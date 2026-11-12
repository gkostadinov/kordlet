//! Non-journaled per-entity values: throttle stamps and poll counters that v1 keeps in document fields
//! (`volatile(kind, id, key, value)`). Written inside the writer's group transaction; not in the chain or in a
//! rebuild. The v1 mirror reads them from here.

use kordlet_types::EntityKind;
use rusqlite::{Connection, OptionalExtension, params};

use crate::tx::TxError;

/// Sets a value, or removes it when `value` is `None`.
pub fn put(
    conn: &Connection,
    kind: &EntityKind,
    id: &str,
    key: &str,
    value: Option<&serde_json::Value>,
) -> Result<(), TxError> {
    match value {
        Some(v) => {
            conn.prepare_cached(
                "INSERT INTO volatile (kind, id, key, value) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (kind, id, key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![
                kind.as_str(),
                id,
                key,
                kordlet_types::canonical::canonical_string(v)
            ])?;
        }
        None => {
            conn.prepare_cached("DELETE FROM volatile WHERE kind = ?1 AND id = ?2 AND key = ?3")?
                .execute(params![kind.as_str(), id, key])?;
        }
    }
    Ok(())
}

/// A value.
pub fn get(conn: &Connection, kind: &EntityKind, id: &str, key: &str) -> Result<Option<serde_json::Value>, TxError> {
    let text: Option<String> = conn
        .prepare_cached("SELECT value FROM volatile WHERE kind = ?1 AND id = ?2 AND key = ?3")?
        .query_row(params![kind.as_str(), id, key], |r| r.get(0))
        .optional()?;
    Ok(text.map(|t| serde_json::from_str(&t)).transpose()?)
}

/// Every value of one entity, by key.
pub fn of_entity(conn: &Connection, kind: &EntityKind, id: &str) -> Result<Vec<(String, serde_json::Value)>, TxError> {
    let mut stmt = conn.prepare_cached("SELECT key, value FROM volatile WHERE kind = ?1 AND id = ?2 ORDER BY key")?;
    let rows = stmt.query_map(params![kind.as_str(), id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (k, v) = row?;
        out.push((k, serde_json::from_str(&v)?));
    }
    Ok(out)
}
