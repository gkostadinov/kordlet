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
        }
    }

    /// The process this record names.
    pub fn identity(&self) -> ProcIdentity {
        ProcIdentity {
            pid: self.pid,
            start: self.birth_time,
        }
    }

    /// Whether the recorded process is still alive: the same pid with the same birth time, not a zombie.
    pub fn holder_alive(&self) -> bool {
        tree::alive(&self.identity())
    }

    /// Stops the recorded process and everything it started. True only when every process of the tree is
    /// confirmed gone; false when the process table cannot be read or something survived `grace` after a kill.
    pub fn kill_holder_tree(&self, grace: Duration) -> bool {
        let root = self.identity();
        if !tree::alive(&root) {
            return true;
        }
        for signal in [15, 9] {
            let Some(rows) = tree::processes() else { return false };
            let mut victims: Vec<ProcIdentity> = tree::descendants(root.pid, &rows)
                .iter()
                .map(|row| row.identity())
                .collect();
            victims.push(root);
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
                });
            }
            Ok(true) => {}
            Ok(false) => {
                return Err(Busy {
                    holder: Self::read_holder(dir),
                    error: None,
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

/// Holds the lock of a worktree until dropped; dropping removes the holder record.
#[derive(Debug)]
pub struct Guard {
    file: Option<File>,
    holder_path: PathBuf,
    holder: Holder,
}

impl Guard {
    /// The holder this guard recorded.
    pub fn holder(&self) -> &Holder {
        &self.holder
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
        let _ = std::fs::remove_file(&self.holder_path);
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
}
