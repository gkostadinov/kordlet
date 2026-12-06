//! POSIX system calls behind safe functions: process listing with birth times, signals, sessions, waits without
//! reaping, clocks, file locks, filesystem kind and peer credentials.
//!
//! Every `unsafe` block in this file calls one libc function with pointers to live locals. Nothing here starts a
//! process; `run` and `tree` do that.

#![cfg(unix)]

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::tree::ProcRow;

/// The last OS error.
fn last() -> io::Error {
    io::Error::last_os_error()
}

fn cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

// ------------------------------------------------------------------------------------------------------ clocks

/// Reads one clock in microseconds.
pub fn clock_us(id: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes into a local timespec.
    let rc = unsafe { libc::clock_gettime(id, &mut ts) };
    if rc != 0 {
        // A supported clock id never fails; 0 makes the caller's monotonic checks fail loudly instead of panicking.
        return 0;
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000) + (ts.tv_nsec as u64) / 1_000
}

/// The clock that counts time asleep, and the one that does not.
#[cfg(target_vendor = "apple")]
pub const CONTINUOUS: libc::clockid_t = libc::CLOCK_MONOTONIC; // mach_continuous_time
#[cfg(target_vendor = "apple")]
pub const AWAKE: libc::clockid_t = libc::CLOCK_UPTIME_RAW; // mach_absolute_time
#[cfg(not(target_vendor = "apple"))]
pub const CONTINUOUS: libc::clockid_t = libc::CLOCK_BOOTTIME;
#[cfg(not(target_vendor = "apple"))]
pub const AWAKE: libc::clockid_t = libc::CLOCK_MONOTONIC;

// ------------------------------------------------------------------------------------------------------ identity

/// The effective user id of this process.
pub fn euid() -> u32 {
    // SAFETY: no arguments; cannot fail.
    unsafe { libc::geteuid() }
}

/// This process id.
pub fn pid() -> u32 {
    std::process::id()
}

/// The parent process id of this process.
pub fn ppid() -> u32 {
    // SAFETY: no arguments; cannot fail.
    unsafe { libc::getppid() as u32 }
}

/// Asks the kernel to send `sig` to this process when the thread that started it exits (Linux `PR_SET_PDEATHSIG`).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn set_parent_death_signal(sig: i32) -> io::Result<()> {
    // SAFETY: plain prctl with integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, sig as libc::c_ulong, 0, 0, 0) } != 0 {
        return Err(last());
    }
    Ok(())
}

/// Blocks until process `pid` has exited, by a kqueue `EVFILT_PROC` `NOTE_EXIT` event; returns at once when it has
/// gone already. `still` is checked once the event is registered (a process that went just before is not waited for).
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
pub fn wait_exit_event(pid: u32, still: impl Fn() -> bool) -> io::Result<()> {
    match ExitEvent::register(pid)? {
        Some(event) if still() => event.wait(),
        _ => Ok(()),
    }
}

