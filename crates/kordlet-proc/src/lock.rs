//! One lock per state directory.
//!
//! The lock is an OS file lock (`flock` on POSIX, `LockFileEx` on Windows) on `<dir>/state.lock`. The file is opened,
//! never replaced or truncated, so a waiter locks the same inode the holder had and anything the holder wrote in it
//! survives. The OS drops the lock when the holder's process ends, however it ends. Ported from v1's
//! `Worker._lock_runtime` (`swarmhub/worker.py:726-761`).
//!
//! An `flock` belongs to the open file, and a child this process forks holds a copy of every descriptor until it
//! execs (all of them are close-on-exec, so none survives the exec). A lock this process just released can therefore
//! still look held for that moment while another thread spawns a child; a lock that looks held is tried again for
//! [`FORK_SETTLE`] before it counts as held ([`try_lock_settled`]).
//!
//! v1 names its lock `.worker-runtime.lock`. When that file exists in the directory (a v1 worker's state directory,
//! as during the bridge release), it is locked too, the same way v1 locks it, so a v1 and a v2 daemon on one state
//! directory exclude each other. A fresh v2 directory gets only `state.lock`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The lock file's name inside a state directory.
pub const LOCK_FILE: &str = "state.lock";
/// v1's lock file name, also locked when present.
pub const V1_LOCK_FILE: &str = ".worker-runtime.lock";
/// The longest bounded wait `acquire_wait` accepts, as v1.
pub const MAX_WAIT: Duration = Duration::from_secs(5);
/// How long a lock that looks held is tried again before it counts as held: a child this process forked keeps a copy
/// of the lock's file until it execs.
pub const FORK_SETTLE: Duration = Duration::from_millis(250);

/// Takes an exclusive lock on `file` without blocking, trying again for [`FORK_SETTLE`] while it looks held, so a
/// copy a forked child holds until its exec is not read as another holder. `Ok(false)` when it is still held.
pub fn try_lock_settled(file: &File) -> std::io::Result<bool> {
    try_lock_settled_within(file, FORK_SETTLE)
}

/// [`try_lock_settled`], trying again for at most `settle` (never more than [`FORK_SETTLE`]), so a caller with a
/// deadline of its own does not overshoot it.
pub fn try_lock_settled_within(file: &File, settle: Duration) -> std::io::Result<bool> {
    let deadline = crate::clock::continuous_us().saturating_add(settle.min(FORK_SETTLE).as_micros() as u64);
    loop {
        if try_lock(file)? {
            return Ok(true);
        }
        if crate::clock::continuous_us() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Whether `file` is still the file at `path`: after a lock is taken on a file that may have been unlinked (a lock
/// file removed and created again), the lock is on the old inode and excludes nobody who opens the path now. On
/// Windows an open file cannot be deleted, so it always is.
pub fn still_at(file: &File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), std::fs::symlink_metadata(path)) {
            (Ok(open), Ok(now)) => open.dev() == now.dev() && open.ino() == now.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        true
    }
}

/// Why the state lock was not taken.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LockBusy {
    /// Another process owns this state directory; do not reuse its session.
    #[error("another process owns this private state; do not reuse its session")]
    Held,
    /// The lock could not be taken for a reason other than contention (permissions, a missing directory). It is
    /// never retried.
    #[error("the private state lock is unavailable: {0}")]
    Unavailable(String),
    /// The caller asked to stop while waiting.
    #[error("stopped while waiting for the state lock")]
    Stopped,
}

/// Holds the lock of a state directory until dropped.
#[derive(Debug)]
pub struct StateLock {
    file: File,
    path: PathBuf,
    /// v1's lock, held as well when the directory has one.
    v1: Option<File>,
}

impl StateLock {
    /// Takes the lock or fails fast.
    pub fn acquire(dir: &Path) -> Result<Self, LockBusy> {
        let path = dir.join(LOCK_FILE);
        let file = open(&path)?;
        match try_both(dir, &file, FORK_SETTLE) {
            Ok(Some(v1)) => Ok(StateLock { file, path, v1 }),
            Ok(None) => Err(LockBusy::Held),
            Err(e) => Err(LockBusy::Unavailable(e.to_string())),
        }
    }

