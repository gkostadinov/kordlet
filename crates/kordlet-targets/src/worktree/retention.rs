//! Retention of finished checkouts and disk pressure.
//!
//! Agent checkouts are kept for inspection for 72 hours after the job finished; unfinished ones a day longer.
//! Trusted command stages (test, merge, deploy) hold nothing new once reported and are removed at once. A checkout
//! with uncommitted work is marked retained, listed by `dispositions` and never removed: deletion of dirty work
//! only happens through an owner action. Under disk pressure every finished checkout is due, oldest first, until
//! free space is back above the floor. The branch of a removed worktree stays, so the job's commits remain in the
//! enrolled repository.
//!
//! Ported from `swarmhub/worker.py:916-994` (`_gc_job_worktrees`, `_free_bytes`, `_relieve_disk_pressure`),
//! `:996-1026` (`_gc_owner_worktrees`) and `:2112-2136` (`_finish_worktrees`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_types::failure::{FailureClass, FailureCode};
use kordlet_types::time::TsUs;
use serde_json::json;

use super::bundle::sha256_hex;
use super::checkout::{
    DEPENDENCY_EXCLUDES, GIT_TIMEOUT, OWNER_WORKTREE_PREFIX, PinnedGit, Workspace, WorkspaceConfig, checkout_failed,
    fail, filled_gitlinks, gitlink_line, is_identifier, path_arg, repository_dir,
};
use super::pool::keeps_warm;
use super::registry::{APP_WORKTREES, Entry, JOB_WORKTREES, WARM_WORKTREES};
use super::wtlock::{Holder, WorktreeLock};

/// Below this much free disk a fresh checkout and its dependencies would fail with `disk_full`, so the worker
/// claims nothing.
pub const CLAIM_FLOOR_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// The shortest time between two pressure passes before a claim. A pass measures every kept checkout, and a card's
/// warm worktree with a Rust build tree in it takes minutes to walk: run before every claim while the disk stayed
/// below `min_free_bytes` (with nothing finished left to remove), it held a freshly restarted worker from claiming
/// anything for minutes on 2026-12-06. In between, only the claim floor is checked.
pub const PRESSURE_PASS_EVERY_US: i64 = 300 * 1_000_000;
/// The registry field that says why a checkout is retained, when it is not uncommitted work.
pub const RETAINED_REASON: &str = "retained_reason";
/// [`RETAINED_REASON`] of a worktree whose `.git` no longer leads to the repository the worker made it in: no Git
/// command runs there, and every later pass checks it again, releasing it once it leads there again.
pub const PIN_REFUSED: &str = "pin_refused";

/// Whether a registry entry is retained only because its worktree's `.git` was refused ([`PIN_REFUSED`]).
pub(crate) fn pin_refused(entry: &Entry) -> bool {
    entry.retained == Some(true)
        && entry.extra.get(RETAINED_REASON).and_then(serde_json::Value::as_str) == Some(PIN_REFUSED)
}

/// Marks an entry retained because its worktree's `.git` was refused ([`PIN_REFUSED`]).
pub(crate) fn mark_refused(e: &mut Entry) {
    e.retained = Some(true);
    e.extra.insert(RETAINED_REASON.into(), PIN_REFUSED.into());
}

/// Clears a refusal ([`PIN_REFUSED`]) once the worktree's `.git` leads to its repository again.
pub(crate) fn clear_refused(e: &mut Entry) {
    if e.extra.get(RETAINED_REASON).and_then(serde_json::Value::as_str) == Some(PIN_REFUSED) {
        e.retained = None;
        e.extra.remove(RETAINED_REASON);
    }
}

/// Marks an entry retained because it holds work: a refusal it carried no longer applies.
pub(crate) fn mark_holding(e: &mut Entry) {
    e.retained = Some(true);
    e.extra.remove(RETAINED_REASON);
}

/// Stages whose work is kept for inspection; every other stage is a trusted command stage.
pub const AGENT_STAGES: [&str; 5] = ["plan", "brainstorm", "implement", "review", "answer"];

/// A linked worktree's Git administration (`<common>/worktrees/<name>`) as the worker reads it without trusting it:
/// a session that could write it could point `commondir` at a repository of its own, whose configuration (a clean
/// filter, a textconv, a merge driver) the worker's own Git commands would then run, or move `HEAD` and `MERGE_HEAD`
/// so the worker commits elsewhere. [`admin_state`] checks it and reads what must not change behind the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminState {
    /// The worktree's own Git directory, `<common>/worktrees/<one name>`.
    pub git_dir: PathBuf,
    /// The common Git directory it belongs to.
    pub common_dir: PathBuf,
    pub head: Option<Vec<u8>>,
    pub merge_head: Option<Vec<u8>>,
    pub config_worktree: Option<Vec<u8>>,
}

/// The state of an operation no worker step leaves behind for an agent: a sequencer, a rebase, a cherry-pick, a
/// revert or a bisection.
pub const FOREIGN_GIT_STATE: &[&str] = &[
    "sequencer",
    "rebase-merge",
    "rebase-apply",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];

/// A file of a Git directory, read without following a link, at most 64 KiB; `None` when it is missing.
fn admin_file(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, &'static str> {
    match kordlet_proc::fs::read_regular(&dir.join(name), 64 * 1024) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("a Git administration file is not a plain file"),
    }
}

/// Checks a linked worktree's Git administration with the worker's one check ([`PinnedGit::check`]) and reads what a
/// session must not change behind the worker: `dotgit` is the worktree's `.git` file as the worker made it (or, when
/// `None`, as it is now), the common directory must be one of `commons` (when any is given), and no state of an
/// operation the worker never starts for an agent may be there ([`FOREIGN_GIT_STATE`]). Why not, otherwise.
pub fn admin_state(worktree: &Path, dotgit: Option<&[u8]>, commons: &[PathBuf]) -> Result<AdminState, &'static str> {
    let commons: Vec<PathBuf> = commons.iter().filter_map(|c| std::fs::canonicalize(c).ok()).collect();
    let pinned = PinnedGit::inspect(worktree, dotgit, |common| {
        commons.is_empty() || commons.iter().any(|c| c == common)
    })?;
    if FOREIGN_GIT_STATE
        .iter()
        .any(|name| std::fs::symlink_metadata(pinned.git_dir.join(name)).is_ok())
    {
        return Err("an operation the worker did not start is in progress");
    }
    Ok(AdminState {
        head: admin_file(&pinned.git_dir, "HEAD")?,
        merge_head: admin_file(&pinned.git_dir, "MERGE_HEAD")?,
        config_worktree: admin_file(&pinned.git_dir, "config.worktree")?,
        git_dir: pinned.git_dir,
        common_dir: pinned.common,
    })
}

/// When a checkout is due for removal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GcPolicy {
    /// Seconds an agent checkout is kept after its job finished.
    pub job_retention_s: f64,
    /// Seconds a worktree in an owner's checkout is kept after its job finished.
    pub owner_retention_s: f64,
    /// Every finished checkout is due, oldest first, until `min_free_bytes` is free again.
    pub pressure: bool,
    pub min_free_bytes: u64,
}

impl GcPolicy {
    /// The policy of a worker's settings.
    pub fn from_config(cfg: &WorkspaceConfig, pressure: bool) -> Self {
        GcPolicy {
            job_retention_s: cfg.job_retention_hours * 3600.0,
            owner_retention_s: cfg.owner_retention_hours * 3600.0,
            pressure,
            min_free_bytes: cfg.min_free_bytes,
        }
    }
}

/// What a pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Worktrees removed.
    pub removed: Vec<PathBuf>,
    /// Checkouts newly marked retained because they hold uncommitted work.
    pub retained: Vec<PathBuf>,
    /// Removals that failed or were refused because the worktree is in use; the next pass retries them.
    pub deferred: Vec<PathBuf>,
    /// A directory a process still holds open (`workspace.locked`), with the holder when it is known.
    pub locked: Vec<(PathBuf, Option<String>)>,
    /// `WarmWorktrees`: the warm trees still do not fit after eviction: `capacity.disk_low` with the numbers.
    pub disk_low: Option<String>,
    /// `WarmWorktrees`: attempt branches that could not be put into the enrolled repository yet; each stays in the
    /// project's mirror with its worktree, and the next pass tries again.
    pub unpublished: Vec<String>,
    /// `WarmWorktrees`: attempt branches the enrolled repository could not take after repeated passes, or whose target
    /// stayed gone, each with the bundle of its commits in the worker's state: those bundled by this pass and those an
    /// earlier pass bundled that are still not in the enrolled repository (every pass tries them again,
    /// `pool::BUNDLED_BRANCHES`). They no longer keep their worktree.
    pub bundled: Vec<(String, PathBuf)>,
}

impl GcReport {
    fn merge(&mut self, other: GcReport) {
        self.removed.extend(other.removed);
        self.retained.extend(other.retained);
        self.deferred.extend(other.deferred);
        self.locked.extend(other.locked);
        if other.disk_low.is_some() {
            self.disk_low = other.disk_low;
        }
        self.unpublished.extend(other.unpublished);
        self.bundled.extend(other.bundled);
    }
}

/// A retained checkout: it holds uncommitted work, so it is listed and kept.
#[derive(Debug, Clone, PartialEq)]
pub struct DirtyCheckout {
    pub path: PathBuf,
    /// Which registry holds it: `job`, `app` or `warm`.
    pub registry: &'static str,
    pub job_id: Option<String>,
    pub stage: Option<String>,
    pub finished_at: Option<f64>,
    /// Why it is kept when that is not uncommitted work: [`PIN_REFUSED`], its `.git` no longer leads to the repository
    /// the worker made it in.
    pub reason: Option<String>,
}

/// Bytes free for an unprivileged user on the filesystem of `path`; none when it cannot be read.
pub fn free_bytes(path: &Path) -> Option<u64> {
    kordlet_proc::sysfacts::free_disk(path).ok()
}

fn seconds(now: TsUs) -> f64 {
    now.0 as f64 / 1e6
}

/// Finished entries wait the retention window; unfinished ones a day longer.
pub(crate) fn retention_due(entry: &Entry, retention_s: f64, now_s: f64, created: f64) -> bool {
    match entry.finished_at {
        Some(finished) => now_s - finished >= retention_s,
        None => now_s - entry.created_at.unwrap_or(created) >= retention_s + 86_400.0,
    }
}

