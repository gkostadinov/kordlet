//! The worktree lock: one exclusive lock per worktree directory, and the record of who holds it.
//!
//! Fencing protects the journal, not a checkout. A step whose lease was lost may still have a process tree writing
//! into its worktree, so the next attempt on the same node takes this lock first, and gets it only when the
//! previous holder's tree is confirmed dead; until then it reports `Busy` and the caller turns that into
//! `capacity.workspace_busy`.
//!
//! Two files sit in a `.wtlocks` directory beside the worktree directory `dir` (so that nothing in the run directory
//! but the checkouts matches the attempt names v1 lists): `<name>.wtlock` carries the operating system's advisory lock
//! (released by the kernel when the locking process dies, and never read), and `<name>.wtholder` carries the
//! holder record as JSON. They are separate because a locked file cannot be read through another handle on
//! Windows. The lock alone is not enough: the process that took it may be gone while the step's own tree, which
//! has a different pid, still writes into the worktree. So the record names the step's process by pid and birth
//! time, and the lock is taken over only when that process is no longer alive. A reused pid has another birth
//! time and is never taken for the holder.
//!
//! In parity mode checkouts are attempt-scoped and the lock never contends.
//!
//! `WarmWorktrees`: a card's worktree is reused by its next attempt, so the record names the attempt's own process
//! tree once its session starts ([`Guard::tree_recorder`]): the leader of the tree (its own process group on POSIX),
//! not the worker. That record outlives the guard, and the next attempt that finds the tree (or a member of its
//! group) still running stops it before it reuses the worktree ([`Busy::leftover`]).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_proc::tree::{self, ProcIdentity};
use serde::{Deserialize, Serialize};

/// Who holds a worktree: the step and attempt, the fence it ran under, and its process by pid and birth time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub step: String,
    pub attempt: u32,
    pub fence: u64,
    pub pid: u32,
    /// The birth time of the process, as the process table reports it (an OS-specific unit, compared only for
    /// equality with another reading of the same process).
    pub birth_time: u64,
    /// The process is the leader of the attempt's process tree (its session), not the worker: its process group's
    /// members count as the tree after the leader is gone ([`Guard::tree_recorder`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree: bool,
}

impl Holder {
    /// The current process as the holder of a step.
    pub fn current(step: &str, attempt: u32, fence: u64) -> Holder {
        Holder {
            step: step.to_string(),
            attempt,
            fence,
            pid: std::process::id(),
            birth_time: tree::current().map_or(0, |id| id.start),
            tree: false,
        }
    }

    /// The process this record names.
    pub fn identity(&self) -> ProcIdentity {
        ProcIdentity {
            pid: self.pid,
            start: self.birth_time,
        }
    }

    /// Whether the recorded process is still alive: the same pid with the same birth time, not a zombie; for an
    /// attempt's tree, also while a member of its process group outlives the leader.
    pub fn holder_alive(&self) -> bool {
        if tree::alive(&self.identity()) {
            return true;
        }
        self.tree && tree::processes().is_some_and(|rows| !self.group_members(&rows).is_empty())
    }

    /// The live members of the recorded leader's process group (POSIX), the leader aside: born no earlier than it,
    /// and none at all when its pid now names another process (the group is not its any more).
    fn group_members(&self, rows: &[tree::ProcRow]) -> Vec<ProcIdentity> {
        if !self.tree || self.pid <= 1 {
            return Vec::new();
        }
        if rows
            .iter()
            .any(|r| r.pid == self.pid && r.start != self.birth_time && !r.zombie)
        {
            return Vec::new();
        }
        rows.iter()
            .filter(|r| !r.zombie && r.pgid == self.pid && r.pid != self.pid && r.start >= self.birth_time)
            .map(tree::ProcRow::identity)
            .collect()
    }

