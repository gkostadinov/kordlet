//! Opening databases. `open` is the only place in the workspace that creates a SQLite connection.
//!
//! Every connection gets the journal's discipline (ported from v1's store): WAL, `synchronous=FULL` (`NORMAL` for
//! `transcript.db`), `busy_timeout=5000` and `foreign_keys=ON`. A database lives on local private storage only: the
//! directory that holds it is checked with `kordlet_proc::fs_kind`, and SMB, NFS and FUSE mounts are refused. New
//! files are created with mode 0600 in a 0700 directory; SQLite gives the `-wal` and `-shm` files the mode of the
//! database file.
//!
//! [`Journal`] is the event journal itself: it owns the single writer thread, the pool of read-only connections and
//! the content-addressed store of one data directory.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use kordlet_proc::FsKind;
use kordlet_types::{Clock, TsUs};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::backup::BackupManifest;
use crate::cas::Cas;
use crate::chain::{ChainReport, Checkpoint};
use crate::index::Registry;
use crate::readpool::ReadPool;
use crate::reserve::Reserve;
use crate::tx::TxError;
use crate::writer::{GroupCommit, WriterHandle};

/// The file name of the event journal inside the data directory.
pub const JOURNAL_FILE: &str = "journal.db";

/// Why a journal operation failed. Messages never carry payload text or secrets.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// SQLite reported an error.
    #[error("sqlite: {0}")]
    Sqlite(String),
    /// A file operation failed.
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    /// The data directory is on a filesystem the journal refuses.
    #[error("the data directory is on a {0:?} filesystem; the journal needs local private storage")]
    NotLocal(FsKind),
    /// The file needs a newer reader than this binary (`meta.min_reader` is above our schema version).
    #[error("this database needs a reader of schema version {min_reader} or newer; this binary reads version {ours}")]
    TooNew { min_reader: i64, ours: i64 },
    /// The hash chain does not verify.
    #[error("the hash chain is broken at sequence {seq}: {reason}")]
    ChainBroken { seq: i64, reason: String },
    /// SQLite reported a full disk; the reserve file was released and the caller should enter read-only mode.
    #[error("the disk is full; the reserve was released and the journal should be read-only")]
    DiskFull,
    /// Free space is below the writer's floor; nothing was written and the reserve is still in place.
    #[error("free space is {free} bytes, below the floor of {floor} bytes")]
    LowDisk { free: u64, floor: u64 },
    /// The writer thread has stopped.
    #[error("the writer has stopped")]
    WriterGone,
    /// A write panicked; it was rolled back and the writer kept running.
    #[error("internal error")]
    Internal,
    /// A stored value has the wrong shape.
    #[error("corrupt: {0}")]
    Corrupt(String),
    /// A request was refused.
    #[error("{0}")]
    Invalid(String),
}

impl From<rusqlite::Error> for JournalError {
    fn from(e: rusqlite::Error) -> Self {
        if is_disk_full(&e) {
            JournalError::DiskFull
        } else {
            JournalError::Sqlite(e.to_string())
        }
    }
}

impl From<TxError> for JournalError {
    fn from(e: TxError) -> Self {
        match e {
            TxError::DiskFull => JournalError::DiskFull,
            TxError::LowDisk { free, floor } => JournalError::LowDisk { free, floor },
            TxError::WriterGone => JournalError::WriterGone,
            TxError::Sqlite(m) => JournalError::Sqlite(m),
            TxError::Corrupt(m) => JournalError::Corrupt(m),
            other => JournalError::Invalid(other.to_string()),
        }
    }
}

/// Whether a SQLite error means the disk (or the page budget) is full.
pub(crate) fn is_disk_full(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::DiskFull)
}

/// The filesystem check: answers the kind of filesystem that holds a path. The default is
/// `kordlet_proc::fs_kind` (`statfs`); tests inject a mock.
pub type FsCheck = fn(&Path) -> std::io::Result<FsKind>;

/// Free bytes on the filesystem that holds a path, for the writer's pre-commit check.
pub type FreeBytes = fn(&Path) -> std::io::Result<u64>;

/// Called when a database of the data directory reports a full disk.
pub type DiskFullHook = Arc<dyn Fn() + Send + Sync>;

