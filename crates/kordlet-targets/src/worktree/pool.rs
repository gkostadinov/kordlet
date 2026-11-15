//! The pool of prepared worktrees and the card and gate worktrees taken from it (`ARCHITECTURE.md` 4.12, P4-13). Flag
//! `WarmWorktrees`.
//!
//! ```text
//! <project>/pool/wt-01 ... wt-0k     prepared worktrees at the tracked head
//! <project>/cards/<card>/            the card's worktree: lives for the whole card on this machine
//! <project>/gates/<card>-<commit>/   a clean checkout of an exact checkpoint for the trusted commands
//! ```
//!
//! A card takes a prepared worktree (a rename and a checkout of its base: well under 2 seconds on a fixture
//! repository) or keeps its own. Trusted gates run in a clean checkout of exactly the checkpoint commit, never in the
//! agent's working directory. Every use of a card worktree goes through the worktree lock (`wtlock`), which the
//! caller holds.
//!
//! **Wiring** (`Workspace::prepare` with a claim that carries `warm_worktrees`). The project's bare mirror lives in
//! the worker's state (`<state>/projects/<project>/mirror.git`, its `origin` the enrolled root) and its trees under
//! `<worktrees>/.warm/<project>/`. An agent stage takes its card's worktree (the card is the run) under the card's
//! worktree lock; a card worktree another attempt holds, or one holding uncommitted work (kept, retained and listed,
//! never cleaned), sends the attempt to a worktree of its own. A trusted stage gets a gate checkout of its own. The
//! attempt's branch is made in the mirror, as v1 makes it in the enrolled repository. A base the mirror cannot get
//! falls back to v1's checkout. Every warm worktree is recorded (`warm-worktrees.json`); retention, the disk
//! governor (`min_free_disk_gb` its floor) and the pool's refill run with the worker's checkout retention
//! (`Workspace::gc`), which touches nothing while no warm worktree was ever made.

use std::path::{Path, PathBuf};

use kordlet_types::failure::FailureCode;

use super::checkout::{JobSpec, Workspace, checkout_failed, identifier, is_identifier, is_revision, path_arg};
use super::governor::{Action, Candidate, DiskGovernor, TreeKind};
use super::mirror::BareMirror;
use super::registry::{APP_WORKTREES, Entry, WARM_WORKTREES};
use super::retention::{GcPolicy, GcReport, Removal, is_agent_stage, retention_due};
use super::wtlock::{Guard, Holder, WorktreeLock};

/// The directory under the worker's worktree root that holds every project's warm trees.
pub const WARM_DIR: &str = ".warm";

/// A project's worktrees on one node.
#[derive(Debug, Clone)]
pub struct Pool {
    mirror: BareMirror,
    root: PathBuf,
    size: usize,
}

impl Pool {
    /// The pool under `root` (the project's directory) with `size` prepared worktrees.
    pub fn new(mirror: BareMirror, root: &Path, size: usize) -> Pool {
        Pool {
            mirror,
            root: root.to_path_buf(),
            size,
        }
    }

    fn pool_dir(&self) -> PathBuf {
        self.root.join("pool")
    }

    /// The card's worktree directory.
    pub fn card_dir(&self, card_id: &str) -> PathBuf {
        self.root.join("cards").join(card_id)
    }

    /// The prepared worktrees now.
    pub fn prepared(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(self.pool_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(".git").exists())
            .collect();
        out.sort();
        out
    }

    /// Prepares worktrees at `rev` until the pool holds its size; answers how many were made.
    pub fn prepare(&self, rev: &str) -> Result<usize, FailureCode> {
        std::fs::create_dir_all(self.pool_dir()).map_err(|e| checkout_failed(&format!("Cannot make the pool: {e}")))?;
        let mut made = 0;
        let mut n = 0;
        while self.prepared().len() < self.size {
            n += 1;
            let dir = self.pool_dir().join(format!("wt-{n:02}"));
            if dir.exists() {
                continue;
            }
            self.mirror.add_worktree(&dir, rev)?;
            made += 1;
        }
        Ok(made)
    }

