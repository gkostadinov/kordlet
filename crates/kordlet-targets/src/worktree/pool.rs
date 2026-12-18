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
//! `<worktrees>/.warm/<project>/`. An implementation takes its card's worktree (the card is the run) under the card's
//! worktree lock; a card worktree another attempt holds, or one holding uncommitted work (kept, retained and listed,
//! never cleaned), sends the attempt to a worktree of its own. A read-only agent stage (a plan, a review, an answer)
//! always gets a worktree of its own (`cards/<job>-attempt-N`), so a review started beside its test
//! (`ParallelGates`), which may still run when the failed test's repair starts, never holds the card's worktree the
//! lead session lives in. Such a worktree is removed as soon as its stage finishes (clean, its branch in the enrolled
//! repository), as a gate checkout is: nothing resumes in it, and its ignored build output would otherwise stay for
//! the whole retention window. A trusted stage gets a gate checkout of its own. The
//! attempt's branch is made in the mirror, as v1 makes it in the enrolled repository. A base the mirror cannot get,
//! and any mirror error (its init, its `origin`, a fetch, a worktree), falls back to v1's checkout for that attempt,
//! and the cause is logged; a mirror Git ran on and refused is moved aside then, while none of the project's warm
//! worktrees is in use, and made afresh on its next use. A card worktree that is not
//! the mirror's (its mirror was moved aside) is kept, never cleaned, and the attempt gets a worktree of its own.
//!
//! `LeadSession`: a CLI keys its saved sessions to the working directory, so a lead turn (a repair or an integration
//! that resumes the run's lead session) is built in the directory the session ran in: the card's worktree, which it
//! takes by the rules above anyway (no read-only stage is in it), or the worktree of its own the lead's attempt got
//! beside it when the card's was held, once that attempt finished, its lock is free, it is clean and its entry names
//! the same card (`Workspace::warm_lead_dir`). The attempt still
//! runs on its own branch from its own base. When neither can be had the turn runs elsewhere and starts a fresh session
//! with the handoff brief.
//!
//! The worktree lock of a card's worktree names the attempt's own process tree once its session starts
//! (`Checkout::tree_recorder`); the card's next attempt stops what is left of that tree before it reuses the worktree
//! ([`warm_lock`]). Every warm worktree is recorded (`warm-worktrees.json`); retention, the disk governor
//! (`min_free_disk_gb` its floor) and the pool's refill run with the worker's checkout retention (`Workspace::gc`),
//! which touches nothing while no warm worktree was ever made.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_types::failure::FailureCode;

use super::checkout::{
    GIT_TIMEOUT, JobSpec, PinnedGit, Workspace, checkout_failed, identifier, is_identifier, is_revision, path_arg,
};
use super::governor::{Action, Candidate, DiskGovernor, TreeKind};
use super::mirror::{BareMirror, KEEP_QUARANTINED, MirrorHealth};
use super::registry::{APP_WORKTREES, Entry, WARM_WORKTREES};
use super::retention::{
    GcPolicy, GcReport, Pin, RETAINED_REASON, Removal, clear_refused, is_agent_stage, mark_holding, mark_refused,
    pin_refused, retention_due,
};
use super::wtlock::{Guard, Holder, WorktreeLock};

/// The directory under the worker's worktree root that holds every project's warm trees.
pub const WARM_DIR: &str = ".warm";

/// The one stage that takes the card's worktree: the card's implementation and its lead turns (repairs, integrations).
const IMPLEMENT: &str = "implement";

/// The registry field (a list) of the branches earlier attempts left at a warm worktree's path that are not yet in the
/// enrolled repository; the entry's own `branch` is unpublished when its `unpublished` is true.
const PENDING_BRANCHES: &str = "pending_branches";

/// The registry field (a count) of the retention and governor passes in a row that could not put a finished warm
/// worktree's branches into the enrolled repository.
const PUBLISH_FAILURES: &str = "publish_failures";

/// The registry field (seconds since the epoch) of the first of those passes.
const PUBLISH_FAILING_SINCE: &str = "publish_failing_since";

/// The registry field (a count) of the passes in a row, the last of them included, that found the target gone (the
/// project's mirror or the enrolled repository); a pass that finds it there ends the count.
const PUBLISH_GONE_PASSES: &str = "publish_gone_passes";

/// The registry field (seconds since the epoch) of the first of those passes.
const PUBLISH_GONE_SINCE: &str = "publish_gone_since";

/// The registry fields of a warm worktree's failed publishes, which a publish that went through, and the worktree
/// taken again, clear.
const PUBLISH_COUNTS: [&str; 4] = [
    PUBLISH_FAILURES,
    PUBLISH_FAILING_SINCE,
    PUBLISH_GONE_PASSES,
    PUBLISH_GONE_SINCE,
];

/// How long a finished warm worktree's branches may keep failing to publish, over at least [`PUBLISH_ATTEMPTS`]
/// passes, before they are bundled. Under the free-space floor a pass runs before every claim, so the count alone
/// would be reached in a minute.
pub(crate) const PUBLISH_GRACE_S: f64 = 3600.0;

/// How many passes in a row, over at least [`PUBLISH_GRACE_S`], may fail to publish a finished warm worktree's branches
/// before they are bundled into the worker's state and the worktree may go.
pub(crate) const PUBLISH_ATTEMPTS: u64 = 3;

/// How many passes in a row, over at least [`PUBLISH_GONE_GRACE_S`], must find the target gone (the project's mirror or
/// the enrolled repository) before the branches are bundled: a disk that is not mounted for a moment, or a checkout
/// being moved, is not taken for one that is gone.
pub(crate) const PUBLISH_GONE_ATTEMPTS: u64 = 2;

/// The least time between the first and the last of the [`PUBLISH_GONE_ATTEMPTS`] passes.
pub(crate) const PUBLISH_GONE_GRACE_S: f64 = 600.0;

/// Under the worker's state: `<project>/<branch>-<tip>.bundle`, the commits of attempt branches the enrolled repository
/// could not take, beyond the commits it had when the bundle was made (the whole branch when it was gone).
pub const UNPUBLISHED_DIR: &str = "unpublished-branches";

/// The registry of the attempt branches held in a bundle in the worker's state ([`UNPUBLISHED_DIR`]) and not yet in
/// the enrolled repository, keyed by the bundle's path: `branch`, `tip`, `project`, `root`, `cause`, `bundled_at` and
/// `tried_at`. Every retention pass tries to put each one into the enrolled repository again
/// ([`Workspace::warm_retry_bundled`]); the worktree it came from is not kept for it.
pub const BUNDLED_BRANCHES: &str = "bundled-branches.json";

/// The least time between two tries to put a bundled branch into the enrolled repository: under the free-space floor a
/// pass runs before every claim.
pub(crate) const BUNDLE_RETRY_S: f64 = 300.0;

/// The most commits of the enrolled repository (its branch, remote-tracking and tag tips, the most recent first) a
/// bundle is cut against; past them a bundle only holds more than it needs.
const BUNDLE_BASES: usize = 600;

/// Whether a finished warm worktree of `stage` is kept for the retention window: an implementation's (the card's next
/// attempt and its lead turns reuse it, warm). A read-only stage's (a plan, a review, a brainstorm, an answer) and a
/// gate checkout go as soon as they finish. An entry without a stage is kept, as before.
pub(crate) fn keeps_warm(stage: Option<&str>) -> bool {
    stage.is_none_or(|s| s == IMPLEMENT)
}

/// How long a previous attempt's leftover processes get between the polite signal and the kill.
const LEFTOVER_GRACE: Duration = Duration::from_secs(5);

