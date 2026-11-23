//! `transcript.db`: live transcript entries with v1's keys, on their own writer thread with `synchronous=NORMAL`.
//!
//! Rows are keyed by `(job_id, entry_id)` as in v1 (`swarmhub/store.py:105-117`). Writing an entry again replaces
//! it and moves it to the newest position, as v1's upsert does. Each row has `seq`, the v2 cursor, and `v1_seq`, the
//! cursor v1 clients hold: imported rows keep their v1 sequence and new rows continue after the highest one, so a
//! `transcript_after` cursor held by a v1 client stays valid. Writes from many callers share a transaction (group
//! commit); reads use their own read-only connections. A write that panics is rolled back alone and answers
//! `Internal`; the writer keeps running. A full disk answers `DiskFull` and calls the hook given at open, which the
//! controller wires to `Journal::disk_full_hook` so the shared reserve is released and the journal is told.
//!
//! # Compaction
//!
//! Transcripts are kept in full unless the owner sets `retention.transcripts = "compact_after_days:<n>"`; the
//! controller then decides which runs' entries may be compacted (`kordlet_controller::retention_svc`). Compacting
//! ([`TranscriptStore::compact_run`]) writes a chunk of a run's entries as one gzip JSONL blob into the
//! content-addressed store first and then, in one transaction, replaces each row's `data` by a stub that names the
//! blob (`{"compacted": <sha256>, "id": <entry id>}`) and sets the row's `blob` column. A row keeps its keys and both
//! cursors, so every cursor a client holds stays valid and every query filters, orders and pages as before; every read
//! here, and [`Compacted`] for a reader with its own pool, puts the entry back from its blob. A row whose `data` is not
//! the stub of its `blob` (a release without compaction rewrote it) reads as stored, and writing an entry again stores
//! it in full. [`TranscriptStore::restore_run`] puts a run's entries back in full. Each compaction and restoration is
//! logged in `transcript_compactions` in the same transaction, where the controller finds what it has not journaled.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Read, Write as _};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::cas::{Cas, Sha256};
use crate::db::{DiskFullHook, JournalError, Mode, Pragmas, check_local, private_dir};
use crate::index::Registry;
use crate::readpool::ReadPool;

/// The file name of the transcript database inside the data directory.
pub const TRANSCRIPT_FILE: &str = "transcript.db";

/// The transcript schema version: 2 added the `blob` column and the compaction log.
pub const TRANSCRIPT_VERSION: i64 = 2;

/// The most rows one read returns, as in v1.
pub const MAX_PAGE: usize = 1000;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS transcript (
  job_id   TEXT NOT NULL,
  entry_id TEXT NOT NULL,
  run_id   TEXT NOT NULL,
  seq      INTEGER NOT NULL,
  v1_seq   INTEGER NOT NULL,
  data     TEXT NOT NULL,
  PRIMARY KEY (job_id, entry_id)
) STRICT;
CREATE INDEX IF NOT EXISTS transcript_seq ON transcript (seq);
CREATE INDEX IF NOT EXISTS transcript_v1_seq ON transcript (v1_seq);
CREATE INDEX IF NOT EXISTS transcript_run ON transcript (run_id, seq);
CREATE INDEX IF NOT EXISTS transcript_job ON transcript (job_id, seq);
"#;

/// The compaction log: one row per blob a run's entries went into (`compacted`) or came back from (`restored`),
/// written in the transaction that changed the rows; `journaled` is set once the controller journaled it.
const COMPACTIONS: &str = r#"
CREATE TABLE IF NOT EXISTS transcript_compactions (
  id           INTEGER PRIMARY KEY,
  action       TEXT NOT NULL,
  run_id       TEXT NOT NULL,
  blob         TEXT NOT NULL,
  entries      INTEGER NOT NULL,
  raw_bytes    INTEGER NOT NULL,
  stored_bytes INTEGER NOT NULL,
  at_us        INTEGER NOT NULL,
  journaled    INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX IF NOT EXISTS transcript_compactions_pending ON transcript_compactions (journaled, id);
"#;

/// The key of a compacted row's stub: `{"compacted": <blob sha256>, "id": <entry id>}`.
pub const STUB_KEY: &str = "compacted";

/// The most JSONL bytes one blob holds (before gzip); a single larger entry goes into a blob of its own.
pub const CHUNK_RAW_BYTES: usize = 16 * 1024 * 1024;

/// The most bytes a blob may inflate to; anything larger is refused as corrupt.
const MAX_INFLATED: u64 = 64 * 1024 * 1024;

/// The most blobs one reader keeps inflated.
const CACHE_BLOBS: usize = 4;

/// The most rows one compaction or restoration changes.
pub const MAX_CHUNK_ROWS: usize = 50_000;

/// What a reader shows for a compacted entry whose blob cannot be read: the entry exists, its text does not.
fn unreadable(entry_id: &str) -> Value {
    serde_json::json!({
        "id": entry_id,
        "kind": "error",
        "status": "error",
        "text": "This entry was compacted and its archive cannot be read.",
    })
}

/// The stub a compacted row stores in place of its entry.
pub fn stub(blob: &str, entry_id: &str) -> Value {
    serde_json::json!({ STUB_KEY: blob, "id": entry_id })
}

/// Whether `data` is the stub of `blob`: only then does the row read from the blob.
pub fn is_stub(data: &Value, blob: &str) -> bool {
    data.get(STUB_KEY).and_then(Value::as_str) == Some(blob)
}

/// One compaction blob's contents: gzip of one canonical JSON line per entry, `{data, entry_id, job_id, run_id, seq,
/// v1_seq}`, in sequence order. Returns the gzip bytes and the JSONL length. Deterministic: the same rows give the
/// same blob.
pub fn encode_blob(rows: &[TranscriptRow]) -> Result<(Vec<u8>, usize), JournalError> {
    let mut raw = Vec::new();
    for r in rows {
        let line = serde_json::json!({
            "data": r.data, "entry_id": r.entry_id, "job_id": r.job_id, "run_id": r.run_id, "seq": r.seq,
            "v1_seq": r.v1_seq,
        });
        raw.extend_from_slice(kordlet_types::canonical::canonical_string(&line).as_bytes());
        raw.push(b'\n');
    }
    let mut gz = flate2::GzBuilder::new().write(Vec::new(), flate2::Compression::default());
    gz.write_all(&raw)?;
    Ok((gz.finish()?, raw.len()))
}

/// The entries of a compaction blob ([`encode_blob`]), refused as corrupt when it does not inflate, inflates to more
/// than 64 MiB, or holds a line that is not an entry.
pub fn decode_blob(bytes: &[u8]) -> Result<Vec<TranscriptRow>, JournalError> {
    let corrupt = |what: &str| JournalError::Corrupt(format!("a transcript blob {what}"));
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .take(MAX_INFLATED + 1)
        .read_to_end(&mut raw)
        .map_err(|_| corrupt("does not inflate"))?;
    if raw.len() as u64 > MAX_INFLATED {
        return Err(corrupt("inflates to more than 64 MiB"));
    }
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.map_err(|_| corrupt("is not text"))?;
        if line.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line).map_err(|_| corrupt("holds a line that is not JSON"))?;
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let num = |k: &str| v.get(k).and_then(Value::as_i64);
        match (
            text("job_id"),
            text("entry_id"),
            text("run_id"),
            num("seq"),
            num("v1_seq"),
            v.get("data"),
        ) {
            (Some(job_id), Some(entry_id), Some(run_id), Some(seq), Some(v1_seq), Some(data)) => {
                out.push(TranscriptRow {
                    job_id,
                    entry_id,
                    run_id,
                    seq,
                    v1_seq,
                    data: data.clone(),
                })
            }
            _ => return Err(corrupt("holds a line that is not an entry")),
        }
    }
    Ok(out)
}

