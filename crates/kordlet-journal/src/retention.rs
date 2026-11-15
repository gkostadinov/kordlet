//! Retention (`ARCHITECTURE.md` 3.6, P11-04). One job per journal table that grows without bound ([`JOBS`]);
//! [`run_jobs`] runs them, and does nothing at all while the compat window is open ([`may_prune`]): v1's data and the
//! handback must stay complete until the owner closes the window. The window is open while `compat_window_open` is
//! true, and also while it was never set on a journal that holds a v1 import (a flipped controller), so a flip that
//! did not set it prunes nothing either; only the owner's explicit `false` closes it. Events and entity documents are
//! never pruned (the journal is the record); transcripts follow their own policy, kept in full by default. The
//! controller runs the jobs (`kordlet_controller::retention_svc`).

use rusqlite::Connection;

use crate::settings::COMPAT_WINDOW_OPEN;
use crate::tx::TxError;

/// What happens to transcript entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptRetention {
    /// Kept in full (the default).
    #[default]
    Keep,
    /// Compacted to gzip JSONL blobs in the CAS after this many days. Not applied yet: the journal has no gzip codec
    /// and the transcript readers no path to a compacted blob, so every transcript is kept in full.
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
    ("transcript", "per the transcript policy: kept in full by default"),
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

/// Runs the retention jobs at `now_us`: nothing while the compat window is open, otherwise each pruning job once.
pub fn run_jobs(conn: &Connection, now_us: i64) -> Result<Vec<Pruned>, TxError> {
    if !may_prune(conn)? {
        return Ok(Vec::new());
    }
    let old = now_us - FINISHED_ROW_DAYS * 86_400 * 1_000_000;
    let mut out = Vec::new();
    let rows = conn.execute(
        "DELETE FROM idempotency WHERE expires_us IS NOT NULL AND expires_us < ?1",
        [now_us],
    )?;
    out.push(Pruned {
        table: "idempotency",
        rows,
    });
    let rows = conn.execute("DELETE FROM timers WHERE fired_seq IS NOT NULL AND due_us < ?1", [old])?;
    out.push(Pruned { table: "timers", rows });
    let rows = conn.execute("DELETE FROM lease_state WHERE lease_until_us < ?1", [old])?;
    out.push(Pruned {
        table: "lease_state",
        rows,
    });
    Ok(out)
}

/// Whether anything may be pruned now: false while the compat window is open, which is while `compat_window_open`
/// is true, or never set on a journal that holds a v1 import. The owner's `false` closes it.
pub fn may_prune(conn: &Connection) -> Result<bool, TxError> {
    Ok(match crate::settings::get(conn, COMPAT_WINDOW_OPEN)? {
        Some(serde_json::Value::Bool(open)) => !open,
        _ => crate::settings::get(conn, crate::settings::V1_IMPORTED)?.is_none(),
    })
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