/// A kqueue `EVFILT_PROC` `NOTE_EXIT` event registered for one process ([`ExitEvent::register`]).
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
#[derive(Debug)]
pub struct ExitEvent {
    kq: std::os::fd::OwnedFd,
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
impl ExitEvent {
    /// Registers the event for `pid`: `None` when it has gone already.
    pub fn register(pid: u32) -> io::Result<Option<ExitEvent>> {
        // SAFETY: no arguments; returns a new descriptor or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(last());
        }
        // SAFETY: `kq` was just returned by kqueue and is owned here.
        let kq = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(kq) };
        let raw = std::os::fd::AsRawFd::as_raw_fd(&kq);
        // SAFETY: kevent is plain data; zeroed is valid.
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = pid as libc::uintptr_t;
        change.filter = libc::EVFILT_PROC;
        change.flags = libc::EV_ADD | libc::EV_ONESHOT;
        change.fflags = libc::NOTE_EXIT;
        // SAFETY: one change from a local, no event list, no timeout.
        let rc = unsafe { libc::kevent(raw, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if rc < 0 {
            let err = last();
            return if err.raw_os_error() == Some(libc::ESRCH) {
                Ok(None)
            } else {
                Err(err)
            };
        }
        Ok(Some(ExitEvent { kq }))
    }

    /// Blocks until the process has exited.
    pub fn wait(self) -> io::Result<()> {
        let raw = std::os::fd::AsRawFd::as_raw_fd(&self.kq);
        wait_registered(raw)
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
fn wait_registered(raw: std::os::fd::RawFd) -> io::Result<()> {
    loop {
        // SAFETY: kevent is plain data; zeroed is valid.
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        // SAFETY: no changes, one event into a local, no timeout.
        let n = unsafe { libc::kevent(raw, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
        if n > 0 {
            return Ok(());
        }
        let err = last();
        if n < 0 && err.raw_os_error() != Some(libc::EINTR) {
            return Err(err);
        }
    }
}

// ------------------------------------------------------------------------------------------------------ signals

/// Sends a signal to one process. `Ok(false)` when it does not exist.
pub fn kill(pid: u32, sig: i32) -> io::Result<bool> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal pid 0 or a group",
        ));
    }
    // SAFETY: plain syscall on a positive pid.
    if unsafe { libc::kill(pid as libc::pid_t, sig) } == 0 {
        return Ok(true);
    }
    let err = last();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Sends a signal to a process group. `Ok(false)` when the group is empty.
pub fn killpg(pgid: u32, sig: i32) -> io::Result<bool> {
    if pgid <= 1 || pgid > i32::MAX as u32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal group 0 or 1",
        ));
    }
    // SAFETY: plain syscall on a group id above 1.
    if unsafe { libc::killpg(pgid as libc::pid_t, sig) } == 0 {
        return Ok(true);
    }
    let err = last();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// The most descriptors [`cloexec_from`] looks at one by one, where the kernel cannot mark a range.
pub const MAX_FD_SWEEP: i32 = 65_536;

/// Marks every open descriptor from `first` up close-on-exec, so a program this process executes next inherits only
/// the ones below (standard input, output and error). Linux marks the whole range at once (`close_range` with
/// `CLOSE_RANGE_CLOEXEC`); elsewhere, or on an older kernel, each descriptor below the open-file limit (at most
/// [`MAX_FD_SWEEP`]) is marked. Only `syscall`, `getrlimit` and `fcntl`: async-signal-safe, so it may run between
/// `fork` and `exec`.
pub fn cloexec_from(first: i32) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        /// `CLOSE_RANGE_CLOEXEC` (Linux 5.11).
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
        // SAFETY: plain syscall with integer arguments.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first as libc::c_uint,
                libc::c_uint::MAX,
                CLOSE_RANGE_CLOEXEC,
            )
        };
        if rc == 0 {
            return;
        }
    }
    // SAFETY: rlimit is plain data; zeroed is valid and getrlimit writes into it.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: a pointer to a local.
    let top = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0 {
        i32::try_from(limit.rlim_cur).unwrap_or(MAX_FD_SWEEP).min(MAX_FD_SWEEP)
    } else {
        MAX_FD_SWEEP
    };
    for fd in first.max(0)..top {
        // SAFETY: fcntl on an integer descriptor; a closed one answers -1.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            // SAFETY: as above, on a descriptor that is open.
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        }
    }
}

/// Makes the calling (forked) process the leader of a new session and process group. Used in `pre_exec`, so it
/// only calls an async-signal-safe function.
pub fn setsid_in_child() -> io::Result<()> {
    // SAFETY: setsid is async-signal-safe and takes no arguments.
    if unsafe { libc::setsid() } < 0 {
        Err(last())
    } else {
        Ok(())
    }
}