pub(crate) fn is_agent_stage(stage: Option<&str>) -> bool {
    stage.is_none_or(|s| AGENT_STAGES.contains(&s))
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

impl Workspace {
    /// Free bytes where checkouts are made; unknown reads as the floor, so nothing is removed early and claiming
    /// continues.
    pub(crate) fn free_or_floor(&self, floor: u64) -> u64 {
        let place = if self.cfg.worktrees.exists() {
            &self.cfg.worktrees
        } else {
            &self.cfg.state
        };
        free_bytes(place).unwrap_or(floor)
    }

    /// Removes finished checkouts that are due. Job worktrees first, then the owner-checkout ones.
    pub fn gc(&self, policy: &GcPolicy, now: TsUs) -> GcReport {
        let mut report = self.gc_job_worktrees(policy, seconds(now));
        report.merge(self.gc_owner_worktrees(policy, seconds(now)));
        // `WarmWorktrees`: nothing at all while no warm worktree was ever made.
        report.merge(self.warm_gc(policy, seconds(now)));
        report
    }

    /// Removes a finished job worktree of this worker at once so a later attempt of its run can be built at the same
    /// path (`LeadSession`, [`Workspace::prepare_reusing`]). Only what a retention pass would remove when due: an entry
    /// of the job worktree registry whose job finished, that is not retained, is a real linked worktree (not a link),
    /// is still on its own attempt branch and holds no uncommitted work, and whose lock no live holder has. Its branch
    /// stays. Answers whether it was removed; anything else leaves it untouched.
    pub fn reclaim(&self, path: &Path) -> bool {
        let text = path.to_string_lossy().into_owned();
        let Some(entry) = self.registry.load(JOB_WORKTREES).get(&text).cloned() else {
            return false;
        };
        let marker_is_file = std::fs::symlink_metadata(path.join(".git")).is_ok_and(|m| m.is_file());
        // One kept only because its `.git` was refused is checked again here: restored, it is reclaimed like any other.
        let refused = pin_refused(&entry);
        if entry.finished_at.is_none() || (entry.retained == Some(true) && !refused) || is_link(path) || !marker_is_file
        {
            return false;
        }
        let Pin::Checked(pinned) = self.pin_worktree(path, &entry) else {
            return false;
        };
        if refused {
            let _ = self.registry.record(JOB_WORKTREES, path, clear_refused);
        }
        let expected = self.attempt_branch(path, &entry);
        if !matches!(self.holds_work(&pinned, Some(&expected)), Ok(false)) {
            return false;
        }
        let Ok(guard) = WorktreeLock::acquire(path, Holder::current("reclaim", 0, 0)) else {
            return false;
        };
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let digest = sha256_hex(resolved.to_string_lossy().as_bytes());
        if !matches!(self.remove_worktree(&pinned), Removal::Done) {
            return false;
        }
        let _ = self.registry.forget(JOB_WORKTREES, &text);
        let _ = std::fs::remove_file(self.cfg.state.join("dependency-cache").join(format!("{digest}.json")));
        drop(guard);
        WorktreeLock::remove(path);
        true
    }

    /// The branch a job worktree's attempt runs on: the one its registry entry records (a worktree built at an earlier
    /// attempt's path), else the one its folder name gives, as v1 names it.
    fn attempt_branch(&self, path: &Path, entry: &Entry) -> String {
        let recorded = entry.extra.get("branch").and_then(serde_json::Value::as_str);
        recorded.map(str::to_string).unwrap_or_else(|| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("codex/swarm-{}-{name}", self.cfg.worker_id)
        })
    }

    /// Whether the checked worktree `pinned` holds work that must not be removed: uncommitted changes (installed
    /// dependencies excluded), or a head that is not the attempt's own branch. `expected_head` is the branch to
    /// compare with, when the worktree has one. Git runs through the checked Git directory, never through the
    /// worktree's `.git`.
    pub(crate) fn holds_work(&self, pinned: &PinnedGit, expected_head: Option<&str>) -> Result<bool, FailureCode> {
        if let Some(expected) = expected_head {
            let head = self
                .git
                .run_pinned_unchecked(pinned, &["symbolic-ref", "--quiet", "--short", "HEAD"], GIT_TIMEOUT)?
                .text()
                .to_string();
            if head != expected {
                return Ok(true);
            }
        }
        // `--ignore-submodules=dirty`: a submodule's new commit still shows, but nothing runs inside a nested repository
        // (its own configuration could name a filter). What that leaves out, uncommitted work inside a submodule, is
        // counted below.
        let mut args = vec!["status", "--porcelain", "--ignore-submodules=dirty", "--", "."];
        args.extend(DEPENDENCY_EXCLUDES);
        let status = self.git.run_pinned_unchecked(pinned, &args, Duration::from_secs(120))?;
        if !status.ok() || !status.stdout.trim().is_empty() {
            return Ok(true);
        }
        // A submodule or nested repository the index records (mode 160000) whose folder holds a repository may hold work
        // `worktree remove --force` would delete: it is checked without its own configuration ([`Self::nested_holds_work`]).
        // Only the gitlink lines are kept: a large repository's whole listing passes the output caps.
        let listed = self
            .git
            .run_pinned_lines(pinned, &["ls-files", "-s"], Duration::from_secs(120), &gitlink_line)?;
        if !listed.ok() {
            return Ok(true);
        }
        let Some(found) = filled_gitlinks(&pinned.work_tree, &listed.stdout) else {
            return Ok(true);
        };
        for (dir, recorded) in found {
            let published = self.published_gitlink(pinned, &dir);
            if self.nested_holds_work(&dir, &recorded, published.as_deref(), 0)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The commit the repository's own default head (the mirror's or the enrolled root's `HEAD`, which no session
    /// writes) records for the gitlink at `dir`, if any: a commit the project's published history points at.
    fn published_gitlink(&self, pinned: &PinnedGit, dir: &Path) -> Option<String> {
        let rel = dir.strip_prefix(&pinned.work_tree).ok()?.to_str()?.to_string();
        let git_dir = format!("--git-dir={}", path_arg(&pinned.common));
        let out = self
            .git
            .run_unchecked(&pinned.common, &[&git_dir, "ls-tree", "HEAD", "--", &rel], GIT_TIMEOUT)
            .ok()
            .filter(|o| o.ok())?;
        let line = out.text().lines().next()?.to_string();
        let (meta, path) = line.split_once('\t')?;
        let mut fields = meta.split_whitespace();
        (fields.next() == Some("160000") && path == rel)
            .then(|| fields.nth(1).map(str::to_string))
            .flatten()
    }

    /// Whether a filled submodule or nested repository at `dir`, recorded at commit `recorded`, holds work: its HEAD is
    /// not `recorded`, it has a stash, uncommitted or untracked (not ignored) changes, a filled submodule of its own that
    /// holds work (checked the same way, at most [`NESTED_DEPTH`] deep), or a commit (the recorded one, or a local
    /// branch's tip) that no remote-tracking ref reaches: a repository with no remote holds work, its commits are
    /// nowhere else. Its refs are read as plain files. The changes and the reachability are read by Git through a
    /// private Git directory the worker writes (its index copied, its objects borrowed), with neither its own
    /// configuration nor the user's or the system's: nothing it configures (a filter, a filesystem monitor, a hook) can
    /// run. Refs or files that cannot be read hold work; a Git command that could not run (a timeout, a cancel) or a
    /// private directory that could not be written is an error, so the caller defers the worktree.
    fn nested_holds_work(
        &self,
        dir: &Path,
        recorded: &str,
        published: Option<&str>,
        depth: usize,
    ) -> Result<bool, FailureCode> {
        if depth > NESTED_DEPTH {
            return Ok(true);
        }
        let Some((git_dir, common)) = nested_dirs(&dir.join(".git")) else {
            return Ok(true);
        };
        if std::fs::symlink_metadata(common.join("reftable")).is_ok() {
            return Ok(true);
        }
        let Some(refs) = plain_refs(&common) else {
            return Ok(true);
        };
        let head = match read_text(&git_dir.join("HEAD"), 4096) {
            Some(head) => match head.strip_prefix("ref:") {
                Some(name) => match plain_ref(&git_dir, name.trim()).or_else(|| refs.get(name.trim()).cloned()) {
                    Some(sha) => sha,
                    None => return Ok(true),
                },
                None => head,
            },
            None => return Ok(true),
        };
        if head != recorded || refs.contains_key("refs/stash") {
            return Ok(true);
        }
        let remotes: Vec<&str> = refs
            .iter()
            .filter(|(name, _)| name.starts_with("refs/remotes/"))
            .map(|(_, sha)| sha.as_str())
            .collect();
        let mut tips: Vec<&str> = vec![recorded];
        tips.extend(
            refs.iter()
                .filter(|(name, _)| name.starts_with("refs/heads/"))
                .map(|(_, sha)| sha.as_str()),
        );
        // A submodule Git filled (its Git directory under the superproject's `modules`), checked out at the commit
        // the repository's published head records for it (`published`, never what the worktree's own index says), with
        // no branch at another commit, has no commit of its own. Without a remote-tracking ref nothing else is needed to
        // know that; a repository a session made (its own `.git` directory), or one moved to another commit, still
        // needs one.
        let filled_by_git = std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_file())
            && !std::fs::canonicalize(&git_dir)
                .is_ok_and(|g| g.starts_with(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())))
            && git_dir.components().any(|c| c.as_os_str() == "modules");
        let own_commits = tips.iter().any(|t| *t != recorded);
        let reach_needed = !(remotes.is_empty() && filled_by_git && !own_commits && published == Some(recorded));
        if (reach_needed && remotes.is_empty()) || remotes.len() + tips.len() > NESTED_REFS {
            return Ok(true);
        }
        let Some(index) = kordlet_proc::fs::read_regular(&git_dir.join("index"), 512 << 20).ok() else {
            return Ok(true);
        };
        // The private Git directory: the worker's own configuration, HEAD at `recorded`, the nested repository's index
        // and ignore rules as data, its objects through an alternate. It goes when the check ends, whatever it found.
        let base = self.cfg.state.join(NESTED_CHECKS);
        static CHECKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let private = Scratch(base.join(format!("{}-{n}", std::process::id())));
        let _ = std::fs::remove_dir_all(&private.0);
        let objects = common.join("objects");
        kordlet_proc::private_dir(&base)
            .and_then(|()| kordlet_proc::private_dir(&private.0))
            .and_then(|()| std::fs::create_dir_all(private.0.join("objects/info")))
            .and_then(|()| std::fs::create_dir_all(private.0.join("refs")))
            .and_then(|()| std::fs::create_dir_all(private.0.join("info")))
            .and_then(|()| std::fs::write(private.0.join("HEAD"), format!("{recorded}\n")))
            .and_then(|()| {
                std::fs::write(
                    private.0.join("config"),
                    "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
                )
            })
            .and_then(|()| {
                std::fs::write(
                    private.0.join("objects/info/alternates"),
                    format!("{}\n", objects.display()),
                )
            })
            .and_then(|()| std::fs::write(private.0.join("index"), &index))
            .and_then(|()| {
                // The nested repository's own ignore rules and the owner's global ones (`core.excludesFile`), which
                // the check, run without the user's configuration, would otherwise miss: a `.DS_Store` ignored
                // everywhere is no work. Both are plain lists of patterns.
                let mut exclude =
                    kordlet_proc::fs::read_regular(&common.join("info/exclude"), 1 << 20).unwrap_or_default();
                let global = self.cfg.git_excludes.clone().or_else(global_excludes);
                if let Some(global) = global.and_then(|g| read_bounded(&g, 1 << 20)) {
                    exclude.push(b'\n');
                    exclude.extend(global);
                }
                std::fs::write(private.0.join("info/exclude"), exclude)
            })
            .map_err(|e| {
                checkout_failed(&format!(
                    "A nested repository's check could not write its private directory: {e}"
                ))
            })?;
        self.git.harden(&base, true);
        let git_dir_arg = format!("--git-dir={}", path_arg(&private.0));
        let work_tree = format!("--work-tree={}", path_arg(dir));
        let argv = |args: &[&str]| -> Vec<String> {
            let mut argv = vec![git_dir_arg.clone(), work_tree.clone()];
            argv.extend(args.iter().map(|a| a.to_string()));
            argv
        };
        let run = |args: &[&str]| -> Result<super::checkout::GitOut, FailureCode> {
            let argv = argv(args);
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            self.git.run_unchecked(&private.0, &argv, Duration::from_secs(120))
        };
        let status = run(&["status", "--porcelain", "--ignore-submodules=all"])?;
        if !status.ok() || !status.stdout.trim().is_empty() {
            return Ok(true);
        }
        let mut reach = vec!["rev-list", "--count"];
        reach.extend(tips.iter().copied());
        reach.push("--not");
        reach.extend(remotes.iter().copied());
        if reach_needed {
            let beyond = run(&reach)?;
            if !beyond.ok() || beyond.text() != "0" {
                return Ok(true);
            }
        }
        let listed = {
            let argv = argv(&["ls-files", "-s"]);
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            self.git
                .run_unchecked_lines(&private.0, &argv, Duration::from_secs(120), &gitlink_line)?
        };
        if !listed.ok() {
            return Ok(true);
        }
        let Some(inner) = filled_gitlinks(dir, &listed.stdout) else {
            return Ok(true);
        };
        for (sub, commit) in inner {
            if self.nested_holds_work(&sub, &commit, None, depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Removes what nested-repository checks of an earlier run of the worker left in its state
    /// (`<state>/nested-check/<pid>-<n>`, when it stopped during one). Call it at the worker's start.
    pub fn sweep_nested_checks(&self) -> usize {
        let base = self.cfg.state.join(NESTED_CHECKS);
        let mine = format!("{}-", std::process::id());
        let mut removed = 0;
        for entry in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with(&mine) {
                continue;
            }
            let path = entry.path();
            let gone = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if gone.is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// The worktree at `path` checked ([`PinnedGit::check`]) against the repositories the worker made it from: the
    /// repository its registry entry records (`repo`, a `.git` file there resolved to the repository it names), the
    /// owner checkout it names (`owner`), its project's mirror (`project`), or any project mirror under the worker's
    /// state. A job worktree whose entry names no repository that can be found (made by v1, or before entries recorded
    /// one) is checked against its project's enrolled repository and the repositories recorded for the project's other
    /// job worktrees. [`Pin::Unknown`] when no repository is known for it; [`Pin::Refused`] when one is and the
    /// worktree's `.git` does not lead to it, as after a session repointed it.
    pub(crate) fn pin_worktree(&self, path: &Path, entry: &Entry) -> Pin {
        let real = |p: &Path| std::fs::canonicalize(p).ok();
        let mut repos: Vec<PathBuf> = Vec::new();
        repos.extend(entry.extra.get("repo").and_then(|v| v.as_str()).map(PathBuf::from));
        repos.extend(entry.owner.as_deref().map(|o| Path::new(o).join(".git")));
        repos.extend(
            entry
                .extra
                .get("project")
                .and_then(|v| v.as_str())
                .filter(|p| is_identifier(p))
                .map(|p| self.cfg.state.join("projects").join(p).join("mirror.git")),
        );
        let mut repos: Vec<PathBuf> = repos.iter().filter_map(|r| repository_dir(r)).collect();
        if repos.is_empty() {
            repos = self.project_repos(path);
        }
        let projects = real(&self.cfg.state.join("projects"));
        let mirror = |common: &Path| {
            common.file_name().is_some_and(|n| n == "mirror.git")
                && projects.is_some()
                && common.parent().and_then(Path::parent).map(Path::to_path_buf) == projects
        };
        match PinnedGit::check(path, |common| mirror(common) || repos.iter().any(|r| r == common)) {
            Some(pinned) => Pin::Checked(pinned),
            None if repos.is_empty() => Pin::Unknown,
            None => Pin::Refused,
        }
    }

    /// The repositories of the project a job worktree at `<worktrees>/<project>/<run>/<attempt>` belongs to, resolved:
    /// the common Git directory of its enrolled root ([`Workspace::set_enrolled_roots`]; a session cannot write the
    /// enrolled root), and those recorded (`repo`) for the project's other job worktrees. Empty for any other path.
    fn project_repos(&self, path: &Path) -> Vec<PathBuf> {
        let project = |p: &Path| -> Option<String> {
            let rest = p.strip_prefix(&self.cfg.worktrees).ok()?;
            let parts: Vec<_> = rest.components().collect();
            (parts.len() == 3).then(|| parts[0].as_os_str().to_string_lossy().into_owned())
        };
        let Some(mine) = project(path) else {
            return Vec::new();
        };
        let mut repos: Vec<PathBuf> = Vec::new();
        let root = self
            .enrolled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&mine)
            .cloned();
        if let Some(root) = root.filter(|r| r.is_dir()) {
            let common = self
                .git
                .try_git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .ok()
                .filter(|o| o.ok())
                .and_then(|o| repository_dir(Path::new(o.text())));
            repos.extend(common);
        }
        for (text, entry) in self.registry.load(JOB_WORKTREES) {
            if project(Path::new(&text)).as_ref() != Some(&mine) {
                continue;
            }
            if let Some(repo) = entry
                .extra
                .get("repo")
                .and_then(|v| v.as_str())
                .and_then(|r| repository_dir(Path::new(r)))
                && !repos.contains(&repo)
            {
                repos.push(repo);
            }
        }
        repos
    }

    fn gc_job_worktrees(&self, policy: &GcPolicy, now_s: f64) -> GcReport {
        let mut report = GcReport::default();
        let registry = self.registry.load(JOB_WORKTREES);
        for text in registry.keys() {
            if !Path::new(text).exists() {
                let _ = self.registry.forget(JOB_WORKTREES, text);
            }
        }
        let mut paths = attempt_dirs(&self.cfg.worktrees);
        if policy.pressure {
            // Unfinished checkouts may belong to a running job.
            let finished = |p: &PathBuf| {
                registry
                    .get(&p.to_string_lossy().into_owned())
                    .and_then(|e| e.finished_at)
            };
            paths.retain(|p| finished(p).is_some());
            paths.sort_by(|a, b| {
                finished(a)
                    .partial_cmp(&finished(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        for path in paths {
            if policy.pressure && self.free_or_floor(policy.min_free_bytes) >= policy.min_free_bytes {
                break;
            }
            let text = path.to_string_lossy().into_owned();
            let marker = path.join(".git");
            let entry = registry.get(&text).cloned().unwrap_or_default();
            let marker_is_file = std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file());
            // A worktree kept because its `.git` was refused is checked again each pass.
            let refused = pin_refused(&entry);
            if (entry.retained == Some(true) && !refused) || is_link(&path) || !marker_is_file {
                continue;
            }
            let retention = if policy.pressure || !is_agent_stage(entry.stage.as_deref()) {
                0.0
            } else {
                policy.job_retention_s
            };
            let created = std::fs::metadata(&marker)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0.0, |d| d.as_secs_f64());
            if !retention_due(&entry, retention, now_s, created) {
                continue;
            }
            let pinned = match self.pin_worktree(&path, &entry) {
                Pin::Checked(pinned) => {
                    if refused {
                        tracing::info!(target: "kordlet::worktree", path = %path.display(), "a job worktree whose .git was refused leads to its repository again; it is no longer kept for that");
                        let _ = self.registry.record(JOB_WORKTREES, &path, clear_refused);
                    }
                    pinned
                }
                Pin::Refused if refused => continue,
                Pin::Refused => {
                    tracing::warn!(target: "kordlet::worktree", path = %path.display(), "a finished job worktree's .git no longer leads to the repository it was made in; it is kept (pin_refused), no Git command runs there, and every pass checks it again");
                    let _ = self.registry.record(JOB_WORKTREES, &path, mark_refused);
                    report.retained.push(path);
                    continue;
                }
                Pin::Unknown => {
                    tracing::warn!(target: "kordlet::worktree", path = %path.display(), "a finished job worktree records no repository it was made in, and none is known for its project; it is left as it is");
                    report.deferred.push(path);
                    continue;
                }
            };
            let expected = self.attempt_branch(&path, &entry);
            match self.holds_work(&pinned, Some(&expected)) {
                Ok(true) => {
                    let _ = self.registry.record(JOB_WORKTREES, &path, mark_holding);
                    report.retained.push(path);
                    continue;
                }
                Ok(false) => {}
                Err(_) => {
                    report.deferred.push(path);
                    continue;
                }
            }
            // Never remove a worktree a live holder is still writing into.
            let Ok(guard) = WorktreeLock::acquire(&path, Holder::current("gc", 0, 0)) else {
                report.deferred.push(path);
                continue;
            };
            match self.remove_worktree(&pinned) {
                Removal::Done => {
                    let _ = self.registry.forget(JOB_WORKTREES, &text);
                    let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
                    let digest = sha256_hex(resolved.to_string_lossy().as_bytes());
                    let _ =
                        std::fs::remove_file(self.cfg.state.join("dependency-cache").join(format!("{digest}.json")));
                    drop(guard);
                    WorktreeLock::remove(&path);
                    for parent in path.ancestors().skip(1).take(2) {
                        if std::fs::remove_dir(parent).is_err() {
                            break;
                        }
                    }
                    report.removed.push(path);
                }
                Removal::Deferred => report.deferred.push(path),
                Removal::Locked(holder) => {
                    let _ = self.registry.record(JOB_WORKTREES, &path, |e| {
                        e.extra.insert(
                            "locked".into(),
                            json!({"code": "workspace.locked", "holder": holder.clone()}),
                        );
                    });
                    report.locked.push((path, holder));
                }
            }
        }
        report
    }

    /// `git worktree remove --force` from the repository the checked worktree belongs to ([`PinnedGit::common`]),
    /// never one found through the worktree's `.git`. `--force` only drops installed dependencies, which the status
    /// check ignored. On Windows a failure falls back to a retrying removal; a directory a process still holds open is
    /// reported as locked and left for the next pass.
    pub(crate) fn remove_worktree(&self, pinned: &PinnedGit) -> Removal {
        let path = pinned.work_tree.as_path();
        let removed = self.git.run_in_common(
            pinned,
            &["worktree", "remove", "--force", &path_arg(path)],
            Duration::from_secs(300),
        );
        if removed.is_ok_and(|o| o.ok()) {
            return Removal::Done;
        }
        if cfg!(windows) {
            return match kordlet_proc::windows::remove_dir_all_retry(path, 5, Duration::from_millis(200)) {
                Ok(()) => {
                    let _ = self
                        .git
                        .run_in_common(pinned, &["worktree", "prune"], Duration::from_secs(60));
                    Removal::Done
                }
                Err(kordlet_proc::windows::RemoveError::Locked { holder }) => Removal::Locked(holder),
                Err(_) => Removal::Deferred,
            };
        }
        Removal::Deferred
    }

    fn gc_owner_worktrees(&self, policy: &GcPolicy, now_s: f64) -> GcReport {
        let mut report = GcReport::default();
        let mut entries: Vec<(String, Entry)> = self.registry.load(APP_WORKTREES).into_iter().collect();
        if policy.pressure {
            entries.retain(|(_, e)| e.finished_at.is_some());
            entries.sort_by(|a, b| {
                a.1.finished_at
                    .partial_cmp(&b.1.finished_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        for (text, entry) in entries {
            if policy.pressure && self.free_or_floor(policy.min_free_bytes) >= policy.min_free_bytes {
                break;
            }
            let path = PathBuf::from(&text);
            let owner = PathBuf::from(entry.owner.clone().unwrap_or_default());
            let retention = if policy.pressure { 0.0 } else { policy.owner_retention_s };
            let refused = pin_refused(&entry);
            if !retention_due(&entry, retention, now_s, 0.0) || (entry.retained == Some(true) && !refused) {
                continue;
            }
            let placed = owner.is_absolute()
                && path.parent() == Some(owner.join(".claude").join("worktrees").as_path())
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(OWNER_WORKTREE_PREFIX))
                && owner.join(".git").is_dir();
            if !placed {
                // An unexpected record is left untouched.
                continue;
            }
            self.git.adopt_owner_root(&owner);
            let listed = self
                .git
                .try_git(&owner, &["worktree", "list", "--porcelain"])
                .map(|o| o.lines())
                .unwrap_or_default();
            if listed.contains(&format!("worktree {}", path.to_string_lossy())) {
                // Git runs there only through the owner checkout's own Git directory for it.
                let Some(pinned) = PinnedGit::check_in(&path, &[owner.join(".git")]) else {
                    if !refused {
                        tracing::warn!(target: "kordlet::worktree", path = %path.display(), "a finished worktree in an owner's checkout no longer leads to that checkout's repository; it is kept (pin_refused), no Git command runs there, and every pass checks it again");
                        let _ = self.registry.record(APP_WORKTREES, &path, mark_refused);
                        report.retained.push(path);
                    }
                    continue;
                };
                if refused {
                    let _ = self.registry.record(APP_WORKTREES, &path, clear_refused);
                }
                // Uncommitted work in a placed worktree is kept like any other.
                match self.holds_work(&pinned, None) {
                    Ok(true) => {
                        let _ = self.registry.record(APP_WORKTREES, &path, mark_holding);
                        report.retained.push(path);
                        continue;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        report.deferred.push(path);
                        continue;
                    }
                }
                let _ = self
                    .git
                    .run_in_common(&pinned, &["worktree", "unlock", &path_arg(&path)], GIT_TIMEOUT);
                let removed = self.git.run_in_common(
                    &pinned,
                    &["worktree", "remove", "--force", &path_arg(&path)],
                    Duration::from_secs(120),
                );
                if !removed.is_ok_and(|o| o.ok()) {
                    report.deferred.push(path);
                    continue;
                }
                report.removed.push(path.clone());
            }
            let _ = self.registry.forget(APP_WORKTREES, &text);
        }
        report
    }

    /// The checkouts that hold uncommitted work: listed, never deleted by this crate.
    pub fn dispositions(&self) -> Vec<DirtyCheckout> {
        let mut found = Vec::new();
        for (name, label) in [(JOB_WORKTREES, "job"), (APP_WORKTREES, "app"), (WARM_WORKTREES, "warm")] {
            for (text, entry) in self.registry.load(name) {
                if entry.retained == Some(true) && Path::new(&text).exists() {
                    found.push(DirtyCheckout {
                        path: PathBuf::from(text),
                        registry: label,
                        job_id: entry.job_id,
                        reason: entry
                            .extra
                            .get(RETAINED_REASON)
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string),
                        stage: entry.stage,
                        finished_at: entry.finished_at,
                    });
                }
            }
        }
        found
    }

    /// Before claiming: removes finished checkouts when space is low, at most once every
    /// [`PRESSURE_PASS_EVERY_US`]. `capacity.disk_low` with the numbers while another checkout would still not fit.
    pub fn relieve_disk_pressure(&self, now: TsUs) -> Result<GcReport, FailureCode> {
        let mut report = GcReport::default();
        let min = self.cfg.min_free_bytes;
        if self.free_or_floor(min) < min && self.pressure_pass_due(now) {
            report = self.gc(&GcPolicy::from_config(&self.cfg, true), now);
        }
        let free = self.free_or_floor(CLAIM_FLOOR_BYTES);
        if free < CLAIM_FLOOR_BYTES {
            return Err(
                fail(FailureClass::Capacity, "disk_low", "too little free disk to claim work")
                    .with_param("free_bytes", free)
                    .with_param("floor_bytes", CLAIM_FLOOR_BYTES),
            );
        }
        Ok(report)
    }

    /// Whether a pressure pass may run at `now`; records it when it may.
    fn pressure_pass_due(&self, now: TsUs) -> bool {
        let mut last = self.pressure_pass.lock().unwrap_or_else(|p| p.into_inner());
        let due = last.is_none_or(|at| now.0.saturating_sub(at.0) >= PRESSURE_PASS_EVERY_US);
        if due {
            *last = Some(now);
        }
        due
    }

    /// Starts the retention clock of a job's worktrees when the job ends, removes at once those with no window
    /// (trusted command stages, or a retention of zero), and drops ignored build output from the rest: it is
    /// regenerable, and the kept checkout holds the job's source for inspection.
    pub fn finish(&self, job_id: &str, now: TsUs) -> GcReport {
        let mut report = GcReport::default();
        let mut cleanable: Vec<(PathBuf, Entry)> = Vec::new();
        for (name, retention_s) in [
            (APP_WORKTREES, self.cfg.owner_retention_hours * 3600.0),
            (JOB_WORKTREES, self.cfg.job_retention_hours * 3600.0),
        ] {
            let Ok((changed, mine)) = self.registry.finish_job(name, job_id, seconds(now)) else {
                continue;
            };
            let immediate = retention_s == 0.0
                || (name == JOB_WORKTREES && mine.iter().any(|(_, e)| !is_agent_stage(e.stage.as_deref())));
            if changed && immediate {
                report.merge(self.gc(&GcPolicy::from_config(&self.cfg, false), now));
            }
            if changed {
                cleanable.extend(mine);
            }
        }
        // `WarmWorktrees`: an implementation's warm worktree starts its retention clock, and its ignored build output
        // stays: it is what keeps the card's next attempt warm. A gate checkout and a read-only agent stage's worktree
        // (a plan, a review, a brainstorm, an answer: nothing resumes in it) go at once, so a review that builds leaves
        // nothing behind; one holding uncommitted work is retained and listed instead, as any agent's.
        // The attempt's branch goes to the enrolled repository, as v1's checkout leaves it there, with any branch an
        // earlier attempt left unpublished at the same path; with a retention of zero every worktree goes at once.
        if let Ok((true, mine)) = self.registry.finish_job(WARM_WORKTREES, job_id, seconds(now)) {
            for (path, entry) in mine.iter().filter(|(_, e)| is_agent_stage(e.stage.as_deref())) {
                report.unpublished.extend(self.warm_publish_all(path, entry, true));
            }
            if self.cfg.job_retention_hours == 0.0 || mine.iter().any(|(_, e)| !keeps_warm(e.stage.as_deref())) {
                report.merge(self.warm_gc(&GcPolicy::from_config(&self.cfg, false), seconds(now)));
            }
        }
        for (path, entry) in cleanable {
            // Ignored files are cleaned only through the Git directory the worker made the worktree with, named
            // outright, with no hook and no filesystem monitor: a `.git` an agent repointed (at a repository whose
            // `core.worktree` names another directory) is never followed, and the worktree is then left as it is.
            if let Pin::Checked(pinned) = self.pin_worktree(&path, &entry) {
                let _ = self
                    .git
                    .run_pinned_unchecked(&pinned, &["clean", "-fdXq"], Duration::from_secs(300));
            }
        }
        report
    }
}

/// A worktree checked against the repositories the worker made it from ([`Workspace::pin_worktree`]).
pub(crate) enum Pin {
    /// Its Git directory, through which every Git command there runs.
    Checked(PinnedGit),
    /// A repository is known for it and its `.git` does not lead there: nothing runs there, and it is kept.
    Refused,
    /// No repository is known for it: nothing runs there, and it is left as it is.
    Unknown,
}

pub(crate) enum Removal {
    Done,
    Deferred,
    Locked(Option<String>),
}

/// The owner's global ignore file as Git finds it: `core.excludesFile` from the global configuration
/// (`$GIT_CONFIG_GLOBAL`, else `$XDG_CONFIG_HOME/git/config` and `~/.gitconfig`), else `$XDG_CONFIG_HOME/git/ignore`
/// (`~/.config/git/ignore`). The configuration is read as text, nothing of it is run: only a plain `excludesFile` line
/// of the `[core]` section counts, `~/` expanded.
pub fn global_excludes() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let configs: Vec<PathBuf> = match std::env::var_os("GIT_CONFIG_GLOBAL") {
        Some(file) => vec![PathBuf::from(file)],
        None => xdg
            .iter()
            .map(|x| x.join("git/config"))
            .chain(home.iter().map(|h| h.join(".gitconfig")))
            .collect(),
    };
    let mut found = None;
    for config in configs {
        if let Some(text) = read_bounded(&config, 1 << 20).and_then(|b| String::from_utf8(b).ok())
            && let Some(value) = excludes_file(&text)
        {
            found = Some(value);
        }
    }
    let expand = |v: String| match v.strip_prefix("~/") {
        Some(rest) => home.as_ref().map(|h| h.join(rest)),
        None => Some(PathBuf::from(v)).filter(|p| p.is_absolute()),
    };
    match found {
        Some(value) => expand(value),
        None => xdg.map(|x| x.join("git/ignore")),
    }
}

/// The last `excludesFile` value of the `[core]` section of a Git configuration text (keys compare without case; a
/// quoted value is unquoted). Includes and conditional sections are not followed.
fn excludes_file(text: &str) -> Option<String> {
    let mut core = false;
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            core = line
                .trim_start_matches('[')
                .split(']')
                .next()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("core"));
            continue;
        }
        if !core || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("excludesfile")
        {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            if !value.is_empty() {
                found = Some(value.to_string());
            }
        }
    }
    found
}

/// The first `max` bytes of a regular file, following a link (the owner's dotfiles), or `None`: anything else (a FIFO,
/// which would block the open, a device, a directory) is not opened.
fn read_bounded(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut out = Vec::new();
    file.take(max).read_to_end(&mut out).ok()?;
    Some(out)
}

/// Where nested-repository checks write their private Git directories, under the worker's state.
const NESTED_CHECKS: &str = "nested-check";
/// How deep submodules of submodules are checked; deeper ones hold work.
const NESTED_DEPTH: usize = 4;
/// The most refs (remote-tracking ones and tips) a nested repository's reachability check names; more hold work.
const NESTED_REFS: usize = 4000;

/// A private directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A small text file, read without following a link, trimmed.
fn read_text(path: &Path, max: u64) -> Option<String> {
    let bytes = kordlet_proc::fs::read_regular(path, max).ok()?;
    Some(String::from_utf8(bytes).ok()?.trim().to_string())
}

/// A nested repository's Git directory and common Git directory, from its `.git` (a directory, or a file naming one,
/// whose `commondir` leads to the common one), read as plain files.
fn nested_dirs(marker: &Path) -> Option<(PathBuf, PathBuf)> {
    let meta = std::fs::symlink_metadata(marker).ok()?;
    let git_dir = if meta.is_dir() {
        marker.to_path_buf()
    } else if meta.is_file() {
        let named = PathBuf::from(read_text(marker, 8192)?.strip_prefix("gitdir:")?.trim());
        if named.is_absolute() {
            named
        } else {
            marker.parent()?.join(named)
        }
    } else {
        return None;
    };
    let git_dir = std::fs::canonicalize(git_dir).ok().filter(|d| d.is_dir())?;
    let common = match read_text(&git_dir.join("commondir"), 8192) {
        Some(common) => {
            let common = PathBuf::from(common);
            std::fs::canonicalize(if common.is_absolute() {
                common
            } else {
                git_dir.join(common)
            })
            .ok()?
        }
        None if std::fs::symlink_metadata(git_dir.join("commondir")).is_err() => git_dir.clone(),
        None => return None,
    };
    Some((git_dir, common))
}

/// A loose ref's commit under `git_dir`, read as a plain file; only a `refs/` name without `..`.
fn plain_ref(git_dir: &Path, name: &str) -> Option<String> {
    if !name.starts_with("refs/") || name.split('/').any(|c| c.is_empty() || c == "..") {
        return None;
    }
    read_text(&git_dir.join(name), 4096).filter(|sha| super::checkout::is_revision(sha))
}

/// Every ref of a repository with its commit, read as plain files (`packed-refs`, then the loose refs under `refs/`,
/// which win). `None` when any of them cannot be read or names no plain commit id.
fn plain_refs(common: &Path) -> Option<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    match kordlet_proc::fs::read_regular(&common.join("packed-refs"), 64 << 20) {
        Ok(bytes) => {
            for line in String::from_utf8(bytes).ok()?.lines() {
                if line.trim().is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                let (sha, name) = line.split_once(' ')?;
                if !super::checkout::is_revision(sha) {
                    return None;
                }
                out.insert(name.trim().to_string(), sha.to_string());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let mut stack = vec![common.join("refs")];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                stack.push(entry.path());
                continue;
            }
            let name = entry
                .path()
                .strip_prefix(common)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            let sha = read_text(&entry.path(), 4096)?;
            if sha.starts_with("ref:") {
                // A symbolic ref (`refs/remotes/origin/HEAD`) names another ref, read on its own.
                continue;
            }
            if !super::checkout::is_revision(&sha) {
                return None;
            }
            out.insert(name, sha);
        }
    }
    Some(out)
}

/// `<root>/<project>/<run>/<job>-attempt-N` directories.
fn attempt_dirs(root: &Path) -> Vec<PathBuf> {
    let list = |dir: &Path| -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default();
        out.sort();
        out
    };
    let mut found = Vec::new();
    for project in list(root) {
        for run in list(&project) {
            for job in list(&run) {
                let named = job.file_name().is_some_and(|n| {
                    n.to_string_lossy().contains("-attempt-") && !n.to_string_lossy().starts_with('.')
                });
                if named && std::fs::symlink_metadata(&job).is_ok_and(|m| m.is_dir() || m.file_type().is_symlink()) {
                    found.push(job);
                }
            }
        }
    }
    found
}

// ------------------------------------------------------------------------------------------------- ended runs

/// WORKTREE-CLEANUP-01: what the controller says of a run, for the worker's cleanup ([`Workspace::cleanup`]); the
/// answer of a heartbeat's `runs_asked` (`kordlet_domain::command::worker::run_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// It runs, waits, or can still be retried or resumed: everything of it stays.
    Active,
    /// It can no longer continue (its card is done, in Trash or has a newer run; it completed or was cancelled): its
    /// worktrees, their build output, its lock files and its branches in the project's mirror go.
    Ended,
    /// The controller holds no such run for this worker: what is left of it goes once it has been left alone for the
    /// orphan ceiling ([`CleanupPolicy::orphan_ceiling_s`]).
    Unknown,
}

impl RunState {
    /// A state as a heartbeat answers it; anything else is no answer, and a run without one is left alone.
    pub fn parse(text: &str) -> Option<RunState> {
        match text {
            "active" => Some(RunState::Active),
            "ended" => Some(RunState::Ended),
            "unknown" => Some(RunState::Unknown),
            _ => None,
        }
    }
}

/// Under the worker's state: `<project>/<run>/<worktree>.patch` (with `<worktree>.json` beside it), the uncommitted
/// work of an ended run's worktree, saved before the worktree went: one binary patch from the attempt's branch (or the
/// run's base) to the worktree as it was, untracked files included. `git apply` puts it back on that commit.
pub const SAVED_WORK_DIR: &str = "ended-run-work";

/// The largest patch [`SAVED_WORK_DIR`] takes by default ([`CleanupPolicy::max_saved_work_bytes`]). A worktree whose
/// work would need more is not removed: its build output goes ([`BUILD_OUTPUT_DIRS`]), and the rest stays retained and
/// listed, for the owner.
pub const MAX_SAVED_WORK_BYTES: u64 = 64 << 20;

/// How long a lock file whose worktree is gone, or an empty run directory, must have been left alone before the sweep
/// removes it: a step that takes a worktree locks it before it makes it.
pub const STALE_AFTER_S: f64 = 3600.0;

/// How long after its lock was last let go a worktree is left alone: a step lets go of its checkout before the worker
/// finishes the job (publishes its attempt branch, cleans it), so a run cancelled in that moment never loses what the
/// finish still has to do. Every release of a worktree lock stamps the lock file ([`Guard`](super::wtlock::Guard)).
pub const RELEASE_GRACE_S: f64 = 600.0;

/// How long a worktree the cleanup kept because its work cannot be saved (a nested repository, a patch over the limit)
/// is left unchecked: it is looked at again after this, or sooner when it changed.
pub const RECHECK_KEPT_S: f64 = 86_400.0;

/// The entry field that remembers a worktree the cleanup kept: when, why, and how it looked then.
pub const CLEANUP_KEPT: &str = "cleanup_kept";

/// The directories a kept worktree loses, at its top level, when they hold no tracked file: Rust's build output
/// (`target`, only with Cargo's `CACHEDIR.TAG`) and installed dependencies, which Kordlet never counts as work. Below
/// the top level only a directory marked as a cache (`CACHEDIR.TAG`) goes. Nothing else ignored is touched (a local
/// `.env`, notes, data).
pub const BUILD_OUTPUT_DIRS: [&str; 3] = ["target", "node_modules", ".kordlet-dependencies"];

/// The first bytes of a cache directory's tag file (the Cache Directory Tagging Specification), which Cargo writes in
/// `target`.
const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// The most directory entries [`nested_repository`] looks at before it gives up (and the worktree is kept).
const NESTED_SCAN_LIMIT: usize = 5_000_000;

/// How a cleanup pass runs ([`Workspace::cleanup`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CleanupPolicy {
    /// Report what would go and remove nothing.
    pub dry_run: bool,
    /// Seconds after its last use that what is left of a run the controller said it does not know
    /// ([`RunState::Unknown`]) is removed: the hard ceiling for orphans.
    pub orphan_ceiling_s: f64,
    /// Seconds saved work ([`SAVED_WORK_DIR`]) is kept; `0` keeps it until the owner removes it.
    pub saved_work_s: f64,
    /// The largest patch saved for one worktree ([`MAX_SAVED_WORK_BYTES`]).
    pub max_saved_work_bytes: u64,
}