/// Whether a connection may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    ReadWrite,
    ReadOnly,
}

/// The durability of commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synchronous {
    /// `synchronous=FULL`: every commit is durable. The journal's setting.
    Full,
    /// `synchronous=NORMAL`: a power loss may lose the last commits. `transcript.db`'s setting.
    Normal,
}

/// Pragmas of a connection; the defaults are the journal's discipline.
#[derive(Clone)]
pub struct Pragmas {
    pub synchronous: Synchronous,
    pub busy_timeout_ms: u32,
    /// A cap on the database size in pages; `None` leaves SQLite's default. Tests use it to simulate a full disk.
    pub max_page_count: Option<u64>,
    /// The filesystem check made before a connection is opened.
    pub fs_check: FsCheck,
}

impl Default for Pragmas {
    fn default() -> Self {
        Pragmas {
            synchronous: Synchronous::Full,
            busy_timeout_ms: 5000,
            max_page_count: None,
            fs_check: kordlet_proc::fs_kind,
        }
    }
}

impl Pragmas {
    /// The pragmas of `transcript.db`: like the journal's, with `synchronous=NORMAL`.
    pub fn transcript() -> Self {
        Pragmas {
            synchronous: Synchronous::Normal,
            ..Pragmas::default()
        }
    }
}

impl fmt::Debug for Pragmas {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pragmas")
            .field("synchronous", &self.synchronous)
            .field("busy_timeout_ms", &self.busy_timeout_ms)
            .field("max_page_count", &self.max_page_count)
            .finish_non_exhaustive()
    }
}

/// Refuses a directory on a network or FUSE filesystem. A path that does not exist yet is checked through its
/// nearest existing ancestor.
pub fn check_local(path: &Path, fs_check: FsCheck) -> Result<(), JournalError> {
    let mut probe: Option<&Path> = Some(path);
    while let Some(p) = probe {
        if p.as_os_str().is_empty() {
            break;
        }
        if p.exists() {
            return match fs_check(p)? {
                FsKind::Local => Ok(()),
                other => Err(JournalError::NotLocal(other)),
            };
        }
        probe = p.parent();
    }
    match fs_check(Path::new("."))? {
        FsKind::Local => Ok(()),
        other => Err(JournalError::NotLocal(other)),
    }
}

/// Creates a directory (and its parents) and makes it private to the current user (0700 on Unix).
pub fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Creates an empty file private to the current user (0600 on Unix) if it does not exist, and tightens the mode of
/// an existing one.
pub(crate) fn private_file(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Syncs a directory so a rename or a new file in it is durable (a no-op where directories cannot be opened).
pub(crate) fn sync_dir(path: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(path) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Opens one SQLite connection with the journal's pragmas.
///
/// The directory that holds `path` must be on a local filesystem. In `ReadWrite` mode the file is created with mode
/// 0600 when missing and the journal mode is set to WAL; in `ReadOnly` mode the file must exist.
pub fn open(path: &Path, mode: Mode, pragmas: Pragmas) -> Result<Connection, JournalError> {
    let parent = path.parent().unwrap_or(Path::new("."));
    check_local(parent, pragmas.fs_check)?;
    let flags = match mode {
        Mode::ReadWrite => {
            private_file(path)?;
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX
        }
        Mode::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    };
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_millis(u64::from(pragmas.busy_timeout_ms)))?;
    if mode == Mode::ReadWrite {
        let journal_mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(JournalError::Invalid(format!(
                "the database refused WAL mode ({journal_mode})"
            )));
        }
    }
    let sync = match pragmas.synchronous {
        Synchronous::Full => "FULL",
        Synchronous::Normal => "NORMAL",
    };
    conn.execute_batch(&format!("PRAGMA synchronous={sync}; PRAGMA foreign_keys=ON;"))?;
    // On macOS `fsync` does not flush the drive's cache; `F_FULLFSYNC` does. Without it `synchronous=FULL` is not
    // durable across a power loss there.
    #[cfg(target_os = "macos")]
    if mode == Mode::ReadWrite && pragmas.synchronous == Synchronous::Full {
        conn.execute_batch("PRAGMA fullfsync=ON; PRAGMA checkpoint_fullfsync=ON;")?;
    }
    if let Some(pages) = pragmas.max_page_count {
        let _: i64 = conn.query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get(0))?;
    }
    Ok(conn)
}

