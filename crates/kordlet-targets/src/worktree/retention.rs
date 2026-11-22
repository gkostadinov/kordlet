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

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_types::failure::{FailureClass, FailureCode};
use kordlet_types::time::TsUs;
use serde_json::json;

use super::bundle::sha256_hex;
use super::checkout::{
    DEPENDENCY_EXCLUDES, GIT_TIMEOUT, OWNER_WORKTREE_PREFIX, PinnedGit, Workspace, WorkspaceConfig, fail,
    is_identifier, path_arg,
};
use super::pool::keeps_warm;
use super::registry::{APP_WORKTREES, Entry, JOB_WORKTREES, WARM_WORKTREES};
use super::wtlock::{Holder, WorktreeLock};

/// Below this much free disk a fresh checkout and its dependencies would fail with `disk_full`, so the worker
/// claims nothing.
pub const CLAIM_FLOOR_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Stages whose work is kept for inspection; every other stage is a trusted command stage.
pub const AGENT_STAGES: [&str; 5] = ["plan", "brainstorm", "implement", "review", "answer"];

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
        if entry.finished_at.is_none() || entry.retained == Some(true) || is_link(path) || !marker_is_file {
            return false;
        }
        let Pin::Checked(pinned) = self.pin_worktree(path, &entry) else {
            return false;
        };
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
        let mut args = vec!["status", "--porcelain", "--", "."];
        args.extend(DEPENDENCY_EXCLUDES);
        let status = self.git.run_pinned_unchecked(pinned, &args, Duration::from_secs(120))?;
        Ok(!status.ok() || !status.stdout.trim().is_empty())
    }

    /// The worktree at `path` checked ([`PinnedGit::check`]) against the repositories the worker made it from: the
    /// repository its registry entry records (`repo`), the owner checkout it names (`owner`), its project's mirror
    /// (`project`), or any project mirror under the worker's state. A job worktree made before its entry recorded
    /// `repo` is checked against the repositories the worker recorded for its project's other job worktrees.
    /// [`Pin::Unknown`] when no repository is known for it; [`Pin::Refused`] when one is and the worktree's `.git` does
    /// not lead to it, as after a session repointed it.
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
        if repos.is_empty() {
            repos = self.project_repos(path);
        }
        let repos: Vec<PathBuf> = repos.iter().filter_map(|r| real(r)).collect();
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

    /// The repositories recorded (`repo`) for the other job worktrees of the project a job worktree at
    /// `<worktrees>/<project>/<run>/<attempt>` belongs to; empty for any other path.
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
        for (text, entry) in self.registry.load(JOB_WORKTREES) {
            if project(Path::new(&text)).as_ref() != Some(&mine) {
                continue;
            }
            if let Some(repo) = entry.extra.get("repo").and_then(|v| v.as_str()).map(PathBuf::from)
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
            if entry.retained == Some(true) || is_link(&path) || !marker_is_file {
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
                Pin::Checked(pinned) => pinned,
                Pin::Refused => {
                    tracing::warn!(target: "kordlet::worktree", path = %path.display(), "a finished job worktree's .git no longer leads to the repository it was made in; it is kept as holding work and no Git command runs there");
                    let _ = self.registry.record(JOB_WORKTREES, &path, |e| e.retained = Some(true));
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
                    let _ = self.registry.record(JOB_WORKTREES, &path, |e| e.retained = Some(true));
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
            if !retention_due(&entry, retention, now_s, 0.0) || entry.retained == Some(true) {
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
                    tracing::warn!(target: "kordlet::worktree", path = %path.display(), "a finished worktree in an owner's checkout no longer leads to that checkout's repository; it is kept as holding work and no Git command runs there");
                    let _ = self.registry.record(APP_WORKTREES, &path, |e| e.retained = Some(true));
                    report.retained.push(path);
                    continue;
                };
                // Uncommitted work in a placed worktree is kept like any other.
                match self.holds_work(&pinned, None) {
                    Ok(true) => {
                        let _ = self.registry.record(APP_WORKTREES, &path, |e| e.retained = Some(true));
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
                        stage: entry.stage,
                        finished_at: entry.finished_at,
                    });
                }
            }
        }
        found
    }

    /// Before claiming: removes finished checkouts when space is low. `capacity.disk_low` with the numbers while
    /// another checkout would still not fit.
    pub fn relieve_disk_pressure(&self, now: TsUs) -> Result<GcReport, FailureCode> {
        let mut report = GcReport::default();
        let min = self.cfg.min_free_bytes;
        if self.free_or_floor(min) < min {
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