/// What a cleanup pass removed, or would remove on a dry run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CleanupReport {
    pub dry_run: bool,
    /// The controller gave no answer: nothing at all was looked at or removed.
    pub unanswered: bool,
    /// Worktrees removed, each with the bytes it held.
    pub removed: Vec<(PathBuf, u64)>,
    /// The patches the uncommitted work of removed worktrees was saved to (on a dry run, the worktrees whose work would
    /// be saved).
    pub saved: Vec<PathBuf>,
    /// Worktrees of runs that ended that stay, each with why: in use, an attempt branch not in the enrolled
    /// repository yet, work that could not be saved, a `.git` that leads elsewhere.
    pub kept: Vec<(PathBuf, String)>,
    /// Worktrees kept by an earlier pass and unchanged since, not looked at again yet ([`RECHECK_KEPT_S`]).
    pub deferred: usize,
    /// Build output removed from kept worktrees ([`BUILD_OUTPUT_DIRS`]), each directory with the bytes it held.
    pub trimmed: Vec<(PathBuf, u64)>,
    /// Attempt branches deleted from the projects' mirrors: the enrolled repository has their commits.
    pub branches: Vec<String>,
    /// Registry entries forgotten because their worktree is gone.
    pub forgotten: usize,
    /// Lock files of worktrees that are gone, removed.
    pub locks: usize,
    /// Empty run directories removed.
    pub dirs: usize,
    /// Saved work removed past its retention.
    pub expired: Vec<PathBuf>,
}

