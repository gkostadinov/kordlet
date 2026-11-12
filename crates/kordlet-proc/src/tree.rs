//! Process trees: new sessions, groups, job objects and detached spawns.
//!
//! A command runs as the leader of its own session and process group on POSIX, and inside its own Job Object with
//! kill-on-close on Windows, where it is created suspended, assigned and only then resumed, so nothing it starts can
//! escape. Descendants that leave the group (a new session) are tracked by identity: a pid together with its birth
//! time, so a reused pid is never signalled. The leader is not reaped until the tree has been stopped, which keeps its
//! pid, and so its group id, reserved while the group is signalled.
//!
//! Ported from v1's `adapters._posix_processes`, `_descendants` and `_stop_process`.

use std::collections::BTreeMap;
use std::io;
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

use crate::clock::continuous_us;
use crate::run::{BoundedCommand, WindowMode};

/// How long a child that reported a terminal result may take to exit on its own before its tree is stopped.
pub const TERMINAL_GRACE: Duration = Duration::from_secs(4);
/// How long a stopped tree gets between the polite signal and the forced kill.
pub const STOP_GRACE: Duration = Duration::from_secs(3);
/// How long the final check waits for identity-checked descendants to disappear.
const SETTLE: Duration = Duration::from_secs(1);
/// Bounds on the ownership walk, as v1.
const MAX_DEPTH: usize = 32;
const MAX_TRACKED: usize = 1024;

/// One row of the process table. `start` is the birth time in an OS-specific unit; it is only ever compared for
/// equality with another reading of the same process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub start: u64,
    pub zombie: bool,
}

/// A process as a pid plus its birth time. Two readings with the same pid and a different birth time are different
/// processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcIdentity {
    pub pid: u32,
    pub start: u64,
}

impl ProcRow {
    /// The identity of this row.
    pub fn identity(&self) -> ProcIdentity {
        ProcIdentity {
            pid: self.pid,
            start: self.start,
        }
    }
}

/// The process table, or `None` when it cannot be read.
pub fn processes() -> Option<Vec<ProcRow>> {
    #[cfg(unix)]
    {
        crate::posix::processes()
    }
    #[cfg(windows)]
    {
        crate::windows::processes()
    }
}

/// One live (non-zombie) process, by pid.
pub fn process(pid: u32) -> Option<ProcRow> {
    #[cfg(unix)]
    let row = crate::posix::process(pid);
    #[cfg(windows)]
    let row = crate::windows::process(pid);
    row.filter(|r| !r.zombie)
}

/// The identity of a live process.
pub fn identity(pid: u32) -> Option<ProcIdentity> {
    process(pid).map(|r| r.identity())
}

/// The identity of this process.
pub fn current() -> Option<ProcIdentity> {
    identity(std::process::id())
}

/// Whether the process with this identity is still alive (same pid, same birth time, not a zombie).
pub fn alive(id: &ProcIdentity) -> bool {
    process(id.pid).is_some_and(|r| r.start == id.start)
}

/// The descendants of `root` in a table: its children, their children, and so on, bounded as v1 bounds them.
/// Pure; the root itself is not included.
pub fn descendants(root: u32, rows: &[ProcRow]) -> Vec<ProcRow> {
    let by_pid: BTreeMap<u32, &ProcRow> = rows.iter().map(|r| (r.pid, r)).collect();
    let mut owned: std::collections::BTreeSet<u32> = std::collections::BTreeSet::from([root]);
    for _ in 0..MAX_DEPTH {
        let before = owned.len();
        for row in rows {
            if row.pid != row.ppid && owned.contains(&row.ppid) && row.pid > 1 {
                // A child is born after its parent; a row that claims an older child marks a reused parent pid.
                let parent_older = by_pid.get(&row.ppid).is_none_or(|p| p.start <= row.start);
                if parent_older {
                    owned.insert(row.pid);
                }
            }
        }
        if owned.len() == before || owned.len() > MAX_TRACKED {
            break;
        }
    }
    owned.remove(&root);
    owned
        .iter()
        .take(MAX_TRACKED)
        .filter_map(|pid| by_pid.get(pid).map(|r| **r))
        .collect()
}

/// Whether `pid` is `root` itself or one of its descendants, by walking parents in a table. Pure. The root must be
/// present with the same birth time, and every ancestor must be at least as old as the process below it.
pub fn in_tree(pid: u32, root: &ProcIdentity, rows: &[ProcRow]) -> bool {
    let by_pid: BTreeMap<u32, &ProcRow> = rows.iter().map(|r| (r.pid, r)).collect();
    match by_pid.get(&root.pid) {
        Some(r) if r.start == root.start && !r.zombie => {}
        _ => return false,
    }
    let mut current = pid;
    let mut born = u64::MAX;
    for _ in 0..MAX_DEPTH * 4 {
        let Some(row) = by_pid.get(&current) else { return false };
        if row.start > born {
            return false;
        }
        if row.pid == root.pid {
            return row.start == root.start;
        }
        if row.ppid == row.pid || row.ppid == 0 {
            return false;
        }
        born = row.start;
        current = row.ppid;
    }
    false
}

