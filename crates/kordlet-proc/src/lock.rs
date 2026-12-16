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
//!
//! A machine display's screen lease ([`DisplayLease`]) is the same kind of lock on `<dir>/screen-<display>.lock`, so
//! one computer-use session at a time drives a display and a crashed holder's lease is free again at once.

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

// ---------------------------------------------------------------------------------------------- the screen lease

/// The longest display name a lease accepts.
pub const MAX_DISPLAY_LEN: usize = 32;
/// The largest holder record [`DisplayLease::read_record`] reads.
const MAX_RECORD: u64 = 64 * 1024;

/// A stable local scope for every worker on this machine, independent of its configuration and state directory.
/// macOS is the only supported presence source. Other systems have no scope and never grant computer use.
/// `/private/var/tmp` is machine-local and does not depend on a worker's `HOME`, `TMPDIR` or XDG overrides.
/// The scope is private to the first worker's OS user. Workers of another user fail closed on ownership/permissions,
/// rather than getting a second lease for the same display.
pub fn machine_display_state() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Some(PathBuf::from("/private/var/tmp/kordlet-machine-display"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// One machine display's screen lease: an exclusive flock on `<dir>/screen-<display>.lock` (opened, never truncated),
/// with the holder's record in `<dir>/screen-<display>.json`. Dropping it removes the record, then releases the lock;
/// the OS releases it when the holding process ends however it ends.
///
/// The lock file is never removed, so every taker locks the same inode. A crashed holder's record stays behind until
/// the next holder writes its own or someone clears it ([`DisplayLease::clear_record`]).
#[derive(Debug)]
pub struct DisplayLease {
    /// The locked file; dropping it releases the lock, after `Drop::drop` has removed the record.
    #[allow(dead_code)] // held for its lock, never read
    file: File,
    dir: PathBuf,
    display: String,
    preserve_record: bool,
}

impl DisplayLease {
    /// Takes the lease of `display` without blocking. `Ok(None)` when another holder has it (another process, or
    /// another lease in this one); `LockBusy::Unavailable` when the display name is not a short token
    /// (`[A-Za-z0-9_-]{1,32}`) or the lock cannot be taken for another reason. A missing `dir` is created private.
    pub fn try_acquire(dir: &Path, display: &str) -> Result<Option<DisplayLease>, LockBusy> {
        if !valid_display(display) {
            return Err(LockBusy::Unavailable(
                "a display name is 1 to 32 letters, digits, '_' or '-'".into(),
            ));
        }
        match std::fs::symlink_metadata(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                crate::fs::private_dir(dir).map_err(|e| LockBusy::Unavailable(e.to_string()))?;
            }
            _ => {}
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::symlink_metadata(dir).map_err(|e| LockBusy::Unavailable(e.to_string()))?;
            if !meta.is_dir() || meta.uid() != crate::peer::current_uid() || meta.permissions().mode() & 0o077 != 0 {
                return Err(LockBusy::Unavailable(
                    "the screen lease directory must be private and owned by this user".into(),
                ));
            }
        }
        let path = lease_path(dir, display, "lock");
        // A lock file removed and created again between the open and the lock leaves this lock on the old inode,
        // which excludes nobody; the file now at the path is tried once more, then the lease counts as held.
        for _ in 0..2 {
            let file = open(&path)?;
            if !try_lock_settled(&file).map_err(|e| LockBusy::Unavailable(e.to_string()))? {
                return Ok(None);
            }
            if still_at(&file, &path) {
                return Ok(Some(DisplayLease {
                    file,
                    dir: dir.to_path_buf(),
                    display: display.to_string(),
                    preserve_record: false,
                }));
            }
        }
        Ok(None)
    }

    /// The display this lease is for.
    pub fn display(&self) -> &str {
        &self.display
    }

    /// Keeps the holder record after the OS lock is released: a session tree whose end could not be confirmed
    /// must keep excluding another screen session until recovery has stopped it.
    pub fn preserve_record_on_drop(&mut self) {
        self.preserve_record = true;
    }

    /// Replaces the holder's record, atomically and readable by this user only.
    pub fn write_record(&self, record: &serde_json::Value) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
        crate::fs::atomic_write(&lease_path(&self.dir, &self.display, "json"), &bytes, true)
    }

    /// The record of the display's holder (or of a holder that crashed); `None` when there is none, or it is not a
    /// regular file, too large or not JSON, or the display name is invalid.
    pub fn read_record(dir: &Path, display: &str) -> Option<serde_json::Value> {
        if !valid_display(display) {
            return None;
        }
        let bytes = crate::fs::read_regular(&lease_path(dir, display, "json"), MAX_RECORD).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Removes the display's record, best effort (a crashed holder's, once its lease is taken).
    pub fn clear_record(dir: &Path, display: &str) {
        if valid_display(display) {
            let _ = std::fs::remove_file(lease_path(dir, display, "json"));
        }
    }
}

impl Drop for DisplayLease {
    fn drop(&mut self) {
        // The record goes first; the lock is released when `file` is dropped after this.
        if !self.preserve_record {
            let _ = std::fs::remove_file(lease_path(&self.dir, &self.display, "json"));
        }
    }
}