    /// Takes the lock, waiting at most `wait` (capped at five seconds) while another process holds it, and giving up
    /// early when `stop` returns true. Errors other than contention are not retried.
    pub fn acquire_wait(dir: &Path, wait: Duration, stop: &dyn Fn() -> bool) -> Result<Self, LockBusy> {
        let deadline = crate::clock::continuous_us().saturating_add(wait.min(MAX_WAIT).as_micros() as u64);
        let path = dir.join(LOCK_FILE);
        if stop() {
            return Err(LockBusy::Stopped);
        }
        let file = open(&path)?;
        loop {
            // A lock that looks held is always settled for the full window, even past a shorter wait: a zero wait
            // must not read a forked child's copy of a just-released lock as another holder. A wait overshoots by at
            // most FORK_SETTLE.
            match try_both(dir, &file, FORK_SETTLE) {
                Ok(Some(v1)) => {
                    if stop() {
                        return Err(LockBusy::Stopped);
                    }
                    return Ok(StateLock { file, path, v1 });
                }
                Ok(None) => {}
                Err(e) => return Err(LockBusy::Unavailable(e.to_string())),
            }
            if stop() {
                return Err(LockBusy::Stopped);
            }
            let now = crate::clock::continuous_us();
            if now >= deadline {
                return Err(LockBusy::Held);
            }
            std::thread::sleep(Duration::from_micros((deadline - now).min(100_000)));
        }
    }

    /// The lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The open lock file (the holder may keep a marker in it).
    pub fn file(&self) -> &File {
        &self.file
    }
}

/// Locks `file` and, when the directory has v1's lock file, that one too. `Ok(None)` when either is held elsewhere
/// (a v1 lock taken here is released when its file is dropped).
fn try_both(dir: &Path, file: &File, settle: Duration) -> std::io::Result<Option<Option<File>>> {
    // One settle window for both locks, so a held directory costs at most `settle` however many locks it has.
    let until = crate::clock::continuous_us().saturating_add(settle.min(FORK_SETTLE).as_micros() as u64);
    let left = || Duration::from_micros(until.saturating_sub(crate::clock::continuous_us()));
    let v1_path = dir.join(V1_LOCK_FILE);
    let v1 = if v1_path.exists() {
        let v1 = open(&v1_path).map_err(|e| std::io::Error::other(e.to_string()))?;
        if !try_lock_settled_within(&v1, left())? {
            return Ok(None);
        }
        Some(v1)
    } else {
        None
    };
    if !try_lock_settled_within(file, left())? {
        return Ok(None);
    }
    Ok(Some(v1))
}

fn open(path: &Path) -> Result<File, LockBusy> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|e| LockBusy::Unavailable(e.to_string()))
}

fn try_lock(file: &File) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        crate::posix::try_flock(file.as_raw_fd())
    }
    #[cfg(windows)]
    {
        crate::windows::try_lock_file(file)
    }
}