/// Reads a `meta` value as text.
pub(crate) fn meta_get(conn: &Connection, key: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
        .optional()
}

/// Reads a `meta` value written as decimal text.
pub(crate) fn meta_get_i64(conn: &Connection, key: &str) -> rusqlite::Result<Option<i64>> {
    Ok(meta_get(conn, key)?.and_then(|v| String::from_utf8(v).ok()?.trim().parse().ok()))
}

/// Writes a `meta` value.
pub(crate) fn meta_put(conn: &Connection, key: &str, value: &[u8]) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Removes a `meta` value.
pub(crate) fn meta_delete(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
    Ok(())
}

/// Options of `Journal::open`.
#[derive(Clone)]
pub struct OpenOpts {
    /// The controller clock: commit stamps (`meta.last_alive_us`), backups and migrations read it.
    pub clock: Arc<dyn Clock>,
    /// The HMAC key that signs the chain head. The database never holds it; `None` leaves the head unsigned.
    pub head_key: Option<Vec<u8>>,
    /// The index tables, as entity files declare them.
    pub indexes: Vec<kordlet_types::IndexSpec>,
    /// Pragmas of `journal.db` (and the filesystem check).
    pub pragmas: Pragmas,
    /// Size of the reserve file released on a full disk (64 MiB by default).
    pub reserve_bytes: u64,
    /// Writes the reserve file's bytes; tests inject a failing one to simulate a disk that is still full at open.
    pub reserve_fill: crate::reserve::ReserveFill,
    /// The free-space floor (`ARCHITECTURE.md` 4.9, 1 GiB by default). Below it the writer refuses jobs with
    /// `TxError::LowDisk { free, floor }`, except jobs submitted with `WriterHandle::submit_below_floor`; the reserve
    /// stays in place, since only a real `SQLITE_FULL` releases it. Checked only when `free_bytes` is set.
    pub min_free_bytes: u64,
    /// Answers free bytes for the pre-commit check; `None` skips the check. The crate ships no probe of its own: the
    /// controller passes one (the `kordlet-proc` free-space fact) at open.
    pub free_bytes: Option<FreeBytes>,
    /// Group commit limits and the idle stamp interval.
    pub group: GroupCommit,
    /// Read-only connections kept open by the pool.
    pub readers: usize,
}

impl OpenOpts {
    /// The defaults with the given clock.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        OpenOpts {
            clock,
            head_key: None,
            indexes: Vec::new(),
            pragmas: Pragmas::default(),
            reserve_bytes: crate::reserve::RESERVE_BYTES,
            reserve_fill: crate::reserve::write_zeros,
            min_free_bytes: crate::reserve::MIN_FREE_BYTES,
            free_bytes: None,
            group: GroupCommit::default(),
            readers: 4,
        }
    }
}

impl fmt::Debug for OpenOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenOpts")
            .field("head_key", &self.head_key.as_ref().map(|_| "<set>"))
            .field("indexes", &self.indexes)
            .field("pragmas", &self.pragmas)
            .field("reserve_bytes", &self.reserve_bytes)
            .field("group", &self.group)
            .finish_non_exhaustive()
    }
}

/// State shared by the journal, its writer thread and every `Tx`.
pub(crate) struct Shared {
    pub dir: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub head_key: Option<Vec<u8>>,
    pub registry: Arc<Registry>,
    pub reserve: Mutex<Reserve>,
    pub disk_full: AtomicBool,
    pub min_free_bytes: u64,
    pub free_bytes: Option<FreeBytes>,
    pub pragmas: Pragmas,
}

impl Shared {
    pub(crate) fn now(&self) -> TsUs {
        self.clock.now()
    }

    /// Releases the reserve file and remembers that the disk ran full.
    pub(crate) fn on_disk_full(&self) {
        self.disk_full.store(true, Ordering::SeqCst);
        if let Ok(mut r) = self.reserve.lock()
            && let Err(e) = r.release()
        {
            tracing::warn!(error = %e, "could not release the reserve file");
        }
        tracing::error!("the journal disk is full; the reserve was released");
    }
}