/// The lock of a warm worktree for `holder`. A previous attempt's process tree that outlived its lock (its session's
/// leader, or a member of its process group, still running: [`super::wtlock::Busy::leftover`]) is stopped first, so
/// nothing of attempt N still writes while attempt N+1 reuses the worktree. A lock another live holder keeps, or a
/// leftover that cannot be confirmed stopped, gives none. Only a record that names an attempt's tree is ever stopped,
/// never a worker.
pub(crate) fn warm_lock(dir: &Path, holder: &Holder) -> Option<Guard> {
    match WorktreeLock::acquire(dir, holder.clone()) {
        Ok(guard) => Some(guard),
        Err(busy) if busy.leftover && busy.holder.as_ref().is_some_and(|h| h.tree) => {
            let (step, attempt) = busy
                .holder
                .as_ref()
                .map_or((String::new(), 0), |h| (h.step.clone(), h.attempt));
            tracing::warn!(target: "kordlet::worktree", %step, attempt, "a previous attempt's processes still run in the warm worktree; they are stopped before it is reused");
            if busy.kill_holder_tree(LEFTOVER_GRACE) {
                WorktreeLock::acquire(dir, holder.clone()).ok()
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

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
        mirror.git().harden(root, false);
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

    /// `dir` checked as one of this mirror's worktrees ([`PinnedGit::check`]): every Git command there after a session
    /// runs through it, never through the worktree's `.git`, which the session could write.
    pub(crate) fn pin(&self, dir: &Path) -> Option<PinnedGit> {
        PinnedGit::check_in(dir, &[self.mirror.path().to_path_buf()])
    }

    fn checkout(&self, dir: &Path, rev: &str) -> Result<(), FailureCode> {
        let pinned = self.pin(dir).ok_or_else(|| {
            checkout_failed("The card's worktree no longer leads to the project's mirror; it was left as it is")
        })?;
        let git = self.mirror.git();
        git.run_pinned(&pinned, &["checkout", "-q", "--force", "--detach", rev], GIT_TIMEOUT)?;
        // Untracked files go, nested repositories among them (`-ff`); ignored build output stays: it is what keeps the
        // card's next attempt warm.
        git.run_pinned(&pinned, &["clean", "-q", "-ffd"], GIT_TIMEOUT)?;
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
    /// The worktree as checked against the project's mirror ([`Pool::pin`]): the attempt's Git commands run pinned to
    /// it from here on, whatever a process an earlier session left writes into its `.git`.
    pub(crate) pinned: PinnedGit,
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

    /// The warm worktree of one attempt at `base`, or `None` when the mirror cannot get the base or any mirror
    /// command fails (the caller makes v1's checkout). A mirror Git can no longer read is moved aside then, so its next
    /// use makes it afresh. `lead` is the directory a lead turn's session ran in (`LeadSession`): the attempt is built
    /// there when that is one of the project's finished card worktrees (`Workspace::warm_lead_dir`). See the module's
    /// wiring.
    pub(crate) fn warm_worktree(
        &self,
        job: &JobSpec,
        root: &Path,
        base: &str,
        attempt: &str,
        lead: Option<&Path>,
    ) -> Result<Option<WarmCheckout>, FailureCode> {
        let project = identifier(&job.project, "project")?;
        match self.try_warm_worktree(job, root, base, attempt, &project, lead) {
            Ok(warm) => Ok(warm),
            Err(failure) => {
                let code = failure.full_code();
                // The detail is Git's message, already redacted (`Git::run`).
                let detail = failure
                    .params
                    .get("detail")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                tracing::warn!(target: "kordlet::worktree", %project, %code, %detail, "the warm worktree could not be made; this attempt uses v1's checkout");
                self.quarantine_if_corrupt(&project, root);
                Ok(None)
            }
        }
    }

    /// Moves the project's mirror aside when Git ran on it and refused it ([`BareMirror::check`]), and only while no
    /// warm worktree of the project is in use: every card and gate lock is held across the move, so no attempt takes
    /// one meanwhile, and a lock held (or a leftover tree still running) keeps the mirror as it is. A check that timed
    /// out or could not run keeps it too. Then the mirrors moved aside are bounded
    /// ([`BareMirror::prune_quarantined`]).
    fn quarantine_if_corrupt(&self, project: &str, root: &Path) {
        let path = self.cfg.state.join("projects").join(project).join("mirror.git");
        let why = match BareMirror::check(&self.git, &path) {
            MirrorHealth::Usable => return,
            MirrorHealth::Unknown(code) => {
                tracing::warn!(target: "kordlet::worktree", %project, %code, "the project's mirror could not be checked; it is kept as it is");
                return;
            }
            MirrorHealth::Corrupt(why) => why,
        };
        let warm = self.cfg.worktrees.join(WARM_DIR).join(project);
        let Some(held) = WorktreeLock::hold_all(&[warm.join("cards"), warm.join("gates")]) else {
            tracing::warn!(target: "kordlet::worktree", %project, %why, "the project's mirror looks corrupt, but a warm worktree of it is in use; it is kept until none is");
            return;
        };
        match BareMirror::quarantine(&path) {
            Ok(_) => {
                tracing::warn!(target: "kordlet::worktree", %project, %why, "the project's mirror is corrupt; it was moved aside and is made again on its next use")
            }
            Err(e) => {
                tracing::warn!(target: "kordlet::worktree", %project, error = %e, "a corrupt mirror could not be moved aside")
            }
        }
        drop(held);
        BareMirror::prune_quarantined(&self.git, &path, root, KEEP_QUARANTINED);
    }

    fn try_warm_worktree(
        &self,
        job: &JobSpec,
        root: &Path,
        base: &str,
        attempt: &str,
        project: &str,
        lead: Option<&Path>,
    ) -> Result<Option<WarmCheckout>, FailureCode> {
        let project = project.to_string();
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
        let lock = |dir: &Path| warm_lock(dir, &holder);
        let lead = lead
            .filter(|_| job.stage == IMPLEMENT)
            .and_then(|dir| self.warm_lead_dir(&pool, &card, dir, attempt, &holder));
        let (path, guard) = if let Some((name, guard)) = lead {
            // `LeadSession`: the lead's own worktree, so its CLI session resumes in the directory it ran in.
            (pool.allocate(&name, base)?, Some(guard))
        } else if job.stage == IMPLEMENT {
            let card_dir = pool.card_dir(&card);
            // The card's worktree is taken when it is free and clean. In use by another attempt, holding work that must
            // not be cleaned, or not leading to this mirror (a mirror moved aside, a `.git` repointed), it is kept as it
            // is, its entry saying why, and the attempt gets a worktree of its own; one that could not be checked now
            // (a Git command that did not finish) is left as it is and checked again next time.
            let taken = match lock(&card_dir) {
                Some(guard) if !card_dir.exists() => Some(guard),
                Some(guard) => match pool.pin(&card_dir) {
                    None => {
                        self.registry
                            .record(WARM_WORKTREES, &card_dir, mark_refused)
                            .map_err(|e| checkout_failed(&e.to_string()))?;
                        None
                    }
                    Some(pinned) => match self.holds_work(&pinned, None) {
                        Ok(false) => Some(guard),
                        Ok(true) => {
                            self.registry
                                .record(WARM_WORKTREES, &card_dir, mark_holding)
                                .map_err(|e| checkout_failed(&e.to_string()))?;
                            None
                        }
                        Err(_) => None,
                    },
                },
                None => None,
            };
            match taken {
                Some(guard) => (pool.allocate(&card, base)?, Some(guard)),
                None => {
                    let own = pool.card_dir(attempt);
                    let guard = lock(&own).ok_or_else(|| checkout_failed("The attempt's warm worktree is held"))?;
                    (pool.allocate(attempt, base)?, Some(guard))
                }
            }
        } else if is_agent_stage(Some(&job.stage)) {
            // A read-only agent stage (a review, a plan, an answer) never takes the card's worktree: it is the
            // implementation's, and a review started beside its test may still run when the lead's repair starts.
            let own = pool.card_dir(attempt);
            let guard = lock(&own).ok_or_else(|| checkout_failed("The attempt's warm worktree is held"))?;
            (pool.allocate(attempt, base)?, Some(guard))
        } else {
            let gate_dir = warm_root.join("gates").join(format!("{attempt}-{}", &base[..12]));
            let guard = lock(&gate_dir).ok_or_else(|| checkout_failed("The gate checkout is held"))?;
            (pool.gate_checkout(attempt, base)?, Some(guard))
        };
        let branch = self.branch_of(attempt);
        let pinned = pool
            .pin(&path)
            .ok_or_else(|| checkout_failed("The warm worktree no longer leads to the project's mirror"))?;
        self.git
            .run_pinned(&pinned, &["switch", "-q", "-C", &branch], GIT_TIMEOUT)?;
        // WARM-BUILD-01: a card worktree (an implementation's or a read-only agent stage's) starts its first build
        // from a finished card worktree's build output, never a gate checkout (the trusted Test's).
        if job.stage == IMPLEMENT || is_agent_stage(Some(&job.stage)) {
            let seeded = super::seed::seed_builds(&warm_root.join("cards"), &path, &holder);
            if !seeded.is_empty() {
                let seeded: Vec<String> = seeded.iter().map(|p| p.display().to_string()).collect();
                tracing::info!(target: "kordlet::worktree", %project, path = %path.display(), ?seeded, "the worktree's build directories were seeded from a finished card worktree");
            }
        }
        let now = kordlet_proc::clock::wall_us().0 as f64 / 1e6;
        self.registry
            .record(WARM_WORKTREES, &path, |e| {
                // An earlier attempt's branch at this path that is not yet in the enrolled repository is kept on the
                // entry, so the next publish still tries it.
                if e.extra.remove("unpublished") == Some(serde_json::Value::Bool(true)) {
                    let earlier = e
                        .extra
                        .get("branch")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    if let Some(earlier) = earlier.filter(|b| *b != branch) {
                        let mut pending = pending_branches(e);
                        if !pending.contains(&earlier) {
                            pending.push(earlier);
                        }
                        e.extra.insert(PENDING_BRANCHES.into(), pending.into());
                    }
                }
                e.job_id = Some(job.id.clone());
                e.stage = Some(job.stage.clone());
                e.created_at = Some(now);
                e.finished_at = None;
                e.retained = None;
                e.extra.remove(RETAINED_REASON);
                // The failed passes counted for the earlier attempt start again: the new attempt's branch, or the
                // earlier one now pending, is never bundled on a count and a first failure the earlier one left.
                for field in PUBLISH_COUNTS {
                    e.extra.remove(field);
                }
                e.extra.insert("project".into(), project.clone().into());
                e.extra.insert("root".into(), path_arg(root).into());
                e.extra.insert("base".into(), base.into());
                e.extra.insert("branch".into(), branch.clone().into());
                e.extra.insert("run_id".into(), card.clone().into());
            })
            .map_err(|e| checkout_failed(&e.to_string()))?;
        Ok(Some(WarmCheckout {
            path,
            branch,
            guard,
            pinned,
        }))
    }

    /// `LeadSession`: the card worktree a lead turn is built in so that it resumes its session where the session ran, as
    /// its name under the project's `cards` directory, with its lock taken for `holder`. Only for a directory the
    /// lead's attempt got beside the card's own (`cards/<job>-attempt-N`, when the card's worktree was held at the
    /// time): the card's own worktree (`cards/<run>`) is what an implementation takes anyway, by the same rules. The
    /// directory must be one of this project's card worktrees; its job finished (its entry says so and it is not
    /// retained), or the directory is gone (retention removed it: it is made afresh at the same path); its lock free (a
    /// live holder is never stolen from; only a finished attempt's leftover tree is stopped, as [`warm_lock`] does);
    /// its entry, while it has one, an implementation of the same card (`card`, the run); a worktree of this mirror;
    /// and clean on the branch its entry records. Otherwise `None`, and the attempt takes a worktree as any other
    /// does.
    fn warm_lead_dir(
        &self,
        pool: &Pool,
        card: &str,
        dir: &Path,
        attempt: &str,
        holder: &Holder,
    ) -> Option<(String, Guard)> {
        let name = dir.file_name()?.to_str()?.to_string();
        // An attempt's own directory (`<job>-attempt-N`), never another card's worktree.
        let attempt_dir = name
            .rsplit_once("-attempt-")
            .is_some_and(|(job, n)| !job.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if pool.card_dir(&name) != dir || !is_identifier(&name) || !attempt_dir || name == card || name == attempt {
            return None;
        }
        let entry = self
            .registry
            .load(WARM_WORKTREES)
            .get(&dir.to_string_lossy().into_owned())
            .cloned();
        // The same card's, and an implementation's: a lead session only ever ran in one.
        let foreign = |e: &Entry| {
            e.extra.get("run_id").and_then(serde_json::Value::as_str) != Some(card) || !keeps_warm(e.stage.as_deref())
        };
        if entry.as_ref().is_some_and(foreign) {
            return None;
        }
        let present = std::fs::symlink_metadata(dir).is_ok();
        if present
            && entry
                .as_ref()
                .is_none_or(|e| e.finished_at.is_none() || e.retained == Some(true))
        {
            return None;
        }
        let guard = warm_lock(dir, holder)?;
        if present {
            let branch = entry
                .as_ref()
                .and_then(|e| e.extra.get("branch"))
                .and_then(serde_json::Value::as_str);
            let pinned = pool.pin(dir)?;
            if !matches!(self.holds_work(&pinned, branch), Ok(false)) {
                return None;
            }
        }
        Some((name, guard))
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
        // Branches bundled by an earlier pass go into the enrolled repository once it takes them.
        self.warm_retry_bundled(&mut report, now_s);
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
        // Worktrees kept because a branch they hold is not yet in the enrolled repository: never the governor's to
        // evict.
        let mut owed: Vec<PathBuf> = Vec::new();
        // Worktrees whose owed branches this pass already settled or counted: each is counted once a pass.
        let mut settled: Vec<PathBuf> = Vec::new();
        for (path, entry) in live {
            let finished = entry.finished_at.is_some();
            let retention = if policy.pressure || !keeps_warm(entry.stage.as_deref()) {
                0.0
            } else {
                policy.job_retention_s
            };
            // A worktree kept because its `.git` was refused is checked again each pass ([`Self::warm_remove`]).
            let refused = pin_refused(&entry);
            if !finished
                || (entry.retained == Some(true) && !refused)
                || !retention_due(&entry, retention, now_s, now_s)
            {
                kept.push((path, entry));
                continue;
            }
            // A branch not yet in the enrolled repository (the entry's own, or an earlier attempt's at this path) keeps
            // its worktree until it is, or until it is bundled into the worker's state ([`Self::warm_settle_owed`]).
            if owes_branches(&entry) {
                settled.push(path.clone());
                if self.warm_settle_owed(&path, &entry, &mut report, now_s) {
                    owed.push(path.clone());
                    kept.push((path, entry));
                    continue;
                }
            }
            let mut entry = entry;
            match self.warm_remove(&path) {
                WarmRemoval::Removed => report.removed.push(path),
                WarmRemoval::Holding { newly } | WarmRemoval::Refused { newly } => {
                    entry.retained = Some(true);
                    if newly {
                        report.retained.push(path.clone());
                    }
                    kept.push((path, entry));
                }
                WarmRemoval::Deferred => {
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
            // A finished worktree whose branch (or an earlier attempt's at its path) is still owed to the enrolled
            // repository is published before the governor may evict it; while it cannot be (nor bundled yet), it is
            // kept like one in use, so its entry, the one record that retries the publish, is never forgotten with it.
            for (path, entry) in &kept {
                if entry.finished_at.is_none() || settled.contains(path) || !owes_branches(entry) {
                    continue;
                }
                if self.warm_settle_owed(path, entry, &mut report, now_s) {
                    owed.push(path.clone());
                }
            }
            let mut candidates: Vec<Candidate> = kept
                .iter()
                .map(|(path, entry)| Candidate {
                    path: path.clone(),
                    kind: if entry.finished_at.is_some() && !owed.contains(path) {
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
                    Action::Delete(path) => match self.warm_remove(&path) {
                        WarmRemoval::Removed => report.removed.push(path),
                        WarmRemoval::Holding { newly: true } | WarmRemoval::Refused { newly: true }
                            if !report.retained.contains(&path) =>
                        {
                            report.retained.push(path);
                        }
                        _ => {}
                    },
                    Action::BundleAndList(path) => {
                        let _ = self.registry.record(WARM_WORKTREES, &path, mark_holding);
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
        let branch = entry.extra.get("branch").and_then(serde_json::Value::as_str)?;
        self.warm_publish_named(entry, branch)
    }

    /// Puts what a warm worktree's entry holds unpublished into the enrolled repository: its own branch when `own` (its
    /// job just finished) or when the entry says it is unpublished, and every branch an earlier attempt left at the
    /// same path ([`PENDING_BRANCHES`]). Records what is still unpublished and answers it; empty when all is there.
    pub(crate) fn warm_publish_all(&self, path: &Path, entry: &Entry, own: bool) -> Vec<String> {
        let unpublished = entry.extra.get("unpublished") == Some(&serde_json::Value::Bool(true));
        let mine = (own || unpublished).then(|| self.warm_publish_branch(entry)).flatten();
        let earlier = pending_branches(entry);
        let left: Vec<String> = earlier
            .iter()
            .filter(|b| self.warm_publish_named(entry, b).is_some())
            .cloned()
            .collect();
        if mine.is_some() != unpublished || left != earlier {
            let _ = self.registry.record(WARM_WORKTREES, path, |e| {
                if mine.is_some() {
                    e.extra.insert("unpublished".into(), serde_json::Value::Bool(true));
                } else {
                    e.extra.remove("unpublished");
                }
                if left.is_empty() {
                    e.extra.remove(PENDING_BRANCHES);
                } else {
                    e.extra.insert(PENDING_BRANCHES.into(), left.clone().into());
                }
            });
        }
        mine.into_iter().chain(left).collect()
    }

    /// Settles what a finished warm worktree owes the enrolled repository before retention or the governor may remove
    /// it; answers whether it must stay. Its branches are published when they can be. A pass that cannot is counted,
    /// and the branches are named in the report ([`GcReport::unpublished`]) until [`PUBLISH_ATTEMPTS`] passes over
    /// [`PUBLISH_GRACE_S`] have failed, or, while the target is gone (the project's mirror or the enrolled repository),
    /// until [`PUBLISH_GONE_ATTEMPTS`] passes in a row over [`PUBLISH_GONE_GRACE_S`] found it gone. Then each branch is bundled into the worker's
    /// state ([`UNPUBLISHED_DIR`]), logged with its cause and listed in [`BUNDLED_BRANCHES`], whose every later pass
    /// tries to put it into the enrolled repository again ([`Self::warm_retry_bundled`]); it no longer keeps the
    /// worktree, and it also stays in the mirror. A branch no repository on this node can bundle, or whose bundle
    /// cannot be listed, keeps its worktree, the only copy left, and stays named.
    pub(crate) fn warm_settle_owed(&self, path: &Path, entry: &Entry, report: &mut GcReport, now_s: f64) -> bool {
        let still = self.warm_publish_all(path, entry, false);
        if still.is_empty() {
            if PUBLISH_COUNTS.iter().any(|f| entry.extra.contains_key(*f)) {
                let _ = self.registry.record(WARM_WORKTREES, path, |e| {
                    for field in PUBLISH_COUNTS {
                        e.extra.remove(field);
                    }
                });
            }
            return false;
        }
        let count = |field: &str| entry.extra.get(field).and_then(serde_json::Value::as_u64).unwrap_or(0);
        let first = |field: &str| {
            entry
                .extra
                .get(field)
                .and_then(serde_json::Value::as_f64)
                .filter(|s| *s <= now_s)
                .unwrap_or(now_s)
        };
        let failures = count(PUBLISH_FAILURES).saturating_add(1);
        let since = first(PUBLISH_FAILING_SINCE);
        let gone = self.publish_target_gone(entry);
        // A target found gone must stay gone over its own passes: the passes that found it refusing do not count.
        let gone_passes = if gone.is_some() {
            count(PUBLISH_GONE_PASSES).saturating_add(1)
        } else {
            0
        };
        let gone_since = gone.is_some().then(|| first(PUBLISH_GONE_SINCE));
        let counts = |e: &mut Entry| {
            e.extra.insert(PUBLISH_FAILURES.into(), failures.into());
            e.extra.insert(PUBLISH_FAILING_SINCE.into(), since.into());
            match gone_since {
                Some(at) => {
                    e.extra.insert(PUBLISH_GONE_PASSES.into(), gone_passes.into());
                    e.extra.insert(PUBLISH_GONE_SINCE.into(), at.into());
                }
                None => {
                    e.extra.remove(PUBLISH_GONE_PASSES);
                    e.extra.remove(PUBLISH_GONE_SINCE);
                }
            }
        };
        let cause = match (gone, gone_since) {
            (Some(gone), Some(at)) if gone_passes >= PUBLISH_GONE_ATTEMPTS && now_s - at >= PUBLISH_GONE_GRACE_S => {
                Some(format!(
                    "{gone}, so found by {gone_passes} passes in a row over {:.0} minutes",
                    (now_s - at) / 60.0
                ))
            }
            (None, _) if failures >= PUBLISH_ATTEMPTS && now_s - since >= PUBLISH_GRACE_S => Some(format!(
                "the enrolled repository refused it {failures} times in a row over {:.0} minutes",
                (now_s - since) / 60.0
            )),
            _ => None,
        };
        let Some(cause) = cause else {
            let _ = self.registry.record(WARM_WORKTREES, path, counts);
            report.unpublished.extend(still);
            return true;
        };
        let mut settled: Vec<String> = Vec::new();
        let mut left: Vec<String> = Vec::new();
        for branch in still {
            match self.warm_bundle_branch(entry, &branch) {
                Ok(Some((file, tip))) if self.list_bundled(entry, &branch, &tip, &file, &cause, now_s) => {
                    tracing::warn!(target: "kordlet::worktree", %branch, %cause, bundle = %file.display(), "an attempt's branch could not be put into the enrolled repository; it was bundled into the worker's state, stays in the project's mirror and is tried again every pass, so its worktree may go");
                    if !report.bundled.iter().any(|(b, _)| *b == branch) {
                        report.bundled.push((branch.clone(), file));
                    }
                    settled.push(branch);
                }
                Ok(Some((file, _))) => {
                    tracing::warn!(target: "kordlet::worktree", %branch, %cause, bundle = %file.display(), "an attempt's branch was bundled, but the bundle could not be listed to be published later; its worktree is kept");
                    left.push(branch);
                }
                Ok(None) => {
                    tracing::info!(target: "kordlet::worktree", %branch, %cause, "an attempt's branch could not be put into the enrolled repository, but the enrolled repository has all its commits; its worktree may go");
                    settled.push(branch);
                }
                Err(why) => {
                    tracing::warn!(target: "kordlet::worktree", %branch, %cause, %why, "an attempt's branch could not be put into the enrolled repository nor bundled; its worktree is kept");
                    left.push(branch);
                }
            }
        }
        let own = entry.extra.get("branch").and_then(serde_json::Value::as_str);
        let _ = self.registry.record(WARM_WORKTREES, path, |e| {
            counts(e);
            if own.is_some_and(|b| settled.iter().any(|s| s == b)) {
                e.extra.remove("unpublished");
            }
            let pending: Vec<String> = pending_branches(e)
                .into_iter()
                .filter(|b| !settled.contains(b))
                .collect();
            if pending.is_empty() {
                e.extra.remove(PENDING_BRANCHES);
            } else {
                e.extra.insert(PENDING_BRANCHES.into(), pending.into());
            }
        });
        report.unpublished.extend(left.iter().cloned());
        !left.is_empty()
    }

    /// Lists a bundled branch in [`BUNDLED_BRANCHES`], so later passes put it into the enrolled repository; answers
    /// whether it is listed.
    fn list_bundled(&self, entry: &Entry, branch: &str, tip: &str, file: &Path, cause: &str, now_s: f64) -> bool {
        let text = |k: &str| entry.extra.get(k).and_then(serde_json::Value::as_str);
        let (Some(project), Some(root)) = (text("project"), text("root")) else {
            return false;
        };
        self.registry
            .record(BUNDLED_BRANCHES, file, |e| {
                e.extra.insert("branch".into(), branch.into());
                e.extra.insert("tip".into(), tip.into());
                e.extra.insert("project".into(), project.into());
                e.extra.insert("root".into(), root.into());
                e.extra.insert("cause".into(), cause.into());
                e.extra.entry("bundled_at").or_insert_with(|| now_s.into());
                e.extra.remove("tried_at");
            })
            .is_ok()
    }

    /// Tries to put every branch listed in [`BUNDLED_BRANCHES`] into its enrolled repository, each at most every
    /// [`BUNDLE_RETRY_S`]: from the project's mirror while it still has the branch at the bundled tip, else from the
    /// bundle. Only a branch the enrolled repository lacks or has at an ancestor of the tip is written (never forced
    /// over a commit of the owner's). Once the enrolled repository has the tip on the branch, the entry and its bundle
    /// go. Every branch still waiting is named in [`GcReport::bundled`] with its bundle; one neither the bundle nor
    /// the mirror holds any more (the owner removed the bundle) is forgotten with a warning.
    pub(crate) fn warm_retry_bundled(&self, report: &mut GcReport, now_s: f64) {
        for (key, entry) in self.registry.load(BUNDLED_BRANCHES) {
            let file = PathBuf::from(&key);
            let text = |k: &str| entry.extra.get(k).and_then(serde_json::Value::as_str);
            let (Some(branch), Some(tip), Some(project), Some(root)) =
                (text("branch"), text("tip"), text("project"), text("root"))
            else {
                tracing::warn!(target: "kordlet::worktree", bundle = %file.display(), "a bundled branch's entry is incomplete; it stays listed and its bundle is kept");
                report.bundled.push((String::from("(unknown)"), file));
                continue;
            };
            let tried = entry.extra.get("tried_at").and_then(serde_json::Value::as_f64);
            if tried.is_some_and(|t| t <= now_s && now_s - t < BUNDLE_RETRY_S) {
                report.bundled.push((branch.to_string(), file));
                continue;
            }
            match self.publish_bundled(&file, branch, tip, project, root) {
                Ok(true) => {
                    let _ = self.registry.forget(BUNDLED_BRANCHES, &key);
                    let _ = std::fs::remove_file(&file);
                    tracing::info!(target: "kordlet::worktree", %branch, "a bundled attempt branch is now in the enrolled repository; its bundle was removed");
                }
                Ok(false) => {
                    let _ = self.registry.forget(BUNDLED_BRANCHES, &key);
                    tracing::warn!(target: "kordlet::worktree", %branch, bundle = %file.display(), "a bundled attempt branch is held neither by its bundle nor by the project's mirror any more; it is no longer listed");
                }
                Err(why) => {
                    let _ = self.registry.record(BUNDLED_BRANCHES, &file, |e| {
                        e.extra.insert("tried_at".into(), now_s.into());
                        e.extra.insert("waiting".into(), why.into());
                    });
                    report.bundled.push((branch.to_string(), file));
                }
            }
        }
    }

    /// One try of [`Self::warm_retry_bundled`]: `Ok(true)` when the enrolled repository has `tip` on `branch` now,
    /// `Ok(false)` when nothing on this node holds it any more, else why it waits.
    fn publish_bundled(&self, file: &Path, branch: &str, tip: &str, project: &str, root: &str) -> Result<bool, String> {
        if !branch.starts_with("codex/swarm-") || branch.contains("..") || !is_revision(tip) || !is_identifier(project)
        {
            return Err("its entry names no attempt branch".into());
        }
        let root = Path::new(root);
        if !root.is_dir() {
            return Err("the enrolled repository is gone".into());
        }
        let reference = format!("refs/heads/{branch}");
        let peeled = format!("{reference}^{{commit}}");
        let has_tip = |dir: &Path| match self.git.try_git(dir, &["rev-parse", "--verify", "-q", &peeled]) {
            Ok(out) if out.ok() && is_revision(out.text()) => {
                out.text() == tip || self.git.is_ancestor(dir, tip, out.text()).unwrap_or(false)
            }
            _ => false,
        };
        if has_tip(root) {
            return Ok(true);
        }
        let mirror = self.cfg.state.join("projects").join(project).join("mirror.git");
        let from_mirror = mirror.join("HEAD").exists() && {
            self.git.harden(&mirror, true);
            matches!(
                self.git.try_git(&mirror, &["rev-parse", "--verify", "-q", &peeled]),
                Ok(out) if out.ok() && out.text() == tip
            )
        };
        let source = if from_mirror {
            mirror
        } else if file.is_file() {
            file.to_path_buf()
        } else {
            return Ok(false);
        };
        // Not forced: a branch the owner moved elsewhere is never overwritten.
        let fetched = self.git.run_unchecked(
            root,
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--no-write-fetch-head",
                &path_arg(&source),
                &format!("{reference}:{reference}"),
            ],
            Duration::from_secs(300),
        );
        if fetched.is_ok_and(|o| o.ok()) && has_tip(root) {
            Ok(true)
        } else {
            Err("the enrolled repository did not take it".into())
        }
    }

    /// Why the entry's branches can never reach the enrolled repository from here: the project's mirror (where they
    /// live) or the enrolled repository is gone. `None` while both are there.
    fn publish_target_gone(&self, entry: &Entry) -> Option<&'static str> {
        let text = |k: &str| entry.extra.get(k).and_then(serde_json::Value::as_str);
        let (project, root) = (text("project")?, text("root")?);
        let mirror = self.cfg.state.join("projects").join(project).join("mirror.git");
        if !mirror.join("HEAD").exists() {
            Some("the project's mirror is gone")
        } else if !Path::new(root).is_dir() {
            Some("the enrolled repository is gone")
        } else {
            None
        }
    }

    /// The commits the enrolled repository of `entry` has now, as the tips of its branches, remote-tracking branches
    /// and tags, the most recent first, at most [`BUNDLE_BASES`]; empty when it is gone or cannot be read.
    fn enrolled_tips(&self, entry: &Entry) -> Vec<String> {
        let Some(root) = entry
            .extra
            .get("root")
            .and_then(serde_json::Value::as_str)
            .map(Path::new)
            .filter(|r| r.is_dir())
        else {
            return Vec::new();
        };
        let listed = self.git.try_git(
            root,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(objectname)",
                "refs/heads",
                "refs/remotes",
                "refs/tags",
            ],
        );
        let Some(out) = listed.ok().filter(|o| o.ok()) else {
            return Vec::new();
        };
        let mut tips: Vec<String> = Vec::new();
        for line in out.stdout.lines().map(str::trim).filter(|l| is_revision(l)) {
            if tips.len() >= BUNDLE_BASES {
                break;
            }
            if !tips.iter().any(|t| t == line) {
                tips.push(line.to_string());
            }
        }
        tips
    }

    /// Whether `file` is a bundle Git accepts in `source` (its prerequisites there) that holds `reference` at `tip`.
    fn bundle_holds(&self, source: &Path, file: &Path, reference: &str, tip: &str) -> bool {
        let file = path_arg(file);
        let verified = self
            .git
            .run_unchecked(source, &["bundle", "verify", "-q", &file], Duration::from_secs(600));
        if !verified.is_ok_and(|o| o.ok()) {
            return false;
        }
        self.git
            .try_git(source, &["bundle", "list-heads", &file, reference])
            .is_ok_and(|o| o.ok() && o.stdout.lines().any(|l| l.split_whitespace().eq([tip, reference])))
    }

    /// Bundles an attempt branch from the project's mirror, or from a mirror moved aside when the mirror no longer has
    /// it, into [`UNPUBLISHED_DIR`], answering the bundle and the branch's tip: the branch's commits beyond those the
    /// enrolled repository has now ([`Self::enrolled_tips`]), or its whole history when the enrolled repository is
    /// gone, so a commit only the mirror holds is never left out. The bundle is verified and synced to disk before it
    /// is named; an existing bundle of the same tip is used only when it verifies too. `Ok(None)` when the enrolled
    /// repository has every commit of the branch (nothing to keep); the error says why no repository here could
    /// bundle it.
    fn warm_bundle_branch(&self, entry: &Entry, branch: &str) -> Result<Option<(PathBuf, String)>, String> {
        let project = entry
            .extra
            .get("project")
            .and_then(serde_json::Value::as_str)
            .filter(|p| is_identifier(p))
            .ok_or("the entry names no project")?;
        if !branch.starts_with("codex/swarm-") || branch.contains("..") {
            return Err("not an attempt branch".into());
        }
        let projects = self.cfg.state.join("projects").join(project);
        let mut aside: Vec<PathBuf> = std::fs::read_dir(&projects)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("mirror.git.corrupt-"))
            })
            .collect();
        aside.sort();
        aside.reverse();
        let mut sources = vec![projects.join("mirror.git")];
        sources.extend(aside);
        let bases = self.enrolled_tips(entry);
        let reference = format!("refs/heads/{branch}");
        // `args`, then the branch less what the enrolled repository has (a base this mirror lacks is skipped).
        let beyond = |args: &[&str]| -> Vec<String> {
            let mut argv: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            argv.push("--ignore-missing".into());
            argv.push(reference.clone());
            if !bases.is_empty() {
                argv.push("--not".into());
                argv.extend(bases.iter().cloned());
            }
            argv
        };
        let mut why = String::from("no mirror of the project on this node holds it");
        for source in sources.iter().filter(|s| s.join("HEAD").exists()) {
            self.git.harden(source, true);
            let tip = match self.git.try_git(
                source,
                &["rev-parse", "--verify", "-q", &format!("{reference}^{{commit}}")],
            ) {
                Ok(out) if out.ok() && is_revision(out.text()) => out.text().to_string(),
                _ => continue,
            };
            let count = beyond(&["rev-list", "--count"]);
            let count: Vec<&str> = count.iter().map(String::as_str).collect();
            match self.git.try_git(source, &count) {
                Ok(out) if out.ok() && out.text() == "0" => return Ok(None),
                Ok(out) if out.ok() => {}
                _ => {
                    why = format!("its commits could not be read in {}", source.display());
                    continue;
                }
            }
            let dir = self.cfg.state.join(UNPUBLISHED_DIR).join(project);
            kordlet_proc::private_dir(&self.cfg.state.join(UNPUBLISHED_DIR))
                .and_then(|()| kordlet_proc::private_dir(&dir))
                .map_err(|e| format!("the bundle directory cannot be made: {e}"))?;
            let stem = format!("{}-{}", branch.replace('/', "__"), &tip[..12]);
            let file = dir.join(format!("{stem}.bundle"));
            if file.is_file() && self.bundle_holds(source, &file, &reference, &tip) {
                return Ok(Some((file, tip)));
            }
            let partial = dir.join(format!("{stem}.partial"));
            let _ = std::fs::remove_file(&partial);
            let partial_arg = path_arg(&partial);
            let create = beyond(&["bundle", "create", "-q", &partial_arg]);
            let create: Vec<&str> = create.iter().map(String::as_str).collect();
            let made = self.git.run_unchecked(source, &create, Duration::from_secs(600));
            let kept = made.is_ok_and(|o| o.ok())
                && self.bundle_holds(source, &partial, &reference, &tip)
                && std::fs::File::open(&partial)
                    .and_then(|f| kordlet_proc::fs::sync_file(&f))
                    .is_ok()
                && {
                    // Windows cannot rename over a file; a bundle there that did not verify is replaced.
                    let _ = std::fs::remove_file(&file);
                    std::fs::rename(&partial, &file).is_ok()
                }
                && kordlet_proc::fs::sync_dir(&dir).is_ok();
            if kept {
                return Ok(Some((file, tip)));
            }
            let _ = std::fs::remove_file(&partial);
            why = format!("git could not bundle and verify it from {}", source.display());
        }
        Err(why)
    }

    /// [`Self::warm_publish_branch`] for one named branch of the entry's project.
    fn warm_publish_named(&self, entry: &Entry, branch: &str) -> Option<String> {
        let text = |k: &str| {
            entry
                .extra
                .get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let (Some(project), Some(root)) = (text("project"), text("root")) else {
            return None;
        };
        let branch = branch.to_string();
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

    /// Removes one warm worktree under its lock, recording on its entry why one that stays is kept. A worktree holds work
    /// when it has uncommitted changes, and, when its entry names its branch, when its HEAD is not on that branch
    /// (detached, or switched to another branch whose commits only it may name), as a reuse checks. In use, not
    /// checked now (a Git command that did not finish) or not removed now: deferred.
    fn warm_remove(&self, path: &Path) -> WarmRemoval {
        let holder = Holder::current("warm-gc", 0, 0);
        let Ok(guard) = WorktreeLock::acquire(path, holder) else {
            return WarmRemoval::Deferred;
        };
        let entry = self
            .registry
            .load(WARM_WORKTREES)
            .get(&path.to_string_lossy().into_owned())
            .cloned()
            .unwrap_or_default();
        let branch = entry
            .extra
            .get("branch")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        // Git runs there only through the mirror's own Git directory for it; one whose `.git` leads elsewhere is kept.
        let pinned = match self.pin_worktree(path, &entry) {
            Pin::Checked(pinned) => {
                if pin_refused(&entry) {
                    let _ = self.registry.record(WARM_WORKTREES, path, clear_refused);
                }
                pinned
            }
            Pin::Refused => {
                let newly = !pin_refused(&entry);
                if newly {
                    tracing::warn!(target: "kordlet::worktree", path = %path.display(), "a warm worktree's .git no longer leads to the project's mirror; it is kept (pin_refused), no Git command runs there, and every pass checks it again");
                    let _ = self.registry.record(WARM_WORKTREES, path, mark_refused);
                }
                return WarmRemoval::Refused { newly };
            }
            Pin::Unknown => return WarmRemoval::Deferred,
        };
        if !is_gate(path) {
            match self.holds_work(&pinned, branch.as_deref()) {
                Ok(false) => {}
                Ok(true) => {
                    let newly = entry.retained != Some(true) || pin_refused(&entry);
                    let _ = self.registry.record(WARM_WORKTREES, path, mark_holding);
                    return WarmRemoval::Holding { newly };
                }
                Err(_) => return WarmRemoval::Deferred,
            }
        }
        let removed = matches!(self.remove_worktree(&pinned), Removal::Done);
        // Forgotten while the lock is still held, so no attempt records the path in between and loses its entry.
        if removed {
            let _ = self.registry.forget(WARM_WORKTREES, &path.to_string_lossy());
        }
        drop(guard);
        if removed {
            WorktreeLock::remove(path);
            WarmRemoval::Removed
        } else {
            WarmRemoval::Deferred
        }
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

/// What [`Workspace::warm_remove`] did with a warm worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarmRemoval {
    Removed,
    /// It holds work and is kept; `newly` when this pass found it so.
    Holding {
        newly: bool,
    },
    /// Its `.git` does not lead to the project's mirror and it is kept ([`super::retention::PIN_REFUSED`]); `newly`
    /// when this pass found it so.
    Refused {
        newly: bool,
    },
    /// In use, not checked now, or not removed now: the next pass tries again.
    Deferred,
}

/// Whether a warm worktree's entry still owes the enrolled repository a branch: its own, or an earlier attempt's.
pub(crate) fn owes_branches(entry: &Entry) -> bool {
    entry.extra.get("unpublished") == Some(&serde_json::Value::Bool(true)) || !pending_branches(entry).is_empty()
}

/// The branches earlier attempts left unpublished at a warm worktree's path ([`PENDING_BRANCHES`]).
pub(crate) fn pending_branches(entry: &Entry) -> Vec<String> {
    entry
        .extra
        .get(PENDING_BRANCHES)
        .and_then(serde_json::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a warm worktree is a gate checkout: it holds nothing of an agent's, so it is removed whatever its state.
pub(crate) fn is_gate(path: &Path) -> bool {
    path.parent().and_then(Path::file_name).is_some_and(|n| n == "gates")
}

/// The bytes of the files under `path`, links not followed; what cannot be read counts as nothing.
pub(crate) fn dir_bytes(path: &Path) -> u64 {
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
    use std::time::Duration;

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
        let runner = std::sync::Arc::new(Recording::default());
        let mirror = BareMirror::open(
            Git::with_runner(&tmp.path().join("state"), runner.clone()),
            &project.join("mirror.git"),
            &origin.to_string_lossy(),
        )
        .unwrap();
        mirror.fetch().unwrap();
        assert_eq!(mirror.head("main").unwrap(), next);
        let pool = Pool::new(mirror, &project, 2);
        assert_eq!(pool.prepare(&base).unwrap(), 2);
        // Fast because nothing is checked out anew: a prepared worktree is moved into place and only switched to the
        // revision it already has. Counted in Git commands, not in seconds, which a loaded machine stretches (one
        // such allocation took 5 s).
        let before = runner.0.lock().unwrap().len();
        let card = pool.allocate("card-1", &base).unwrap();
        let ran: Vec<String> = runner.0.lock().unwrap()[before..]
            .iter()
            .map(|c| {
                c.argv
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert!(ran.iter().any(|c| c.contains(" worktree move ")), "{ran:?}");
        assert!(
            !ran.iter().any(|c| c.contains(" worktree add ")),
            "no new checkout: {ran:?}"
        );
        assert!(ran.len() <= 3, "a move, a checkout and a clean: {ran:?}");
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

    /// The system runner, recording every command it runs.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Vec<kordlet_proc::BoundedCommand>>);

    impl kordlet_proc::run::Runner for Recording {
        fn run(
            &self,
            cmd: &kordlet_proc::BoundedCommand,
            sink: &mut dyn kordlet_proc::OutputSink,
            cancel: &kordlet_proc::CancelToken,
        ) -> Result<kordlet_proc::RunResult, kordlet_proc::RunError> {
            self.0.lock().unwrap().push(cmd.clone());
            kordlet_proc::run(cmd, sink, cancel)
        }
    }

    fn origin_repo(dir: &Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(dir.join("src.txt"), "source\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "base"]);
        git(dir, &["rev-parse", "HEAD"])
    }

    // Review of 670a087: every Git command on the mirror runs without hooks, without a filesystem monitor and without
    // the user's global or the system configuration; a warm worktree's commands run without hooks or a monitor. A
    // hook planted in the mirror never runs when a worktree is added.
    #[test]
    fn mirror_commands_never_run_a_hook_a_monitor_or_the_configuration_outside_kordlet() {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, project) = (tmp.path().join("origin"), tmp.path().join("project"));
        let base = origin_repo(&origin);
        let recording = std::sync::Arc::new(Recording::default());
        let mirror_path = project.join("mirror.git");
        let mirror = BareMirror::open(
            Git::with_runner(&tmp.path().join("state"), recording.clone()),
            &mirror_path,
            &origin.to_string_lossy(),
        )
        .unwrap();
        mirror.fetch().unwrap();
        let marker = tmp.path().join("hook-ran");
        let hook = mirror_path.join("hooks").join("post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let pool = Pool::new(mirror, &project.join("trees"), 1);
        pool.prepare(&base).unwrap();
        pool.allocate("card-1", &base).unwrap();
        assert!(!marker.exists(), "no hook ran");
        let commands = recording.0.lock().unwrap().clone();
        let at = |cmd: &kordlet_proc::BoundedCommand, root: &Path| cmd.cwd.starts_with(root);
        let has = |cmd: &kordlet_proc::BoundedCommand, arg: &str| {
            cmd.argv.iter().any(|a| a.to_string_lossy().starts_with(arg))
        };
        let on_mirror: Vec<_> = commands.iter().filter(|c| at(c, &mirror_path)).collect();
        let on_trees: Vec<_> = commands.iter().filter(|c| at(c, &project.join("trees"))).collect();
        assert!(on_mirror.len() >= 3 && !on_trees.is_empty(), "{commands:?}");
        for cmd in on_mirror.iter().chain(&on_trees) {
            assert!(
                has(cmd, "core.hooksPath=") && has(cmd, "core.fsmonitor=false"),
                "{cmd:?}"
            );
        }
        for cmd in &on_mirror {
            let kordlet_proc::EnvSpec::WithJob { job, .. } = &cmd.env else {
                panic!("the configuration outside Kordlet is off: {cmd:?}");
            };
            let names: Vec<&str> = job.metadata.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_NOSYSTEM"]);
            // Review of 69f7725: without the global configuration the mirror names itself a safe directory.
            assert!(has(cmd, "safe.directory="), "{cmd:?}");
        }
    }

    // Review of 670a087: a card's worktree reused by its next attempt loses its untracked files, nested repositories
    // among them, and keeps its ignored build output, which is what keeps the attempt warm.
    #[test]
    fn a_reused_card_keeps_ignored_build_output_and_loses_untracked_files_and_nested_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, project) = (tmp.path().join("origin"), tmp.path().join("project"));
        let base = origin_repo(&origin);
        let mirror = BareMirror::open(
            Git::new(&tmp.path().join("state")),
            &project.join("mirror.git"),
            &origin.to_string_lossy(),
        )
        .unwrap();
        mirror.fetch().unwrap();
        let pool = Pool::new(mirror, &project.join("trees"), 0);
        let card = pool.allocate("card-1", &base).unwrap();
        std::fs::create_dir_all(card.join("target")).unwrap();
        std::fs::write(card.join("target").join("build.bin"), "built").unwrap();
        std::fs::write(card.join("scratch.txt"), "untracked").unwrap();
        let nested = card.join("vendor").join("lib");
        std::fs::create_dir_all(&nested).unwrap();
        git(&nested, &["init", "-q"]);
        std::fs::write(nested.join("a.txt"), "nested").unwrap();
        assert_eq!(pool.allocate("card-1", &base).unwrap(), card);
        assert!(
            card.join("target").join("build.bin").is_file(),
            "ignored build output stays"
        );
        assert!(!card.join("scratch.txt").exists());
        assert!(!card.join("vendor").exists(), "a nested repository goes too");
        assert!(card.join("src.txt").is_file());
    }

    // Review of 670a087: the card's next attempt stops what the previous attempt's session left running in the warm
    // worktree before it takes the worktree; a lock a live holder keeps is never taken, and its holder never stopped.
    #[test]
    fn the_next_attempt_stops_a_leftover_tree_before_it_reuses_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("cards").join("run-1");
        let guard = WorktreeLock::acquire(&card, Holder::current("step-1", 1, 1)).unwrap();
        #[cfg(unix)]
        let mut leftover = Command::new("sleep").arg("60").spawn().unwrap();
        #[cfg(windows)]
        let mut leftover = Command::new("ping").args(["-n", "60", "127.0.0.1"]).spawn().unwrap();
        let leader = kordlet_proc::tree::identity(leftover.id()).unwrap();
        assert!(guard.tree_recorder().record(leader));
        drop(guard);
        let next = Holder::current("step-1", 2, 2);
        let taken = warm_lock(&card, &next).expect("the leftover is stopped and the worktree taken");
        assert!(!kordlet_proc::tree::alive(&leader));
        let _ = leftover.wait();
        // Held by a live attempt: none, and nothing is stopped.
        assert!(warm_lock(&card, &Holder::current("step-1", 3, 3)).is_none());
        assert_eq!(taken.holder().attempt, 2);
    }

    /// The system runner, except that `fsck` times out (`timeout`) or no Git can run at all (`missing`).
    struct Failing {
        missing: bool,
        timeouts: std::sync::Mutex<Vec<Duration>>,
    }

    impl kordlet_proc::run::Runner for Failing {
        fn run(
            &self,
            cmd: &kordlet_proc::BoundedCommand,
            sink: &mut dyn kordlet_proc::OutputSink,
            cancel: &kordlet_proc::CancelToken,
        ) -> Result<kordlet_proc::RunResult, kordlet_proc::RunError> {
            if self.missing {
                return Err(kordlet_proc::RunError::Spawn(std::io::Error::other("no git")));
            }
            if cmd.argv.iter().any(|a| a == "fsck") {
                self.timeouts.lock().unwrap().push(cmd.deadline);
                return Ok(kordlet_proc::RunResult {
                    exit_code: None,
                    signal: None,
                    timed_out: true,
                    stdout_truncated: false,
                    stderr_truncated: false,
                });
            }
            kordlet_proc::run(cmd, sink, cancel)
        }
    }

    // Review of 69f7725 (Medium 2): a mirror is corrupt only when Git ran on it and refused it. A check that timed out
    // (`fsck` gets its own, longer timeout) or could not run is unknown, never corrupt.
    #[test]
    fn a_mirror_check_that_times_out_or_cannot_run_is_never_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, project) = (tmp.path().join("origin"), tmp.path().join("project"));
        origin_repo(&origin);
        let path = project.join("mirror.git");
        let state = tmp.path().join("state");
        let mirror = BareMirror::open(Git::new(&state), &path, &origin.to_string_lossy()).unwrap();
        mirror.fetch().unwrap();
        assert_eq!(BareMirror::check(mirror.git(), &path), MirrorHealth::Usable);
        let slow = std::sync::Arc::new(Failing {
            missing: false,
            timeouts: Default::default(),
        });
        let health = BareMirror::check(&Git::with_runner(&state, slow.clone()), &path);
        assert!(matches!(health, MirrorHealth::Unknown(_)), "{health:?}");
        assert_eq!(*slow.timeouts.lock().unwrap(), [crate::worktree::mirror::FSCK_TIMEOUT]);
        let missing = std::sync::Arc::new(Failing {
            missing: true,
            timeouts: Default::default(),
        });
        let health = BareMirror::check(&Git::with_runner(&state, missing), &path);
        assert!(matches!(health, MirrorHealth::Unknown(_)), "{health:?}");
        std::fs::remove_dir_all(path.join("objects")).unwrap();
        let health = BareMirror::check(mirror.git(), &path);
        assert!(matches!(health, MirrorHealth::Corrupt(_)), "{health:?}");
    }

    // Review of 69f7725 (Medium 2): of the mirrors moved aside the newest two stay; an older one goes only when every
    // branch it holds is in the enrolled repository, and one whose branches cannot be read, or that holds a branch the
    // enrolled repository lacks, is kept.
    #[test]
    fn only_old_mirrors_moved_aside_whose_branches_are_all_published_are_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let base = origin_repo(&origin);
        git(&origin, &["branch", "codex/swarm-w-a-attempt-1"]);
        std::fs::write(origin.join("src.txt"), "later\n").unwrap();
        git(&origin, &["commit", "-q", "-am", "later"]);
        let path = tmp.path().join("project").join("mirror.git");
        let aside = |secs: u32, branch: &str, commit: &str, packed: bool| {
            let dir = path.with_file_name(format!("mirror.git.corrupt-{secs}"));
            if packed {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    dir.join("packed-refs"),
                    format!("# pack-refs\n{commit} refs/heads/{branch}\n"),
                )
                .unwrap();
            } else {
                let file = dir.join("refs/heads").join(branch);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, format!("{commit}\n")).unwrap();
            }
            dir
        };
        // Published: the same branch at that commit (packed), or a branch the enrolled repository has moved past.
        let same = aside(100, "codex/swarm-w-a-attempt-1", &base, true);
        let behind = aside(110, "main", &base, false);
        // Not published: a branch the enrolled repository lacks; unreadable: not a commit id.
        let lacking = aside(120, "codex/swarm-w-b-attempt-1", &base, false);
        let unreadable = aside(130, "codex/swarm-w-c-attempt-1", "garbage", false);
        let newest = [aside(140, "x", &base, false), aside(150, "y", &base, false)];
        let removed = BareMirror::prune_quarantined(&Git::new(&tmp.path().join("state")), &path, &origin, 2);
        assert_eq!(removed.len(), 2, "{removed:?}");
        assert!(!same.exists() && !behind.exists());
        assert!(lacking.is_dir() && unreadable.is_dir());
        assert!(
            newest.iter().all(|d| d.is_dir()),
            "the newest two stay whatever they hold"
        );
    }
}