    /// Stops the recorded process and everything it started (for an attempt's tree, its group's members too). True
    /// only when every process of the tree is confirmed gone; false when the process table cannot be read or
    /// something survived `grace` after a kill.
    pub fn kill_holder_tree(&self, grace: Duration) -> bool {
        let root = self.identity();
        if !self.holder_alive() {
            return true;
        }
        for signal in [15, 9] {
            let Some(rows) = tree::processes() else { return false };
            let mut victims: Vec<ProcIdentity> = Vec::new();
            if tree::alive(&root) {
                victims.extend(tree::descendants(root.pid, &rows).iter().map(|row| row.identity()));
                victims.push(root);
            }
            for member in self.group_members(&rows) {
                if !victims.contains(&member) {
                    victims.push(member);
                }
            }
            for victim in &victims {
                send(victim, signal);
            }
            let deadline = kordlet_proc::continuous_us().saturating_add(grace.as_micros() as u64);
            loop {
                if victims.iter().all(|victim| !tree::alive(victim)) {
                    return true;
                }
                if kordlet_proc::continuous_us() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        false
    }
}

#[cfg(unix)]
fn send(victim: &ProcIdentity, signal: i32) {
    let _ = tree::signal_identity(victim, signal);
}

#[cfg(windows)]
fn send(victim: &ProcIdentity, _signal: i32) {
    if tree::alive(victim) {
        let _ = kordlet_proc::windows::terminate_process(victim.pid);
    }
}

/// Why the lock was not taken.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", describe(.holder, .error))]
pub struct Busy {
    /// The recorded holder, when there is one.
    pub holder: Option<Holder>,
    /// Set when the lock could not be examined at all (permissions, a missing directory), as opposed to being held.
    pub error: Option<String>,
    /// No one holds the operating system lock: the recorded holder's process (tree) outlived it, and stopping it
    /// ([`Busy::kill_holder_tree`]) frees the worktree. False while a live holder keeps the lock.
    pub leftover: bool,
}

fn describe(holder: &Option<Holder>, error: &Option<String>) -> String {
    match (holder, error) {
        (_, Some(error)) => format!("the worktree lock is unavailable: {error}"),
        (Some(h), None) => format!(
            "the worktree is held by step {} attempt {} (fence {}, pid {})",
            h.step, h.attempt, h.fence, h.pid
        ),
        (None, None) => "the worktree is held by another process".to_string(),
    }
}

impl Busy {
    /// Whether the holder is alive; false when no holder is recorded.
    pub fn holder_alive(&self) -> bool {
        self.holder.as_ref().is_some_and(Holder::holder_alive)
    }

    /// Stops the holder's process tree (`Holder::kill_holder_tree`); true when there is nothing left to wait for.
    pub fn kill_holder_tree(&self, grace: Duration) -> bool {
        self.holder.as_ref().is_none_or(|h| h.kill_holder_tree(grace))
    }
}

/// The lock of one worktree directory.
#[derive(Debug, Clone, Copy)]
pub struct WorktreeLock;

impl WorktreeLock {
    /// The file that carries the operating system lock for `dir`: a sibling named `<name>.wtlock`.
    pub fn lock_path(dir: &Path) -> PathBuf {
        sibling(dir, "wtlock")
    }

    /// The file that carries the holder record for `dir`: a sibling named `<name>.wtholder`.
    pub fn holder_path(dir: &Path) -> PathBuf {
        sibling(dir, "wtholder")
    }

    /// The recorded holder of `dir`, whether or not it is alive.
    pub fn read_holder(dir: &Path) -> Option<Holder> {
        let text = std::fs::read_to_string(Self::holder_path(dir)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Takes the lock of `dir` for `holder`, or says who holds it. Never waits.
    pub fn acquire(dir: &Path, holder: Holder) -> Result<Guard, Busy> {
        let unavailable = |error: std::io::Error| Busy {
            holder: None,
            error: Some(error.to_string()),
            leftover: false,
        };
        let lock_path = Self::lock_path(dir);
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).map_err(unavailable)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&lock_path).map_err(unavailable)?;
        // A child this process forked holds a copy of a just-released lock until it execs: waited out, not read as a
        // holder (`kordlet_proc::lock::try_lock_settled`).
        match kordlet_proc::lock::try_lock_settled(&file) {
            // A `remove` may have unlinked the file while this one waited: a lock on the old inode excludes nobody
            // who opens the path now, so it counts as not taken.
            Ok(true) if !kordlet_proc::lock::still_at(&file, &lock_path) => {
                return Err(Busy {
                    holder: Self::read_holder(dir),
                    error: None,
                    leftover: false,
                });
            }
            Ok(true) => {}
            Ok(false) => {
                return Err(Busy {
                    holder: Self::read_holder(dir),
                    error: None,
                    leftover: false,
                });
            }
            Err(e) => return Err(unavailable(e)),
        }
        // The lock is ours; the previous holder's process may still be running without it.
        if let Some(previous) = Self::read_holder(dir)
            && previous.holder_alive()
            && previous.identity() != holder.identity()
        {
            return Err(Busy {
                holder: Some(previous),
                error: None,
                leftover: true,
            });
        }
        let holder_path = Self::holder_path(dir);
        let record = serde_json::to_vec(&holder).map_err(|e| unavailable(std::io::Error::other(e)))?;
        kordlet_proc::atomic_write(&holder_path, &record, true).map_err(unavailable)?;
        Ok(Guard {
            file: Some(file),
            holder_path,
            holder,
        })
    }

    /// Removes the two files of a worktree that is gone. Takes the lock first and does nothing when it is held.
    pub fn remove(dir: &Path) {
        let lock = Self::lock_path(dir);
        if let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock) {
            if kordlet_proc::lock::try_lock_settled(&file).unwrap_or(false)
                && !Self::read_holder(dir).is_some_and(|h| h.holder_alive())
            {
                let _ = std::fs::remove_file(Self::holder_path(dir));
                let _ = std::fs::remove_file(&lock);
            }
        } else {
            let _ = std::fs::remove_file(Self::holder_path(dir));
        }
        // The directory goes with its last file, so an emptied run directory can be removed.
        if let Some(parent) = lock.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn sibling(dir: &Path, extension: &str) -> PathBuf {
    let name = dir
        .file_name()
        .map_or_else(|| "worktree".into(), |n| n.to_string_lossy().into_owned());
    dir.with_file_name(".wtlocks").join(format!("{name}.{extension}"))
}

/// Holds the lock of a worktree until dropped; dropping removes the holder record, unless it names the attempt's
/// process tree ([`Guard::tree_recorder`]), which a later taker checks.
#[derive(Debug)]
pub struct Guard {
    file: Option<File>,
    holder_path: PathBuf,
    holder: Holder,
}

/// Writes the leader of an attempt's process tree into the record of a held lock ([`Guard::tree_recorder`]).
#[derive(Debug, Clone)]
pub struct TreeRecorder {
    holder_path: PathBuf,
    holder: Holder,
}

impl TreeRecorder {
    /// Records `leader` as the holder's process: the attempt's tree, in place of the worker. False when the record
    /// could not be written.
    pub fn record(&self, leader: ProcIdentity) -> bool {
        let holder = Holder {
            pid: leader.pid,
            birth_time: leader.start,
            tree: true,
            ..self.holder.clone()
        };
        serde_json::to_vec(&holder)
            .ok()
            .is_some_and(|record| kordlet_proc::atomic_write(&self.holder_path, &record, true).is_ok())
    }
}

impl Guard {
    /// The holder this guard recorded.
    pub fn holder(&self) -> &Holder {
        &self.holder
    }

    /// What records the attempt's process tree in this lock's record as its session starts.
    pub fn tree_recorder(&self) -> TreeRecorder {
        TreeRecorder {
            holder_path: self.holder_path.clone(),
            holder: self.holder.clone(),
        }
    }

    /// Lets go of the operating system lock but leaves the holder record, as when the process that took it is gone
    /// while the step's own tree still runs: the next acquirer is `Busy` until that tree is dead.
    pub fn leave_record(mut self) {
        self.file = None;
        std::mem::forget(self);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // A record that names the attempt's process tree stays: the next taker stops what is left of that tree.
        let names_tree = std::fs::read(&self.holder_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Holder>(&bytes).ok())
            .is_some_and(|h| h.tree);
        if !names_tree {
            let _ = std::fs::remove_file(&self.holder_path);
        }
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child() -> std::process::Child {
        #[cfg(unix)]
        let mut command = std::process::Command::new("sleep");
        #[cfg(unix)]
        command.arg("60");
        #[cfg(windows)]
        let mut command = std::process::Command::new("ping");
        #[cfg(windows)]
        command.args(["-n", "60", "127.0.0.1"]);
        command
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("a child that sleeps")
    }

    fn holder_of(child: &std::process::Child, step: &str, attempt: u32) -> Holder {
        let id = tree::identity(child.id()).expect("the child is alive");
        Holder {
            step: step.to_string(),
            attempt,
            fence: 3,
            pid: id.pid,
            birth_time: id.start,
            tree: false,
        }
    }

    #[test]
    fn a_live_holder_is_busy_until_its_tree_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("project").join("run").join("job-attempt-1");
        let mut sleeper = child();
        WorktreeLock::acquire(&dir, holder_of(&sleeper, "step-1", 1))
            .unwrap()
            .leave_record();
        let ours = Holder::current("step-1", 2, 4);
        let busy = WorktreeLock::acquire(&dir, ours.clone()).unwrap_err();
        assert_eq!(busy.holder.as_ref().map(|h| h.attempt), Some(1));
        assert!(busy.holder_alive());
        assert!(busy.kill_holder_tree(Duration::from_secs(5)));
        let _ = sleeper.wait();
        assert!(!busy.holder_alive());
        let guard = WorktreeLock::acquire(&dir, ours).unwrap();
        assert_eq!(guard.holder().attempt, 2);
        // While the guard lives a second taker is refused by the operating system lock itself.
        assert!(WorktreeLock::acquire(&dir, Holder::current("step-1", 3, 5)).is_err());
        drop(guard);
        assert!(WorktreeLock::read_holder(&dir).is_none());
    }

    #[test]
    fn the_lock_files_stay_out_of_the_run_directory_and_go_with_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("job-1-attempt-1");
        let guard = WorktreeLock::acquire(&dir, Holder::current("step-1", 1, 1)).unwrap();
        let names: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains("-attempt-")), "{names:?}");
        drop(guard);
        WorktreeLock::remove(&dir);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_reused_pid_with_another_birth_time_is_not_the_holder() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("worktree");
        let mut stale = Holder::current("step-1", 1, 1);
        stale.birth_time = stale.birth_time.wrapping_add(7);
        assert!(!stale.holder_alive());
        WorktreeLock::acquire(&dir, stale).unwrap().leave_record();
        // The same pid now names a different process: the old record does not block a new holder.
        let guard = WorktreeLock::acquire(&dir, Holder::current("step-1", 2, 2)).unwrap();
        assert_eq!(guard.holder().attempt, 2);
    }