struct Inner {
    shared: Arc<Shared>,
    writer: WriterHandle,
    readers: ReadPool,
    cas: Cas,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let Ok(mut t) = self.thread.lock() else {
            self.writer.stop(true);
            return;
        };
        let Some(handle) = t.take() else {
            self.writer.stop(true);
            return;
        };
        if handle.thread().id() == std::thread::current().id() {
            // The last clone was dropped by a job on the writer thread itself: joining would wait for ourselves.
            // Ask it to stop without blocking and let it finish on its own.
            self.writer.stop(false);
            return;
        }
        self.writer.stop(true);
        let _ = handle.join();
    }
}

/// The event journal: one writer, many readers, a content-addressed store.
#[derive(Clone)]
pub struct Journal {
    inner: Arc<Inner>,
}

impl fmt::Debug for Journal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Journal").finish_non_exhaustive()
    }
}

impl Journal {
    /// Opens the journal in a directory. Refuses network filesystems.
    ///
    /// Creates the directory (0700) and `journal.db` (0600) when missing, migrates the schema forward (with an
    /// online backup first), refuses a file whose `min_reader` is above this binary's schema version, creates the
    /// declared index tables, creates the reserve file and starts the writer thread.
    pub fn open(dir: &Path, opts: OpenOpts) -> Result<Self, JournalError> {
        check_local(dir, opts.pragmas.fs_check)?;
        private_dir(dir)?;
        let path = dir.join(JOURNAL_FILE);
        let mut conn = open(&path, Mode::ReadWrite, opts.pragmas.clone())?;
        crate::migrate::migrate(&mut conn, dir, opts.clock.now(), opts.pragmas.clone())?;
        let registry = Arc::new(Registry::new(opts.indexes.clone())?);
        crate::index::ensure(&conn, &registry)?;
        // A failed reserve does not stop the journal: after a full disk the space may still be short at restart, and
        // the controller must come up in its read-only degraded mode rather than crash-loop (`ARCHITECTURE.md` 4.9).
        // `disk_full()` then answers true until `restore_reserve()` succeeds.
        let (reserve, short) = match Reserve::create_with(dir, opts.reserve_bytes, opts.reserve_fill) {
            Ok(r) => (r, false),
            Err(e) => {
                tracing::error!(error = %e, "could not create the reserve file; opening without it");
                (Reserve::absent(dir, opts.reserve_bytes, opts.reserve_fill), true)
            }
        };
        let shared = Arc::new(Shared {
            dir: dir.to_path_buf(),
            clock: opts.clock.clone(),
            head_key: opts.head_key.clone(),
            registry: registry.clone(),
            reserve: Mutex::new(reserve),
            disk_full: AtomicBool::new(short),
            min_free_bytes: opts.min_free_bytes,
            free_bytes: opts.free_bytes,
            pragmas: opts.pragmas.clone(),
        });
        let (writer, thread) = crate::writer::spawn(conn, shared.clone(), opts.group.clone())?;
        let readers = ReadPool::new(path, opts.pragmas.clone(), registry, opts.readers.max(1));
        let cas = Cas::open(&dir.join("cas"))?;
        Ok(Journal {
            inner: Arc::new(Inner {
                shared,
                writer,
                readers,
                cas,
                thread: Mutex::new(Some(thread)),
            }),
        })
    }

    /// The handle of the single writer.
    pub fn writer(&self) -> WriterHandle {
        self.inner.writer.clone()
    }

    /// The pool of read-only connections.
    pub fn readers(&self) -> ReadPool {
        self.inner.readers.clone()
    }

    /// The content-addressed store.
    pub fn cas(&self) -> Cas {
        self.inner.cas.clone()
    }

    /// The data directory.
    pub fn dir(&self) -> &Path {
        &self.inner.shared.dir
    }

    /// Verifies the hash chain, optionally against an expected checkpoint.
    pub fn verify_chain(&self, expected: Option<Checkpoint>) -> Result<ChainReport, JournalError> {
        let key = self.inner.shared.head_key.clone();
        self.inner
            .readers
            .with(|conn| crate::chain::verify(conn, expected.as_ref(), key.as_deref()))
    }

