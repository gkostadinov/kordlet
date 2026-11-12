//! One lock per state directory.
//!
//! The lock is an OS file lock (`flock` on POSIX, `LockFileEx` on Windows) on `<dir>/state.lock`. The file is opened,
//! never replaced or truncated, so a waiter locks the same inode the holder had and anything the holder wrote in it
//! survives. The OS drops the lock when the holder's process ends, however it ends. Ported from v1's
//! `Worker._lock_runtime` (`swarmhub/worker.py:726-761`).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The lock file's name inside a state directory.
pub const LOCK_FILE: &str = "state.lock";
/// The longest bounded wait `acquire_wait` accepts, as v1.
pub const MAX_WAIT: Duration = Duration::from_secs(5);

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
}

impl StateLock {
    /// Takes the lock or fails fast.
    pub fn acquire(dir: &Path) -> Result<Self, LockBusy> {
        let path = dir.join(LOCK_FILE);
        let file = open(&path)?;
        match try_lock(&file) {
            Ok(true) => Ok(StateLock { file, path }),
            Ok(false) => Err(LockBusy::Held),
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
            match try_lock(&file) {
                Ok(true) => {
                    if stop() {
                        return Err(LockBusy::Stopped);
                    }
                    return Ok(StateLock { file, path });
                }
                Ok(false) => {}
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
            crate::clock::continuous_us() - started < 100_000,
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

    #[test]
    fn a_held_lock_past_the_deadline_fails_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let _owner = StateLock::acquire(dir.path()).unwrap();
        let started = crate::clock::continuous_us();
        let err = StateLock::acquire_wait(dir.path(), Duration::from_millis(180), &|| false).unwrap_err();
        let elapsed = crate::clock::continuous_us() - started;
        assert_eq!(err, LockBusy::Held);
        assert!((150_000..600_000).contains(&elapsed), "waited {elapsed} us");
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
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(owner);
        });
        let started = crate::clock::continuous_us();
        let waiter = StateLock::acquire_wait(dir.path(), Duration::from_millis(800), &|| false).unwrap();
        let elapsed = crate::clock::continuous_us() - started;
        release.join().unwrap();
        assert!((100_000..700_000).contains(&elapsed), "waited {elapsed} us");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(waiter.path()).unwrap().ino(), inode);
        }
        assert_eq!(std::fs::read(waiter.path()).unwrap(), b"original-owner-marker");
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
        let started = crate::clock::continuous_us();
        let err = StateLock::acquire_wait(&dir.path().join("missing"), Duration::from_secs(5), &|| false).unwrap_err();
        assert!(matches!(err, LockBusy::Unavailable(_)));
        assert!(crate::clock::continuous_us() - started < 100_000);
    }
}