/// Whether a live process is `root` or inside its tree, read from the live process table.
pub fn is_in_tree(pid: u32, root: &ProcIdentity) -> bool {
    processes().is_some_and(|rows| in_tree(pid, root, &rows))
}

/// Sends a signal to a process only if it is still the process that was recorded. `Ok(true)` when signalled.
#[cfg(unix)]
pub fn signal_identity(id: &ProcIdentity, sig: i32) -> io::Result<bool> {
    if !alive(id) {
        return Ok(false);
    }
    crate::posix::kill(id.pid, sig)
}

/// Builds the std command for a bounded command: argv, cwd, environment, window flags and the new session. Stdio is
/// left to the caller.
pub(crate) fn command(cmd: &BoundedCommand, detached: bool) -> io::Result<Command> {
    let Some(program) = cmd.argv.first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the command has no program",
        ));
    };
    for arg in &cmd.argv {
        if arg.as_encoded_bytes().contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "an argument contains NUL"));
        }
    }
    #[cfg(windows)]
    if crate::windows::is_shell_shim(std::path::Path::new(program)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing a .cmd or .bat program: it would run through cmd.exe; resolve the native executable first",
        ));
    }
    let mut command = Command::new(program);
    command.args(&cmd.argv[1..]).current_dir(&cmd.cwd);
    match &cmd.env {
        crate::env::EnvSpec::InheritStripped => {}
        crate::env::EnvSpec::Allowlist(names) => {
            command.env_clear();
            for name in names {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = detached;
        let _ = cmd.window;
        // SAFETY: the closure runs between fork and exec and calls only setsid, which is async-signal-safe.
        unsafe {
            command.pre_exec(crate::posix::setsid_in_child);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::windows::creation_flags(cmd.window, detached));
    }
    Ok(command)
}

/// A started process tree: the leader, its group or job, and the descendants seen so far.
pub struct Spawned {
    child: Child,
    #[cfg(unix)]
    known: BTreeMap<u32, ProcRow>,
    #[cfg(unix)]
    identity_ok: bool,
    exited: bool,
    #[cfg(windows)]
    job: crate::windows::Job,
}

/// How a stop went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopReport {
    /// The leader and every identity-checked descendant are confirmed gone, and ownership could be read.
    pub clean: bool,
    /// The leader had already exited before the stop began.
    pub leader_had_exited: bool,
}

impl Spawned {
    /// Starts a command as a new tree. The command's stdio must already be configured.
    pub fn start(mut command: Command, window: WindowMode) -> io::Result<Self> {
        let _ = window;
        #[cfg(unix)]
        {
            let child = command.spawn()?;
            Ok(Spawned {
                child,
                known: BTreeMap::new(),
                identity_ok: true,
                exited: false,
            })
        }
        #[cfg(windows)]
        {
            let job = crate::windows::Job::new()?;
            let child = command.spawn()?;
            let mut spawned = Spawned {
                child,
                exited: false,
                job,
            };
            if let Err(error) = spawned.adopt_suspended() {
                let _ = spawned.child.kill();
                let _ = spawned.child.wait();
                return Err(error);
            }
            Ok(spawned)
        }
    }