    fn checkout(&self, dir: &Path, rev: &str) -> Result<(), FailureCode> {
        let git = self.mirror.git();
        git.git(dir, &["checkout", "-q", "--force", "--detach", rev])?;
        git.git(dir, &["clean", "-q", "-fdx"])?;
        Ok(())
    }

    /// The card's worktree checked out at `rev`: its own when it has one, else a prepared one moved into place, else
    /// a new one.
    pub fn allocate(&self, card_id: &str, rev: &str) -> Result<PathBuf, FailureCode> {
        if !is_identifier(card_id) || !is_revision(rev) {
            return Err(checkout_failed("Invalid card or revision for a worktree"));
        }
        let dir = self.card_dir(card_id);
        if dir.join(".git").exists() {
            self.checkout(&dir, rev)?;
            return Ok(dir);
        }
        std::fs::create_dir_all(self.root.join("cards"))
            .map_err(|e| checkout_failed(&format!("Cannot make the card directory: {e}")))?;
        // Another allocation may take the same warm worktree first: a move that fails because its source is gone
        // tries the next one, and with none left a new worktree is made.
        for warm in self.prepared() {
            let moved = self
                .mirror
                .git()
                .try_git(
                    self.mirror.path(),
                    &["worktree", "move", &path_arg(&warm), &path_arg(&dir)],
                )?
                .ok();
            if moved {
                self.checkout(&dir, rev)?;
                return Ok(dir);
            }
            if warm.exists() && !dir.exists() {
                return Err(checkout_failed("A prepared worktree could not be moved into place"));
            }
            if dir.join(".git").exists() {
                self.checkout(&dir, rev)?;
                return Ok(dir);
            }
        }
        self.mirror.add_worktree(&dir, rev)?;
        Ok(dir)
    }

    /// A clean checkout of exactly `checkpoint` for the trusted commands; never the card's own directory.
    pub fn gate_checkout(&self, card_id: &str, checkpoint: &str) -> Result<PathBuf, FailureCode> {
        if !is_identifier(card_id) || !is_revision(checkpoint) {
            return Err(checkout_failed("Invalid card or checkpoint for a gate"));
        }
        let dir = self.root.join("gates").join(format!("{card_id}-{}", &checkpoint[..12]));
        if dir.exists() {
            self.mirror.remove_worktree(&dir)?;
        }
        std::fs::create_dir_all(self.root.join("gates"))
            .map_err(|e| checkout_failed(&format!("Cannot make the gate directory: {e}")))?;
        self.mirror.add_worktree(&dir, checkpoint)?;
        Ok(dir)
    }

    /// Removes a gate checkout after use, or a finished card's worktree.
    pub fn remove(&self, dir: &Path) -> Result<(), FailureCode> {
        self.mirror.remove_worktree(dir)
    }
}

/// A warm worktree an attempt was given.
#[derive(Debug)]
pub(crate) struct WarmCheckout {
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
    /// The worktree lock of a card's or a gate's worktree.
    pub(crate) guard: Option<Guard>,
}

impl Workspace {
    /// The project's bare mirror, its `origin` the enrolled root.
    fn warm_mirror(&self, project: &str, root: &Path) -> Result<BareMirror, FailureCode> {
        let dir = self.cfg.state.join("projects").join(project);
        kordlet_proc::private_dir(&self.cfg.state.join("projects")).map_err(|e| checkout_failed(&e.to_string()))?;
        kordlet_proc::private_dir(&dir).map_err(|e| checkout_failed(&e.to_string()))?;
        BareMirror::open(self.git.clone(), &dir.join("mirror.git"), &path_arg(root))
    }

    fn mirror_has(&self, mirror: &BareMirror, rev: &str) -> Result<bool, FailureCode> {
        Ok(self
            .git
            .try_git(mirror.path(), &["cat-file", "-e", &format!("{rev}^{{commit}}")])?
            .ok())
    }