type BlobEntries = Arc<HashMap<(String, String), Value>>;

/// Puts compacted entries back for a reader: the blobs of the data directory's content-addressed store, read with
/// their hash verified, the last few kept inflated. Every reader of `transcript.db` goes through one.
pub struct Compacted {
    cas: Cas,
    cache: Mutex<VecDeque<(String, BlobEntries)>>,
}

impl std::fmt::Debug for Compacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compacted").finish_non_exhaustive()
    }
}

impl Compacted {
    /// The reader of a data directory's compacted entries (its `cas`); it creates and sweeps nothing.
    pub fn new(data_dir: &Path) -> Self {
        Compacted {
            cas: Cas::reader(&data_dir.join("cas")),
            cache: Mutex::new(VecDeque::new()),
        }
    }

    fn entries(&self, blob: &str) -> Result<BlobEntries, JournalError> {
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((_, e)) = cache.iter().find(|(b, _)| b == blob) {
                return Ok(e.clone());
            }
        }
        let entries = Arc::new(blob_entries(&self.cas, blob)?);
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.push_front((blob.to_string(), entries.clone()));
        cache.truncate(CACHE_BLOBS);
        Ok(entries)
    }

    /// The entry a row holds: `data` itself unless it is the stub of `blob`, then the entry from the blob (or, when
    /// the blob cannot be read, an error entry that says so).
    pub fn resolve(&self, job_id: &str, entry_id: &str, data: Value, blob: Option<&str>) -> Value {
        let Some(blob) = blob.filter(|b| is_stub(&data, b)) else {
            return data;
        };
        match self.entries(blob) {
            Ok(entries) => entries
                .get(&(job_id.to_string(), entry_id.to_string()))
                .cloned()
                .unwrap_or_else(|| {
                    tracing::warn!(blob, "a compacted transcript entry is missing from its blob");
                    unreadable(entry_id)
                }),
            Err(error) => {
                tracing::warn!(blob, %error, "a compacted transcript entry cannot be read");
                unreadable(entry_id)
            }
        }
    }

    /// [`Compacted::resolve`] of a stored `data` text.
    pub fn resolve_text(
        &self,
        job_id: &str,
        entry_id: &str,
        data: &str,
        blob: Option<&str>,
    ) -> Result<Value, JournalError> {
        let data: Value = serde_json::from_str(data).map_err(|e| JournalError::Corrupt(e.to_string()))?;
        Ok(self.resolve(job_id, entry_id, data, blob))
    }
}

/// The entries of a stored blob by `(job_id, entry_id)`.
fn blob_entries(cas: &Cas, blob: &str) -> Result<HashMap<(String, String), Value>, JournalError> {
    let digest = Sha256::from_hex(blob).ok_or_else(|| JournalError::Corrupt("a transcript blob name".into()))?;
    let bytes = cas
        .get(&digest)?
        .ok_or_else(|| JournalError::Corrupt(format!("the transcript blob {blob} is not stored")))?;
    Ok(decode_blob(&bytes)?
        .into_iter()
        .map(|r| ((r.job_id, r.entry_id), r.data))
        .collect())
}

/// One run's transcript as compaction sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTranscript {
    pub run_id: String,
    /// Entries stored in full, and their stored bytes.
    pub full_entries: i64,
    pub full_bytes: i64,
    /// Entries stored as a stub of a blob.
    pub compacted_entries: i64,
}