    #[cfg(windows)]
    fn adopt_suspended(&mut self) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        self.job.assign(self.child.as_raw_handle())?;
        crate::windows::resume_main_thread(self.child.id())
    }

    /// Whether a process is inside this tree's Job Object.
    #[cfg(windows)]
    pub fn job_contains(&self, pid: u32) -> io::Result<bool> {
        self.job.contains(pid)
    }

    /// The leader's pid.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The leader's std handle (for its pipes).
    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Records the leader's current descendants, so those that later leave the group can still be stopped.
    pub fn track(&mut self) {
        #[cfg(unix)]
        {
            if self.exited {
                return;
            }
            match processes() {
                Some(rows) => {
                    for row in descendants(self.pid(), &rows) {
                        if self.known.len() < MAX_TRACKED {
                            self.known.entry(row.pid).or_insert(row);
                        }
                    }
                }
                None => self.identity_ok = false,
            }
        }
    }

    /// Whether the leader has exited. On POSIX the leader is not reaped, so its pid stays reserved.
    pub fn has_exited(&mut self) -> io::Result<bool> {
        if self.exited {
            return Ok(true);
        }
        #[cfg(unix)]
        let done = crate::posix::exited_nowait(self.pid())?;
        #[cfg(windows)]
        let done = self.child.try_wait()?.is_some();
        if done {
            self.exited = true;
        }
        Ok(done)
    }

    fn wait_exit(&mut self, limit: Duration) -> bool {
        let deadline = continuous_us().saturating_add(limit.as_micros() as u64);
        loop {
            if self.has_exited().unwrap_or(false) {
                return true;
            }
            if continuous_us() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stops the whole tree: the polite signal, `grace` for the leader to go, then the forced kill, then a check that
    /// every recorded descendant is gone. Never reaps the leader; `finish` does.
    pub fn stop(&mut self, grace: Duration) -> StopReport {
        let leader_had_exited = self.has_exited().unwrap_or(false);
        #[cfg(unix)]
        {
            self.track();
            let pid = self.pid();
            self.signal_known(libc::SIGTERM);
            let _ = crate::posix::killpg(pid, libc::SIGTERM);
            if !self.wait_exit(grace) {
                let _ = crate::posix::killpg(pid, libc::SIGKILL);
                let _ = crate::posix::kill(pid, libc::SIGKILL);
                self.wait_exit(STOP_GRACE);
            }
            // Members of the group that ignored the polite signal, and descendants in their own sessions.
            let _ = crate::posix::killpg(pid, libc::SIGKILL);
            let mut clean = self.has_exited().unwrap_or(false) && self.settle();
            clean &= self.identity_ok;
            StopReport {
                clean,
                leader_had_exited,
            }
        }
        #[cfg(windows)]
        {
            if !leader_had_exited && !grace.is_zero() {
                // Windows has no polite signal for a console-less child; the grace only lets it finish on its own.
                self.wait_exit(grace);
            }
            let _ = self.job.terminate(1);
            let leader_gone = self.wait_exit(STOP_GRACE);
            let deadline = continuous_us().saturating_add(SETTLE.as_micros() as u64);
            let mut empty = self.job.active_processes().map(|n| n == 0).unwrap_or(false);
            while !empty && continuous_us() < deadline {
                std::thread::sleep(Duration::from_millis(20));
                empty = self.job.active_processes().map(|n| n == 0).unwrap_or(false);
            }
            StopReport {
                clean: leader_gone && empty,
                leader_had_exited,
            }
        }
    }

    #[cfg(unix)]
    fn signal_known(&mut self, sig: i32) {
        for row in self.known.values() {
            let _ = signal_identity(&row.identity(), sig);
        }
    }

    /// Kills recorded descendants that are still alive and waits briefly; true when none and no group member is left.
    #[cfg(unix)]
    fn settle(&mut self) -> bool {
        let pid = self.pid();
        let deadline = continuous_us().saturating_add(SETTLE.as_micros() as u64);
        loop {
            let Some(rows) = processes() else {
                self.identity_ok = false;
                return false;
            };
            let live: Vec<ProcRow> = rows
                .iter()
                .filter(|r| !r.zombie && r.pid != pid)
                .filter(|r| r.pgid == pid || self.known.get(&r.pid).is_some_and(|k| k.start == r.start))
                .copied()
                .collect();
            if live.is_empty() {
                return true;
            }
            if continuous_us() >= deadline {
                return false;
            }
            for row in &live {
                let _ = signal_identity(&row.identity(), libc::SIGKILL);
            }
            let _ = crate::posix::killpg(pid, libc::SIGKILL);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Reaps the leader and returns its status. Call after `stop` or once `has_exited` is true and the tree has been
    /// cleaned up.
    pub fn finish(mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        // A tree is never left running behind a dropped handle.
        if let Ok(None) = self.child.try_wait() {
            if !self.exited {
                let _ = self.stop(Duration::ZERO);
            }
            let _ = self.child.wait();
        }
    }
}

/// Starts a command in a new session (POSIX) or outside the caller's job (Windows) and does not wait for it.
pub fn spawn_detached(cmd: &BoundedCommand) -> io::Result<u32> {
    let mut command = command(cmd, true)?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = command.spawn()?;
    let pid = child.id();
    // Reap it in the background so it never lingers as a zombie of this process.
    std::thread::Builder::new()
        .name("kordlet-detached-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(io::Error::other)?;
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, ppid: u32, start: u64) -> ProcRow {
        ProcRow {
            pid,
            ppid,
            pgid: pid,
            start,
            zombie: false,
        }
    }

    #[test]
    fn descendants_follow_parents_and_skip_reused_parent_pids() {
        let rows = vec![
            row(1, 0, 0),
            row(10, 1, 100),
            row(11, 10, 110),
            row(12, 11, 120),
            row(13, 1, 90),
            row(14, 10, 50),
        ];
        let found: Vec<u32> = descendants(10, &rows).iter().map(|r| r.pid).collect();
        // 14 claims parent 10 but was born before it: the parent pid was reused, so it is not ours.
        assert_eq!(found, vec![11, 12]);
    }

    #[test]
    fn tree_membership_requires_the_same_root_birth_time() {
        let rows = vec![row(1, 0, 0), row(10, 1, 100), row(11, 10, 110), row(20, 1, 105)];
        let root = ProcIdentity { pid: 10, start: 100 };
        assert!(in_tree(10, &root, &rows));
        assert!(in_tree(11, &root, &rows));
        assert!(!in_tree(20, &root, &rows));
        assert!(!in_tree(99, &root, &rows));
        let reused = ProcIdentity { pid: 10, start: 7 };
        assert!(!in_tree(11, &reused, &rows));
    }

    #[test]
    fn this_process_is_in_its_own_tree_and_not_in_a_strangers() {
        let me = current().expect("own identity");
        assert!(alive(&me));
        assert!(is_in_tree(me.pid, &me));
        let fake = ProcIdentity {
            pid: me.pid,
            start: me.start.wrapping_add(1),
        };
        assert!(!alive(&fake));
        assert!(!is_in_tree(me.pid, &fake));
    }
}