impl CleanupReport {
    /// The bytes the removed worktrees and build output held.
    pub fn bytes(&self) -> u64 {
        self.removed.iter().chain(&self.trimmed).map(|(_, b)| *b).sum()
    }

    /// Whether the pass found nothing to do.
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty()
            && self.saved.is_empty()
            && self.kept.is_empty()
            && self.trimmed.is_empty()
            && self.branches.is_empty()
            && self.forgotten == 0
            && self.locks == 0
            && self.dirs == 0
            && self.expired.is_empty()
    }
}

/// Why the work of a worktree was not saved ([`Workspace::save_work`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SaveError {
    /// It cannot be saved as a patch (a nested repository, more than the limit): the worktree is kept, remembered, and
    /// only its build output goes.
    Unsaveable(String),
    /// Saving failed this time (a full disk, a timeout, an index Git could not read): everything stays, and the next
    /// pass tries again.
    Failed(String),
}

/// What [`nested_repository`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Nested {
    None,
    /// A repository inside the worktree (a submodule's checkout, a clone, an ignored one), relative to it.
    Found(PathBuf),
    /// The worktree could not be looked through: why.
    Unchecked(String),
}

/// Whether the worktree at `root` holds a repository of its own anywhere below its top level: any `.git` (a directory
/// or a file) but the worktree's own. A patch cannot carry a repository's commits, and `git worktree remove --force`
/// would delete it whole, so such a worktree is kept. Links are not followed; installed dependencies
/// (`node_modules`, `.yarn`, `.kordlet-dependencies`), which Kordlet never counts as work, are not looked into.
fn nested_repository(root: &Path) -> Nested {
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => return Nested::Unchecked(format!("{}: {e}", dir.display())),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => return Nested::Unchecked(format!("{}: {e}", dir.display())),
            };
            seen += 1;
            if seen > NESTED_SCAN_LIMIT {
                return Nested::Unchecked("it holds too many files to look through".into());
            }
            let name = entry.file_name();
            let top = dir == root;
            if name == ".git" {
                if !top {
                    return Nested::Found(dir.strip_prefix(root).unwrap_or(&dir).to_path_buf());
                }
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if !kind.is_dir() {
                continue;
            }
            if name == "node_modules" || name == ".yarn" || (top && name == ".kordlet-dependencies") {
                continue;
            }
            stack.push(entry.path());
        }
    }
    Nested::None
}

