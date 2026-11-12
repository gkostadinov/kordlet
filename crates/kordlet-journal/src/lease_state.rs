//! Non-journaled lease and liveness state (`ARCHITECTURE.md` 3.4, 4.2).
//!
//! * `lease_state(step, attempt, token_hash, lease_until_us, last_beat_us)`: the deadline of every live lease. A
//!   grant writes it with its event; a heartbeat renews it without an event; the event that ends the lease drops it.
//! * `worker_liveness(worker, last_seen_us, telemetry)`: each worker's last contact.
//! * `meta.last_alive_us`: the controller's own last-alive time, stamped by the writer with every group commit and
//!   at least every 5 s, so a restart can tell how long nobody could renew.
//!
//! All of it is written inside the writer's group transaction and none of it is in the hash chain or in a rebuild.

use kordlet_types::{LeaseState, TsUs};
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::{meta_get_i64, meta_put};
use crate::tx::TxError;

/// The `meta` key of the controller's last-alive time.
pub const LAST_ALIVE_KEY: &str = "last_alive_us";

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<LeaseState> {
    Ok(LeaseState {
        step: r.get(0)?,
        attempt: r.get(1)?,
        token_hash: r.get(2)?,
        lease_until_us: to_u64(r.get(3)?),
        last_beat_us: to_u64(r.get(4)?),
    })
}

const COLS: &str = "step, attempt, token_hash, lease_until_us, last_beat_us";

/// The newest attempt's lease of a step.
pub fn get(conn: &Connection, step: &str) -> Result<Option<LeaseState>, TxError> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {COLS} FROM lease_state WHERE step = ?1 ORDER BY attempt DESC LIMIT 1"
        ))?
        .query_row(params![step], read)
        .optional()?)
}

/// Every stored lease, by step and attempt.
pub fn all(conn: &Connection) -> Result<Vec<LeaseState>, TxError> {
    let mut stmt = conn.prepare_cached(&format!("SELECT {COLS} FROM lease_state ORDER BY step, attempt"))?;
    let rows = stmt.query_map([], read)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Writes a grant or a renewal.
pub fn put(conn: &Connection, l: &LeaseState) -> Result<(), TxError> {
    conn.prepare_cached(
        "INSERT INTO lease_state (step, attempt, token_hash, lease_until_us, last_beat_us) \
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (step, attempt) DO UPDATE SET token_hash = excluded.token_hash, \
         lease_until_us = excluded.lease_until_us, last_beat_us = excluded.last_beat_us",
    )?
    .execute(params![
        l.step,
        l.attempt,
        l.token_hash,
        to_i64(l.lease_until_us),
        to_i64(l.last_beat_us)
    ])?;
    Ok(())
}

/// Drops the lease of one attempt (with the event that ends it).
pub fn drop_lease(conn: &Connection, step: &str, attempt: i64) -> Result<(), TxError> {
    conn.prepare_cached("DELETE FROM lease_state WHERE step = ?1 AND attempt = ?2")?
        .execute(params![step, attempt])?;
    Ok(())
}

/// Records a worker's contact.
pub fn seen_put(conn: &Connection, worker: &str, at: TsUs, telemetry: &str) -> Result<(), TxError> {
    conn.prepare_cached(
        "INSERT INTO worker_liveness (worker, last_seen_us, telemetry) VALUES (?1, ?2, ?3) \
         ON CONFLICT (worker) DO UPDATE SET last_seen_us = excluded.last_seen_us, telemetry = excluded.telemetry",
    )?
    .execute(params![worker, at.0, telemetry])?;
    Ok(())
}

/// A worker's last contact and telemetry.
pub fn seen(conn: &Connection, worker: &str) -> Result<Option<(TsUs, String)>, TxError> {
    Ok(conn
        .prepare_cached("SELECT last_seen_us, telemetry FROM worker_liveness WHERE worker = ?1")?
        .query_row(params![worker], |r| Ok((TsUs(r.get(0)?), r.get(1)?)))
        .optional()?)
}

/// Stamps the controller's last-alive time.
pub fn stamp_alive(conn: &Connection, now: TsUs) -> Result<(), TxError> {
    meta_put(conn, LAST_ALIVE_KEY, now.0.to_string().as_bytes())?;
    Ok(())
}

/// The controller's last-alive time, if it was ever stamped.
pub fn last_alive(conn: &Connection) -> Result<Option<TsUs>, TxError> {
    Ok(meta_get_i64(conn, LAST_ALIVE_KEY)?.map(TsUs))
}