    /// The project's warm trees' directory, made private (or with the owner's permissions under an owner-chosen root).
    fn warm_root(&self, project: &str) -> Result<PathBuf, FailureCode> {
        let base = self.cfg.worktrees.join(WARM_DIR);
        let dir = base.join(project);
        let made = if self.cfg.external_worktrees {
            std::fs::create_dir_all(&dir)
        } else {
            kordlet_proc::private_dir(&base).and_then(|()| kordlet_proc::private_dir(&dir))
        };
        made.map_err(|e| checkout_failed(&e.to_string()))?;
        Ok(dir)
    }

    /// The warm worktree of one attempt at `base`, or `None` when the mirror cannot get the base (the caller makes
    /// v1's checkout). See the module's wiring.
    pub(crate) fn warm_worktree(
        &self,
        job: &JobSpec,
        root: &Path,
        base: &str,
        attempt: &str,
    ) -> Result<Option<WarmCheckout>, FailureCode> {
        let project = identifier(&job.project, "project")?;
        let card = identifier(&job.run_id, "run id")?;
        let mirror = self.warm_mirror(&project, root)?;
        if !self.mirror_has(&mirror, base)? {
            mirror.fetch()?;
        }
        if !self.mirror_has(&mirror, base)? {
            let _ = self
                .git
                .try_git(mirror.path(), &["fetch", "-q", "--no-tags", "origin", base])?;
        }
        if !self.mirror_has(&mirror, base)? {
            return Ok(None);
        }
        let warm_root = self.warm_root(&project)?;
        let pool = Pool::new(mirror.clone(), &warm_root, self.cfg.warm_pool_size);
        let holder = Holder::current(&job.id, job.attempt, job.fence);
        let lock = |dir: &Path| WorktreeLock::acquire(dir, holder.clone()).ok();
        let (path, guard) = if is_agent_stage(Some(&job.stage)) {
            let card_dir = pool.card_dir(&card);
            match lock(&card_dir) {
                Some(guard) if !card_dir.exists() || !self.holds_work(&card_dir, None).unwrap_or(true) => {
                    (pool.allocate(&card, base)?, Some(guard))
                }
                held => {
                    // In use by another attempt, or holding work that must not be cleaned: kept as it is, and the
                    // attempt gets a worktree of its own.
                    if held.is_some() {
                        self.registry
                            .record(WARM_WORKTREES, &card_dir, |e| e.retained = Some(true))
                            .map_err(|e| checkout_failed(&e.to_string()))?;
                    }
                    drop(held);
                    let own = pool.card_dir(attempt);
                    let guard = lock(&own).ok_or_else(|| checkout_failed("The attempt's warm worktree is held"))?;
                    (pool.allocate(attempt, base)?, Some(guard))
                }
            }
        } else {
            let gate_dir = warm_root.join("gates").join(format!("{attempt}-{}", &base[..12]));
            let guard = lock(&gate_dir).ok_or_else(|| checkout_failed("The gate checkout is held"))?;
            (pool.gate_checkout(attempt, base)?, Some(guard))
        };
        let branch = self.branch_of(attempt);
        self.git.git(&path, &["switch", "-q", "-C", &branch])?;
        let now = kordlet_proc::clock::wall_us().0 as f64 / 1e6;
        self.registry
            .record(WARM_WORKTREES, &path, |e| {
                e.job_id = Some(job.id.clone());
                e.stage = Some(job.stage.clone());
                e.created_at = Some(now);
                e.finished_at = None;
                e.retained = None;
                e.extra.insert("project".into(), project.clone().into());
                e.extra.insert("root".into(), path_arg(root).into());
                e.extra.insert("base".into(), base.into());
                e.extra.insert("branch".into(), branch.clone().into());
            })
            .map_err(|e| checkout_failed(&e.to_string()))?;
        Ok(Some(WarmCheckout { path, branch, guard }))
    }