fn valid_display(display: &str) -> bool {
    (1..=MAX_DISPLAY_LEN).contains(&display.len())
        && display
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn lease_path(dir: &Path, display: &str, extension: &str) -> PathBuf {
    dir.join(format!("screen-{display}.{extension}"))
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

    /// Takes the lease, allowing a child another test forks a moment to drop its copy of a just-released lock.
    fn take(dir: &Path, display: &str) -> DisplayLease {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match DisplayLease::try_acquire(dir, display) {
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                other => return other.unwrap().expect("the lease is free"),
            }
        }
    }

    /// A temporary directory the screen lease accepts: private to this user whatever the umask (`tempdir` makes one
    /// with the umask's mode, which a lease rightly refuses when it lets others in).
    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    #[test]
    fn a_display_lease_excludes_a_second_taker_until_it_is_dropped() {
        let dir = private_tempdir();
        let held = DisplayLease::try_acquire(dir.path(), "main").unwrap().unwrap();
        assert_eq!(held.display(), "main");
        assert!(DisplayLease::try_acquire(dir.path(), "main").unwrap().is_none());
        held.write_record(&serde_json::json!({"job_id": "j1"})).unwrap();
        drop(held);
        assert_eq!(
            DisplayLease::read_record(dir.path(), "main"),
            None,
            "the record goes with the lease"
        );
        assert!(
            dir.path().join("screen-main.lock").exists(),
            "the lock file is never removed"
        );
        let again = take(dir.path(), "main");
        assert!(DisplayLease::try_acquire(dir.path(), "main").unwrap().is_none());
        drop(again);
    }

    #[test]
    fn different_displays_do_not_exclude_each_other() {
        let dir = private_tempdir();
        let main = DisplayLease::try_acquire(dir.path(), "main").unwrap().unwrap();
        let second = DisplayLease::try_acquire(dir.path(), "display-2").unwrap().unwrap();
        main.write_record(&serde_json::json!({"job_id": "a"})).unwrap();
        second.write_record(&serde_json::json!({"job_id": "b"})).unwrap();
        drop(main);
        assert_eq!(DisplayLease::read_record(dir.path(), "main"), None);
        assert_eq!(
            DisplayLease::read_record(dir.path(), "display-2"),
            Some(serde_json::json!({"job_id": "b"}))
        );
    }

    #[test]
    fn an_unconfirmed_holder_can_keep_its_record_for_recovery() {
        let dir = private_tempdir();
        let mut lease = DisplayLease::try_acquire(dir.path(), "main").unwrap().unwrap();
        let record = serde_json::json!({"job_id": "still-running"});
        lease.write_record(&record).unwrap();
        lease.preserve_record_on_drop();
        drop(lease);
        assert_eq!(DisplayLease::read_record(dir.path(), "main"), Some(record));
        // The OS lock is free, while the record remains available for the guard's identity-checked recovery.
        let next = DisplayLease::try_acquire(dir.path(), "main").unwrap().unwrap();
        drop(next);
        assert_eq!(DisplayLease::read_record(dir.path(), "main"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_screen_lease_refuses_a_public_or_symlink_directory() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = private_tempdir();
        let public = dir.path().join("public");
        std::fs::create_dir(&public).unwrap();
        std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(DisplayLease::try_acquire(&public, "main").is_err());
        let link = dir.path().join("link");
        symlink(dir.path(), &link).unwrap();
        assert!(DisplayLease::try_acquire(&link, "main").is_err());
    }

    #[test]
    fn the_live_display_scope_is_machine_local_and_independent_of_worker_configuration() {
        #[cfg(target_os = "macos")]
        assert_eq!(
            machine_display_state(),
            Some(PathBuf::from("/private/var/tmp/kordlet-machine-display"))
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(machine_display_state(), None);
    }

    #[test]
    fn a_display_name_that_is_not_a_short_token_is_refused() {
        let dir = private_tempdir();
        let long = "a".repeat(MAX_DISPLAY_LEN + 1);
        for bad in ["", "../main", "main.lock", "ma in", "dísplay", long.as_str()] {
            assert!(
                matches!(
                    DisplayLease::try_acquire(dir.path(), bad),
                    Err(LockBusy::Unavailable(_))
                ),
                "{bad:?}"
            );
            assert_eq!(DisplayLease::read_record(dir.path(), bad), None);
        }
        assert!(
            DisplayLease::try_acquire(dir.path(), &"A_z-9".repeat(6))
                .unwrap()
                .is_some()
        );
        let only: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            only,
            vec![std::ffi::OsString::from(format!("screen-{}.lock", "A_z-9".repeat(6)))]
        );
    }

    #[test]
    fn a_holders_record_round_trips_and_can_be_cleared() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("screens");
        let lease = DisplayLease::try_acquire(&dir, "main").unwrap().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert_eq!(DisplayLease::read_record(&dir, "main"), None);
        let record =
            serde_json::json!({"job_id": "j1", "run_id": "r1", "pid": 42, "since_us": 1_700_000_000_000_000_i64});
        lease.write_record(&record).unwrap();
        assert_eq!(DisplayLease::read_record(&dir, "main"), Some(record));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("screen-main.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        lease.write_record(&serde_json::json!({"job_id": "j2"})).unwrap();
        assert_eq!(
            DisplayLease::read_record(&dir, "main"),
            Some(serde_json::json!({"job_id": "j2"}))
        );
        DisplayLease::clear_record(&dir, "main");
        assert_eq!(DisplayLease::read_record(&dir, "main"), None);
        DisplayLease::clear_record(&dir, "main");
        std::fs::write(dir.join("screen-main.json"), b"not json").unwrap();
        assert_eq!(DisplayLease::read_record(&dir, "main"), None);
        drop(lease);
    }
}