/// The `si_code` values with which `waitid` reports a child that has ended: `CLD_EXITED`, `CLD_KILLED` and
/// `CLD_DUMPED` (`<sys/signal.h>`, the same numbers on Linux and macOS; the libc crate names them for Linux only).
const ENDED: [libc::c_int; 3] = [1, 2, 3];

/// Whether a child has exited, without reaping it: its pid stays reserved (a zombie) so the group can still be
/// signalled safely. `Ok(true)` once it has exited.
///
/// A stopped child has not exited. macOS's `waitid` reports it to `WEXITED` alone (`si_code` `CLD_STOPPED`, and
/// `CLD_CONTINUED` once resumed), and since `WNOWAIT` leaves the report in place it comes back on every call: a
/// command whose leader an operator paused was taken for exited on 2026-12-06, and its tree was stopped after the
/// orphan grace with nothing in its result saying why (EXITED-STOP-01).
pub fn exited_nowait(pid: u32) -> io::Result<bool> {
    // SAFETY: siginfo_t is plain data; zeroed is valid and waitid writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointer to a local; WNOWAIT leaves the child waitable.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        let err = last();
        if err.raw_os_error() == Some(libc::EINTR) {
            return Ok(false);
        }
        return Err(err);
    }
    // With WNOHANG and no state change, si_pid is 0.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: reading a union field that waitid filled.
    let child = unsafe { info.si_pid() };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let child = info.si_pid;
    Ok(child != 0 && ENDED.contains(&info.si_code))
}

/// Reaps a child, blocking until it exits. For a background reaper of a leader that would not die in time.
pub fn wait_blocking(pid: u32) {
    let mut status = 0;
    loop {
        // SAFETY: a pointer to a local; pid is a child of this process.
        let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        if rc >= 0 || last().raw_os_error() != Some(libc::EINTR) {
            return;
        }
    }
}

// ------------------------------------------------------------------------------------------------------ processes

/// Every process the caller can see: pid, parent, group, birth time and whether it is a zombie. `None` when the
/// table cannot be read; a caller then cannot prove ownership and must not claim a clean stop.
#[cfg(target_os = "macos")]
pub fn processes() -> Option<Vec<ProcRow>> {
    let mut pids: Vec<libc::pid_t> = vec![0; 8192];
    let mut count = 0;
    for _ in 0..4 {
        let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: the buffer is live and its size in bytes is passed.
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if n < 0 {
            return None;
        }
        count = n as usize;
        if count < pids.len() {
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }
    let mut rows = Vec::with_capacity(count);
    for &pid in pids.iter().take(count) {
        if pid <= 0 {
            continue;
        }
        if let Some(row) = process(pid as u32) {
            rows.push(row);
        }
    }
    readable(rows)
}

/// One process, or `None` when it does not exist (or cannot be read).
#[cfg(target_os = "macos")]
pub fn process(pid: u32) -> Option<ProcRow> {
    // SAFETY: proc_bsdinfo is plain data.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is a live local of the size passed.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    Some(ProcRow {
        pid,
        ppid: info.pbi_ppid,
        pgid: info.pbi_pgid,
        start: info.pbi_start_tvsec.saturating_mul(1_000_000) + info.pbi_start_tvusec,
        zombie: info.pbi_status == libc::SZOMB,
    })
}

/// Every process the caller can see (Linux: `/proc`).
#[cfg(not(target_os = "macos"))]
pub fn processes() -> Option<Vec<ProcRow>> {
    let dir = std::fs::read_dir("/proc").ok()?;
    let mut rows = Vec::new();
    for entry in dir.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if let Some(row) = process(pid) {
            rows.push(row);
        }
    }
    readable(rows)
}

/// A table is only trusted when it shows this process: a read that skips every row it may not see (or all of
/// them) would otherwise look like a tree with no descendants, and a stop would be reported clean.
fn readable(rows: Vec<ProcRow>) -> Option<Vec<ProcRow>> {
    let me = std::process::id();
    rows.iter().any(|r| r.pid == me).then_some(rows)
}

