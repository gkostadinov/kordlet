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
//! group) still running stops it before it reuses the worktree ([`Busy::leftover`]). When the guard goes, the record
//! goes too if nothing of the tree runs; else it names exactly the processes that still run, by pid and birth time, and
//! only those (and what they start) are ever stopped. A record of an earlier boot names nothing alive.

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
    /// The process is the leader of the attempt's process tree (its session), not the worker ([`Guard::tree_recorder`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree: bool,
    /// The boot the record was written in ([`boot_id`]): a record of an earlier boot names nothing alive. Empty in a
    /// record written before it was kept.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub boot: String,
    /// For an attempt's tree whose guard has gone: exactly the processes of the tree alive at that moment, each as
    /// `[pid, birth time]` (the leader's group members and every descendant). Only these, re-checked by pid and birth
    /// time, and what they started since are ever stopped: never whatever has the old group id now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<(u32, u64)>,
}

/// How far apart two readings of the boot time (wall clock less the time since boot) may be and still be one boot.
const BOOT_SLACK_S: i64 = 120;

/// This boot: the kernel's boot id on Linux, else the boot time in unix seconds (`up:<secs>`, the wall clock less the
/// time since boot, sleep included), which [`same_boot`] compares with some slack.
pub fn boot_id() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(text) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        let id = text.trim();
        if !id.is_empty() {
            return id.to_string();
        }
    }
    let since_boot = i64::try_from(kordlet_proc::continuous_us()).unwrap_or(i64::MAX);
    let booted_us = kordlet_proc::clock::wall_us().0.saturating_sub(since_boot);
    format!("up:{}", booted_us.div_euclid(1_000_000))
}

