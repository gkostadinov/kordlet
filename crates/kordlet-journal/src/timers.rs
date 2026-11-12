//! Durable timers: a deadline the controller re-arms after every restart.
//!
//! A timer is set (or reset) and cancelled inside the transaction of the command that decided it. `due(now)` lists
//! the timers whose time has come and that have not fired; the event a timer causes marks it fired with its
//! sequence number, so a crash between firing and committing fires it again and a committed firing never repeats.

use kordlet_types::TsUs;
use rusqlite::{Connection, OptionalExtension, params};

use crate::tx::TxError;

/// A durable timer.
#[derive(Debug, Clone, PartialEq)]
pub struct Timer {
    /// Unique id; setting an id again replaces the timer and clears its fired mark.
    pub id: String,
    /// When it is due.
    pub due: TsUs,
    /// The stream its event goes to.
    pub stream: String,
    /// What it is for, for example `lease.expiry`.
    pub kind: String,
    /// Data the firing needs.
    pub payload: serde_json::Value,
}

type Row5 = (String, i64, String, String, String);

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row5> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

fn to_timer(row: Row5) -> Result<Timer, TxError> {
    let (id, due, stream, kind, payload) = row;
    Ok(Timer {
        id,
        due: TsUs(due),
        stream,
        kind,
        payload: serde_json::from_str(&payload)?,
    })
}

/// Sets or replaces a timer.
pub fn set(conn: &Connection, t: &Timer) -> Result<(), TxError> {
    if t.id.is_empty() {
        return Err(TxError::Invalid("a timer needs an id".into()));
    }
    conn.prepare_cached(
        "INSERT INTO timers (id, due_us, stream, kind, payload, fired_seq) VALUES (?1, ?2, ?3, ?4, ?5, NULL) \
         ON CONFLICT (id) DO UPDATE SET due_us = excluded.due_us, stream = excluded.stream, kind = excluded.kind, \
         payload = excluded.payload, fired_seq = NULL",
    )?
    .execute(params![
        t.id,
        t.due.0,
        t.stream,
        t.kind,
        kordlet_types::canonical::canonical_string(&t.payload)
    ])?;
    Ok(())
}

/// Removes a timer; removing an unknown id is not an error.
pub fn cancel(conn: &Connection, id: &str) -> Result<(), TxError> {
    conn.prepare_cached("DELETE FROM timers WHERE id = ?1")?
        .execute(params![id])?;
    Ok(())
}

/// Timers due at `now` that have not fired, earliest first.
pub fn due(conn: &Connection, now: TsUs) -> Result<Vec<Timer>, TxError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, due_us, stream, kind, payload FROM timers WHERE fired_seq IS NULL AND due_us <= ?1 \
         ORDER BY due_us, id",
    )?;
    let rows = stmt.query_map(params![now.0], read)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(to_timer(row?)?);
    }
    Ok(out)
}

/// The earliest time a timer that has not fired is due, to sleep until.
pub fn next_due(conn: &Connection) -> Result<Option<TsUs>, TxError> {
    let t: Option<i64> = conn.query_row("SELECT MIN(due_us) FROM timers WHERE fired_seq IS NULL", [], |r| {
        r.get(0)
    })?;
    Ok(t.map(TsUs))
}

/// One timer, fired or not.
pub fn get(conn: &Connection, id: &str) -> Result<Option<Timer>, TxError> {
    conn.query_row(
        "SELECT id, due_us, stream, kind, payload FROM timers WHERE id = ?1",
        params![id],
        read,
    )
    .optional()?
    .map(to_timer)
    .transpose()
}

/// Marks a timer fired by the event at `seq`.
pub fn mark_fired(conn: &Connection, id: &str, seq: i64) -> Result<(), TxError> {
    let n = conn
        .prepare_cached("UPDATE timers SET fired_seq = ?2 WHERE id = ?1")?
        .execute(params![id, seq])?;
    if n == 0 {
        return Err(TxError::NotFound(format!("timer {id}")));
    }
    Ok(())
}