/// One process (Linux: `/proc/<pid>/stat`).
#[cfg(not(target_os = "macos"))]
pub fn process(pid: u32) -> Option<ProcRow> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(pid, &text)
}

/// Parses `/proc/<pid>/stat`. The command name may contain spaces and parentheses, so fields are read after the
/// last `)`. Fields (1-based, `man 5 proc`): 3 state, 4 ppid, 5 pgrp, 22 starttime in clock ticks.
pub fn parse_proc_stat(pid: u32, text: &str) -> Option<ProcRow> {
    let (_, rest) = text.rsplit_once(") ")?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // rest starts at field 3.
    let state = fields.first()?;
    let ppid = fields.get(1)?.parse().ok()?;
    let pgid = fields.get(2)?.parse().ok()?;
    let start = fields.get(19)?.parse().ok()?;
    Some(ProcRow {
        pid,
        ppid,
        pgid,
        start,
        zombie: state.starts_with('Z') || state.starts_with('X'),
    })
}

/// The CPU time (user plus system) one process has used so far, in microseconds; `None` when it cannot be read (it
/// exited, or belongs to a user this process may not inspect). macOS reports Mach time units, converted with the
/// timebase, so a reading means the same on Intel and Apple silicon.
#[cfg(target_os = "macos")]
pub fn cpu_time_us(pid: u32) -> Option<u64> {
    // SAFETY: proc_taskinfo is plain data.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: the buffer is a live local of the size passed.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    let units = info.pti_total_user.saturating_add(info.pti_total_system);
    let (numer, denom) = mach_timebase();
    Some(((units as u128 * numer as u128) / (denom as u128 * 1_000)) as u64)
}

/// The Mach timebase (`numer / denom` nanoseconds per unit); 1/1 when it cannot be read.
#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn mach_timebase() -> (u32, u32) {
    let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: writes into a live local.
    let rc = unsafe { libc::mach_timebase_info(&mut info) };
    if rc != 0 || info.numer == 0 || info.denom == 0 {
        return (1, 1);
    }
    (info.numer, info.denom)
}

/// The CPU time (user plus system) one process has used so far, in microseconds (Linux: `/proc/<pid>/stat`).
#[cfg(not(target_os = "macos"))]
pub fn cpu_time_us(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // SAFETY: a plain query with no pointers.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    parse_proc_cpu_us(&text, u64::try_from(hz).ok().filter(|h| *h > 0).unwrap_or(100))
}

/// The CPU time in `/proc/<pid>/stat`, in microseconds: fields 14 (utime) and 15 (stime), in clock ticks of `hz` per
/// second, read after the last `)` as [`parse_proc_stat`] does.
pub fn parse_proc_cpu_us(text: &str, hz: u64) -> Option<u64> {
    let (_, rest) = text.rsplit_once(") ")?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // rest starts at field 3.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime.saturating_add(stime).saturating_mul(1_000_000) / hz.max(1))
}

// ------------------------------------------------------------------------------------------------------ files

/// Takes an exclusive `flock` without waiting. `Ok(false)` when another holder has it.
pub fn try_flock(fd: RawFd) -> io::Result<bool> {
    // SAFETY: plain syscall on a descriptor the caller owns.
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let err = last();
    match err.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(false),
        _ => Err(err),
    }
}

/// A plain `fsync(2)` of an open file. On macOS `File::sync_all` issues `F_FULLFSYNC`, which SMB and other network
/// filesystems refuse with `ENOTSUP`; this is the call Python's `os.fsync` makes, which they accept.
pub fn fsync_file(file: &std::fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor belongs to `file`, which outlives the call.
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(last());
    }
    Ok(())
}

/// `fsync` of a directory, so a rename inside it is durable.
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    let file = std::fs::File::open(dir)?;
    file.sync_all()
}