impl StateLock {
    /// Whether v1's lock file is held as well.
    pub fn holds_v1_lock(&self) -> bool {
        self.v1.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn a_second_acquire_fails_fast_and_the_marker_survives() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOCK_FILE), b"original-owner-marker").unwrap();
        let owner = StateLock::acquire(dir.path()).unwrap();
        let started = crate::clock::continuous_us();
        assert_eq!(StateLock::acquire(dir.path()).unwrap_err(), LockBusy::Held);
        assert!(
            crate::clock::continuous_us() - started < 1_000_000,
            "the default must not wait"
        );
        let mut text = String::new();
        let mut file = owner.file();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "original-owner-marker");
        drop(owner);
        assert!(StateLock::acquire(dir.path()).is_ok());
    }

    // A lock taken on a lock file that was unlinked and created again holds the old inode, which excludes nobody.
    #[cfg(unix)]
    #[test]
    fn a_lock_on_an_unlinked_file_is_seen_as_not_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let file = open(&path).unwrap();
        assert!(still_at(&file, &path));
        std::fs::remove_file(&path).unwrap();
        assert!(!still_at(&file, &path), "gone");
        let _again = open(&path).unwrap();
        assert!(!still_at(&file, &path), "another inode at the path");
    }

    // A short or zero wait still settles a lock that looks held, and overshoots by at most the settle window.
    #[test]
    fn a_short_wait_overshoots_by_at_most_the_settle() {
        let dir = tempfile::tempdir().unwrap();
        let _owner = StateLock::acquire(dir.path()).unwrap();
        for wait in [Duration::ZERO, Duration::from_millis(20)] {
            let started = crate::clock::continuous_us();
            let err = StateLock::acquire_wait(dir.path(), wait, &|| false).unwrap_err();
            assert_eq!(err, LockBusy::Held);
            let elapsed = crate::clock::continuous_us() - started;
            assert!(
                elapsed >= FORK_SETTLE.as_micros() as u64,
                "settled only {elapsed} us for {wait:?}"
            );
            assert!(elapsed < 1_000_000, "waited {elapsed} us for {wait:?}");
        }
    }

    #[test]
    fn a_held_lock_past_the_deadline_fails_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let _owner = StateLock::acquire(dir.path()).unwrap();
        let started = crate::clock::continuous_us();
        let err = StateLock::acquire_wait(dir.path(), Duration::from_millis(180), &|| false).unwrap_err();
        let elapsed = crate::clock::continuous_us() - started;
        assert_eq!(err, LockBusy::Held);
        // Bounded below by the wait and above loosely, so a loaded runner does not flake.
        assert!((150_000..3_000_000).contains(&elapsed), "waited {elapsed} us");
    }

    #[test]
    fn a_waiter_takes_the_same_file_once_the_holder_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOCK_FILE), b"original-owner-marker").unwrap();
        let owner = StateLock::acquire(dir.path()).unwrap();
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(owner.path()).unwrap().ino()
        };
        // The waiter is told when the holder lets go, instead of guessing with timings.
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = released.clone();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(owner);
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let waiter = StateLock::acquire_wait(dir.path(), MAX_WAIT, &|| false).unwrap();
        release.join().unwrap();
        assert!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            "taken while still held"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(waiter.path()).unwrap().ino(), inode);
        }
        // Read through the waiter's own handle: on Windows the byte-range lock blocks reads through other handles.
        let mut text = Vec::new();
        let mut file = waiter.file();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_to_end(&mut text).unwrap();
        assert_eq!(text, b"original-owner-marker");
    }

    #[test]
    fn a_stop_ends_the_wait_and_a_missing_directory_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let _owner = StateLock::acquire(dir.path()).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let stopper = || {
            let fired = stop.load(std::sync::atomic::Ordering::SeqCst);
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            fired
        };
        assert_eq!(
            StateLock::acquire_wait(dir.path(), Duration::from_secs(5), &stopper).unwrap_err(),
            LockBusy::Stopped
        );
        assert_eq!(
            StateLock::acquire_wait(dir.path(), Duration::ZERO, &|| true).unwrap_err(),
            LockBusy::Stopped
        );
        // A stop before the start never opens (so never creates) the lock file.
        let fresh = tempfile::tempdir().unwrap();
        assert_eq!(
            StateLock::acquire_wait(fresh.path(), Duration::ZERO, &|| true).unwrap_err(),
            LockBusy::Stopped
        );
        assert!(!fresh.path().join(LOCK_FILE).exists());
        let started = crate::clock::continuous_us();
        let err = StateLock::acquire_wait(&dir.path().join("missing"), Duration::from_secs(5), &|| false).unwrap_err();
        assert!(matches!(err, LockBusy::Unavailable(_)));
        assert!(
            crate::clock::continuous_us() - started < 2_000_000,
            "an unavailable lock was retried"
        );
    }

    #[test]
    fn a_v1_state_directory_is_locked_under_v1s_name_as_well() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = StateLock::acquire(dir.path()).unwrap();
        assert!(!fresh.holds_v1_lock());
        assert!(!dir.path().join(V1_LOCK_FILE).exists(), "v1's file is never created");
        drop(fresh);
        // A v1 daemon holds its lock: a v2 daemon on the same directory is refused.
        std::fs::write(dir.path().join(V1_LOCK_FILE), b"0").unwrap();
        let v1 = open(&dir.path().join(V1_LOCK_FILE)).unwrap();
        assert!(try_lock(&v1).unwrap());
        assert_eq!(StateLock::acquire(dir.path()).unwrap_err(), LockBusy::Held);
        drop(v1);
        // Under the parallel test run, a process another test forks can hold a copy of the closed descriptor (and so
        // the lock) for a moment; the lock is free once that copy closes at its exec.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let owner = loop {
            match StateLock::acquire(dir.path()) {
                Err(LockBusy::Held) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => break other.unwrap(),
            }
        };
        assert!(owner.holds_v1_lock());
        // And while v2 holds it, v1's lock is taken.
        let v1 = open(&dir.path().join(V1_LOCK_FILE)).unwrap();
        assert!(!try_lock(&v1).unwrap());
    }
}
