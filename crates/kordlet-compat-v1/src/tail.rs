//! The tailer: follows the live v1 database after an import (`ARCHITECTURE.md` 11.2, 11.3).
//!
//! A pass:
//!
//! 1. pauses, without opening the database, while the live WAL is above a size limit, so the sidecar never holds back
//!    a checkpoint of the live WAL on a nearly full disk;
//! 2. copies the v1 events after the stored cursor (`events.id`);
//! 3. re-reads only the rows those events name (their run, the run's jobs and messages, and any job, card, worker,
//!    node, draft or message their data names) and the transcript entries above the stored sequence;
//! 4. every 15 minutes, re-reads every table, to catch rows that changed without an event (settings receipts,
//!    `last_seen`, `lease_until`, deletions in the sign-in tables).
//!
//! It never rehashes the tables; full hashes are computed only when a manifest is built. Every read is a single
//! autocommit statement of at most `batch` rows, so each read transaction is short; a read that takes longer than
//! the bound halves the batch for the rest of the pass, and the longest read is reported.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kordlet_journal::Journal;
use kordlet_journal::db::{self, Mode, Pragmas};
use kordlet_types::TsUs;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::import::events::{EventCopier, SecretHit, apply_ops};
use crate::manifest::{
    ImportError, TableInfo, V1Row, named_rows, ops_for_row, read_rows, read_where, sync_table, table_infos,
};
use crate::tokens::TokenVault;

/// Options of a tail pass.
#[derive(Clone)]
pub struct TailOpts {
    pub pragmas: Pragmas,
    /// The pass pauses while the live WAL file is larger than this.
    pub wal_limit_bytes: u64,
    /// Rows per read.
    pub batch: usize,
    /// The longest a read transaction should take; a slower read halves the batch.
    pub read_bound: Duration,
    /// How often every table is re-read.
    pub sweep_every: Duration,
    /// The time of this pass (it schedules sweeps and stamps field changes).
    pub now: TsUs,
    /// Sweep in this pass whatever the schedule says.
    pub force_sweep: bool,
    /// The token vault; by default the journal's.
    pub vault: Option<PathBuf>,
}

impl Default for TailOpts {
    fn default() -> Self {
        TailOpts {
            pragmas: Pragmas::default(),
            wal_limit_bytes: 64 * 1024 * 1024,
            batch: 500,
            read_bound: Duration::from_millis(100),
            sweep_every: Duration::from_secs(15 * 60),
            now: TsUs(0),
            force_sweep: false,
            vault: None,
        }
    }
}

impl std::fmt::Debug for TailOpts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TailOpts")
            .field("wal_limit_bytes", &self.wal_limit_bytes)
            .field("batch", &self.batch)
            .field("read_bound", &self.read_bound)
            .field("sweep_every", &self.sweep_every)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

/// Where the tailer is. The event and transcript cursors are also stored in the journal (and the stored ones win,
/// because they commit with the rows they cover); the sweep time lives only here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailCursor {
    pub event_id: i64,
    pub transcript_seq: i64,
    pub last_sweep: Option<TsUs>,
}

/// What a pass did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TailReport {
    pub cursor: TailCursor,
    /// Why the pass did nothing, if it paused.
    pub paused: Option<String>,
    /// v1 events copied.
    pub events: usize,
    /// Rows re-read because new events named them.
    pub rows_reread: usize,
    /// Transcript entries written.
    pub transcript_rows: usize,
    /// Whether every table was re-read.
    pub swept: bool,
    /// Journal events appended.
    pub appended: usize,
    /// Read statements run.
    pub reads: usize,
    /// The longest read.
    pub longest_read: Duration,
    pub secret_hits: Vec<SecretHit>,
    pub cursor_mismatches: Vec<i64>,
}

/// The size of a database's WAL file (0 when there is none).
pub fn wal_bytes(v1_db: &Path) -> u64 {
    let mut wal = v1_db.as_os_str().to_owned();
    wal.push("-wal");
    std::fs::metadata(PathBuf::from(wal)).map_or(0, |m| m.len())
}

struct Reads {
    batch: usize,
    bound: Duration,
    count: usize,
    longest: Duration,
}

impl Reads {
    fn run<T>(&mut self, f: impl FnOnce(usize) -> Result<T, ImportError>) -> Result<T, ImportError> {
        let started = Instant::now();
        let out = f(self.batch);
        let took = started.elapsed();
        self.count += 1;
        self.longest = self.longest.max(took);
        if took > self.bound && self.batch > 1 {
            self.batch /= 2;
        }
        out
    }
}

fn find<'a>(infos: &'a [TableInfo], name: &str) -> Option<&'a TableInfo> {
    infos.iter().find(|t| t.name == name)
}