/// The filesystem type of a path: the type name on macOS, the magic number on Linux.
#[cfg(target_vendor = "apple")]
pub fn statfs_kind(path: &Path) -> io::Result<crate::fs::FsKind> {
    let c = cstr(path)?;
    // SAFETY: statfs is plain data.
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a live buffer.
    if unsafe { libc::statfs(c.as_ptr(), &mut buf) } != 0 {
        return Err(last());
    }
    let name: Vec<u8> = buf
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    Ok(crate::fs::kind_from_type_name(&String::from_utf8_lossy(&name)))
}

/// The filesystem type of a path: the magic number on Linux.
#[cfg(not(target_vendor = "apple"))]
pub fn statfs_kind(path: &Path) -> io::Result<crate::fs::FsKind> {
    let c = cstr(path)?;
    // SAFETY: statfs is plain data.
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a live buffer.
    if unsafe { libc::statfs(c.as_ptr(), &mut buf) } != 0 {
        return Err(last());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(crate::fs::kind_from_magic(buf.f_type as u64))
}

/// Free bytes available to an unprivileged user on the filesystem of a path.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let c = cstr(path)?;
    // SAFETY: statvfs is plain data.
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a live buffer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut buf) } != 0 {
        return Err(last());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((buf.f_bavail as u64).saturating_mul(buf.f_frsize as u64))
}

/// Clones a file or a directory tree with `clonefile` (APFS). `Ok(false)` when the filesystem cannot clone.
#[cfg(target_vendor = "apple")]
pub fn clone_path(src: &Path, dst: &Path) -> io::Result<bool> {
    let (s, d) = (cstr(src)?, cstr(dst)?);
    // SAFETY: two NUL-terminated paths; CLONE_NOFOLLOW (1) does not follow a symlink at src.
    if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 1) } == 0 {
        return Ok(true);
    }
    let err = last();
    match err.raw_os_error() {
        Some(code) if code == libc::ENOTSUP || code == libc::EXDEV => Ok(false),
        _ => Err(err),
    }
}

/// Clones one regular file's contents into an open destination with `FICLONE`. `Ok(false)` when unsupported.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn ficlone(src: &std::fs::File, dst: &std::fs::File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: two live descriptors; FICLONE takes the source descriptor as its argument.
    if unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE as _, src.as_raw_fd()) } == 0 {
        return Ok(true);
    }
    let err = last();
    match err.raw_os_error() {
        Some(code)
            if code == libc::EOPNOTSUPP || code == libc::EXDEV || code == libc::EINVAL || code == libc::ENOTTY =>
        {
            Ok(false)
        }
        _ => Err(err),
    }
}

// ------------------------------------------------------------------------------------------------------ peers

/// The user and process id at the other end of a connected Unix socket.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_cred(fd: RawFd) -> io::Result<(u32, u32)> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a live local and its length.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(last());
    }
    if cred.pid <= 0 {
        return Err(io::Error::other("the peer has no process id"));
    }
    Ok((cred.uid, cred.pid as u32))
}

/// The user and process id at the other end of a connected Unix socket.
#[cfg(target_vendor = "apple")]
pub fn peer_cred(fd: RawFd) -> io::Result<(u32, u32)> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: two live locals.
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
        return Err(last());
    }
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: a live local and its length.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(last());
    }
    if pid <= 0 {
        return Err(io::Error::other("the peer has no process id"));
    }
    Ok((uid, pid as u32))
}

// ------------------------------------------------------------------------------------------------------ open files

/// The soft open-file limit a worker asks for: well past what a job's test suite opens on every core, and below each
/// system's per-process ceiling.
pub const OPEN_FILES_WANTED: u64 = 65_536;
/// macOS's `OPEN_MAX`: the soft limit it accepts when `kern.maxfilesperproc` refuses a larger one.
const OPEN_MAX_DARWIN: u64 = 10_240;