/// Whether `dir` is marked as a cache directory (its `CACHEDIR.TAG` starts with the standard signature).
fn cache_tagged(dir: &Path) -> bool {
    kordlet_proc::fs::read_regular(&dir.join("CACHEDIR.TAG"), 4096).is_ok_and(|b| b.starts_with(CACHEDIR_SIGNATURE))
}

/// One worktree a cleanup pass looks at: a registry's entry, or a directory no registry names.
#[derive(Debug, Clone)]
struct Held {
    path: PathBuf,
    /// [`WARM_WORKTREES`] or [`JOB_WORKTREES`].
    registry: &'static str,
    /// The run it belongs to, as its entry, its name or its lock files say; `None` when nothing says (it is then never
    /// removed by the cleanup: the controller cannot be asked about it).
    run: Option<String>,
    project: String,
    /// Seconds since the epoch: its entry's finish (or start) or its directory's last change, the later.
    last_used: f64,
}

fn mtime_s(path: &Path) -> Option<f64> {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

fn dirs_in(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn name_of(path: &Path) -> Option<String> {
    path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Whether a directory name is an attempt's (`<job>-attempt-N`).
fn attempt_named(name: &str) -> bool {
    name.rsplit_once("-attempt-")
        .is_some_and(|(job, n)| !job.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The attempt a gate checkout belongs to: its name without the `-<12 hex>` of its base (`<job>-attempt-N-<base>`).
fn gate_attempt(name: &str) -> Option<&str> {
    let (attempt, base) = name.rsplit_once('-')?;
    let hex = base.len() == 12 && base.bytes().all(|b| b.is_ascii_hexdigit());
    (hex && attempt_named(attempt)).then_some(attempt)
}

fn entry_text<'e>(entry: &'e Entry, key: &str) -> Option<&'e str> {
    entry.extra.get(key).and_then(serde_json::Value::as_str)
}

/// Whether nothing holds the lock of the worktree at `dir`: its lock file is not locked (or is missing) and no recorded
/// holder is alive. Looks only; the lock is let go at once.
fn lock_free(dir: &Path) -> bool {
    let lock = WorktreeLock::lock_path(dir);
    let free = match std::fs::OpenOptions::new().read(true).write(true).open(&lock) {
        Ok(file) => kordlet_proc::lock::try_lock_settled(&file).unwrap_or(false),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    free && !WorktreeLock::read_holder(dir).is_some_and(|h| h.holder_alive())
}

/// Whether the lock of the worktree at `dir` was let go less than [`RELEASE_GRACE_S`] before `now_s`.
fn released_recently(dir: &Path, now_s: f64) -> bool {
    mtime_s(&WorktreeLock::lock_path(dir)).is_some_and(|at| now_s - at < RELEASE_GRACE_S)
}

/// How a kept worktree looks, cheaply: its top directory, and its index and HEAD in its Git directory.
fn change_stamp(pinned: &PinnedGit) -> String {
    let at = |p: &Path| mtime_s(p).map_or(0, |s| (s * 1000.0) as i64);
    format!(
        "{}:{}:{}",
        at(&pinned.work_tree),
        at(&pinned.git_dir.join("index")),
        at(&pinned.git_dir.join("HEAD"))
    )
}

impl Workspace {
    /// The project directories of v1's job worktrees (`<worktrees>/<project>`), the warm root and dot directories left out.
    fn job_projects(&self) -> Vec<PathBuf> {
        dirs_in(&self.cfg.worktrees)
            .into_iter()
            .filter(|p| name_of(p).is_some_and(|n| !n.starts_with('.') && is_identifier(&n)))
            .collect()
    }

    /// The run directories of v1's job worktrees (`<worktrees>/<project>/<run>`), with their project.
    fn run_dirs(&self) -> Vec<(String, PathBuf)> {
        let mut out = Vec::new();
        for project in self.job_projects() {
            let Some(name) = name_of(&project) else { continue };
            for run in dirs_in(&project) {
                if name_of(&run).is_some_and(|r| !r.starts_with('.') && is_identifier(&r) && !attempt_named(&r)) {
                    out.push((name.clone(), run));
                }
            }
        }
        out
    }

    /// The projects' warm roots (`<worktrees>/.warm/<project>`).
    fn warm_projects(&self) -> Vec<PathBuf> {
        dirs_in(&self.cfg.worktrees.join(super::pool::WARM_DIR))
            .into_iter()
            .filter(|p| name_of(p).is_some_and(|n| is_identifier(&n)))
            .collect()
    }

    /// The run of each attempt, by project and attempt name, from the lock files of the v1 run directories: every
    /// attempt (a warm one too) takes the lock of its v1 path, `<worktrees>/<project>/<run>/<attempt>`, so its lock file
    /// names the run. An attempt found under two runs is left out.
    fn attempt_runs(&self) -> BTreeMap<(String, String), String> {
        let mut found: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
        for (project, run_dir) in self.run_dirs() {
            let Some(run) = name_of(&run_dir) else { continue };
            let mut attempts: Vec<String> = dirs_in(&run_dir).iter().filter_map(|d| name_of(d)).collect();
            for file in std::fs::read_dir(run_dir.join(".wtlocks"))
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = file.file_name().to_string_lossy().into_owned();
                attempts.extend(name.strip_suffix(".wtlock").map(str::to_string));
            }
            for attempt in attempts.into_iter().filter(|a| attempt_named(a)) {
                let slot = found
                    .entry((project.clone(), attempt))
                    .or_insert_with(|| Some(run.clone()));
                if slot.as_deref() != Some(run.as_str()) {
                    *slot = None;
                }
            }
        }
        found.into_iter().filter_map(|(k, v)| v.map(|run| (k, run))).collect()
    }

    /// The run a warm worktree belongs to, when its entry does not name one: a card's own worktree is named after its
    /// run; an attempt's (and a gate's) run is found through its lock files ([`Self::attempt_runs`]).
    fn warm_run(
        attempts: &BTreeMap<(String, String), String>,
        project: &str,
        kind: &str,
        name: &str,
    ) -> Option<String> {
        let attempt = match kind {
            "cards" if !attempt_named(name) => return is_identifier(name).then(|| name.to_string()),
            "cards" => name,
            _ => gate_attempt(name)?,
        };
        attempts.get(&(project.to_string(), attempt.to_string())).cloned()
    }

    /// Every worktree a cleanup pass looks at: the warm and job registries' entries whose worktree is there, and the
    /// worktree directories no registry names.
    fn held(&self) -> Vec<Held> {
        let mut out: Vec<Held> = Vec::new();
        let used = |entry: Option<&Entry>, path: &Path| -> f64 {
            let at = entry.and_then(|e| e.finished_at.or(e.created_at)).unwrap_or(0.0);
            at.max(mtime_s(path).unwrap_or(0.0))
        };
        let attempts = self.attempt_runs();
        let warm = self.registry.load(WARM_WORKTREES);
        for (text, entry) in &warm {
            let path = PathBuf::from(text);
            let Some(project) = entry_text(entry, "project").filter(|p| is_identifier(p)) else {
                continue;
            };
            // A card's or a gate's worktree; the pool's spares are the pool's own.
            let kind = path.parent().and_then(name_of).unwrap_or_default();
            let Some(name) = name_of(&path) else { continue };
            if std::fs::symlink_metadata(&path).is_err() || !matches!(kind.as_str(), "cards" | "gates") {
                continue;
            }
            // Entries written before they named their run (2026-11-15 to 2026-11-22) are matched by name.
            let run = entry_text(entry, "run_id")
                .filter(|r| is_identifier(r))
                .map(str::to_string)
                .or_else(|| Self::warm_run(&attempts, project, &kind, &name));
            out.push(Held {
                last_used: used(Some(entry), &path),
                path,
                registry: WARM_WORKTREES,
                run,
                project: project.to_string(),
            });
        }
        for project_dir in self.warm_projects() {
            let Some(project) = name_of(&project_dir) else { continue };
            for kind in ["cards", "gates"] {
                for path in dirs_in(&project_dir.join(kind)) {
                    let Some(name) = name_of(&path).filter(|n| !n.starts_with('.') && is_identifier(n)) else {
                        continue;
                    };
                    if warm.contains_key(&path.to_string_lossy().into_owned()) {
                        continue;
                    }
                    let run = Self::warm_run(&attempts, &project, kind, &name);
                    out.push(Held {
                        last_used: used(None, &path),
                        path,
                        registry: WARM_WORKTREES,
                        run,
                        project: project.clone(),
                    });
                }
            }
        }
        let jobs = self.registry.load(JOB_WORKTREES);
        for (project, run_dir) in self.run_dirs() {
            let Some(run) = name_of(&run_dir) else { continue };
            for path in dirs_in(&run_dir) {
                if !name_of(&path).is_some_and(|n| attempt_named(&n)) {
                    continue;
                }
                let entry = jobs.get(&path.to_string_lossy().into_owned());
                out.push(Held {
                    last_used: used(entry, &path),
                    path,
                    registry: JOB_WORKTREES,
                    run: Some(run.clone()),
                    project: project.clone(),
                });
            }
        }
        out
    }

    /// WORKTREE-CLEANUP-01: the runs this worker keeps anything for (a worktree, a run directory, a lock file), to ask
    /// the controller about ([`RunState`]).
    pub fn held_runs(&self) -> Vec<String> {
        let mut runs: std::collections::BTreeSet<String> = self.held().into_iter().filter_map(|h| h.run).collect();
        for (_, run_dir) in self.run_dirs() {
            runs.extend(name_of(&run_dir));
        }
        for project_dir in self.warm_projects() {
            for file in std::fs::read_dir(project_dir.join("cards").join(".wtlocks"))
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = file.file_name().to_string_lossy().into_owned();
                if let Some(run) = name
                    .strip_suffix(".wtlock")
                    .filter(|r| is_identifier(r) && !attempt_named(r))
                {
                    runs.insert(run.to_string());
                }
            }
        }
        runs.into_iter().collect()
    }

    /// WORKTREE-CLEANUP-01: the cleanup pass. `states` is what the controller said of the runs [`Self::held_runs`]
    /// named; `None` when it gave no answer, and then nothing at all is looked at or removed. A run it said nothing of
    /// is left alone, as is a worktree whose run nothing names.
    ///
    /// Everything of a run that [`RunState::Ended`] goes: its warm worktrees (the card's, its attempts' and gates'), its
    /// job worktrees, with their build output, their registry entries and lock files, its emptied run directory, and
    /// the attempt branches of its warm worktrees in the project's mirror once the enrolled repository has their
    /// commits. The same goes for a run the controller said it does not know ([`RunState::Unknown`]) once nothing of it
    /// was used for [`CleanupPolicy::orphan_ceiling_s`]. Never touched: a worktree a step holds (its lock is held, or a
    /// process of an earlier attempt still runs there) or let go of less than [`RELEASE_GRACE_S`] ago, one whose `.git`
    /// no longer leads to the repository the worker made it in, one holding a repository of its own
    /// ([`nested_repository`]: kept whole), and one whose attempt branch the enrolled repository has not taken yet.
    /// Uncommitted work is saved first ([`SAVED_WORK_DIR`]); a worktree whose work cannot be saved keeps its source,
    /// retained and listed, and loses only its build output ([`BUILD_OUTPUT_DIRS`]); one whose save failed this time
    /// keeps everything. A worktree kept for good is remembered and looked at again only after [`RECHECK_KEPT_S`] or
    /// once it changed.
    ///
    /// Then the sweep: registry entries whose worktree is gone, lock files of worktrees that are gone and empty run
    /// directories of runs that ended or that the controller does not know (both left alone for [`STALE_AFTER_S`]
    /// first), saved work past [`CleanupPolicy::saved_work_s`], and this worker's attempt branches in the projects'
    /// mirrors that the enrolled repository has and no kept worktree names.
    pub fn cleanup(
        &self,
        states: Option<&BTreeMap<String, RunState>>,
        policy: &CleanupPolicy,
        now: TsUs,
    ) -> CleanupReport {
        let now_s = seconds(now);
        let mut report = CleanupReport {
            dry_run: policy.dry_run,
            ..CleanupReport::default()
        };
        let Some(states) = states else {
            report.unanswered = true;
            return report;
        };
        for name in [WARM_WORKTREES, JOB_WORKTREES] {
            for text in self.registry.load(name).keys() {
                if std::fs::symlink_metadata(text).is_err() {
                    if !policy.dry_run {
                        let _ = self.registry.forget(name, text);
                    }
                    report.forgotten += 1;
                }
            }
        }
        let held = self.held();
        // A run's last use: the latest of its worktrees' and its run directory's.
        let mut last_used: BTreeMap<String, f64> = BTreeMap::new();
        for h in &held {
            if let Some(run) = &h.run {
                let at = last_used.entry(run.clone()).or_insert(0.0);
                *at = at.max(h.last_used);
            }
        }
        let run_dirs = self.run_dirs();
        for (_, dir) in &run_dirs {
            if let Some(run) = name_of(dir) {
                let at = last_used.entry(run).or_insert(0.0);
                *at = at.max(mtime_s(dir).unwrap_or(0.0));
            }
        }
        let doomed = |run: &str| match states.get(run) {
            Some(RunState::Ended) => true,
            Some(RunState::Unknown) => now_s - last_used.get(run).copied().unwrap_or(0.0) >= policy.orphan_ceiling_s,
            _ => false,
        };
        let mut branches: Vec<(Entry, String)> = Vec::new();
        let mut went: std::collections::BTreeSet<String> = Default::default();
        for h in &held {
            if h.run.as_deref().is_some_and(doomed) {
                self.cleanup_worktree(h, policy, now_s, &mut report, &mut branches);
            }
        }
        // The run directories of the runs that went, their lock files with them.
        for (_, dir) in &run_dirs {
            let Some(run) = name_of(dir) else { continue };
            if doomed(&run) {
                went.insert(run);
                report.locks += self.sweep_locks(&dir.join(".wtlocks"), policy.dry_run, None, &|_| true);
                if !policy.dry_run && std::fs::remove_dir(dir).is_ok() {
                    report.dirs += 1;
                }
            }
        }
        for (entry, branch) in branches {
            if self.drop_mirror_branch(&entry, &branch, policy.dry_run) {
                report.branches.push(branch);
            }
        }
        self.sweep(states, &went, policy, now_s, &mut report);
        report
    }

    /// Removes one worktree of a run that went ([`Self::cleanup`]), under its lock. `branches` collects the attempt
    /// branches a removed warm worktree's entry names, to drop from the mirror.
    fn cleanup_worktree(
        &self,
        h: &Held,
        policy: &CleanupPolicy,
        now_s: f64,
        report: &mut CleanupReport,
        branches: &mut Vec<(Entry, String)>,
    ) {
        let path = h.path.as_path();
        let text = path.to_string_lossy().into_owned();
        let warm = h.registry == WARM_WORKTREES;
        let keep = |report: &mut CleanupReport, why: &str| report.kept.push((path.to_path_buf(), why.to_string()));
        if is_link(path) {
            keep(report, "it is a link, not a worktree");
            return;
        }
        if released_recently(path, now_s) {
            keep(
                report,
                "a step let go of it moments ago; it is looked at again next pass",
            );
            return;
        }
        let guard = if policy.dry_run {
            if !lock_free(path) {
                keep(report, "a step holds it");
                return;
            }
            None
        } else {
            match WorktreeLock::acquire(path, Holder::current("cleanup", 0, 0)) {
                Ok(guard) => Some(guard),
                Err(_) => {
                    keep(report, "a step holds it");
                    return;
                }
            }
        };
        // Read again under the lock: another run's attempt may have taken the path since it was listed.
        let entry = self.registry.load(h.registry).get(&text).cloned();
        if warm
            && entry
                .as_ref()
                .and_then(|e| entry_text(e, "run_id"))
                .is_some_and(|r| Some(r) != h.run.as_deref())
        {
            return;
        }
        // A directory no registry names is checked against its project's mirror (or its project's repository).
        let entry = entry.unwrap_or_else(|| {
            let mut e = Entry::default();
            if warm {
                e.extra.insert("project".into(), h.project.clone().into());
            }
            e
        });
        if warm && super::pool::owes_branches(&entry) {
            let mut owed = GcReport::default();
            if policy.dry_run || self.warm_settle_owed(path, &entry, &mut owed, now_s) {
                keep(
                    report,
                    "an attempt branch it holds is not in the enrolled repository yet",
                );
                return;
            }
        }
        let pinned = match self.pin_worktree(path, &entry) {
            Pin::Checked(pinned) => pinned,
            Pin::Refused => {
                keep(report, "its .git no longer leads to the repository it was made in");
                return;
            }
            Pin::Unknown => {
                keep(report, "no repository is known for it");
                return;
            }
        };
        // Kept for good by an earlier pass and unchanged since: not looked through again yet.
        let stamp = change_stamp(&pinned);
        if let Some(kept) = entry.extra.get(CLEANUP_KEPT) {
            let at = kept.get("at").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
            let same = kept.get("stamp").and_then(serde_json::Value::as_str) == Some(stamp.as_str());
            if same && now_s - at < RECHECK_KEPT_S {
                report.deferred += 1;
                return;
            }
        }
        let gate = warm && super::pool::is_gate(path);
        if !gate {
            match nested_repository(path) {
                Nested::None => {}
                Nested::Found(inner) => {
                    let why = format!(
                        "it holds a repository of its own ({}), which a patch cannot carry; it is kept whole",
                        inner.display()
                    );
                    if !policy.dry_run {
                        self.remember_kept(h, &stamp, &why, now_s);
                    }
                    keep(report, &why);
                    return;
                }
                Nested::Unchecked(why) => {
                    keep(
                        report,
                        &format!("it could not be looked through for a repository of its own ({why})"),
                    );
                    return;
                }
            }
        }
        let expected = if warm {
            entry_text(&entry, "branch").map(str::to_string)
        } else {
            Some(self.attempt_branch(path, &entry))
        };
        let holds = if gate {
            Ok(false)
        } else {
            self.holds_work(&pinned, expected.as_deref())
        };
        match holds {
            Err(_) => {
                keep(report, "it could not be checked now");
                return;
            }
            Ok(true) if policy.dry_run => report.saved.push(path.to_path_buf()),
            Ok(true) => match self.save_work(&pinned, &entry, expected.as_deref(), h, policy, now_s) {
                Ok(file) => report.saved.push(file),
                Err(SaveError::Unsaveable(why)) => {
                    // The source stays for the owner; only the build output beside it, which is regenerable, goes.
                    let trimmed = self.trim_build_output(&pinned);
                    let why = format!(
                        "its uncommitted work cannot be saved ({why}); {} of build output was removed and the rest is kept",
                        if trimmed.is_empty() {
                            "none".to_string()
                        } else {
                            format!(
                                "{} director{}",
                                trimmed.len(),
                                if trimmed.len() == 1 { "y" } else { "ies" }
                            )
                        }
                    );
                    report.trimmed.extend(trimmed);
                    self.remember_kept(h, &change_stamp(&pinned), &why, now_s);
                    keep(report, &why);
                    return;
                }
                Err(SaveError::Failed(why)) => {
                    keep(
                        report,
                        &format!("its uncommitted work could not be saved now ({why}); it is kept as it is"),
                    );
                    return;
                }
            },
            Ok(false) => {}
        }
        let bytes = super::pool::dir_bytes(path);
        let mut named: Vec<String> = Vec::new();
        if warm {
            named = super::pool::pending_branches(&entry);
            named.extend(entry_text(&entry, "branch").map(str::to_string));
        }
        if policy.dry_run {
            report.removed.push((path.to_path_buf(), bytes));
            branches.extend(named.into_iter().map(|b| (entry.clone(), b)));
            return;
        }
        if !matches!(self.remove_worktree(&pinned), Removal::Done) {
            keep(report, "Git could not remove it now");
            return;
        }
        let _ = self.registry.forget(h.registry, &text);
        if !warm {
            let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let digest = sha256_hex(resolved.to_string_lossy().as_bytes());
            let _ = std::fs::remove_file(self.cfg.state.join("dependency-cache").join(format!("{digest}.json")));
        }
        drop(guard);
        WorktreeLock::remove(path);
        report.removed.push((path.to_path_buf(), bytes));
        branches.extend(named.into_iter().map(|b| (entry.clone(), b)));
    }

    /// Remembers a worktree the cleanup keeps for good ([`CLEANUP_KEPT`]), retained and listed for the owner; its entry
    /// names its project and run, so the next passes still find it.
    fn remember_kept(&self, h: &Held, stamp: &str, why: &str, now_s: f64) {
        let _ = self.registry.record(h.registry, &h.path, |e| {
            mark_holding(e);
            if h.registry == WARM_WORKTREES && entry_text(e, "project").is_none() {
                e.extra.insert("project".into(), h.project.clone().into());
            }
            if let Some(run) = &h.run
                && entry_text(e, "run_id").is_none()
            {
                e.extra.insert("run_id".into(), run.clone().into());
            }
            e.extra
                .insert(CLEANUP_KEPT.into(), json!({"at": now_s, "stamp": stamp, "why": why}));
        });
    }

    /// Removes the build output of a kept worktree ([`BUILD_OUTPUT_DIRS`] at its top level, and directories marked as a
    /// cache up to three levels down), each only when it is a real directory holding no tracked file. Answers what went,
    /// with the bytes each held.
    fn trim_build_output(&self, pinned: &PinnedGit) -> Vec<(PathBuf, u64)> {
        let root = &pinned.work_tree;
        let mut candidates: Vec<PathBuf> = Vec::new();
        for name in BUILD_OUTPUT_DIRS {
            let dir = root.join(name);
            if name != "target" || cache_tagged(&dir) {
                candidates.push(dir);
            }
        }
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            for child in dirs_in(&dir) {
                let name = name_of(&child).unwrap_or_default();
                if name == ".git" || candidates.contains(&child) {
                    continue;
                }
                if cache_tagged(&child) {
                    candidates.push(child);
                } else if depth < 2 {
                    stack.push((child, depth + 1));
                }
            }
        }
        let mut removed = Vec::new();
        for dir in candidates {
            let real = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
            let Ok(rel) = dir.strip_prefix(root) else { continue };
            if !real {
                continue;
            }
            let tracked = self.git.run_pinned_unchecked(
                pinned,
                &["ls-files", "-z", "--", &path_arg(rel)],
                Duration::from_secs(120),
            );
            if !tracked.is_ok_and(|o| o.ok() && o.stdout.is_empty()) {
                continue;
            }
            let bytes = super::pool::dir_bytes(&dir);
            if std::fs::remove_dir_all(&dir).is_ok() {
                removed.push((dir, bytes));
            }
        }
        removed
    }

    /// Saves the uncommitted work of a worktree that is about to go ([`SAVED_WORK_DIR`]): one binary patch from the
    /// attempt's branch (else the run's base, else its HEAD) to the worktree as it is, untracked files included and
    /// installed dependencies left out, at most [`CleanupPolicy::max_saved_work_bytes`] (Git is stopped there). Git
    /// runs through the checked Git directory, with no external diff driver and no text conversion. A worktree whose
    /// index records a filled nested repository, before or after its untracked files are added, is not saved: a patch
    /// cannot carry its commits. Answers the patch, or why it was not saved.
    fn save_work(
        &self,
        pinned: &PinnedGit,
        entry: &Entry,
        branch: Option<&str>,
        h: &Held,
        policy: &CleanupPolicy,
        now_s: f64,
    ) -> Result<PathBuf, SaveError> {
        self.no_filled_gitlinks(pinned)?;
        // Untracked files are added as intents only (no object is written), so the diff shows them whole. The index is
        // copied first and put back when the work is not saved: a worktree that stays looks as it did.
        let index = pinned.git_dir.join("index");
        let copy = pinned.git_dir.join("index.cleanup");
        let had_index = std::fs::symlink_metadata(&index).is_ok_and(|m| m.is_file());
        if had_index {
            std::fs::copy(&index, &copy)
                .map_err(|e| SaveError::Failed(format!("its index could not be copied: {e}")))?;
        }
        let saved = self.save_work_diff(pinned, entry, branch, h, policy, now_s);
        if saved.is_err() {
            if had_index {
                let _ = std::fs::rename(&copy, &index);
            } else {
                let _ = std::fs::remove_file(&index);
            }
        } else {
            let _ = std::fs::remove_file(&copy);
        }
        saved
    }

    /// Refuses a worktree whose index records a gitlink with a repository in its folder ([`filled_gitlinks`]).
    fn no_filled_gitlinks(&self, pinned: &PinnedGit) -> Result<(), SaveError> {
        let listed = self
            .git
            .run_pinned_lines(pinned, &["ls-files", "-s"], Duration::from_secs(120), &gitlink_line)
            .map_err(|e| SaveError::Failed(e.full_code()))?;
        if !listed.ok() {
            return Err(SaveError::Failed("its index could not be read".into()));
        }
        match filled_gitlinks(&pinned.work_tree, &listed.stdout) {
            Some(found) if found.is_empty() => Ok(()),
            Some(_) => Err(SaveError::Unsaveable("it holds a nested repository".into())),
            None => Err(SaveError::Failed("its index lists a path that cannot be read".into())),
        }
    }

    /// [`Self::save_work`] once the index is copied: the patch and its description.
    fn save_work_diff(
        &self,
        pinned: &PinnedGit,
        entry: &Entry,
        branch: Option<&str>,
        h: &Held,
        policy: &CleanupPolicy,
        now_s: f64,
    ) -> Result<PathBuf, SaveError> {
        let failed = |why: String| SaveError::Failed(why);
        let commit = |rev: &str| -> Option<String> {
            let out = self
                .git
                .run_pinned_unchecked(
                    pinned,
                    &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
                    GIT_TIMEOUT,
                )
                .ok()?;
            (out.ok() && super::checkout::is_revision(out.text())).then(|| out.text().to_string())
        };
        let from = branch
            .filter(|b| b.starts_with("codex/swarm-") && !b.contains(".."))
            .and_then(|b| commit(&format!("refs/heads/{b}")))
            .or_else(|| {
                entry_text(entry, "base")
                    .filter(|b| super::checkout::is_revision(b))
                    .and_then(&commit)
            })
            .or_else(|| commit("HEAD"))
            .ok_or_else(|| failed("no commit to save it against".into()))?;
        let mut add = vec!["add", "--intent-to-add", "--all", "--", "."];
        add.extend(DEPENDENCY_EXCLUDES);
        let added = self
            .git
            .run_pinned_unchecked(pinned, &add, Duration::from_secs(300))
            .map_err(|e| failed(e.full_code()))?;
        if !added.ok() {
            return Err(failed("its untracked files could not be listed".into()));
        }
        // An untracked repository the add turned into a gitlink (one that appeared since the worktree was looked
        // through): the diff would leave its contents out.
        self.no_filled_gitlinks(pinned)?;
        let run = h.run.as_deref().unwrap_or("unattributed");
        let base = self.cfg.state.join(SAVED_WORK_DIR);
        let dir = base.join(&h.project).join(run);
        kordlet_proc::private_dir(&base)
            .and_then(|()| kordlet_proc::private_dir(&base.join(&h.project)))
            .and_then(|()| kordlet_proc::private_dir(&dir))
            .map_err(|e| failed(format!("its directory cannot be made: {e}")))?;
        let name = name_of(&h.path).unwrap_or_else(|| "worktree".into());
        let patch = dir.join(format!("{name}.patch"));
        let partial = dir.join(format!("{name}.patch.partial"));
        let _ = std::fs::remove_file(&partial);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&partial)
            .map_err(|e| failed(format!("it could not be written: {e}")))?;
        let mut diff = vec![
            "diff",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=all",
            from.as_str(),
            "--",
            ".",
        ];
        diff.extend(DEPENDENCY_EXCLUDES);
        let max = policy.max_saved_work_bytes;
        let diffed = self
            .git
            .run_pinned_to_file(pinned, &diff, Duration::from_secs(600), &mut file, max);
        let written = match diffed {
            Ok(Some(out)) if out.ok() => kordlet_proc::fs::sync_file(&file).map_err(|e| failed(e.to_string())),
            Ok(Some(_)) => Err(failed("Git could not write it".into())),
            Ok(None) => Err(SaveError::Unsaveable(format!(
                "it would take more than {}",
                if max >= 1 << 20 {
                    format!("{} MiB", max >> 20)
                } else {
                    format!("{max} bytes")
                }
            ))),
            Err(e) => Err(failed(e.full_code())),
        };
        drop(file);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
        let head = commit("HEAD").unwrap_or_default();
        let about = json!({
            "worktree": path_arg(&h.path),
            "project": h.project,
            "run_id": h.run,
            "from": from,
            "branch": branch,
            "head": head,
            "saved_at": now_s,
            "apply": format!("git checkout {from} && git apply --binary {name}.patch"),
        });
        let kept = std::fs::rename(&partial, &patch).and_then(|()| {
            kordlet_proc::atomic_write(
                &dir.join(format!("{name}.json")),
                serde_json::to_vec_pretty(&about).unwrap_or_default().as_slice(),
                true,
            )
        });
        match kept {
            Ok(()) => Ok(patch),
            Err(e) => {
                let _ = std::fs::remove_file(&partial);
                Err(failed(format!("it could not be written: {e}")))
            }
        }
    }

    /// Deletes an attempt branch from the project's mirror once the enrolled repository has its tip (on the same branch,
    /// at that commit or past it): the mirror can fetch it again. Never a branch a worktree has checked out (`git branch
    /// -D` refuses it). Answers whether it was deleted (on a dry run, whether it would be).
    fn drop_mirror_branch(&self, entry: &Entry, branch: &str, dry_run: bool) -> bool {
        let (Some(project), Some(root)) = (entry_text(entry, "project"), entry_text(entry, "root")) else {
            return false;
        };
        let mirror = self.cfg.state.join("projects").join(project).join("mirror.git");
        if !is_identifier(project) || !mirror.join("HEAD").exists() || !Path::new(root).is_dir() {
            return false;
        }
        if !self.mirror_branch_redundant(&mirror, Path::new(root), branch) {
            return false;
        }
        dry_run
            || self
                .git
                .try_git(&mirror, &["branch", "-D", branch])
                .is_ok_and(|o| o.ok())
    }

    /// Whether the enrolled repository at `root` has `branch` at the mirror's tip of it or past it.
    fn mirror_branch_redundant(&self, mirror: &Path, root: &Path, branch: &str) -> bool {
        if !branch.starts_with("codex/swarm-") || branch.contains("..") {
            return false;
        }
        self.git.harden(mirror, true);
        let peeled = format!("refs/heads/{branch}^{{commit}}");
        let tip = |dir: &Path| {
            self.git
                .try_git(dir, &["rev-parse", "--verify", "-q", &peeled])
                .ok()
                .filter(|o| o.ok() && super::checkout::is_revision(o.text()))
                .map(|o| o.text().to_string())
        };
        match (tip(mirror), tip(root)) {
            (Some(ours), Some(theirs)) => ours == theirs || self.git.is_ancestor(root, &ours, &theirs).unwrap_or(false),
            _ => false,
        }
    }

    /// Removes the lock files in `locks` (a `.wtlocks` directory) whose worktree is gone, that nothing holds and whose
    /// name `may` takes; with `stale_before` (seconds since the epoch), only those not changed since. The directory
    /// goes with its last file. Answers how many worktrees' lock files went (on a dry run, would go). A step that takes
    /// one of these locks meanwhile gets it all the same ([`WorktreeLock::acquire`] opens the file again when it was
    /// removed under it).
    fn sweep_locks(&self, locks: &Path, dry_run: bool, stale_before: Option<f64>, may: &dyn Fn(&str) -> bool) -> usize {
        let Some(parent) = locks.parent() else { return 0 };
        let mut names: Vec<String> = std::fs::read_dir(locks)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_suffix(".wtlock")
                    .or_else(|| name.strip_suffix(".wtholder"))
                    .map(str::to_string)
            })
            .collect();
        names.sort();
        names.dedup();
        let mut removed = 0;
        for name in names {
            let dir = parent.join(&name);
            if name.is_empty() || std::fs::symlink_metadata(&dir).is_ok() || !may(&name) {
                continue;
            }
            let files = [WorktreeLock::lock_path(&dir), WorktreeLock::holder_path(&dir)];
            let fresh =
                stale_before.is_some_and(|before| files.iter().any(|f| mtime_s(f).is_some_and(|at| at > before)));
            if fresh || !lock_free(&dir) {
                continue;
            }
            if dry_run {
                removed += 1;
                continue;
            }
            let gone = match stale_before {
                // Checked again on the file it locks: one a step made or let go of since is never removed under it.
                Some(before) => {
                    WorktreeLock::remove_stale(&dir, std::time::UNIX_EPOCH + Duration::from_secs_f64(before.max(0.0)))
                }
                None => {
                    WorktreeLock::remove(&dir);
                    files.iter().all(|f| std::fs::symlink_metadata(f).is_err())
                }
            };
            if gone {
                removed += 1;
            }
        }
        removed
    }

    /// The sweep of [`Self::cleanup`]. Lock files and run directories go only for runs the controller said ended or does
    /// not know; a warm lock file whose run nothing names is swept by its age alone.
    fn sweep(
        &self,
        states: &BTreeMap<String, RunState>,
        went: &std::collections::BTreeSet<String>,
        policy: &CleanupPolicy,
        now_s: f64,
        report: &mut CleanupReport,
    ) {
        let stale = Some(now_s - STALE_AFTER_S);
        let over = |run: &str| matches!(states.get(run), Some(RunState::Ended | RunState::Unknown));
        // The run directories of runs that went were swept already.
        let run_dirs: Vec<(String, PathBuf)> = self
            .run_dirs()
            .into_iter()
            .filter(|(_, d)| name_of(d).is_none_or(|r| !went.contains(&r)))
            .collect();
        for (_, dir) in &run_dirs {
            if name_of(dir).is_some_and(|r| over(&r)) {
                report.locks += self.sweep_locks(&dir.join(".wtlocks"), policy.dry_run, stale, &|_| true);
            }
        }
        let attempts = self.attempt_runs();
        for project_dir in self.warm_projects() {
            let Some(project) = name_of(&project_dir) else { continue };
            for kind in ["cards", "gates"] {
                let may = |name: &str| Self::warm_run(&attempts, &project, kind, name).is_none_or(|run| over(&run));
                report.locks += self.sweep_locks(&project_dir.join(kind).join(".wtlocks"), policy.dry_run, stale, &may);
            }
        }
        for (_, dir) in run_dirs {
            let ended = name_of(&dir).is_some_and(|r| over(&r));
            let empty = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_none());
            let old = mtime_s(&dir).is_some_and(|at| now_s - at >= STALE_AFTER_S);
            if !ended || !empty || !old {
                continue;
            }
            if policy.dry_run || std::fs::remove_dir(&dir).is_ok() {
                report.dirs += 1;
            }
        }
        if policy.saved_work_s > 0.0 {
            self.expire_saved_work(policy, now_s, report);
        }
        self.prune_mirror_branches(policy.dry_run, report);
    }

    /// Removes saved work ([`SAVED_WORK_DIR`]) older than [`CleanupPolicy::saved_work_s`], and the directories it
    /// empties.
    fn expire_saved_work(&self, policy: &CleanupPolicy, now_s: f64, report: &mut CleanupReport) {
        let base = self.cfg.state.join(SAVED_WORK_DIR);
        for project in dirs_in(&base) {
            for run in dirs_in(&project) {
                for file in std::fs::read_dir(&run).into_iter().flatten().flatten() {
                    let path = file.path();
                    let regular = file.file_type().is_ok_and(|t| t.is_file());
                    if regular && mtime_s(&path).is_some_and(|at| now_s - at >= policy.saved_work_s) {
                        if !policy.dry_run && std::fs::remove_file(&path).is_err() {
                            continue;
                        }
                        report.expired.push(path);
                    }
                }
                if !policy.dry_run {
                    let _ = std::fs::remove_dir(&run);
                }
            }
            if !policy.dry_run {
                let _ = std::fs::remove_dir(&project);
            }
        }
    }

    /// Deletes this worker's attempt branches from each project's mirror that the enrolled repository has
    /// ([`Self::mirror_branch_redundant`]) and that no warm worktree's entry still names (its own branch, or one an
    /// earlier attempt left at its path) and no bundled branch is waiting for. Two listings per project; only a branch
    /// the enrolled repository has at another commit is checked on its own.
    fn prune_mirror_branches(&self, dry_run: bool, report: &mut CleanupReport) {
        let mut named: std::collections::BTreeSet<String> = Default::default();
        let mut roots: BTreeMap<String, PathBuf> = self.enrolled.read().unwrap_or_else(|p| p.into_inner()).clone();
        for entry in self.registry.load(WARM_WORKTREES).values() {
            named.extend(entry_text(entry, "branch").map(str::to_string));
            named.extend(super::pool::pending_branches(entry));
            if let (Some(project), Some(root)) = (entry_text(entry, "project"), entry_text(entry, "root")) {
                roots.entry(project.to_string()).or_insert_with(|| PathBuf::from(root));
            }
        }
        for entry in self.registry.load(super::pool::BUNDLED_BRANCHES).values() {
            named.extend(entry_text(entry, "branch").map(str::to_string));
        }
        let pattern = format!("refs/heads/codex/swarm-{}-*", self.cfg.worker_id);
        for (project, root) in roots {
            let mirror = self.cfg.state.join("projects").join(&project).join("mirror.git");
            if !is_identifier(&project) || !mirror.join("HEAD").exists() || !root.is_dir() {
                continue;
            }
            self.git.harden(&mirror, true);
            let listing = |dir: &Path| -> Option<BTreeMap<String, String>> {
                let out = self
                    .git
                    .try_git(
                        dir,
                        &["for-each-ref", "--format=%(objectname) %(refname:short)", &pattern],
                    )
                    .ok()
                    .filter(|o| o.ok())?;
                Some(
                    out.stdout
                        .lines()
                        .filter_map(|l| l.split_once(' '))
                        .map(|(sha, name)| (name.to_string(), sha.to_string()))
                        .collect(),
                )
            };
            let (Some(ours), Some(theirs)) = (listing(&mirror), listing(&root)) else {
                continue;
            };
            for (branch, tip) in ours {
                if named.contains(&branch) {
                    continue;
                }
                let redundant = match theirs.get(&branch) {
                    Some(their) if *their == tip => true,
                    Some(_) => self.mirror_branch_redundant(&mirror, &root, &branch),
                    None => false,
                };
                if redundant
                    && (dry_run
                        || self
                            .git
                            .try_git(&mirror, &["branch", "-D", &branch])
                            .is_ok_and(|o| o.ok()))
                {
                    report.branches.push(branch);
                }
            }
        }
    }
}