/// One row of the compaction log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compaction {
    pub id: i64,
    /// `compacted` or `restored`.
    pub action: String,
    pub run_id: String,
    /// The blob's SHA-256, lower-case hex.
    pub blob: String,
    /// Rows changed.
    pub entries: i64,
    /// JSONL bytes the rows hold, and the blob's own size.
    pub raw_bytes: i64,
    pub stored_bytes: i64,
    pub at_us: i64,
}

/// One stored transcript entry.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptRow {
    pub job_id: String,
    pub entry_id: String,
    pub run_id: String,
    pub seq: i64,
    pub v1_seq: i64,
    pub data: Value,
}

enum Write {
    /// Entries of one job; each must carry a string `id`.
    Upsert {
        job_id: String,
        run_id: String,
        entries: Vec<Value>,
    },
    /// Imported rows that keep their v1 sequence.
    Import(Vec<TranscriptRow>),
    /// Rows `(job_id, entry_id, seq)` of one run whose entries are in `blob`: each still at that `seq` and in full
    /// becomes the blob's stub, and the change is logged.
    Compact {
        run_id: String,
        blob: String,
        rows: Vec<(String, String, i64)>,
        raw_bytes: i64,
        stored_bytes: i64,
        at_us: i64,
    },
    /// Rows `(job_id, entry_id, seq, data)` of one run that are still the stub of `blob` get their entry back.
    Restore {
        run_id: String,
        blob: String,
        rows: Vec<(String, String, i64, String)>,
        stored_bytes: i64,
        at_us: i64,
    },
    /// Log rows the controller journaled.
    Journaled(Vec<i64>),
}

/// What one write did: the rows it stored (upserts and imports), how many rows it changed and the log row it added.
#[derive(Default)]
struct Applied {
    rows: Vec<TranscriptRow>,
    changed: usize,
    logged: Option<i64>,
}

type Reply = SyncSender<Result<Applied, JournalError>>;

struct Inner {
    tx: Mutex<Option<SyncSender<(Write, Reply)>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    readers: ReadPool,
    compacted: Compacted,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(mut tx) = self.tx.lock() {
            tx.take();
        }
        if let Ok(mut t) = self.thread.lock()
            && let Some(h) = t.take()
        {
            let _ = h.join();
        }
    }
}

/// The transcript store of a data directory.
#[derive(Clone)]
pub struct TranscriptStore {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for TranscriptStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptStore").finish_non_exhaustive()
    }
}

type Stored = (String, String, String, i64, i64, String, Option<String>);

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Stored> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
    ))
}

/// A stored row as an entry; `compacted` puts a compacted one back, `None` leaves it as stored.
fn to_row(t: Stored, compacted: Option<&Compacted>) -> Result<TranscriptRow, JournalError> {
    let data: Value = serde_json::from_str(&t.5).map_err(|e| JournalError::Corrupt(e.to_string()))?;
    let data = match compacted {
        Some(c) => c.resolve(&t.0, &t.1, data, t.6.as_deref()),
        None => data,
    };
    Ok(TranscriptRow {
        job_id: t.0,
        entry_id: t.1,
        run_id: t.2,
        seq: t.3,
        v1_seq: t.4,
        data,
    })
}

const COLS: &str = "job_id, entry_id, run_id, seq, v1_seq, data, blob";

fn query(
    conn: &Connection,
    compacted: Option<&Compacted>,
    sql: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Vec<TranscriptRow>, JournalError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(args, read)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(to_row(r?, compacted)?);
    }
    Ok(out)
}

/// Brings a `transcript.db` of schema version 1 to 2: the `blob` column and the compaction log.
fn migrate(conn: &Connection) -> Result<(), JournalError> {
    let has_blob: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('transcript') WHERE name = 'blob')",
        [],
        |r| r.get(0),
    )?;
    if !has_blob {
        conn.execute_batch("ALTER TABLE transcript ADD COLUMN blob TEXT")?;
    }
    conn.execute_batch(COMPACTIONS)?;
    Ok(())
}

fn page(limit: usize) -> i64 {
    limit.clamp(1, MAX_PAGE) as i64
}

impl TranscriptStore {
    /// Opens (and creates) `transcript.db` in the data directory and starts its writer thread, with no full-disk
    /// hook.
    pub fn open(dir: &Path, pragmas: Pragmas) -> Result<Self, JournalError> {
        Self::open_with_hook(dir, pragmas, None)
    }

    /// Like `open`; `on_disk_full` is called whenever SQLite reports a full disk on `transcript.db`.
    pub fn open_with_hook(
        dir: &Path,
        pragmas: Pragmas,
        on_disk_full: Option<DiskFullHook>,
    ) -> Result<Self, JournalError> {
        check_local(dir, pragmas.fs_check)?;
        private_dir(dir)?;
        let path: PathBuf = dir.join(TRANSCRIPT_FILE);
        let conn = crate::db::open(&path, Mode::ReadWrite, pragmas.clone())?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < TRANSCRIPT_VERSION {
            conn.execute_batch(&format!("PRAGMA user_version = {TRANSCRIPT_VERSION}"))?;
        }
        let (tx, rx) = sync_channel(1024);
        let thread = std::thread::Builder::new()
            .name("kordlet-transcript-writer".into())
            .spawn(move || writer(conn, rx, on_disk_full))?;
        let readers = ReadPool::new(path, pragmas, Arc::new(Registry::default()), 2);
        Ok(TranscriptStore {
            inner: Arc::new(Inner {
                tx: Mutex::new(Some(tx)),
                thread: Mutex::new(Some(thread)),
                readers,
                compacted: Compacted::new(dir),
            }),
        })
    }