/// One tail pass over the live v1 database.
pub fn tail(v1_db: &Path, journal: &Journal, cursor: TailCursor, opts: &TailOpts) -> Result<TailReport, ImportError> {
    let mut report = TailReport {
        cursor: cursor.clone(),
        ..TailReport::default()
    };
    let wal = wal_bytes(v1_db);
    if wal > opts.wal_limit_bytes {
        report.paused = Some(format!(
            "the v1 WAL is {wal} bytes, above the limit of {} bytes",
            opts.wal_limit_bytes
        ));
        return Ok(report);
    }
    let conn = db::open(v1_db, Mode::ReadOnly, opts.pragmas.clone())?;
    let mut reads = Reads {
        batch: opts.batch.max(1),
        bound: opts.read_bound,
        count: 0,
        longest: Duration::ZERO,
    };
    let infos = reads.run(|_| table_infos(&conn))?;
    let vault_path = opts
        .vault
        .clone()
        .unwrap_or_else(|| TokenVault::default_path(journal.dir()));
    let vault = TokenVault::open(&vault_path, opts.pragmas.clone())?;

    // New events, then the rows they name.
    let mut copied: Vec<V1Row> = Vec::new();
    if let Some(events) = find(&infos, "events") {
        let mut copier = EventCopier::new(journal)?;
        loop {
            let after = copier.after();
            let rows = reads.run(|batch| read_rows(&conn, events, after, batch))?;
            if rows.is_empty() {
                break;
            }
            copier.copy(journal, rows)?;
        }
        let synced = copier.finish(journal)?;
        report.events = synced.v1_events;
        report.appended += synced.appended;
        report.secret_hits = synced.secret_hits;
        report.cursor_mismatches = synced.cursor_mismatches;
        report.cursor.event_id = synced.last_id;
        copied = synced.rows;
    }
    report.appended += reread(
        &conn,
        &infos,
        journal,
        &vault,
        &copied,
        opts.now,
        &mut reads,
        &mut report.rows_reread,
    )?;

    if let Some(transcript) = find(&infos, "transcript") {
        let synced = crate::import::transcript::sync(&conn, transcript, journal, &opts.pragmas, 0, usize::MAX)?;
        report.transcript_rows = synced.rows;
        report.cursor.transcript_seq = synced.last_seq;
        reads.longest = reads.longest.max(synced.longest_read);
    }

    let due = match cursor.last_sweep {
        None => true,
        Some(last) => {
            opts.now.0.saturating_sub(last.0) >= i64::try_from(opts.sweep_every.as_micros()).unwrap_or(i64::MAX)
        }
    };
    if due || opts.force_sweep {
        for info in infos.iter().filter(|t| t.name != "events" && t.name != "transcript") {
            let synced = sync_table(&conn, info, journal, &vault, opts.now, reads.batch, true)?;
            report.appended += synced.appended;
            reads.count += synced.reads;
            reads.longest = reads.longest.max(synced.longest_read);
        }
        report.swept = true;
        report.cursor.last_sweep = Some(opts.now);
    }
    report.reads = reads.count;
    report.longest_read = reads.longest;
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn reread(
    conn: &Connection,
    infos: &[TableInfo],
    journal: &Journal,
    vault: &TokenVault,
    events: &[V1Row],
    now: TsUs,
    reads: &mut Reads,
    count: &mut usize,
) -> Result<usize, ImportError> {
    let mut seen = BTreeSet::new();
    let mut ops = Vec::new();
    for (table, column, value) in named_rows(events) {
        let Some(info) = find(infos, table) else { continue };
        let rows = reads.run(|_| read_where(conn, info, column, &value, 10_000))?;
        for row in rows {
            if !seen.insert((row.table.clone(), kordlet_types::canonical_json(&row.key))) {
                continue;
            }
            *count += 1;
            let row_ops = ops_for_row(&row);
            for (job, attempt, token) in &row_ops.tokens {
                vault.put(job, *attempt, token)?;
            }
            ops.extend(row_ops.ops);
        }
    }
    Ok(apply_ops(journal, ops, now)?.appended)
}

/// A tailer that keeps its cursor between passes.
#[derive(Debug)]
pub struct Tailer {
    v1_db: PathBuf,
    cursor: TailCursor,
    opts: TailOpts,
}

impl Tailer {
    /// A tailer of `v1_db`; the first pass sweeps.
    pub fn new(v1_db: &Path, opts: TailOpts) -> Self {
        Tailer {
            v1_db: v1_db.to_path_buf(),
            cursor: TailCursor::default(),
            opts,
        }
    }

    /// The cursor after the last pass.
    pub fn cursor(&self) -> &TailCursor {
        &self.cursor
    }

    /// One pass at `now`.
    pub fn pass(&mut self, journal: &Journal, now: TsUs) -> Result<TailReport, ImportError> {
        let mut opts = self.opts.clone();
        opts.now = now;
        let report = tail(&self.v1_db, journal, self.cursor.clone(), &opts)?;
        self.cursor = report.cursor.clone();
        Ok(report)
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run. The sidecar
/// (P1-21) drives [`Tailer`] itself, because only it knows the v1 database's path.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_wal_is_zero_bytes() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(wal_bytes(&dir.path().join("controller.sqlite3")), 0);
        std::fs::write(dir.path().join("controller.sqlite3-wal"), [0u8; 10]).unwrap();
        assert_eq!(wal_bytes(&dir.path().join("controller.sqlite3")), 10);
    }

    #[test]
    fn a_slow_read_halves_the_batch() {
        let mut reads = Reads {
            batch: 8,
            bound: Duration::ZERO,
            count: 0,
            longest: Duration::ZERO,
        };
        let _ = reads.run(|b| {
            // Work until the clock moves, so the read is measurably longer than a zero bound.
            let start = Instant::now();
            while start.elapsed().is_zero() {
                std::hint::black_box(b);
            }
            Ok(())
        });
        assert_eq!(reads.batch, 4);
        assert_eq!(reads.count, 1);
    }
}