    /// Retention, the disk governor and the pools' refill of the warm trees; nothing at all while no warm worktree was
    /// ever made. A finished, clean worktree past its retention (a gate at once; every finished one under pressure)
    /// is removed under its lock; one holding work is retained and listed, never removed. When the trees pass their
    /// budget or free space falls under the floor (`min_free_bytes`), the governor's plan evicts in its order, and what
    /// it cannot free is `capacity.disk_low` with the numbers. With room above the floor, each project's pool is
    /// refilled at its most recent base.
    pub(crate) fn warm_gc(&self, policy: &GcPolicy, now_s: f64) -> GcReport {
        let mut report = GcReport::default();
        let entries = self.registry.load(WARM_WORKTREES);
        if entries.is_empty() && !self.cfg.worktrees.join(WARM_DIR).exists() {
            return report;
        }
        let mut live: Vec<(PathBuf, Entry)> = Vec::new();
        for (text, entry) in entries {
            if Path::new(&text).exists() {
                live.push((PathBuf::from(text), entry));
            } else {
                let _ = self.registry.forget(WARM_WORKTREES, &text);
            }
        }
        // Retention.
        let mut kept: Vec<(PathBuf, Entry)> = Vec::new();
        for (path, entry) in live {
            let finished = entry.finished_at.is_some();
            let retention = if policy.pressure || !is_agent_stage(entry.stage.as_deref()) {
                0.0
            } else {
                policy.job_retention_s
            };
            if !finished || entry.retained == Some(true) || !retention_due(&entry, retention, now_s, now_s) {
                kept.push((path, entry));
                continue;
            }
            // A branch not yet in the enrolled repository keeps its worktree until it is.
            if entry.extra.get("unpublished") == Some(&serde_json::Value::Bool(true)) {
                if let Some(branch) = self.warm_publish_branch(&entry) {
                    report.unpublished.push(branch);
                    kept.push((path, entry));
                    continue;
                }
                let _ = self.registry.record(WARM_WORKTREES, &path, |e| {
                    e.extra.remove("unpublished");
                });
            }
            match self.warm_remove(&path) {
                Some(true) => report.removed.push(path),
                Some(false) => {
                    let _ = self.registry.record(WARM_WORKTREES, &path, |e| e.retained = Some(true));
                    report.retained.push(path.clone());
                    kept.push((path, entry));
                }
                None => {
                    report.deferred.push(path.clone());
                    kept.push((path, entry));
                }
            }
        }
        // The disk governor.
        let free = self.free_or_floor(self.cfg.min_free_bytes);
        let bounded = self.cfg.warm_budget_bytes != u64::MAX;
        if free < self.cfg.min_free_bytes || bounded {
            let protected: Vec<PathBuf> = self
                .registry
                .load(APP_WORKTREES)
                .values()
                .filter_map(|e| e.owner.as_ref().map(PathBuf::from))
                .collect();
            let governor = DiskGovernor {
                budget_bytes: self.cfg.warm_budget_bytes,
                floor_bytes: self.cfg.min_free_bytes,
                protected_paths: protected,
            };
            let mut candidates: Vec<Candidate> = kept
                .iter()
                .map(|(path, entry)| Candidate {
                    path: path.clone(),
                    kind: if entry.finished_at.is_some() {
                        TreeKind::FinishedCard
                    } else {
                        TreeKind::InUse
                    },
                    bytes: dir_bytes(path),
                    last_used: entry.finished_at.or(entry.created_at).unwrap_or(0.0) as i64,
                    dirty: entry.retained == Some(true),
                })
                .collect();
            for prepared in self.warm_pools() {
                for extra in prepared.prepared() {
                    candidates.push(Candidate {
                        bytes: dir_bytes(&extra),
                        path: extra,
                        kind: TreeKind::PoolExtra,
                        last_used: 0,
                        dirty: false,
                    });
                }
            }
            let used = candidates.iter().map(|c| c.bytes).sum();
            let plan = governor.plan(&candidates, used, free);
            for action in plan.actions {
                match action {
                    Action::Delete(path) => {
                        if self.warm_remove(&path) == Some(true) {
                            report.removed.push(path);
                        }
                    }
                    Action::BundleAndList(path) => {
                        let _ = self.registry.record(WARM_WORKTREES, &path, |e| e.retained = Some(true));
                        if !report.retained.contains(&path) {
                            report.retained.push(path);
                        }
                    }
                }
            }
            report.disk_low = plan.short;
        }
        // The pools' refill, with room above the floor only.
        if self.free_or_floor(self.cfg.min_free_bytes) >= self.cfg.min_free_bytes && !policy.pressure {
            for (pool, base) in self.warm_pools_with_base() {
                let _ = pool.prepare(&base);
            }
        }
        report
    }