/// The soft limit to set for `want` given the current `soft` and `hard` limits: `want` within `hard`, or `None` when
/// `soft` reaches it already (a limit is never lowered).
pub fn raised_open_files(soft: u64, hard: u64, want: u64) -> Option<u64> {
    let target = want.min(hard);
    (soft < target).then_some(target)
}

/// Raises this process's soft open-file limit toward `want`, never past the hard limit and never lowering it, so the
/// processes it starts inherit it: a launchd job starts with 256, which a card's test suite (databases and runtimes
/// on every core) runs out of. Answers the soft and hard limits in force afterwards.
pub fn raise_open_files(want: u64) -> io::Result<(u64, u64)> {
    // SAFETY: rlimit is plain data; zeroed is valid and getrlimit writes into it.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: a pointer to a local.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(last());
    }
    let (soft, hard) = (limit.rlim_cur, limit.rlim_max);
    let Some(target) = raised_open_files(soft, hard, want) else {
        return Ok((soft, hard));
    };
    let mut error = None;
    for candidate in [target, target.min(OPEN_MAX_DARWIN)] {
        if candidate <= soft {
            break;
        }
        let raised = libc::rlimit {
            rlim_cur: candidate,
            rlim_max: hard,
        };
        // SAFETY: a pointer to a local.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            return Ok((candidate, hard));
        }
        error = Some(last());
    }
    Err(error.unwrap_or_else(|| io::Error::other("the open-file limit cannot be raised")))
}

// ------------------------------------------------------------------------------------------------------ system

/// The 1, 5 and 15 minute load averages.
#[cfg(target_vendor = "apple")]
pub fn load_average() -> Option<[f64; 3]> {
    let mut out = [0f64; 3];
    // SAFETY: a live array of three doubles.
    let n = unsafe { libc::getloadavg(out.as_mut_ptr(), 3) };
    (n == 3).then_some(out)
}

/// The 1, 5 and 15 minute load averages (Linux: `/proc/loadavg`).
#[cfg(not(target_vendor = "apple"))]
pub fn load_average() -> Option<[f64; 3]> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    crate::sysfacts::parse_loadavg(&text)
}