    fn send(&self, w: Write) -> Result<Applied, JournalError> {
        let (reply, answer) = sync_channel(1);
        let tx = self
            .inner
            .tx
            .lock()
            .map_err(|_| JournalError::WriterGone)?
            .clone()
            .ok_or(JournalError::WriterGone)?;
        tx.send((w, reply)).map_err(|_| JournalError::WriterGone)?;
        answer.recv().map_err(|_| JournalError::WriterGone)?
    }

    /// Writes entries of one job (each with a string `id`); returns the stored rows with their new cursors.
    pub fn upsert(&self, job_id: &str, run_id: &str, entries: Vec<Value>) -> Result<Vec<TranscriptRow>, JournalError> {
        if job_id.is_empty() || run_id.is_empty() {
            return Err(JournalError::Invalid("a transcript entry needs a job and a run".into()));
        }
        for e in &entries {
            if !e.get("id").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                return Err(JournalError::Invalid("a transcript entry needs a string id".into()));
            }
        }
        self.send(Write::Upsert {
            job_id: job_id.into(),
            run_id: run_id.into(),
            entries,
        })
        .map(|a| a.rows)
    }

    /// Imports rows that keep their v1 sequence (`v1_seq`); `seq` is assigned.
    pub fn import(&self, rows: Vec<TranscriptRow>) -> Result<Vec<TranscriptRow>, JournalError> {
        self.send(Write::Import(rows)).map(|a| a.rows)
    }

    /// The read-only pool.
    pub fn readers(&self) -> ReadPool {
        self.inner.readers.clone()
    }

    /// Entries after a v2 cursor, optionally of one job or run, oldest first.
    pub fn after(
        &self,
        after_seq: i64,
        job_id: Option<&str>,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TranscriptRow>, JournalError> {
        self.page_after("seq", after_seq, job_id, run_id, limit)
    }

    /// Entries after a v1 cursor (`transcript_after`), in v1 order.
    pub fn after_v1(
        &self,
        after_v1_seq: i64,
        job_id: Option<&str>,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TranscriptRow>, JournalError> {
        self.page_after("v1_seq", after_v1_seq, job_id, run_id, limit)
    }

    fn page_after(
        &self,
        col: &str,
        after: i64,
        job_id: Option<&str>,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TranscriptRow>, JournalError> {
        let sql = format!(
            "SELECT {COLS} FROM transcript WHERE {col} > ?1 AND (?2 IS NULL OR job_id = ?2) \
             AND (?3 IS NULL OR run_id = ?3) ORDER BY {col} LIMIT ?4"
        );
        let lim = page(limit);
        let compacted = Some(&self.inner.compacted);
        self.inner
            .readers
            .with(|c| query(c, compacted, &sql, &[&after, &job_id, &run_id, &lim]))
    }

    /// One entry.
    pub fn entry(&self, job_id: &str, entry_id: &str) -> Result<Option<TranscriptRow>, JournalError> {
        self.inner.readers.with(|c| {
            c.query_row(
                &format!("SELECT {COLS} FROM transcript WHERE job_id = ?1 AND entry_id = ?2"),
                params![job_id, entry_id],
                read,
            )
            .optional()?
            .map(|t| to_row(t, Some(&self.inner.compacted)))
            .transpose()
        })
    }

    /// The newest `limit` entries of a job, oldest first.
    pub fn tail(&self, job_id: &str, limit: usize) -> Result<Vec<TranscriptRow>, JournalError> {
        let lim = page(limit);
        let mut rows = self.inner.readers.with(|c| {
            query(
                c,
                Some(&self.inner.compacted),
                &format!("SELECT {COLS} FROM transcript WHERE job_id = ?1 ORDER BY seq DESC LIMIT ?2"),
                &[&job_id, &lim],
            )
        })?;
        rows.reverse();
        Ok(rows)
    }

    /// The highest v1 cursor (v1's `transcript_seq`).
    pub fn v1_seq(&self) -> Result<i64, JournalError> {
        self.inner
            .readers
            .with(|c| Ok(c.query_row("SELECT COALESCE(MAX(v1_seq), 0) FROM transcript", [], |r| r.get(0))?))
    }

    /// The reader of compacted entries this store uses.
    pub fn compacted(&self) -> &Compacted {
        &self.inner.compacted
    }

    /// Every run with a transcript: its entries in full (with their stored bytes) and compacted, oldest run first.
    pub fn runs(&self) -> Result<Vec<RunTranscript>, JournalError> {
        self.inner.readers.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT run_id, SUM(blob IS NULL), SUM(CASE WHEN blob IS NULL THEN length(data) ELSE 0 END), \
                 SUM(blob IS NOT NULL) FROM transcript GROUP BY run_id ORDER BY MIN(seq)",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(RunTranscript {
                    run_id: r.get(0)?,
                    full_entries: r.get(1)?,
                    full_bytes: r.get(2)?,
                    compacted_entries: r.get(3)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// Whether any entry is stored compacted.
    pub fn any_compacted(&self) -> Result<bool, JournalError> {
        self.inner.readers.with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS (SELECT 1 FROM transcript WHERE blob IS NOT NULL)",
                [],
                |r| r.get(0),
            )?)
        })
    }

    /// Compacts the oldest entries of a run that are still in full, at most `max_rows` and [`CHUNK_RAW_BYTES`] of
    /// JSONL (at least one entry): writes their blob into `cas` (the journal's store), then turns each row that is
    /// still unchanged into the blob's stub and logs it, in one transaction. `None` when nothing was compacted (no
    /// entry in full, or every one was written again meanwhile). Blocking.
    pub fn compact_run(
        &self,
        cas: &Cas,
        run_id: &str,
        max_rows: usize,
        now_us: i64,
    ) -> Result<Option<Compaction>, JournalError> {
        let lim = max_rows.clamp(1, MAX_CHUNK_ROWS) as i64;
        let stored = self.inner.readers.with(|c| {
            query(
                c,
                None,
                &format!("SELECT {COLS} FROM transcript WHERE run_id = ?1 AND blob IS NULL ORDER BY seq LIMIT ?2"),
                &[&run_id, &lim],
            )
        })?;
        let mut rows = Vec::new();
        let mut raw = 0usize;
        for r in stored {
            let size = kordlet_types::canonical::canonical_string(&r.data).len() + r.job_id.len() + r.entry_id.len();
            if !rows.is_empty() && raw + size > CHUNK_RAW_BYTES {
                break;
            }
            raw += size;
            rows.push(r);
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let (bytes, raw_bytes) = encode_blob(&rows)?;
        let digest = cas.put(&bytes)?;
        let applied = self.send(Write::Compact {
            run_id: run_id.to_string(),
            blob: digest.hex(),
            rows: rows.into_iter().map(|r| (r.job_id, r.entry_id, r.seq)).collect(),
            raw_bytes: raw_bytes as i64,
            stored_bytes: bytes.len() as i64,
            at_us: now_us,
        })?;
        Ok(applied.logged.map(|id| Compaction {
            id,
            action: "compacted".into(),
            run_id: run_id.to_string(),
            blob: digest.hex(),
            entries: applied.changed as i64,
            raw_bytes: raw_bytes as i64,
            stored_bytes: bytes.len() as i64,
            at_us: now_us,
        }))
    }

    /// Puts compacted entries of a run back in full: those of its oldest blob, at most `max_rows`, each row that is
    /// still that blob's stub, logged in the same transaction. `None` when the run has no compacted entry. A blob
    /// that cannot be read is an error, and nothing changes. Blocking.
    pub fn restore_run(&self, run_id: &str, max_rows: usize, now_us: i64) -> Result<Option<Compaction>, JournalError> {
        let lim = max_rows.clamp(1, MAX_CHUNK_ROWS) as i64;
        let stubs = self.inner.readers.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT job_id, entry_id, seq, data, blob FROM transcript WHERE run_id = ?1 AND blob = \
                 (SELECT blob FROM transcript WHERE run_id = ?1 AND blob IS NOT NULL ORDER BY seq LIMIT 1) \
                 ORDER BY seq LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![run_id, lim], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?;
        let Some(blob) = stubs.first().map(|s| s.4.clone()) else {
            return Ok(None);
        };
        let digest = Sha256::from_hex(&blob).ok_or_else(|| JournalError::Corrupt("a transcript blob name".into()))?;
        let stored_bytes = self.inner.compacted.cas.get(&digest)?.map_or(0, |b| b.len() as i64);
        let entries = blob_entries(&self.inner.compacted.cas, &blob)?;
        let mut rows = Vec::new();
        for (job_id, entry_id, seq, data, _) in stubs {
            let still_stub = serde_json::from_str::<Value>(&data).is_ok_and(|d| is_stub(&d, &blob));
            let Some(entry) = entries.get(&(job_id.clone(), entry_id.clone())).filter(|_| still_stub) else {
                continue;
            };
            rows.push((job_id, entry_id, seq, kordlet_types::canonical::canonical_string(entry)));
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let raw: usize = rows.iter().map(|r| r.3.len()).sum();
        let applied = self.send(Write::Restore {
            run_id: run_id.to_string(),
            blob: blob.clone(),
            rows,
            stored_bytes,
            at_us: now_us,
        })?;
        Ok(applied.logged.map(|id| Compaction {
            id,
            action: "restored".into(),
            run_id: run_id.to_string(),
            blob,
            entries: applied.changed as i64,
            raw_bytes: raw as i64,
            stored_bytes,
            at_us: now_us,
        }))
    }

    /// Logged compactions and restorations not journaled yet, oldest first, at most `limit` (1 to 1000).
    pub fn unjournaled(&self, limit: usize) -> Result<Vec<Compaction>, JournalError> {
        let lim = page(limit);
        self.inner.readers.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT id, action, run_id, blob, entries, raw_bytes, stored_bytes, at_us FROM transcript_compactions \
                 WHERE journaled = 0 ORDER BY id LIMIT ?1",
            )?;
            let rows = stmt.query_map([lim], |r| {
                Ok(Compaction {
                    id: r.get(0)?,
                    action: r.get(1)?,
                    run_id: r.get(2)?,
                    blob: r.get(3)?,
                    entries: r.get(4)?,
                    raw_bytes: r.get(5)?,
                    stored_bytes: r.get(6)?,
                    at_us: r.get(7)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// Marks log rows as journaled.
    pub fn mark_journaled(&self, ids: Vec<i64>) -> Result<(), JournalError> {
        if ids.is_empty() {
            return Ok(());
        }
        self.send(Write::Journaled(ids)).map(|_| ())
    }
}

fn writer(conn: Connection, rx: Receiver<(Write, Reply)>, on_disk_full: Option<DiskFullHook>) {
    let full = |r: &Result<Applied, JournalError>| {
        if matches!(r, Err(JournalError::DiskFull))
            && let Some(h) = &on_disk_full
        {
            h();
        }
    };
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        let deadline = Instant::now() + Duration::from_millis(3);
        while batch.len() < 64 {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(m) => batch.push(m),
                Err(_) => break,
            }
        }
        if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE") {
            full(&Err(err_of(&e)));
            for (_, reply) in batch {
                let _ = reply.send(Err(err_of(&e)));
            }
            continue;
        }
        let mut results = Vec::with_capacity(batch.len());
        for (w, reply) in batch {
            let r = (|| {
                conn.execute_batch("SAVEPOINT w")?;
                let applied = catch_unwind(AssertUnwindSafe(|| apply(&conn, w))).unwrap_or_else(|_| {
                    tracing::error!("a transcript write panicked; it was rolled back");
                    Err(JournalError::Internal)
                });
                match applied {
                    Ok(rows) => {
                        conn.execute_batch("RELEASE w")?;
                        Ok(rows)
                    }
                    Err(e) => {
                        if !conn.is_autocommit() {
                            conn.execute_batch("ROLLBACK TO w; RELEASE w")?;
                        }
                        Err(e)
                    }
                }
            })();
            full(&r);
            results.push((reply, r));
        }
        if conn.is_autocommit() {
            // SQLite rolled the whole transaction back (a full disk does): nothing of this batch is stored.
            let was_full = results.iter().any(|(_, r)| matches!(r, Err(JournalError::DiskFull)));
            for (reply, r) in results {
                let _ = reply.send(match r {
                    Ok(_) if was_full => Err(JournalError::DiskFull),
                    Ok(_) => Err(JournalError::Sqlite("the transaction was rolled back".into())),
                    Err(e) => Err(e),
                });
            }
            continue;
        }
        match conn.execute_batch("COMMIT") {
            Ok(()) => {
                for (reply, r) in results {
                    let _ = reply.send(r);
                }
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                full(&Err(err_of(&e)));
                for (reply, _) in results {
                    let _ = reply.send(Err(err_of(&e)));
                }
            }
        }
    }
}

fn err_of(e: &rusqlite::Error) -> JournalError {
    if crate::db::is_disk_full(e) {
        JournalError::DiskFull
    } else {
        JournalError::Sqlite(e.to_string())
    }
}

fn next(conn: &Connection, col: &str) -> Result<i64, JournalError> {
    Ok(conn.query_row(
        &format!("SELECT COALESCE(MAX({col}), 0) + 1 FROM transcript"),
        [],
        |r| r.get(0),
    )?)
}

struct Logged<'a> {
    action: &'a str,
    run_id: &'a str,
    blob: &'a str,
    entries: usize,
    raw: i64,
    stored: i64,
    at_us: i64,
}

fn log(conn: &Connection, l: Logged<'_>) -> Result<i64, JournalError> {
    conn.prepare_cached(
        "INSERT INTO transcript_compactions (action, run_id, blob, entries, raw_bytes, stored_bytes, at_us) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        l.action,
        l.run_id,
        l.blob,
        l.entries as i64,
        l.raw,
        l.stored,
        l.at_us
    ])?;
    Ok(conn.last_insert_rowid())
}

