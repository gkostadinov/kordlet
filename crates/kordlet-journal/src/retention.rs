//! Retention (`ARCHITECTURE.md` 3.6, P11-04). One job per journal table that grows without bound ([`JOBS`]);
//! [`run_jobs`] runs them, and does nothing at all while the compat window is open ([`may_prune`]): v1's data and the
//! handback must stay complete until the owner closes the window. The window is open while `compat_window_open` is
//! true, and also while it was never set on a journal that holds any v1 data: the import's setting, its journaled
//! `system.import_manifest` event, or any event with a v1 cursor (so a crashed or partial import, or a journal
//! restored from a backup, counts as open too). Only the owner's explicit `false` closes it, written with its
//! `system.compat_window_closed` event by `kordlet admin compat close` (`kordlet_controller::retention_svc::compat_close`)
//! on the owner's tier 3 approval. Events and entity documents are
//! never pruned (the journal is the record); transcripts follow their own policy, kept in full by default. The
//! controller runs the jobs (`kordlet_controller::retention_svc`).

use rusqlite::{Connection, OptionalExtension};

use crate::settings::COMPAT_WINDOW_OPEN;
use crate::tx::TxError;

/// What happens to transcript entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptRetention {
    /// Kept in full (the default).
    #[default]
    Keep,
    /// The entries of a run that finished this many days ago are compacted to gzip JSONL blobs in the CAS
    /// (`crate::transcript`), and every transcript reader reads them back transparently. Never while the compat
    /// window is open, never a run that is still open, never a run an eval case references
    /// (`kordlet_controller::retention_svc::compact_transcripts`).
    CompactAfterDays(u32),
}

impl TranscriptRetention {
    /// Parses `keep` or `compact_after_days:<n>` (n at least 1).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "keep" => Some(TranscriptRetention::Keep),
            other => {
                let n: u32 = other.strip_prefix("compact_after_days:")?.parse().ok()?;
                (n >= 1).then_some(TranscriptRetention::CompactAfterDays(n))
            }
        }
    }

    /// The text form.
    pub fn as_text(&self) -> String {
        match self {
            TranscriptRetention::Keep => "keep".into(),
            TranscriptRetention::CompactAfterDays(n) => format!("compact_after_days:{n}"),
        }
    }
}

/// The retention defaults. Journal events are kept forever and are not listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub transcripts: TranscriptRetention,
    /// Days ingress idempotency receipts are kept; publication and effect receipts are kept forever.
    pub ingress_idempotency_days: u32,
    /// Days bundles are kept after their card landed or was cancelled.
    pub bundle_days: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        RetentionPolicy {
            transcripts: TranscriptRetention::Keep,
            ingress_idempotency_days: 30,
            bundle_days: 30,
        }
    }
}

/// Days a fired timer and an ended lease row are kept.
pub const FINISHED_ROW_DAYS: i64 = 30;

/// The journal's tables and what retention does with each.
pub const JOBS: &[(&str, &str)] = &[
    ("events", "never pruned: the journal is the record"),
    ("entities", "never pruned: current documents"),
    (
        "transcript",
        "per the transcript policy: kept in full by default, compacted (never deleted) if the owner says",
    ),
    (
        "idempotency",
        "receipts past their expiry; publication and effect receipts carry none and are kept",
    ),
    ("timers", "fired timers older than 30 days"),
    ("lease_state", "lease rows that ended more than 30 days ago"),
];

/// What one job removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pruned {
    pub table: &'static str,
    pub rows: usize,
}

/// The most rows one retention transaction removes from one table.
pub const BATCH: usize = 5_000;

/// Runs the retention jobs at `now_us`: nothing while the compat window is open, otherwise each pruning job once,
/// without a bound on the rows.
pub fn run_jobs(conn: &Connection, now_us: i64) -> Result<Vec<Pruned>, TxError> {
    run_batch(conn, now_us, usize::MAX)
}

/// One bounded pass: at most `limit` rows per table. A caller repeats it, one transaction each, until every table
/// removed fewer than `limit` rows.
pub fn run_batch(conn: &Connection, now_us: i64, limit: usize) -> Result<Vec<Pruned>, TxError> {
    if !may_prune(conn)? {
        return Ok(Vec::new());
    }
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let old = now_us - FINISHED_ROW_DAYS * 86_400 * 1_000_000;
    let jobs: [(&'static str, &str, i64); 3] = [
        (
            "idempotency",
            "DELETE FROM idempotency WHERE rowid IN (SELECT rowid FROM idempotency WHERE expires_us IS NOT NULL \
             AND expires_us < ?1 LIMIT ?2)",
            now_us,
        ),
        (
            "timers",
            "DELETE FROM timers WHERE rowid IN (SELECT rowid FROM timers WHERE fired_seq IS NOT NULL AND due_us < ?1 \
             LIMIT ?2)",
            old,
        ),
        (
            "lease_state",
            "DELETE FROM lease_state WHERE rowid IN (SELECT rowid FROM lease_state WHERE lease_until_us < ?1 LIMIT ?2)",
            old,
        ),
    ];
    let mut out = Vec::new();
    for (table, sql, before) in jobs {
        let rows = conn.execute(sql, rusqlite::params![before, limit])?;
        out.push(Pruned { table, rows });
    }
    Ok(out)
}

/// Whether anything may be pruned now: false while the compat window is open, which is while `compat_window_open`
/// is true, or never set on a journal that holds any v1 data (the import's setting, its `system.import_manifest`
/// event, or an event with a v1 cursor). The owner's `false` closes it.
pub fn may_prune(conn: &Connection) -> Result<bool, TxError> {
    if let Some(serde_json::Value::Bool(open)) = crate::settings::get(conn, COMPAT_WINDOW_OPEN)? {
        return Ok(!open);
    }
    if crate::settings::get(conn, crate::settings::V1_IMPORTED)?.is_some() {
        return Ok(false);
    }
    let v1_data: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM events WHERE type = 'system.import_manifest') \
         OR EXISTS (SELECT 1 FROM events WHERE v1_cursor IS NOT NULL)",
        [],
        |r| r.get(0),
    )?;
    Ok(!v1_data)
}