/// Whether a record's boot is `now`'s: the same id, or two boot times within [`BOOT_SLACK_S`]. A record without one
/// (written before it was kept) is taken for this boot.
pub fn same_boot(recorded: &str, now: &str) -> bool {
    if recorded.is_empty() {
        return true;
    }
    match (recorded.strip_prefix("up:"), now.strip_prefix("up:")) {
        (Some(a), Some(b)) => match (a.parse::<i64>(), b.parse::<i64>()) {
            (Ok(a), Ok(b)) => a.abs_diff(b) <= BOOT_SLACK_S as u64,
            _ => false,
        },
        _ => recorded == now,
    }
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
            boot: boot_id(),
            members: Vec::new(),
        }
    }

    /// The process this record names.
    pub fn identity(&self) -> ProcIdentity {
        ProcIdentity {
            pid: self.pid,
            start: self.birth_time,
        }
    }

    /// Whether the recorded process is still alive: the same pid with the same birth time, not a zombie, in this boot;
    /// for an attempt's tree, also while one of the processes recorded with it ([`Holder::members`]) or one they
    /// started still runs.
    pub fn holder_alive(&self) -> bool {
        if !same_boot(&self.boot, &boot_id()) {
            return false;
        }
        match tree::processes() {
            Some(rows) => !self.tree_processes(&rows, false).is_empty(),
            None => {
                tree::alive(&self.identity())
                    || self
                        .members
                        .iter()
                        .any(|&(pid, start)| tree::alive(&ProcIdentity { pid, start }))
            }
        }
    }

    /// The live processes of the recorded tree in a process table (pure): the recorded process and the recorded
    /// members, each only with its own pid and birth time, and everything they started. For an attempt's tree, the
    /// members of the leader's process group too, but only while the leader itself is alive (its pid, and so its group
    /// id, is then no one else's), or `at_drop`, the moment its guard goes, when the session has just ended and its
    /// pid has not been given to another process. Never "whatever has this group id now".
    pub fn tree_processes(&self, rows: &[tree::ProcRow], at_drop: bool) -> Vec<ProcIdentity> {
        let live = |pid: u32, start: u64| rows.iter().any(|r| r.pid == pid && r.start == start && !r.zombie);
        let leader_live = live(self.pid, self.birth_time);
        let mut roots: Vec<ProcIdentity> = Vec::new();
        if leader_live {
            roots.push(self.identity());
        }
        let pid_reused = rows
            .iter()
            .any(|r| r.pid == self.pid && r.start != self.birth_time && !r.zombie);
        if self.tree && self.pid > 1 && (leader_live || (at_drop && !pid_reused)) {
            roots.extend(
                rows.iter()
                    .filter(|r| !r.zombie && r.pgid == self.pid && r.pid != self.pid && r.start >= self.birth_time)
                    .map(tree::ProcRow::identity),
            );
        }
        if self.tree {
            roots.extend(
                self.members
                    .iter()
                    .filter(|&&(pid, start)| live(pid, start))
                    .map(|&(pid, start)| ProcIdentity { pid, start }),
            );
        }
        let mut out: Vec<ProcIdentity> = Vec::new();
        for root in roots {
            for id in std::iter::once(root).chain(
                tree::descendants(root.pid, rows)
                    .iter()
                    .filter(|r| !r.zombie)
                    .map(tree::ProcRow::identity),
            ) {
                if id.pid != std::process::id() && !out.contains(&id) {
                    out.push(id);
                }
            }
        }
        out
    }

    /// Stops the recorded process and everything it started (for an attempt's tree, the processes recorded with it
    /// too). True only when every process of the tree is confirmed gone; false when the process table cannot be read
    /// or something survived `grace` after a kill.
    pub fn kill_holder_tree(&self, grace: Duration) -> bool {
        if !self.holder_alive() {
            return true;
        }
        // Each round adds what the table shows now to what an earlier round found: a group member found while its
        // leader lived is still the tree's once the polite signal has stopped the leader.
        let mut victims: Vec<ProcIdentity> = Vec::new();
        for signal in [15, 9] {
            let Some(rows) = tree::processes() else { return false };
            for id in self.tree_processes(&rows, false) {
                if !victims.contains(&id) {
                    victims.push(id);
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
    pub holder: Option<Box<Holder>>,
    /// Set when the lock could not be examined at all (permissions, a missing directory), as opposed to being held.
    pub error: Option<String>,
    /// No one holds the operating system lock: the recorded holder's process (tree) outlived it, and stopping it
    /// ([`Busy::kill_holder_tree`]) frees the worktree. False while a live holder keeps the lock.
    pub leftover: bool,
}

fn describe(holder: &Option<Box<Holder>>, error: &Option<String>) -> String {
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
        self.holder.as_ref().is_some_and(|h| h.holder_alive())
    }

    /// Stops the holder's process tree (`Holder::kill_holder_tree`); true when there is nothing left to wait for.
    pub fn kill_holder_tree(&self, grace: Duration) -> bool {
        self.holder.as_ref().is_none_or(|h| h.kill_holder_tree(grace))
    }
}

/// How many times [`WorktreeLock::acquire`] opens a lock file again that was removed under it.
const ACQUIRE_REOPENS: usize = 16;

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
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        // A `remove` of a stale lock file (the cleanup's sweep) may unlink the file, or its directory, between this
        // open and this lock: the lock is then on a file nobody who opens the path now sees, so the path is opened
        // again, a few times, rather than the claim failing (WORKTREE-CLEANUP-01).
        let mut taken = None;
        for _ in 0..ACQUIRE_REOPENS {
            if let Some(parent) = lock_path.parent() {
                match std::fs::create_dir_all(parent) {
                    Ok(()) => {}
                    // Found, then removed before it was checked to be a directory: made again.
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(unavailable(e)),
                }
            }
            let file = match options.open(&lock_path) {
                Ok(file) => file,
                // The directory was removed between its making and this open (macOS answers EINVAL for a create in a
                // directory removed meanwhile, other systems ENOENT): made again.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(22) => continue,
                Err(e) => return Err(unavailable(e)),
            };
            // A child this process forked holds a copy of a just-released lock until it execs: waited out, not read as
            // a holder (`kordlet_proc::lock::try_lock_settled`).
            match kordlet_proc::lock::try_lock_settled(&file) {
                Ok(true) if !kordlet_proc::lock::still_at(&file, &lock_path) => continue,
                Ok(true) => {
                    taken = Some(file);
                    break;
                }
                Ok(false) => {
                    return Err(Busy {
                        holder: Self::read_holder(dir).map(Box::new),
                        error: None,
                        leftover: false,
                    });
                }
                Err(e) => return Err(unavailable(e)),
            }
        }
        let Some(file) = taken else {
            return Err(Busy {
                holder: Self::read_holder(dir).map(Box::new),
                error: None,
                leftover: false,
            });
        };
        // The lock is ours; the previous holder's process may still be running without it.
        if let Some(previous) = Self::read_holder(dir)
            && previous.holder_alive()
            && previous.identity() != holder.identity()
        {
            return Err(Busy {
                holder: Some(Box::new(previous)),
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

    /// [`WorktreeLock::remove`] for the cleanup's sweep of lock files left behind (WORKTREE-CLEANUP-01): only a lock
    /// file last changed before `before` goes, checked on the file it locked, so a file a step just made, or let go of
    /// (a release stamps it), is never removed under the step. Answers whether the files are gone.
    pub fn remove_stale(dir: &Path, before: std::time::SystemTime) -> bool {
        let lock = Self::lock_path(dir);
        let holder = Self::holder_path(dir);
        let older = |m: std::io::Result<std::fs::Metadata>| m.and_then(|m| m.modified()).is_ok_and(|t| t < before);
        match OpenOptions::new().read(true).write(true).open(&lock) {
            Ok(file) => {
                let mine = kordlet_proc::lock::try_lock_settled(&file).unwrap_or(false)
                    && kordlet_proc::lock::still_at(&file, &lock);
                if !mine || !older(file.metadata()) || Self::read_holder(dir).is_some_and(|h| h.holder_alive()) {
                    return false;
                }
                let _ = std::fs::remove_file(&holder);
                let _ = std::fs::remove_file(&lock);
            }
            Err(_) if older(std::fs::symlink_metadata(&holder)) && std::fs::symlink_metadata(&lock).is_err() => {
                let _ = std::fs::remove_file(&holder);
            }
            Err(_) => return false,
        }
        if let Some(parent) = lock.parent() {
            let _ = std::fs::remove_dir(parent);
        }
        std::fs::symlink_metadata(&lock).is_err() && std::fs::symlink_metadata(&holder).is_err()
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

impl WorktreeLock {
    /// Takes the lock of every worktree whose lock lives in `parents` (the directories that hold the worktrees) and
    /// keeps them for as long as the answer is held, so nothing takes one meanwhile. `None` when any of them is held,
    /// its recorded holder (an attempt's leftover tree among them) is still alive, or a lock cannot be examined: the
    /// worktrees are in use.
    pub fn hold_all(parents: &[PathBuf]) -> Option<Vec<File>> {
        let mut held = Vec::new();
        for parent in parents {
            let locks = parent.join(".wtlocks");
            let entries = match std::fs::read_dir(&locks) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            for entry in entries {
                let path = entry.ok()?.path();
                let Some(name) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_suffix(".wtlock"))
                else {
                    continue;
                };
                let file = OpenOptions::new().read(true).write(true).open(&path).ok()?;
                if !kordlet_proc::lock::try_lock_settled(&file).ok()? {
                    return None;
                }
                if Self::read_holder(&parent.join(name)).is_some_and(|h| h.holder_alive()) {
                    return None;
                }
                held.push(file);
            }
        }
        Some(held)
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
        // A record that names the attempt's process tree stays while something of that tree still runs, and then names
        // exactly what runs now (`Holder::members`): the next taker stops only those. With nothing left it goes, so a
        // later process that happens to get the old group id is never taken for the tree.
        let recorded = std::fs::read(&self.holder_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Holder>(&bytes).ok());
        match recorded.filter(|h| h.tree) {
            // When the table cannot be read the record stays as it is, naming the leader alone.
            Some(tree_record) => {
                if let Some(rows) = tree::processes() {
                    let left = tree_record.tree_processes(&rows, true);
                    if left.is_empty() {
                        let _ = std::fs::remove_file(&self.holder_path);
                    } else {
                        let holder = Holder {
                            members: left.iter().map(|id| (id.pid, id.start)).collect(),
                            boot: boot_id(),
                            ..tree_record
                        };
                        if let Ok(record) = serde_json::to_vec(&holder) {
                            let _ = kordlet_proc::atomic_write(&self.holder_path, &record, true);
                        }
                    }
                }
            }
            None => {
                let _ = std::fs::remove_file(&self.holder_path);
            }
        }
        if let Some(file) = self.file.take() {
            // The release is stamped on the lock file: the cleanup leaves a worktree alone for a while after a step let
            // go of it (`retention::RELEASE_GRACE_S`), so the job's finish runs first.
            let _ = file.set_modified(std::time::SystemTime::now());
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

    /// What `take` answers once a lock this test released has settled: tried again, for at most 30 s, while `held`
    /// says the answer is only that the lock still looks held; any other answer is returned at once. A child that
    /// another test of this process forked keeps a copy of the lock's open file, and so the lock, until it execs;
    /// the lock waits that out for `FORK_SETTLE` (250 ms), which a loaded machine outlasts.
    fn settled<T>(mut take: impl FnMut() -> T, held: impl Fn(&T) -> bool) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let answer = take();
            if !held(&answer) || std::time::Instant::now() >= deadline {
                return answer;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// [`WorktreeLock::acquire`] of a lock this test released ([`settled`]).
    fn acquire_released(dir: &Path, holder: Holder) -> Result<Guard, Busy> {
        settled(
            || WorktreeLock::acquire(dir, holder.clone()),
            |r| matches!(r, Err(b) if b.error.is_none() && !b.leftover),
        )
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
            boot: boot_id(),
            members: Vec::new(),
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
        let guard = acquire_released(&dir, ours).unwrap();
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
        let guard = acquire_released(&dir, Holder::current("step-1", 2, 2)).unwrap();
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
        let busy = acquire_released(&dir, next.clone()).unwrap_err();
        assert!(
            busy.leftover && busy.holder.as_ref().is_some_and(|h| h.tree),
            "{busy:?}"
        );
        assert!(busy.kill_holder_tree(Duration::from_secs(5)));
        let _ = session.wait();
        let guard = acquire_released(&dir, next).unwrap();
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
        let busy = acquire_released(&dir, Holder::current("step-1", 2, 2)).unwrap_err();
        assert!(busy.leftover);
        assert!(busy.kill_holder_tree(Duration::from_secs(5)));
        let _ = member.wait();
        assert!(!recorded.holder_alive());
        assert!(acquire_released(&dir, Holder::current("step-1", 2, 2)).is_ok());
    }

    fn row(pid: u32, ppid: u32, pgid: u32, start: u64) -> tree::ProcRow {
        tree::ProcRow {
            pid,
            ppid,
            pgid,
            start,
            zombie: false,
        }
    }

    fn tree_record(pid: u32, start: u64, members: Vec<(u32, u64)>) -> Holder {
        Holder {
            step: "step-1".into(),
            attempt: 1,
            fence: 1,
            pid,
            birth_time: start,
            tree: true,
            boot: boot_id(),
            members,
        }
    }

    // Review of 69f7725 (Medium 1): once the leader is gone, a process whose group id merely equals the old leader's
    // pid (a daemon a later short-lived process with the reused pid started) is never the tree; only the processes
    // recorded by pid and birth time, re-checked, and what they started are.
    #[test]
    fn a_process_that_only_shares_the_old_group_id_is_never_the_attempts_tree() {
        // The leader 500 is gone; 900 is in group 500 and born later: the old pid's next owner's daemon.
        let rows = vec![row(1, 0, 1, 1), row(900, 1, 500, 2_000)];
        let record = tree_record(500, 1_000, Vec::new());
        assert!(record.tree_processes(&rows, false).is_empty());
        // Recorded members count only with their own birth time; what they started counts with them.
        let rows = vec![
            row(1, 0, 1, 1),
            row(600, 1, 500, 1_100),
            row(601, 600, 601, 1_200),
            row(700, 1, 500, 9),
        ];
        let record = tree_record(500, 1_000, vec![(600, 1_100), (700, 1_150)]);
        assert_eq!(
            record.tree_processes(&rows, false),
            vec![
                ProcIdentity { pid: 600, start: 1_100 },
                ProcIdentity { pid: 601, start: 1_200 }
            ]
        );
        // While the leader lives its group is its own, so the group's members are the tree.
        let rows = vec![row(500, 1, 500, 1_000), row(800, 500, 500, 1_300)];
        assert_eq!(
            tree_record(500, 1_000, Vec::new()).tree_processes(&rows, false).len(),
            2
        );
        // A pid that now names another process gives no group, even at the guard's drop.
        let rows = vec![row(500, 1, 500, 5_000), row(800, 1, 500, 6_000)];
        assert!(
            tree_record(500, 1_000, Vec::new())
                .tree_processes(&rows, true)
                .is_empty()
        );
    }

    // Review of 69f7725 (Medium 1): the guard of an attempt whose tree has exited takes its record with it.
    #[test]
    fn a_tree_record_goes_with_its_guard_once_nothing_of_the_tree_runs() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cards").join("run-1");
        let guard = WorktreeLock::acquire(&dir, Holder::current("step-1", 1, 1)).unwrap();
        let mut session = child();
        assert!(guard.tree_recorder().record(tree::identity(session.id()).unwrap()));
        session.kill().unwrap();
        let _ = session.wait();
        drop(guard);
        assert!(WorktreeLock::read_holder(&dir).is_none(), "nothing of the tree is left");
    }

    // Review of 69f7725 (Medium 1): the guard of an attempt whose tree still runs records exactly what runs, in this
    // boot.
    #[test]
    fn a_tree_record_names_exactly_what_still_runs_when_its_guard_goes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cards").join("run-1");
        let guard = WorktreeLock::acquire(&dir, Holder::current("step-1", 1, 1)).unwrap();
        let mut session = child();
        let leader = tree::identity(session.id()).unwrap();
        assert!(guard.tree_recorder().record(leader));
        drop(guard);
        let recorded = WorktreeLock::read_holder(&dir).unwrap();
        assert!(
            recorded.tree && recorded.members.contains(&(leader.pid, leader.start)),
            "{recorded:?}"
        );
        assert!(!recorded.boot.is_empty());
        assert!(recorded.kill_holder_tree(Duration::from_secs(5)));
        let _ = session.wait();
        assert!(!recorded.holder_alive());
    }

    // Review of 69f7725 (Medium 1): a record written in an earlier boot names nothing alive, whatever runs now under
    // its pids, and a new holder takes the worktree.
    #[test]
    fn a_record_of_an_earlier_boot_names_nothing_alive() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("worktree");
        let mut sleeper = child();
        let mut stale = holder_of(&sleeper, "step-1", 1);
        stale.tree = true;
        assert!(stale.holder_alive());
        stale.boot = "up:1".into();
        assert!(!stale.holder_alive());
        WorktreeLock::acquire(&dir, stale).unwrap().leave_record();
        assert!(acquire_released(&dir, Holder::current("step-1", 2, 2)).is_ok());
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        assert!(same_boot("up:1000", "up:1100") && !same_boot("up:1000", "up:5000"));
        assert!(same_boot("", "up:1000") && same_boot("abc", "abc") && !same_boot("abc", "up:1000"));
    }

    // Review of 69f7725 (Medium 2): the worktrees of a directory are in use while any of their locks is held, and held
    // all at once otherwise.
    #[test]
    fn hold_all_answers_none_while_any_worktree_lock_is_held() {
        let root = tempfile::tempdir().unwrap();
        let cards = root.path().join("cards");
        let a = WorktreeLock::acquire(&cards.join("a"), Holder::current("step-1", 1, 1)).unwrap();
        drop(WorktreeLock::acquire(&cards.join("b"), Holder::current("step-2", 1, 1)).unwrap());
        assert!(WorktreeLock::hold_all(std::slice::from_ref(&cards)).is_none());
        drop(a);
        let held = settled(
            || WorktreeLock::hold_all(&[cards.clone(), root.path().join("gates")]),
            Option::is_none,
        )
        .unwrap();
        assert_eq!(held.len(), 2);
        assert!(WorktreeLock::acquire(&cards.join("a"), Holder::current("step-1", 2, 2)).is_err());
        drop(held);
        assert!(acquire_released(&cards.join("a"), Holder::current("step-1", 2, 2)).is_ok());
    }

    // WORKTREE-CLEANUP-01: the cleanup's sweep removes stale lock files (`WorktreeLock::remove_stale`) while a step may
    // be taking the same lock: the step waits out the sweep's moment on the file, opens the file again when it was
    // removed under it, and never fails for it; a lock file made or let go of since the cutoff is never removed.
    #[test]
    fn taking_a_lock_survives_its_stale_file_being_removed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("cards").join("j1-attempt-1");
        let lock = WorktreeLock::lock_path(&worktree);
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(60);
        // A lock file left an hour ago; the sweeper may remove its directory meanwhile, so made until it is there.
        let stale = || loop {
            let _ = std::fs::create_dir_all(lock.parent().unwrap());
            let made = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock)
                .and_then(|file| file.set_modified(hour_ago));
            if made.is_ok() {
                break;
            }
        };
        // Alone: a stale file goes, a held one stays, one let go of just now stays.
        stale();
        assert!(WorktreeLock::remove_stale(&worktree, cutoff) && !lock.exists());
        let guard = WorktreeLock::acquire(&worktree, Holder::current("step", 1, 1)).unwrap();
        assert!(!WorktreeLock::remove_stale(&worktree, cutoff) && lock.exists(), "held");
        drop(guard);
        assert!(
            !WorktreeLock::remove_stale(&worktree, cutoff) && lock.exists(),
            "let go of just now"
        );
        // Racing: every take succeeds, on the file the path names.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sweeper = {
            let (worktree, stop) = (worktree.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut swept = 0u64;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    swept += u64::from(WorktreeLock::remove_stale(&worktree, cutoff));
                }
                swept
            })
        };
        for _ in 0..300 {
            stale();
            let guard = WorktreeLock::acquire(&worktree, Holder::current("step", 1, 1));
            assert!(guard.is_ok(), "{:?}", guard.err());
            assert!(lock.exists(), "the lock is on the file the path names");
            drop(guard);
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(sweeper.join().unwrap() > 0, "the sweeper raced the takes");
    }
}