    /// Puts a finished attempt's branch into the enrolled repository, as v1's checkout leaves it there: the step's
    /// commits stay reachable in the owner's repository whatever becomes of the warm worktree. Objects and the one
    /// branch only; nothing is checked out and no hook runs.
    ///
    /// Answers the branch when it could not be put there: the branch stays in the mirror (a fetch never prunes the
    /// mirror's own branches), the worktree is kept, and the next retention pass tries again.
    pub(crate) fn warm_publish_branch(&self, entry: &Entry) -> Option<String> {
        let text = |k: &str| {
            entry
                .extra
                .get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let (Some(project), Some(root), Some(branch)) = (text("project"), text("root"), text("branch")) else {
            return None;
        };
        let mirror = self.cfg.state.join("projects").join(&project).join("mirror.git");
        if !branch.starts_with("codex/swarm-") {
            return None;
        }
        if !mirror.join("HEAD").exists() {
            return Some(branch);
        }
        let fetched = self.git.run_unchecked(
            Path::new(&root),
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--no-write-fetch-head",
                &path_arg(&mirror),
                &format!("+refs/heads/{branch}:refs/heads/{branch}"),
            ],
            std::time::Duration::from_secs(300),
        );
        if fetched.is_ok_and(|o| o.ok()) {
            None
        } else {
            tracing::warn!(target: "kordlet::worktree", %branch, "an attempt's branch could not be put into the enrolled repository; it stays in the project's mirror");
            Some(branch)
        }
    }

    /// Removes one warm worktree under its lock: `Some(true)` removed, `Some(false)` it holds work (kept), `None` it
    /// is in use or could not be removed now.
    fn warm_remove(&self, path: &Path) -> Option<bool> {
        let holder = Holder::current("warm-gc", 0, 0);
        let guard = WorktreeLock::acquire(path, holder).ok()?;
        if self.holds_work(path, None).unwrap_or(true) && !is_gate(path) {
            return Some(false);
        }
        let removed = matches!(self.remove_worktree(path), Removal::Done);
        drop(guard);
        if removed {
            let _ = self.registry.forget(WARM_WORKTREES, &path.to_string_lossy());
            WorktreeLock::remove(path);
        }
        removed.then_some(true)
    }

    /// Each project's pool, from the warm entries' projects.
    fn warm_pools(&self) -> Vec<Pool> {
        self.warm_pools_with_base().into_iter().map(|(pool, _)| pool).collect()
    }

    /// Each project's pool with its most recent base.
    fn warm_pools_with_base(&self) -> Vec<(Pool, String)> {
        let mut latest: std::collections::BTreeMap<String, (f64, String, String)> = Default::default();
        for entry in self.registry.load(WARM_WORKTREES).values() {
            let text = |k: &str| {
                entry
                    .extra
                    .get(k)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            };
            let (Some(project), Some(root), Some(base)) = (text("project"), text("root"), text("base")) else {
                continue;
            };
            let at = entry.created_at.unwrap_or(0.0);
            if latest.get(&project).is_none_or(|(t, _, _)| at > *t) {
                latest.insert(project, (at, root, base));
            }
        }
        latest
            .into_iter()
            .filter_map(|(project, (_, root, base))| {
                let mirror = self.state_mirror(&project, &root)?;
                let dir = self.cfg.worktrees.join(WARM_DIR).join(&project);
                Some((Pool::new(mirror, &dir, self.cfg.warm_pool_size), base))
            })
            .collect()
    }

