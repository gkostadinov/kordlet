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

/// The CPU time (user plus system) a process has used so far, in microseconds; `None` when it cannot be read, and
/// always on Windows, where nothing asks for it yet.
pub fn cpu_time_us(pid: u32) -> Option<u64> {
    #[cfg(unix)]
    {
        crate::posix::cpu_time_us(pid)
    }
    #[cfg(windows)]
    {
        let _ = pid;
        None
    }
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
    let mut found = descendants_of(&std::collections::BTreeSet::from([root]), rows);
    found.truncate(MAX_TRACKED);
    found
}

/// The descendants of every process in `roots`, as [`descendants`] walks them but not cut to `MAX_TRACKED` (the walk
/// stops growing past it); the roots themselves are not included.
fn descendants_of(roots: &std::collections::BTreeSet<u32>, rows: &[ProcRow]) -> Vec<ProcRow> {
    let by_pid: BTreeMap<u32, &ProcRow> = rows.iter().map(|r| (r.pid, r)).collect();
    let mut owned = roots.clone();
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
        if owned.len() == before || owned.len() - roots.len() > MAX_TRACKED {
            break;
        }
    }
    owned
        .iter()
        .filter(|pid| !roots.contains(pid))
        .filter_map(|pid| by_pid.get(pid).map(|r| **r))
        .collect()
}

/// Updates `known`, a tree's recorded descendants, from the process table `rows`. It forgets those that exited (or
/// whose pid now names another process), so a tree that starts many short-lived processes over hours keeps room for
/// new ones, then records every live descendant of `leader` and of each process still recorded, so one whose parent
/// exited (an orphan in its own session) is still followed. Pure. False when a live descendant could not be recorded
/// (more than `MAX_TRACKED` at once).
#[cfg(any(unix, test))]
fn record(known: &mut BTreeMap<u32, ProcRow>, leader: u32, rows: &[ProcRow]) -> bool {
    let live: BTreeMap<u32, &ProcRow> = rows.iter().filter(|r| !r.zombie).map(|r| (r.pid, r)).collect();
    known.retain(|pid, row| live.get(pid).is_some_and(|now| now.start == row.start));
    for (pid, row) in known.iter_mut() {
        if let Some(now) = live.get(pid) {
            *row = **now;
        }
    }
    let mut roots: std::collections::BTreeSet<u32> = known.keys().copied().collect();
    roots.insert(leader);
    let mut complete = true;
    for row in descendants_of(&roots, rows) {
        if row.zombie || known.contains_key(&row.pid) {
            continue;
        }
        if known.len() < MAX_TRACKED {
            known.insert(row.pid, row);
        } else {
            complete = false;
        }
    }
    complete
}

/// Updates `led`, the process groups that recorded processes started (by id, with the birth time of the process that
/// started each), from the process table `rows`. A group stays while it has a live member, also once the process that
/// started it exited; it goes for good once a reading finds it empty, or its id names another process (a group id is
/// the pid of the process that started it, given out again only once the group is empty). A recorded process that
/// leads its group adds it. `own` is the group of the process that holds the tree, never added. Pure.
#[cfg(any(unix, test))]
fn record_groups(led: &mut BTreeMap<u32, u64>, known: &BTreeMap<u32, ProcRow>, rows: &[ProcRow], own: Option<u32>) {
    let live: BTreeMap<u32, &ProcRow> = rows.iter().filter(|r| !r.zombie).map(|r| (r.pid, r)).collect();
    let members: std::collections::BTreeSet<u32> = live.values().map(|r| r.pgid).collect();
    led.retain(|group, start| members.contains(group) && live.get(group).is_none_or(|r| r.start == *start));
    for row in known.values() {
        if row.pgid == row.pid && row.pid > 1 && Some(row.pid) != own {
            led.entry(row.pid).or_insert(row.start);
        }
    }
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

/// Ties this process to `parent`, which must be its parent process now (pid and birth time): otherwise an error, and
/// the caller must not start. On Linux the kernel then sends this process `SIGTERM` when the thread that started it
/// exits (`PR_SET_PDEATHSIG`; the caller's starting thread lives as long as it does), checked again after it is set
/// so a parent that went in between is noticed. Elsewhere [`wait_exit`] is the caller's watch.
pub fn tie_to_parent(parent: &ProcIdentity) -> io::Result<()> {
    let mismatch = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the parent process is not the one named",
        )
    };
    #[cfg(unix)]
    let linked = crate::posix::ppid() == parent.pid;
    // Windows keeps no live parent link; the process table records the pid that created this one, which a younger
    // process may have taken over since.
    #[cfg(not(unix))]
    let linked = recorded_parent_is(process(std::process::id()).as_ref(), parent);
    if !linked || !alive(parent) {
        return Err(mismatch());
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        crate::posix::set_parent_death_signal(libc::SIGTERM)?;
        if crate::posix::ppid() != parent.pid {
            return Err(mismatch());
        }
    }
    Ok(())
}

