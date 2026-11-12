//! `transcript.db`: live transcript entries with v1's keys, on their own writer thread with `synchronous=NORMAL`.
//!
//! Rows are keyed by `(job_id, entry_id)` as in v1 (`swarmhub/store.py:105-117`). Writing an entry again replaces
//! it and moves it to the newest position, as v1's upsert does. Each row has `seq`, the v2 cursor, and `v1_seq`, the
//! cursor v1 clients hold: imported rows keep their v1 sequence and new rows continue after the highest one, so a
//! `transcript_after` cursor held by a v1 client stays valid. Writes from many callers share a transaction (group
//! commit); reads use their own read-only connections. A write that panics is rolled back alone and answers
//! `Internal`; the writer keeps running. A full disk answers `DiskFull` and calls the hook given at open, which the
//! controller wires to `Journal::disk_full_hook` so the shared reserve is released and the journal is told.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::db::{DiskFullHook, JournalError, Mode, Pragmas, check_local, private_dir};
use crate::index::Registry;
use crate::readpool::ReadPool;

/// The file name of the transcript database inside the data directory.
pub const TRANSCRIPT_FILE: &str = "transcript.db";

/// The transcript schema version.
pub const TRANSCRIPT_VERSION: i64 = 1;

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
}

type Reply = SyncSender<Result<Vec<TranscriptRow>, JournalError>>;

struct Inner {
    tx: Mutex<Option<SyncSender<(Write, Reply)>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    readers: ReadPool,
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

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String, i64, i64, String)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
}

fn to_row(t: (String, String, String, i64, i64, String)) -> Result<TranscriptRow, JournalError> {
    Ok(TranscriptRow {
        job_id: t.0,
        entry_id: t.1,
        run_id: t.2,
        seq: t.3,
        v1_seq: t.4,
        data: serde_json::from_str(&t.5).map_err(|e| JournalError::Corrupt(e.to_string()))?,
    })
}

const COLS: &str = "job_id, entry_id, run_id, seq, v1_seq, data";

fn query(conn: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<TranscriptRow>, JournalError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(args, read)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(to_row(r?)?);
    }
    Ok(out)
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
            }),
        })
    }

    fn send(&self, w: Write) -> Result<Vec<TranscriptRow>, JournalError> {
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
    }

    /// Imports rows that keep their v1 sequence (`v1_seq`); `seq` is assigned.
    pub fn import(&self, rows: Vec<TranscriptRow>) -> Result<Vec<TranscriptRow>, JournalError> {
        self.send(Write::Import(rows))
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
        self.inner
            .readers
            .with(|c| query(c, &sql, &[&after, &job_id, &run_id, &lim]))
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
            .map(to_row)
            .transpose()
        })
    }

    /// The newest `limit` entries of a job, oldest first.
    pub fn tail(&self, job_id: &str, limit: usize) -> Result<Vec<TranscriptRow>, JournalError> {
        let lim = page(limit);
        let mut rows = self.inner.readers.with(|c| {
            query(
                c,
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
}

fn writer(conn: Connection, rx: Receiver<(Write, Reply)>, on_disk_full: Option<DiskFullHook>) {
    let full = |r: &Result<Vec<TranscriptRow>, JournalError>| {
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

fn apply(conn: &Connection, w: Write) -> Result<Vec<TranscriptRow>, JournalError> {
    let mut out = Vec::new();
    let mut put = conn.prepare_cached(
        "INSERT INTO transcript (job_id, entry_id, run_id, seq, v1_seq, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (job_id, entry_id) DO UPDATE SET seq = excluded.seq, v1_seq = excluded.v1_seq, \
         data = excluded.data",
    )?;
    match w {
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
    Ok(out)
}