    /// The mirror of a project that has one already; never makes one.
    fn state_mirror(&self, project: &str, root: &str) -> Option<BareMirror> {
        let path = self.cfg.state.join("projects").join(project).join("mirror.git");
        path.join("HEAD")
            .exists()
            .then(|| BareMirror::open(self.git.clone(), &path, root).ok())
            .flatten()
    }
}

/// Whether a warm worktree is a gate checkout: it holds nothing of an agent's, so it is removed whatever its state.
fn is_gate(path: &Path) -> bool {
    path.parent().and_then(Path::file_name).is_some_and(|n| n == "gates")
}

/// The bytes of the files under `path`, links not followed; what cannot be read counts as nothing.
fn dir_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::worktree::checkout::Git;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@localhost",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_card_takes_a_warm_worktree_fast_and_a_gate_never_shares_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, project) = (tmp.path().join("origin"), tmp.path().join("project"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        for n in 0..50 {
            std::fs::write(origin.join(format!("f{n}.txt")), format!("{n}\n")).unwrap();
        }
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "base"]);
        let base = git(&origin, &["rev-parse", "HEAD"]);
        std::fs::write(origin.join("f0.txt"), "changed\n").unwrap();
        git(&origin, &["commit", "-q", "-am", "next"]);
        let next = git(&origin, &["rev-parse", "HEAD"]);
        let mirror = BareMirror::open(
            Git::new(&tmp.path().join("state")),
            &project.join("mirror.git"),
            &origin.to_string_lossy(),
        )
        .unwrap();
        mirror.fetch().unwrap();
        assert_eq!(mirror.head("main").unwrap(), next);
        let pool = Pool::new(mirror, &project, 2);
        assert_eq!(pool.prepare(&base).unwrap(), 2);
        let started = Instant::now();
        let card = pool.allocate("card-1", &base).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(pool.prepared().len(), 1, "it took a prepared worktree");
        assert_eq!(git(&card, &["rev-parse", "HEAD"]), base);
        // The agent edits; the card keeps its worktree and moves to a new base.
        std::fs::write(card.join("scratch.txt"), "work in progress").unwrap();
        let again = pool.allocate("card-1", &next).unwrap();
        assert_eq!(again, card);
        assert_eq!(git(&card, &["rev-parse", "HEAD"]), next);
        // The gate is a clean checkout of exactly the checkpoint, apart from the agent's directory.
        std::fs::write(card.join("dirty.txt"), "agent").unwrap();
        let gate = pool.gate_checkout("card-1", &next).unwrap();
        assert_ne!(gate, card);
        assert!(!gate.starts_with(&card) && !card.starts_with(&gate));
        assert_eq!(git(&gate, &["rev-parse", "HEAD"]), next);
        assert!(!gate.join("dirty.txt").exists());
        pool.remove(&gate).unwrap();
        assert!(!gate.exists());
        assert!(pool.allocate("../escape", &base).is_err());
        // A live attempt's branch is the mirror's own: a fetch, while the card works on it, never prunes it.
        git(&card, &["switch", "-q", "-C", "codex/swarm-w-live-attempt-1"]);
        std::fs::write(card.join("work.txt"), "committed").unwrap();
        git(&card, &["add", "work.txt"]);
        git(&card, &["commit", "-q", "-m", "attempt work"]);
        let tip = git(&card, &["rev-parse", "HEAD"]);
        std::fs::write(origin.join("f1.txt"), "moved\n").unwrap();
        git(&origin, &["commit", "-q", "-am", "origin moves"]);
        pool.mirror.fetch().unwrap();
        let live = git(
            pool.mirror.path(),
            &["rev-parse", "refs/heads/codex/swarm-w-live-attempt-1"],
        );
        assert_eq!(live, tip, "the live branch survived the fetch");
        assert_eq!(pool.mirror.head("main").unwrap(), git(&origin, &["rev-parse", "HEAD"]));
    }
}
