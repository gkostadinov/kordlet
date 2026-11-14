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

/// Whether a child has exited, without reaping it: its pid stays reserved (a zombie) so the group can still be
/// signalled safely. `Ok(true)` once it has exited.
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
    Ok(child != 0)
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
    fn proc_stat_is_read_after_the_last_parenthesis() {
        let text = "4242 (odd) name (x)) S 17 4242 4242 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 98765 0 0";
        let row = parse_proc_stat(4242, text).unwrap();
        assert_eq!((row.ppid, row.pgid, row.start, row.zombie), (17, 4242, 98765, false));
        let zombie = "7 (z) Z 1 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0";
        assert!(parse_proc_stat(7, zombie).unwrap().zombie);
        assert!(parse_proc_stat(7, "garbage").is_none());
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