#[cfg(test)]
mod admin_tests {
    use super::*;

    // SANDBOX-REVIEW-02: the owner's global ignore file is read from the `[core]` section's `excludesFile`, the last one
    // winning, quoted or not, keys without case; another section's, a comment's or an empty value is not one.
    // SANDBOX-REVIEW-03 (LOW): an excludes file that is a FIFO (or anything but a regular file) is not opened, so the
    // check never blocks on it; a regular one is read.
    #[cfg(unix)]
    #[test]
    fn an_excludes_file_that_is_no_regular_file_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("ignore");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_bounded(&path, 1024));
        });
        let read = rx.recv_timeout(Duration::from_secs(5));
        if read.is_err() {
            // Unblock the reader so the test process can end.
            let _ = std::fs::write(&fifo, b"");
        }
        assert_eq!(read, Ok(None), "a FIFO is never opened");
        assert_eq!(read_bounded(dir.path(), 1024), None, "nor a directory");
        let plain = dir.path().join("plain");
        std::fs::write(&plain, ".DS_Store\n").unwrap();
        assert_eq!(read_bounded(&plain, 1024).as_deref(), Some(&b".DS_Store\n"[..]));
    }

    #[test]
    fn the_global_ignore_file_is_read_from_the_core_section() {
        let text = "[user]\n\texcludesFile = /no/user\n[core]\n\t# excludesFile = /no/comment\n\tExcludesFile = /first\n\
                    [Core]\n\texcludesfile = \"~/.gitignore_global\"\n[alias]\n\texcludesFile = /no/alias\n";
        assert_eq!(excludes_file(text).as_deref(), Some("~/.gitignore_global"));
        assert_eq!(excludes_file("[core]\n\texcludesFile =\n"), None);
        assert_eq!(excludes_file("[user]\n\tname = x\n"), None);
    }

    fn run(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    /// A repository with one commit and a linked worktree of it.
    fn linked() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a"), "x").unwrap();
        run(&repo, &["add", "a"]);
        run(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e.invalid",
                "commit",
                "-q",
                "-m",
                "m",
            ],
        );
        let wt = dir.path().join("wt");
        run(&repo, &["worktree", "add", "-q", "-b", "card", wt.to_str().unwrap()]);
        (dir, repo, wt)
    }

    // SANDBOX-CLI-HOME-01, review of 18fb2ca: a worktree's Git administration is accepted only in the shape the worker
    // makes, leading back to its own repository and worktree, with no operation in progress the worker never starts;
    // a `commondir` or `gitdir` rewritten to point elsewhere, or a `.git` naming another directory, is refused.
    #[test]
    fn a_worktrees_git_administration_is_accepted_only_as_the_worker_made_it() {
        let (dir, repo, wt) = linked();
        let common = std::fs::canonicalize(repo.join(".git")).unwrap();
        let ok = admin_state(&wt, None, &[repo.join(".git")]).unwrap();
        assert_eq!(ok.common_dir, common);
        assert!(ok.git_dir.starts_with(common.join("worktrees")));
        assert!(ok.head.is_some() && ok.merge_head.is_none() && ok.config_worktree.is_none());
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(
            admin_state(&wt, None, std::slice::from_ref(&elsewhere)),
            Err("the Git directory belongs to another repository")
        );

        let planted = dir.path().join("planted");
        std::fs::create_dir(&planted).unwrap();
        run(&planted, &["init", "-q", "--bare"]);
        let commondir = ok.git_dir.join("commondir");
        let saved = std::fs::read(&commondir).unwrap();
        std::fs::write(&commondir, format!("{}\n", planted.display())).unwrap();
        assert_eq!(
            admin_state(&wt, None, &[]),
            Err("commondir leads to another repository")
        );
        std::fs::write(&commondir, &saved).unwrap();

        let back = ok.git_dir.join("gitdir");
        let saved = std::fs::read(&back).unwrap();
        std::fs::write(&back, format!("{}\n", repo.join(".git").display())).unwrap();
        assert_eq!(
            admin_state(&wt, None, &[]),
            Err("the Git directory names another worktree")
        );
        std::fs::write(&back, &saved).unwrap();

        std::fs::create_dir(ok.git_dir.join("rebase-merge")).unwrap();
        assert_eq!(
            admin_state(&wt, None, &[]),
            Err("an operation the worker did not start is in progress")
        );
        std::fs::remove_dir(ok.git_dir.join("rebase-merge")).unwrap();

        let other = format!("gitdir: {}\n", repo.join(".git").display());
        assert_eq!(
            admin_state(&wt, Some(other.as_bytes()), &[]),
            Err("the Git directory is not <common>/worktrees/<name>")
        );
        assert_eq!(admin_state(&wt, None, &[]).unwrap(), ok, "as the worker made it again");

        // A relative back link (`worktree.useRelativePaths`) is read relative to the Git directory.
        std::fs::write(&back, "../../../../wt/.git\n").unwrap();
        assert_eq!(
            admin_state(&wt, None, &[]).unwrap(),
            ok,
            "relative to the Git directory"
        );
    }
}