/// Whether the process table's row of this process (`own`) names `parent` as the one that created it: the recorded
/// parent pid is the parent's, and the parent was born no later than this process, so a younger process that took over
/// the freed pid does not pass.
#[cfg(any(not(unix), test))]
fn recorded_parent_is(own: Option<&ProcRow>, parent: &ProcIdentity) -> bool {
    own.is_some_and(|row| row.ppid == parent.pid && parent.start <= row.start)
}

/// Blocks until the process `id` has exited: by a kqueue `NOTE_EXIT` event on macOS and the BSDs, by looking every
/// second elsewhere (or when the event cannot be registered).
pub fn wait_exit(id: &ProcIdentity) {
    watch_exit(id).wait();
}

/// How a process's exit is waited for ([`watch_exit`]).
#[derive(Debug)]
pub enum ExitWatch {
    /// A kernel event registered for it (kqueue `NOTE_EXIT`).
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    Event(crate::posix::ExitEvent, ProcIdentity),
    /// Looking every second.
    Poll(ProcIdentity),
    /// It has gone already.
    Gone,
}

impl ExitWatch {
    /// `event`, `poll` or `gone`.
    pub fn kind(&self) -> &'static str {
        match self {
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            ))]
            ExitWatch::Event(..) => "event",
            ExitWatch::Poll(_) => "poll",
            ExitWatch::Gone => "gone",
        }
    }

    /// Blocks until the kernel event says the process has exited, or the event fails (taken as gone, never looked at
    /// every second instead); a [`ExitWatch::Poll`] still looks every second.
    pub fn wait_without_fallback(self) {
        match self {
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            ))]
            ExitWatch::Event(event, _) => {
                let _ = event.wait();
            }
            other => other.wait(),
        }
    }

    /// Blocks until the process has exited.
    pub fn wait(self) {
        let id = match self {
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            ))]
            ExitWatch::Event(event, id) => {
                if event.wait().is_ok() {
                    return;
                }
                id
            }
            ExitWatch::Poll(id) => id,
            ExitWatch::Gone => return,
        };
        while alive(&id) {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Starts watching for the exit of the process `id`, registering the kernel event where there is one (so a caller can
/// tell how it will learn of the exit before it waits).
pub fn watch_exit(id: &ProcIdentity) -> ExitWatch {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    match crate::posix::ExitEvent::register(id.pid) {
        Ok(Some(event)) if alive(id) => return ExitWatch::Event(event, *id),
        Ok(_) => return ExitWatch::Gone,
        Err(_) => {}
    }
    if alive(id) {
        ExitWatch::Poll(*id)
    } else {
        ExitWatch::Gone
    }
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
    apply_env(&cmd.env, &mut command);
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

/// Applies an environment spec to a command. Only `Allowlist` is acted on here; every other spec inherits this
/// process's environment unchanged until P2-04 fills the construction in `env.rs` (no secret is stripped yet, whatever
/// the variant is called). This match is deliberately not exhaustive, so P2-04 can change the enum without editing
/// this file; it then replaces this body with one call to its `build_env`.
fn apply_env(spec: &crate::env::EnvSpec, command: &mut Command) {
    crate::env::apply(spec, command);
}

/// Where the process table comes from; injectable so a test can make it unreadable.
pub type ProcessTable = fn() -> Option<Vec<ProcRow>>;

/// A started process tree: the leader, its group or job, and the descendants seen so far.
pub struct Spawned {
    child: Child,
    #[cfg(unix)]
    known: BTreeMap<u32, ProcRow>,
    #[cfg(unix)]
    identity_ok: bool,
    /// `track` once found more live descendants than it records (warned once).
    #[cfg(unix)]
    crowded: bool,
    /// The process groups recorded processes started ([`record_groups`]).
    #[cfg(unix)]
    led: BTreeMap<u32, u64>,
    exited: bool,
    /// `stop` has run at least once.
    stopped: bool,
    /// `finish` reaped the leader.
    finished: bool,
    table: ProcessTable,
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
                crowded: false,
                led: Default::default(),
                exited: false,
                stopped: false,
                finished: false,
                table: processes,
            })
        }
        #[cfg(windows)]
        {
            let job = crate::windows::Job::new()?;
            let child = command.spawn()?;
            let mut spawned = Spawned {
                child,
                exited: false,
                stopped: false,
                finished: false,
                table: processes,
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

    /// Reads the process table from `table` instead of the OS (tests: an unreadable table must never give a clean
    /// stop). On Windows the job, not the table, decides membership, so this changes nothing there.
    pub fn with_table(mut self, table: ProcessTable) -> Self {
        self.table = table;
        self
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

    /// Records the tree's live descendants (see [`record`]), so those that leave the group, or outlive their parent
    /// in a session of their own, can still be stopped; also after the leader exited, whose unreaped pid stays its own.
    pub fn track(&mut self) {
        #[cfg(unix)]
        {
            let pid = self.pid();
            match (self.table)() {
                Some(rows) => {
                    let complete = self.read(&rows);
                    if !complete && !self.crowded {
                        self.crowded = true;
                        tracing::warn!(
                            pid,
                            limit = MAX_TRACKED,
                            "a process tree has more live descendants than are tracked; a stop may miss one that \
                             leaves its group"
                        );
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
    ///
    /// Windows has no polite signal for a console-less child, so there the job is terminated at once, whatever the
    /// grace, with `windows::STOPPED_EXIT_CODE` (the runner gives a child that reported a terminal result its grace
    /// before it calls this).
    pub fn stop(&mut self, grace: Duration) -> StopReport {
        if self.finished {
            // The leader was reaped: its pid, and so its group id, may belong to another process now.
            return StopReport {
                clean: true,
                leader_had_exited: true,
            };
        }
        self.stopped = true;
        let leader_had_exited = self.has_exited().unwrap_or(false);
        #[cfg(unix)]
        {
            self.track();
            let pid = self.pid();
            self.signal_known(libc::SIGTERM);
            for group in self.groups() {
                let _ = crate::posix::killpg(group, libc::SIGTERM);
            }
            let _ = crate::posix::killpg(pid, libc::SIGTERM);
            if !self.wait_exit(grace) {
                let _ = crate::posix::killpg(pid, libc::SIGKILL);
                let _ = crate::posix::kill(pid, libc::SIGKILL);
                self.wait_exit(STOP_GRACE);
            }
            // Members of the group that ignored the polite signal, and descendants in their own sessions.
            let _ = crate::posix::killpg(pid, libc::SIGKILL);
            self.track();
            for group in self.groups() {
                let _ = crate::posix::killpg(group, libc::SIGKILL);
            }
            let mut clean = self.has_exited().unwrap_or(false) && self.settle();
            clean &= self.identity_ok;
            StopReport {
                clean,
                leader_had_exited,
            }
        }
        #[cfg(windows)]
        {
            let _ = grace;
            let _ = self.job.terminate(crate::windows::STOPPED_EXIT_CODE);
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

    /// Updates the recorded processes ([`record`]) and the groups they started ([`record_groups`]) from one reading of
    /// the process table; answers whether every live descendant could be recorded.
    #[cfg(unix)]
    fn read(&mut self, rows: &[ProcRow]) -> bool {
        let pid = self.pid();
        let complete = record(&mut self.known, pid, rows);
        let own = rows.iter().find(|r| r.pid == std::process::id()).map(|r| r.pgid);
        record_groups(&mut self.led, &self.known, rows, own);
        complete
    }

    /// The process groups recorded processes started that had members at the last reading ([`record_groups`]), the
    /// leader's own left out: a process started moments before the stop, too late for a reading, stays in its parent's
    /// group when the stop kills that parent. Each is the tree's own, and a group the tree only joined (the holder's
    /// own, when the leader shares it) is never one. Read again right before each signal, since an emptied group's id
    /// may be given out again.
    #[cfg(unix)]
    fn groups(&self) -> Vec<u32> {
        let pid = self.pid();
        self.led.keys().copied().filter(|group| *group != pid).collect()
    }

    #[cfg(unix)]
    fn signal_known(&mut self, sig: i32) {
        for row in self.known.values() {
            let _ = signal_identity(&row.identity(), sig);
        }
    }

    /// Kills recorded descendants that are still alive, and the members of the leader's group and of the groups
    /// recorded processes started ([`Self::groups`]), recording at each reading any child a living one started since,
    /// and waits briefly; true when none is left.
    #[cfg(unix)]
    fn settle(&mut self) -> bool {
        let pid = self.pid();
        let deadline = continuous_us().saturating_add(SETTLE.as_micros() as u64);
        loop {
            let Some(rows) = (self.table)() else {
                self.identity_ok = false;
                return false;
            };
            self.read(&rows);
            let groups = self.groups();
            let live: Vec<ProcRow> = rows
                .iter()
                .filter(|r| !r.zombie && r.pid != pid)
                .filter(|r| {
                    r.pgid == pid
                        || groups.contains(&r.pgid)
                        || self.known.get(&r.pid).is_some_and(|k| k.start == r.start)
                })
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
            for group in &groups {
                let _ = crate::posix::killpg(*group, libc::SIGKILL);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Reaps the leader when it has exited, and its status; `None` while it runs. A reaped tree is never signalled again
    /// (`stop` and dropping it do nothing), since its pid may be given out again: only for a holder that tracks nothing
    /// below the leader (the launcher), whose descendants then go on their own.
    pub fn reap_if_exited(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.finished {
            return Ok(None);
        }
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.exited = true;
            self.finished = true;
        }
        Ok(status)
    }

    /// Reaps the leader and returns its status. Call after `stop` or once `has_exited` is true and the tree has been
    /// cleaned up. When the leader has not exited this would block until it does; `run` never calls it then.
    pub fn finish(mut self) -> io::Result<ExitStatus> {
        self.finished = true;
        self.child.wait()
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // A tree is never left running behind a dropped handle, also when its leader already exited: group members
        // may survive it, and its pid (so its group id) is only reserved until it is reaped.
        if !self.stopped {
            let _ = self.stop(Duration::ZERO);
        }
        if self.has_exited().unwrap_or(false) {
            let _ = self.child.wait();
        } else {
            // A leader that would not die (uninterruptible I/O): reap it in the background instead of blocking the
            // caller. Windows has no zombies; dropping the handle is enough there.
            #[cfg(unix)]
            {
                let pid = self.pid();
                let _ = std::thread::Builder::new()
                    .name("kordlet-tree-reaper".into())
                    .spawn(move || crate::posix::wait_blocking(pid));
            }
        }
    }
}

/// A started detached process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detached {
    pub pid: u32,
    /// The child is outside every job and group of the caller: a new session on POSIX, a breakaway from the caller's
    /// job on Windows. `false` on Windows when the caller's job forbids breakaway (`ERROR_ACCESS_DENIED`): the child
    /// then still runs on its own, but it ends when that job is closed or terminated.
    pub outside_job: bool,
}

/// Starts a command in a new session (POSIX) or outside the caller's job (Windows) and does not wait for it.
pub fn spawn_detached(cmd: &BoundedCommand) -> io::Result<u32> {
    spawn_detached_report(cmd).map(|d| d.pid)
}

/// `spawn_detached`, saying whether the child could leave the caller's job.
pub fn spawn_detached_report(cmd: &BoundedCommand) -> io::Result<Detached> {
    let mut command = command(cmd, true)?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    let (mut child, outside_job) = (command.spawn()?, true);
    #[cfg(windows)]
    let (mut child, outside_job) = match command.spawn() {
        Ok(child) => (child, true),
        // The caller's job does not allow breakaway: start it inside that job instead.
        Err(e) if e.raw_os_error() == Some(5) => {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::windows::detached_flags(cmd.window, false));
            let child = command.spawn()?;
            tracing::info!(
                pid = child.id(),
                "the caller's job forbids breakaway; the detached child stays in that job"
            );
            (child, false)
        }
        Err(e) => return Err(e),
    };
    let pid = child.id();
    // Reap it in the background so it never lingers as a zombie of this process.
    std::thread::Builder::new()
        .name("kordlet-detached-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(io::Error::other)?;
    Ok(Detached { pid, outside_job })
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

    // ORPHAN-STOP-01: recorded processes that exited are forgotten, so a long tree that has started far more than
    // MAX_TRACKED short-lived processes still records a new one (an agent's shell started after hours of builds);
    // a recorded process whose parent exited is still followed, and so are its children; a pid now naming another
    // process is dropped; a tree with more live descendants than the bound says it could not record them all.
    #[test]
    fn a_long_tree_keeps_recording_new_descendants_and_follows_orphans() {
        let mut known = BTreeMap::new();
        for pid in 1000..1000 + MAX_TRACKED as u32 {
            assert!(record(
                &mut known,
                10,
                &[row(1, 0, 0), row(10, 1, 100), row(pid, 10, pid as u64)]
            ));
        }
        assert_eq!(known.len(), 1);

        // The shell of a tool call, in its own session, then its parent (the agent) exits and it is reparented.
        let shell = row(50_000, 10, 60_000);
        assert!(record(&mut known, 10, &[row(1, 0, 0), row(10, 1, 100), shell]));
        assert!(known.contains_key(&50_000));
        let orphaned = row(50_000, 1, 60_000);
        let test = row(50_001, 50_000, 60_001);
        let grandchild = row(50_002, 50_001, 60_002);
        assert!(record(&mut known, 10, &[row(1, 0, 0), orphaned, test, grandchild]));
        assert_eq!(known.keys().copied().collect::<Vec<_>>(), [50_000, 50_001, 50_002]);

        // 50_001 exited and its pid went to an unrelated process; 50_000 became a zombie.
        let stranger = row(50_001, 1, 70_000);
        let zombie = ProcRow {
            zombie: true,
            ..orphaned
        };
        assert!(record(
            &mut known,
            10,
            &[row(1, 0, 0), zombie, stranger, row(50_002, 1, 60_002)]
        ));
        assert_eq!(known.keys().copied().collect::<Vec<_>>(), [50_002]);

        let mut crowded = BTreeMap::new();
        let mut rows = vec![row(1, 0, 0), row(10, 1, 100)];
        rows.extend((0..=MAX_TRACKED as u32).map(|i| row(2000 + i, 10, 2000 + i as u64)));
        assert!(!record(&mut crowded, 10, &rows));
        assert_eq!(crowded.len(), MAX_TRACKED);
    }

    // ORPHAN-STOP-01: the groups a stop also kills are those recorded processes started: kept while a member lives,
    // also after the process that started it exited, dropped once empty, and never one a recorded process only joined
    // (the holder's own group, when the leader did not start a session of its own).
    #[test]
    fn a_stop_kills_only_groups_its_recorded_processes_started() {
        let grouped = |pid: u32, ppid: u32, pgid: u32, start: u64| ProcRow {
            pgid,
            ..row(pid, ppid, start)
        };
        let shell = grouped(500, 10, 500, 600);
        let test = grouped(501, 500, 500, 601);
        let plain = grouped(502, 10, 7, 602);
        let mut known = BTreeMap::new();
        let mut led = BTreeMap::new();
        let ids = |led: &BTreeMap<u32, u64>| led.keys().copied().collect::<Vec<_>>();
        let rows = [row(1, 0, 0), grouped(10, 7, 7, 100), shell, test, plain];
        record(&mut known, 10, &rows);
        record_groups(&mut led, &known, &rows, Some(7));
        assert_eq!(ids(&led), [500]);

        // The shell exited; the test it started is still in its group.
        let rows = [row(1, 0, 0), grouped(501, 1, 500, 601)];
        record(&mut known, 10, &rows);
        record_groups(&mut led, &known, &rows, Some(7));
        assert_eq!(ids(&led), [500]);

        // The shell's pid went to an unrelated process that started a group of its own: not the shell's group any more,
        // and it stays gone.
        let rows = [row(1, 0, 0), grouped(500, 1, 500, 900), grouped(501, 1, 500, 601)];
        record(&mut known, 10, &rows);
        record_groups(&mut led, &known, &rows, Some(7));
        assert!(led.is_empty());
        let rows = [row(1, 0, 0), grouped(501, 1, 500, 601)];
        record_groups(&mut led, &known, &rows, Some(7));
        assert!(led.is_empty());

        // An emptied group goes.
        led.insert(500, 600);
        let rows = [row(1, 0, 0)];
        record(&mut known, 10, &rows);
        record_groups(&mut led, &known, &rows, Some(7));
        assert!(led.is_empty());

        // A recorded process that later starts a group of its own adds it.
        let rows = [row(1, 0, 0), grouped(10, 7, 7, 100), grouped(600, 10, 7, 700)];
        record(&mut known, 10, &rows);
        let rows = [row(1, 0, 0), grouped(10, 7, 7, 100), grouped(600, 10, 600, 700)];
        record(&mut known, 10, &rows);
        record_groups(&mut led, &known, &rows, Some(7));
        assert_eq!(ids(&led), [600]);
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

    // SANDBOX-NETNS-REVIEW-02 (LOW): off Unix a process is tied to the parent its table row records only when that
    // parent is no younger than it, so a process that took over the freed parent pid later never passes.
    #[test]
    fn a_recorded_parent_must_be_no_younger_than_the_process() {
        let own = row(20, 10, 200);
        assert!(recorded_parent_is(Some(&own), &ProcIdentity { pid: 10, start: 100 }));
        assert!(recorded_parent_is(Some(&own), &ProcIdentity { pid: 10, start: 200 }));
        assert!(
            !recorded_parent_is(Some(&own), &ProcIdentity { pid: 10, start: 300 }),
            "a reused pid"
        );
        assert!(!recorded_parent_is(Some(&own), &ProcIdentity { pid: 11, start: 100 }));
        assert!(!recorded_parent_is(None, &ProcIdentity { pid: 10, start: 100 }));
    }

    // On macOS a process's exit is watched by a kernel event (`event`, so no look every second is behind it), which
    // answers once the process is killed; a process gone already is `gone`.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_exit_is_watched_by_the_kernels_event() {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let id = identity(child.id()).unwrap();
        let watch = watch_exit(&id);
        assert_eq!(watch.kind(), "event");
        let waiting = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            watch.wait_without_fallback();
            started
        });
        std::thread::sleep(Duration::from_millis(100));
        let killed = std::time::Instant::now();
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = waiting.join().unwrap();
        assert!(killed.elapsed() < Duration::from_secs(5), "{:?}", killed.elapsed());
        assert_eq!(watch_exit(&id).kind(), "gone");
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