/// An integer sysctl by name (macOS).
#[cfg(target_vendor = "apple")]
pub fn sysctl_i32(name: &str) -> Option<i32> {
    let c = CString::new(name).ok()?;
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name, a live local and its length; no new value is set.
    let rc = unsafe { libc::sysctlbyname(c.as_ptr(), (&raw mut value).cast(), &mut len, std::ptr::null_mut(), 0) };
    (rc == 0 && len == std::mem::size_of::<libc::c_int>()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_open_file_limit_rises_to_the_wanted_one_within_the_hard_one_and_never_falls() {
        assert_eq!(raised_open_files(256, u64::MAX, 65_536), Some(65_536));
        assert_eq!(
            raised_open_files(256, 4_096, 65_536),
            Some(4_096),
            "never past the hard limit"
        );
        assert_eq!(raised_open_files(1_048_576, u64::MAX, 65_536), None, "never lowered");
        assert_eq!(raised_open_files(4_096, 4_096, 65_536), None);
    }

    // A worker started with launchd's 256 raises its limit, and what it starts inherits the raised one. Run in a child
    // process of this test binary, so lowering the limit first never starves the tests running beside it.
    #[test]
    fn a_process_started_with_256_open_files_raises_the_limit_its_children_inherit() {
        const CHILD: &str = "KORDLET_TEST_OPEN_FILES_CHILD";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: rlimit is plain data; zeroed is valid and getrlimit writes into it.
            let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
            // SAFETY: a pointer to a local.
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
            limit.rlim_cur = 256;
            // SAFETY: a pointer to a local; lowering the soft limit is always allowed.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            let want = 4_096.min(limit.rlim_max);
            let (soft, hard) = raise_open_files(want).unwrap();
            assert_eq!((soft, hard), (want, limit.rlim_max));
            let shell = std::process::Command::new("/bin/sh")
                .args(["-c", "ulimit -n"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&shell.stdout).trim(),
                want.to_string(),
                "a child inherits it"
            );
            assert_eq!(
                raise_open_files(want).unwrap(),
                (want, hard),
                "raising again changes nothing"
            );
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "posix::tests::a_process_started_with_256_open_files_raises_the_limit_its_children_inherit",
                "--exact",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Whether `waitid` reports `pid` stopped (`CLD_STOPPED`), leaving the report in place.
    fn stop_reported(pid: u32) -> bool {
        // SAFETY: siginfo_t is plain data; zeroed is valid and waitid writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: a pointer to a local; WNOWAIT leaves the report in place.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        rc == 0 && info.si_code == 5
    }

    // A paused child is still running: macOS's waitid reports its stop to WEXITED too, which took a paused Test's
    // leader for exited and stopped its tree (EXITED-STOP-01). Killed while stopped, it has exited.
    #[test]
    fn a_stopped_child_has_not_exited_until_it_dies() {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        assert!(!exited_nowait(pid).unwrap(), "running");
        assert!(kill(pid, libc::SIGSTOP).unwrap());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !stop_reported(pid) {
            assert!(std::time::Instant::now() < until, "the stop was never reported");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!exited_nowait(pid).unwrap(), "stopped is not exited");
        assert!(!exited_nowait(pid).unwrap(), "nor on the next look");
        assert!(kill(pid, libc::SIGKILL).unwrap());
        while !exited_nowait(pid).unwrap() {
            assert!(std::time::Instant::now() < until, "the kill was never reported");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn proc_stat_is_read_after_the_last_parenthesis() {
        let text = "4242 (odd) name (x)) S 17 4242 4242 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 98765 0 0";
        let row = parse_proc_stat(4242, text).unwrap();
        assert_eq!((row.ppid, row.pgid, row.start, row.zombie), (17, 4242, 98765, false));
        let zombie = "7 (z) Z 1 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0";
        assert!(parse_proc_stat(7, zombie).unwrap().zombie);
        assert!(parse_proc_stat(7, "garbage").is_none());
    }

    #[test]
    fn proc_stat_cpu_time_is_utime_plus_stime_in_microseconds() {
        // Fields 14 and 15 (utime 250, stime 50 ticks) after a name with a parenthesis.
        let text = "4242 (odd) name (x)) S 17 4242 4242 0 -1 4194560 1 0 0 0 250 50 0 0 20 0 1 0 98765 0 0";
        assert_eq!(parse_proc_cpu_us(text, 100), Some(3_000_000));
        assert_eq!(parse_proc_cpu_us(text, 1000), Some(300_000));
        assert!(parse_proc_cpu_us("garbage", 100).is_none());
    }

    #[test]
    fn this_process_cpu_time_is_readable_and_grows_while_it_works() {
        let before = cpu_time_us(pid()).expect("this process's CPU time is readable");
        let start = std::time::Instant::now();
        let mut x = 0u64;
        while start.elapsed() < std::time::Duration::from_millis(200) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        }
        std::hint::black_box(x);
        let after = cpu_time_us(pid()).expect("still readable");
        assert!(after > before, "{before} -> {after}");
        assert!(
            after - before < 60_000_000,
            "a reading is in microseconds: {before} -> {after}"
        );
    }

    #[test]
    fn this_process_is_listed_with_its_parent_and_a_birth_time() {
        let me = process(pid()).expect("this process is visible");
        assert_eq!(me.pid, pid());
        assert!(me.start > 0);
        assert!(!me.zombie);
        let all = processes().expect("the process table is readable");
        assert!(all.iter().any(|r| r.pid == pid() && r.start == me.start));
    }

    #[test]
    fn signals_to_pid_zero_and_group_one_are_refused() {
        assert!(kill(0, 0).is_err());
        assert!(killpg(0, 0).is_err());
        assert!(killpg(1, 0).is_err());
    }
}
