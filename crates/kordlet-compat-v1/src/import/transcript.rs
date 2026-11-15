//! v1 `transcript(job_id, entry_id, run_id, seq, data)` into `transcript.db` (`ARCHITECTURE.md` 3.4).
//!
//! Entries keep their keys and their v1 sequence as `v1_seq`, so `transcript_after` cursors held by v1 clients stay
//! valid. v1 gives an entry a new `seq` on every rewrite, so copying the entries above a sequence cursor picks up
//! both new and rewritten entries. An entry already stored with the same `v1_seq` and data is not written again,
//! so a repeated import changes nothing.

use std::time::{Duration, Instant};

use kordlet_journal::Journal;
use kordlet_journal::db::Pragmas;
use kordlet_journal::transcript::{TranscriptRow, TranscriptStore};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::import::events::{Op, apply_ops};
use crate::manifest::{ImportError, TRANSCRIPT_CURSOR_KEY, TableInfo, V1Row, quote, row_from};

/// What copying transcript entries did.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TranscriptSync {
    /// Entries written to `transcript.db`.
    pub rows: usize,
    /// Entries read from v1.
    pub read: usize,
    /// The highest v1 sequence read.
    pub last_seq: i64,
    /// The longest read transaction.
    pub longest_read: Duration,
}

/// Rows per read.
const BATCH: i64 = 500;

/// Reads up to `limit` entries with a sequence above `after`, in sequence order, in one read transaction.
pub fn read_after(conn: &Connection, info: &TableInfo, after: i64, limit: i64) -> Result<Vec<V1Row>, ImportError> {
    let sql = format!(
        "SELECT rowid, * FROM {} WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        quote(&info.name)
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let names: Vec<String> = stmt.column_names().skip(1).map(|s| s.to_string()).collect();
    let rows = stmt
        .query_map(rusqlite::params![after, limit], |r| row_from(info, &names, r, 1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn to_row(row: &V1Row) -> Option<TranscriptRow> {
    Some(TranscriptRow {
        job_id: row.text("job_id")?.to_string(),
        entry_id: row.text("entry_id")?.to_string(),
        run_id: row.text("run_id").unwrap_or_default().to_string(),
        seq: 0,
        v1_seq: row.columns.get("seq")?.as_i64()?,
        data: row.columns.get("data").cloned().unwrap_or(Value::Null),
    })
}

/// Copies at most `max` entries with a v1 sequence above `after` (and above the stored cursor).
pub fn sync(
    conn: &Connection,
    info: &TableInfo,
    journal: &Journal,
    pragmas: &Pragmas,
    after: i64,
    max: usize,
) -> Result<TranscriptSync, ImportError> {
    let stored = journal
        .readers()
        .setting(TRANSCRIPT_CURSOR_KEY)?
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let mut out = TranscriptSync {
        last_seq: after.max(stored),
        ..TranscriptSync::default()
    };
    let store = TranscriptStore::open(journal.dir(), pragmas.clone())?;
    while out.read < max {
        let limit = BATCH.min(i64::try_from(max - out.read).unwrap_or(BATCH));
        let started = Instant::now();
        let rows = read_after(conn, info, out.last_seq, limit)?;
        out.longest_read = out.longest_read.max(started.elapsed());
        if rows.is_empty() {
            break;
        }
        out.read += rows.len();
        let mut fresh = Vec::new();
        for row in &rows {
            let Some(t) = to_row(row) else { continue };
            out.last_seq = out.last_seq.max(t.v1_seq);
            let same = store
                .entry(&t.job_id, &t.entry_id)?
                .is_some_and(|e| e.v1_seq == t.v1_seq && e.data == t.data);
            if !same {
                fresh.push(t);
            }
        }
        out.rows += fresh.len();
        if !fresh.is_empty() {
            store.import(fresh)?;
        }
        apply_ops(
            journal,
            vec![Op::Setting {
                key: TRANSCRIPT_CURSOR_KEY.to_string(),
                value: json!(out.last_seq),
            }],
            kordlet_types::TsUs(0),
        )?;
    }
    Ok(out)
}

/// The v1 transcript rows `transcript.db` holds, in hash form: `(key, form)`.
pub fn rows_from_journal(journal: &Journal, pragmas: &Pragmas) -> Result<Vec<(Value, Value)>, ImportError> {
    if !journal.dir().join("transcript.db").exists() {
        return Ok(Vec::new());
    }
    let store = TranscriptStore::open(journal.dir(), pragmas.clone())?;
    let mut out = Vec::new();
    let mut after = 0;
    loop {
        let batch = store.after_v1(after, None, None, 1000)?;
        let Some(last) = batch.last() else { break };
        after = last.v1_seq;
        for row in batch {
            let data = v1_data(row.data, &row.job_id, &row.run_id, row.v1_seq);
            out.push((
                json!([row.job_id, row.entry_id]),
                json!({"job_id": row.job_id, "entry_id": row.entry_id, "run_id": row.run_id,
                       "seq": row.v1_seq, "data": data}),
            ));
        }
    }
    Ok(out)
}

/// An entry's `data` as v1 stores it: `{**entry, "seq": seq, "job_id": job_id, "run_id": run_id}`
/// (`store.upsert_transcript`). v1 reads those fields back from `data` (`live.job_transcript` answers
/// `entries[-1]["seq"]` as the next cursor), so an entry this controller wrote, whose stored data is the bare entry,
/// gets them at handback; an entry imported from v1 already holds the same values.
pub fn v1_data(data: Value, job_id: &str, run_id: &str, seq: i64) -> Value {
    let Value::Object(mut map) = data else {
        return data;
    };
    map.insert("seq".to_string(), json!(seq));
    map.insert("job_id".to_string(), json!(job_id));
    map.insert("run_id".to_string(), json!(run_id));
    Value::Object(map)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_v1_row_becomes_a_transcript_row_with_its_v1_sequence() {
        let row = V1Row {
            table: "transcript".into(),
            key: json!(["job-1", "e1"]),
            columns: serde_json::from_value(json!({
                "job_id": "job-1", "entry_id": "e1", "run_id": "run-1", "seq": 42,
                "data": {"id": "e1", "kind": "message", "seq": 42}
            }))
            .unwrap(),
            nonfinite: false,
        };
        let t = to_row(&row).unwrap();
        assert_eq!((t.job_id.as_str(), t.entry_id.as_str(), t.v1_seq), ("job-1", "e1", 42));
        assert_eq!(t.data.get("kind"), Some(&json!("message")));
        let mut bad = row.clone();
        bad.columns.remove("seq");
        assert!(to_row(&bad).is_none());
    }

    // An entry the Rust controller wrote reaches v1 with the fields v1 reads from `data` (`seq`, `job_id`, `run_id`);
    // an entry imported from v1, which holds them already, is unchanged.
    #[test]
    fn a_handed_back_entry_carries_the_fields_v1_reads_from_its_data() {
        let bare = json!({"id": "e1", "kind": "message", "text": "Working"});
        assert_eq!(
            v1_data(bare, "job-1", "run-1", 7),
            json!({"id": "e1", "kind": "message", "text": "Working", "seq": 7, "job_id": "job-1", "run_id": "run-1"})
        );
        let imported = json!({"id": "e1", "kind": "message", "seq": 42, "job_id": "job-1", "run_id": "run-1"});
        assert_eq!(v1_data(imported.clone(), "job-1", "run-1", 42), imported);
    }
}