    // Review of 670a087 (`WarmWorktrees`): the record names the attempt's own process tree once its session starts,
    // not the worker, and outlives the guard. While that tree runs, the next taker finds it a leftover (the lock is
    // free, the tree is not) and stopping it frees the worktree. A record of the worker is never a leftover tree.
    #[test]
    fn the_attempts_tree_is_recorded_outlives_its_guard_and_is_a_leftover_until_stopped() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cards").join("run-1");
        let guard = WorktreeLock::acquire(&dir, Holder::current("step-1", 1, 1)).unwrap();
        assert!(
            !WorktreeLock::read_holder(&dir).unwrap().tree,
            "the worker until the session starts"
        );
        let mut session = child();
        let leader = tree::identity(session.id()).unwrap();
        assert!(guard.tree_recorder().record(leader));
        let recorded = WorktreeLock::read_holder(&dir).unwrap();
        assert_eq!((recorded.pid, recorded.tree, recorded.attempt), (leader.pid, true, 1));
        assert_ne!(recorded.pid, std::process::id(), "not the worker");
        drop(guard);
        assert!(
            WorktreeLock::read_holder(&dir).is_some(),
            "the tree's record outlives the guard"
        );
        // The same worker, the card's next attempt: the session left running is a leftover, stopped before reuse.
        let next = Holder::current("step-1", 2, 2);
        let busy = WorktreeLock::acquire(&dir, next.clone()).unwrap_err();
        assert!(
            busy.leftover && busy.holder.as_ref().is_some_and(|h| h.tree),
            "{busy:?}"
        );
        assert!(busy.kill_holder_tree(Duration::from_secs(5)));
        let _ = session.wait();
        let guard = WorktreeLock::acquire(&dir, next).unwrap();
        assert_eq!(guard.holder().attempt, 2);
        // A live holder that keeps the lock is never a leftover.
        let busy = WorktreeLock::acquire(&dir, Holder::current("step-1", 3, 3)).unwrap_err();
        assert!(!busy.leftover);
        drop(guard);
        assert!(
            WorktreeLock::read_holder(&dir).is_none(),
            "a worker's record goes with its guard"
        );
    }

    // Review of 670a087: a member of the attempt's process group that outlives the session's leader still counts as
    // the attempt's tree, and is stopped with it.
    #[cfg(unix)]
    #[test]
    fn a_group_member_that_outlives_the_leader_is_still_the_attempts_tree() {
        use std::os::unix::process::CommandExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cards").join("run-1");
        let mut leader = std::process::Command::new("sleep");
        leader.arg("60").process_group(0);
        let mut leader = leader.spawn().unwrap();
        let mut member = std::process::Command::new("sleep");
        member.arg("60").process_group(leader.id() as i32);
        let mut member = member.spawn().unwrap();
        let guard = WorktreeLock::acquire(&dir, Holder::current("step-1", 1, 1)).unwrap();
        assert!(guard.tree_recorder().record(tree::identity(leader.id()).unwrap()));
        drop(guard);
        leader.kill().unwrap();
        let _ = leader.wait();
        let recorded = WorktreeLock::read_holder(&dir).unwrap();
        assert!(recorded.holder_alive(), "the member keeps the tree alive");
        let busy = WorktreeLock::acquire(&dir, Holder::current("step-1", 2, 2)).unwrap_err();
        assert!(busy.leftover);
        assert!(busy.kill_holder_tree(Duration::from_secs(5)));
        let _ = member.wait();
        assert!(!recorded.holder_alive());
        assert!(WorktreeLock::acquire(&dir, Holder::current("step-1", 2, 2)).is_ok());
    }
}