/// Whether the journal's latest authority epoch is still held (taken and not released): retention prunes only on
/// the controller that holds authority now, never after a handback released it.
pub fn authority_held(conn: &Connection) -> Result<bool, TxError> {
    let released: Option<Option<i64>> = conn
        .query_row(
            "SELECT released_us FROM authority ORDER BY epoch DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(matches!(released, Some(None)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_transcript_retention() {
        assert_eq!(TranscriptRetention::parse("keep"), Some(TranscriptRetention::Keep));
        assert_eq!(
            TranscriptRetention::parse("compact_after_days:14"),
            Some(TranscriptRetention::CompactAfterDays(14))
        );
        assert_eq!(TranscriptRetention::parse("compact_after_days:0"), None);
        assert_eq!(TranscriptRetention::parse("forever"), None);
        assert_eq!(
            TranscriptRetention::CompactAfterDays(3).as_text(),
            "compact_after_days:3"
        );
        assert_eq!(RetentionPolicy::default().ingress_idempotency_days, 30);
    }

    #[test]
    fn retention_jobs_do_nothing_while_the_compat_window_is_open_and_never_touch_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let pragmas = crate::db::Pragmas::default();
        let mut conn = crate::db::open(&path, crate::db::Mode::ReadWrite, pragmas.clone()).unwrap();
        crate::migrate::migrate(&mut conn, dir.path(), kordlet_types::TsUs(0), pragmas).unwrap();
        let day = 86_400 * 1_000_000i64;
        let now = 100 * day;
        conn.execute_batch(&format!(
            "INSERT INTO idempotency VALUES ('ingress', x'01', x'00', '{{}}', 1, {});
             INSERT INTO idempotency VALUES ('ingress', x'02', x'00', '{{}}', 2, {});
             INSERT INTO idempotency VALUES ('publication', x'03', x'00', '{{}}', 3, NULL);
             INSERT INTO timers VALUES ('t-old', {}, 's', 'k', '{{}}', 7);
             INSERT INTO timers VALUES ('t-live', {}, 's', 'k', '{{}}', NULL);
             INSERT INTO lease_state VALUES ('step-old', 1, x'00', {}, 0);
             INSERT INTO lease_state VALUES ('step-live', 1, x'00', {}, 0);",
            now - day,
            now + day,
            now - 40 * day,
            now - 40 * day,
            now - 40 * day,
            now + day
        ))
        .unwrap();
        let count = |t: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                .unwrap()
        };
        crate::settings::put(&conn, COMPAT_WINDOW_OPEN, &serde_json::json!(true)).unwrap();
        assert!(
            run_jobs(&conn, now).unwrap().is_empty(),
            "the compat window keeps everything"
        );
        assert_eq!((count("idempotency"), count("timers"), count("lease_state")), (3, 2, 2));
        // A flipped journal that never set the window keeps everything too; only the owner's `false` closes it.
        conn.execute("DELETE FROM settings WHERE key = ?1", [COMPAT_WINDOW_OPEN])
            .unwrap();
        crate::settings::put(&conn, crate::settings::V1_IMPORTED, &serde_json::json!({"tables": {}})).unwrap();
        assert!(!may_prune(&conn).unwrap());
        assert!(run_jobs(&conn, now).unwrap().is_empty(), "a v1 import opens the window");
        // Without the setting, the journaled manifest event (or any v1-cursor event) still marks v1 data: a crashed
        // import or a restored journal keeps the window open.
        conn.execute("DELETE FROM settings WHERE key = ?1", [crate::settings::V1_IMPORTED])
            .unwrap();
        assert!(may_prune(&conn).unwrap(), "no v1 data at all");
        conn.execute(
            "INSERT INTO events (seq, v1_cursor, id, ts_us, stream, stream_rev, type, ver, actor, epoch, payload, \
             payload_sha256, prev_hash, hash) VALUES (1, NULL, 'e1', 0, 'system', 1, 'system.import_manifest', 1, \
             'import', 0, '{}', x'00', x'00', x'00')",
            [],
        )
        .unwrap();
        assert!(!may_prune(&conn).unwrap(), "the manifest event");
        assert_eq!((count("idempotency"), count("timers"), count("lease_state")), (3, 2, 2));
        crate::settings::put(&conn, COMPAT_WINDOW_OPEN, &serde_json::json!(false)).unwrap();
        let pruned = run_jobs(&conn, now).unwrap();
        assert_eq!(
            pruned,
            vec![
                Pruned {
                    table: "idempotency",
                    rows: 1
                },
                Pruned {
                    table: "timers",
                    rows: 1
                },
                Pruned {
                    table: "lease_state",
                    rows: 1
                },
            ]
        );
        assert_eq!((count("idempotency"), count("timers"), count("lease_state")), (2, 1, 1));
        assert!(JOBS.iter().any(|(t, what)| *t == "events" && what.starts_with("never")));
    }
}