fn apply(conn: &Connection, w: Write) -> Result<Applied, JournalError> {
    let mut out = Vec::new();
    // Writing an entry again stores it in full, compacted or not.
    let mut put = conn.prepare_cached(
        "INSERT INTO transcript (job_id, entry_id, run_id, seq, v1_seq, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (job_id, entry_id) DO UPDATE SET seq = excluded.seq, v1_seq = excluded.v1_seq, \
         data = excluded.data, blob = NULL",
    )?;
    match w {
        Write::Compact {
            run_id,
            blob,
            rows,
            raw_bytes,
            stored_bytes,
            at_us,
        } => {
            let mut set = conn.prepare_cached(
                "UPDATE transcript SET data = ?4, blob = ?5 WHERE job_id = ?1 AND entry_id = ?2 AND seq = ?3 \
                 AND blob IS NULL",
            )?;
            let mut changed = 0;
            for (job_id, entry_id, seq) in rows {
                let stub = kordlet_types::canonical::canonical_string(&stub(&blob, &entry_id));
                changed += set.execute(params![job_id, entry_id, seq, stub, blob])?;
            }
            let logged = if changed > 0 {
                Some(log(
                    conn,
                    Logged {
                        action: "compacted",
                        run_id: &run_id,
                        blob: &blob,
                        entries: changed,
                        raw: raw_bytes,
                        stored: stored_bytes,
                        at_us,
                    },
                )?)
            } else {
                None
            };
            return Ok(Applied {
                rows: Vec::new(),
                changed,
                logged,
            });
        }
        Write::Restore {
            run_id,
            blob,
            rows,
            stored_bytes,
            at_us,
        } => {
            let mut set = conn.prepare_cached(
                "UPDATE transcript SET data = ?4, blob = NULL WHERE job_id = ?1 AND entry_id = ?2 AND seq = ?3 \
                 AND blob = ?5 AND data = ?6",
            )?;
            let (mut changed, mut raw) = (0, 0i64);
            for (job_id, entry_id, seq, data) in rows {
                let stub = kordlet_types::canonical::canonical_string(&stub(&blob, &entry_id));
                let n = set.execute(params![job_id, entry_id, seq, data, blob, stub])?;
                changed += n;
                if n > 0 {
                    raw += data.len() as i64;
                }
            }
            let logged = if changed > 0 {
                Some(log(
                    conn,
                    Logged {
                        action: "restored",
                        run_id: &run_id,
                        blob: &blob,
                        entries: changed,
                        raw,
                        stored: stored_bytes,
                        at_us,
                    },
                )?)
            } else {
                None
            };
            return Ok(Applied {
                rows: Vec::new(),
                changed,
                logged,
            });
        }
        Write::Journaled(ids) => {
            let mut set = conn.prepare_cached("UPDATE transcript_compactions SET journaled = 1 WHERE id = ?1")?;
            let mut changed = 0;
            for id in ids {
                changed += set.execute([id])?;
            }
            return Ok(Applied {
                changed,
                ..Applied::default()
            });
        }

        Write::Upsert {
            job_id,
            run_id,
            entries,
        } => {
            for data in entries {
                let entry_id = data
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| JournalError::Invalid("a transcript entry needs a string id".into()))?
                    .to_string();
                let (seq, v1_seq) = (next(conn, "seq")?, next(conn, "v1_seq")?);
                put.execute(params![
                    job_id,
                    entry_id,
                    run_id,
                    seq,
                    v1_seq,
                    kordlet_types::canonical::canonical_string(&data)
                ])?;
                out.push(TranscriptRow {
                    job_id: job_id.clone(),
                    entry_id,
                    run_id: run_id.clone(),
                    seq,
                    v1_seq,
                    data,
                });
            }
        }
        Write::Import(rows) => {
            for mut row in rows {
                row.seq = next(conn, "seq")?;
                put.execute(params![
                    row.job_id,
                    row.entry_id,
                    row.run_id,
                    row.seq,
                    row.v1_seq,
                    kordlet_types::canonical::canonical_string(&row.data)
                ])?;
                out.push(row);
            }
        }
    }
    Ok(Applied {
        changed: out.len(),
        rows: out,
        logged: None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn pragmas() -> Pragmas {
        Pragmas {
            fs_check: |_| Ok(kordlet_proc::FsKind::Local),
            ..Pragmas::transcript()
        }
    }

    fn entry(id: &str, text: &str) -> Value {
        json!({"id": id, "kind": "tool", "status": "completed", "text": text, "tool": {"name": "shell"}})
    }

    /// A store with two runs: `run-a` (three entries of two jobs) and `run-b` (one entry).
    fn store(dir: &Path) -> (TranscriptStore, Cas) {
        let s = TranscriptStore::open(dir, pragmas()).unwrap();
        s.upsert("job-a1", "run-a", vec![entry("e1", "one"), entry("e2", "two")])
            .unwrap();
        s.upsert("job-b", "run-b", vec![entry("e1", "other")]).unwrap();
        s.upsert("job-a2", "run-a", vec![entry("e3", &"x".repeat(5000))])
            .unwrap();
        (s, Cas::open(&dir.join("cas")).unwrap())
    }

    fn everything(s: &TranscriptStore) -> Vec<TranscriptRow> {
        s.after(0, None, None, MAX_PAGE).unwrap()
    }

    fn stored(dir: &Path, sql: &str) -> Vec<(String, Option<String>)> {
        let c = crate::db::open(&dir.join(TRANSCRIPT_FILE), Mode::ReadOnly, pragmas()).unwrap();
        let mut stmt = c.prepare(sql).unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    // Compacting a run leaves its keys and both cursors, stores stubs that name one CAS blob, logs it once, and every
    // read answers exactly what it answered before.
    #[test]
    fn a_compacted_run_reads_exactly_as_before_from_one_blob() {
        let dir = tempfile::tempdir().unwrap();
        let (s, cas) = store(dir.path());
        let before = everything(&s);
        let (tail, one, v1) = (
            s.tail("job-a1", 10).unwrap(),
            s.entry("job-a2", "e3").unwrap(),
            s.after_v1(0, None, Some("run-a"), 10).unwrap(),
        );
        let c = s.compact_run(&cas, "run-a", 100, 77).unwrap().expect("compacted");
        assert_eq!(
            (c.action.as_str(), c.run_id.as_str(), c.entries, c.at_us),
            ("compacted", "run-a", 3, 77)
        );
        assert!(c.stored_bytes < c.raw_bytes, "gzip shrinks the entries");
        let rows = stored(
            dir.path(),
            "SELECT data, blob FROM transcript WHERE run_id = 'run-a' ORDER BY seq",
        );
        assert!(rows.iter().all(|(data, blob)| blob.as_deref() == Some(c.blob.as_str())
            && serde_json::from_str::<Value>(data).is_ok_and(|d| is_stub(&d, &c.blob))));
        assert_eq!(
            stored(dir.path(), "SELECT data, blob FROM transcript WHERE run_id = 'run-b'")[0].1,
            None,
            "another run stays in full"
        );
        assert_eq!(everything(&s), before);
        assert_eq!(s.tail("job-a1", 10).unwrap(), tail);
        assert_eq!(s.entry("job-a2", "e3").unwrap(), one);
        assert_eq!(s.after_v1(0, None, Some("run-a"), 10).unwrap(), v1);
        // A fresh reader of the same directory (another process's pool) reads it too.
        let other = Compacted::new(dir.path());
        assert_eq!(
            other
                .resolve_text("job-a1", "e2", &rows[1].0, rows[1].1.as_deref())
                .unwrap(),
            entry("e2", "two")
        );
        let blob = cas.get(&Sha256::from_hex(&c.blob).unwrap()).unwrap().unwrap();
        assert_eq!(decode_blob(&blob).unwrap().len(), 3);
        assert_eq!(s.unjournaled(10).unwrap(), vec![c.clone()]);
        s.mark_journaled(vec![c.id]).unwrap();
        assert!(s.unjournaled(10).unwrap().is_empty());
        assert!(
            s.compact_run(&cas, "run-a", 100, 78).unwrap().is_none(),
            "nothing left in full"
        );
        let runs = s.runs().unwrap();
        assert_eq!(
            (runs[0].run_id.as_str(), runs[0].full_entries, runs[0].compacted_entries),
            ("run-a", 0, 3)
        );
        assert_eq!((runs[1].run_id.as_str(), runs[1].full_entries), ("run-b", 1));
        assert!(s.any_compacted().unwrap());
    }

    // Chunks hold at most `max_rows` entries, oldest first; writing a compacted entry again stores it in full.
    #[test]
    fn chunks_are_bounded_and_a_rewritten_entry_is_stored_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let (s, cas) = store(dir.path());
        let first = s.compact_run(&cas, "run-a", 2, 1).unwrap().unwrap();
        assert_eq!(first.entries, 2);
        let second = s.compact_run(&cas, "run-a", 2, 1).unwrap().unwrap();
        assert_eq!(second.entries, 1);
        assert_ne!(first.blob, second.blob);
        s.upsert("job-a1", "run-a", vec![entry("e1", "rewritten")]).unwrap();
        assert_eq!(s.entry("job-a1", "e1").unwrap().unwrap().data, entry("e1", "rewritten"));
        let row = stored(
            dir.path(),
            "SELECT data, blob FROM transcript WHERE entry_id = 'e1' AND job_id = 'job-a1'",
        );
        assert_eq!(row[0].1, None, "a rewritten entry is in full again");
        assert_eq!(s.entry("job-a1", "e2").unwrap().unwrap().data, entry("e2", "two"));
    }

    // Restoring puts every entry of a blob back in full and logs it; a blob that cannot be read changes nothing, and
    // a reader shows an error entry for it instead of failing the page.
    #[test]
    fn restoring_puts_entries_back_and_a_missing_blob_reads_as_an_error_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (s, cas) = store(dir.path());
        let before = everything(&s);
        let c = s.compact_run(&cas, "run-a", 100, 1).unwrap().unwrap();
        let r = s.restore_run("run-a", 100, 2).unwrap().unwrap();
        assert_eq!(
            (r.action.as_str(), r.blob.as_str(), r.entries),
            ("restored", c.blob.as_str(), 3)
        );
        assert!(!s.any_compacted().unwrap());
        assert_eq!(everything(&s), before);
        assert_eq!(s.unjournaled(10).unwrap().len(), 2);
        assert!(s.restore_run("run-a", 100, 3).unwrap().is_none());
        // Compact again, then lose the blob.
        let c = s.compact_run(&cas, "run-a", 100, 4).unwrap().unwrap();
        std::fs::remove_file(cas.path_of(&Sha256::from_hex(&c.blob).unwrap())).unwrap();
        let fresh = TranscriptStore::open(dir.path(), pragmas()).unwrap();
        let rows = fresh.after(0, None, Some("run-a"), 10).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(
            rows.iter()
                .all(|r| r.data["kind"] == json!("error") && r.data["id"] == json!(r.entry_id))
        );
        assert!(fresh.restore_run("run-a", 100, 5).is_err(), "nothing to restore from");
        assert!(fresh.any_compacted().unwrap(), "and nothing changed");
    }

    // A row whose data is not its blob's stub (a release without compaction rewrote the entry) reads as stored; a
    // blob that is not a transcript blob is refused as corrupt.
    #[test]
    fn only_a_stub_reads_from_its_blob_and_foreign_blobs_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (s, cas) = store(dir.path());
        assert!(s.compact_run(&cas, "run-b", 100, 1).unwrap().is_some());
        let rw = crate::db::open(&dir.path().join(TRANSCRIPT_FILE), Mode::ReadWrite, pragmas()).unwrap();
        rw.execute(
            "UPDATE transcript SET data = ?1 WHERE run_id = 'run-b'",
            [kordlet_types::canonical::canonical_string(&entry(
                "e1",
                "older release",
            ))],
        )
        .unwrap();
        assert_eq!(
            s.entry("job-b", "e1").unwrap().unwrap().data,
            entry("e1", "older release")
        );
        assert!(
            s.restore_run("run-b", 10, 2).unwrap().is_none(),
            "not a stub: nothing to restore"
        );
        assert!(decode_blob(b"not gzip").is_err());
        let (gz, _) = encode_blob(&[]).unwrap();
        assert!(decode_blob(&gz).unwrap().is_empty());
        let mut junk = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        junk.write_all(b"{\"data\": 1}\n").unwrap();
        assert!(decode_blob(&junk.finish().unwrap()).is_err());
    }

    // A transcript.db of schema version 1 gains the column and the log when it opens, and reads as before.
    #[test]
    fn a_version_one_transcript_is_migrated_in_place() {
        let dir = tempfile::tempdir().unwrap();
        {
            let c = crate::db::open(&dir.path().join(TRANSCRIPT_FILE), Mode::ReadWrite, pragmas()).unwrap();
            c.execute_batch(SCHEMA).unwrap();
            c.execute_batch(
                "PRAGMA user_version = 1; INSERT INTO transcript VALUES ('job', 'e1', 'run', 1, 1, '{\"id\":\"e1\"}');",
            )
            .unwrap();
        }
        let s = TranscriptStore::open(dir.path(), pragmas()).unwrap();
        assert_eq!(s.entry("job", "e1").unwrap().unwrap().data, json!({"id": "e1"}));
        let c = crate::db::open(&dir.path().join(TRANSCRIPT_FILE), Mode::ReadOnly, pragmas()).unwrap();
        let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, TRANSCRIPT_VERSION);
        assert!(s.unjournaled(1).unwrap().is_empty());
    }
}