    /// Writes an online backup with a manifest.
    pub fn backup(&self, dest: &Path) -> Result<BackupManifest, JournalError> {
        crate::backup::backup(self, dest)
    }

    /// True after SQLite reported a full disk (here or through [`Journal::report_disk_full`]), or when the reserve
    /// could not be created at open: the reserve is not in place and the caller should be read-only.
    pub fn disk_full(&self) -> bool {
        self.inner.shared.disk_full.load(Ordering::SeqCst)
    }

    /// Records a full disk that another database of this directory saw (`transcript.db`): releases the reserve and
    /// sets [`Journal::disk_full`].
    pub fn report_disk_full(&self) {
        self.inner.shared.on_disk_full();
    }

    /// A hook that does [`Journal::report_disk_full`], for the transcript store. It holds the journal's shared
    /// state, not the journal, so it does not keep the writer running.
    pub fn disk_full_hook(&self) -> DiskFullHook {
        let shared = self.inner.shared.clone();
        Arc::new(move || shared.on_disk_full())
    }

    /// Recreates the reserve file after space was freed and clears the full-disk state.
    pub fn restore_reserve(&self) -> Result<(), JournalError> {
        let mut r = self
            .inner
            .shared
            .reserve
            .lock()
            .map_err(|_| JournalError::Invalid("the reserve lock is poisoned".into()))?;
        r.restore()?;
        self.inner.shared.disk_full.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Whether the reserve file is in place.
    pub fn reserve_present(&self) -> bool {
        self.inner
            .shared
            .reserve
            .lock()
            .map(|r| r.is_present())
            .unwrap_or(false)
    }

    /// The controller clock the journal was opened with.
    pub fn clock(&self) -> Arc<dyn Clock> {
        self.inner.shared.clock.clone()
    }

    /// Drops this handle. `Journal` is `Clone`: the writer stops (after the jobs already queued) and is waited for
    /// only when the last clone is dropped, so `close` on one clone while others live leaves the writer running.
    /// After the stop, a job submitted through a `WriterHandle` that outlived the journal answers `WriterGone`.
    pub fn close(self) {
        drop(self);
    }

    /// The pragmas (and filesystem check) the journal was opened with.
    pub(crate) fn pragmas(&self) -> Pragmas {
        self.inner.shared.pragmas.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(_: &Path) -> std::io::Result<FsKind> {
        Ok(FsKind::Local)
    }
    fn nfs(_: &Path) -> std::io::Result<FsKind> {
        Ok(FsKind::Network)
    }

    fn pragmas(check: FsCheck) -> Pragmas {
        Pragmas {
            fs_check: check,
            ..Pragmas::default()
        }
    }

    #[test]
    fn open_sets_the_discipline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let conn = open(&path, Mode::ReadWrite, pragmas(local)).unwrap();
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        let sync: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 2, "FULL");
        let fk: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(fk, 1);
        let timeout: i64 = conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
        assert_eq!(timeout, 5000);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
    }

    #[test]
    fn transcript_pragmas_are_normal() {
        let dir = tempfile::tempdir().unwrap();
        let p = Pragmas {
            fs_check: local,
            ..Pragmas::transcript()
        };
        let conn = open(&dir.path().join("t.db"), Mode::ReadWrite, p).unwrap();
        let sync: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 1, "NORMAL");
    }

    #[test]
    fn network_filesystem_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let err = open(&dir.path().join("x.db"), Mode::ReadWrite, pragmas(nfs)).unwrap_err();
        assert!(matches!(err, JournalError::NotLocal(FsKind::Network)), "{err}");
        assert!(!dir.path().join("x.db").exists());
    }

    #[test]
    fn read_only_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let rw = open(&path, Mode::ReadWrite, pragmas(local)).unwrap();
        rw.execute_batch("CREATE TABLE t (a INTEGER)").unwrap();
        let ro = open(&path, Mode::ReadOnly, pragmas(local)).unwrap();
        assert!(ro.execute_batch("INSERT INTO t VALUES (1)").is_err());
    }

    #[test]
    fn private_dir_is_0700() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a/b");
        private_dir(&p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o700);
        }
    }
}
