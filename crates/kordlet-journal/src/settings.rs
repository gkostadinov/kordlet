//! Controller settings: JSON values by key, as v1's `settings` table holds them. Written in the transaction of the
//! command that changes them; the command's events record the change.

use rusqlite::{Connection, OptionalExtension, params};

use crate::tx::TxError;

/// The setting that keeps the compatibility window open; nothing is pruned while it is true.
pub const COMPAT_WINDOW_OPEN: &str = "compat_window_open";

/// A setting's value.
pub fn get(conn: &Connection, key: &str) -> Result<Option<serde_json::Value>, TxError> {
    let text: Option<String> = conn
        .prepare_cached("SELECT value FROM settings WHERE key = ?1")?
        .query_row(params![key], |r| r.get(0))
        .optional()?;
    Ok(text.map(|t| serde_json::from_str(&t)).transpose()?)
}

/// Sets a setting.
pub fn put(conn: &Connection, key: &str, value: &serde_json::Value) -> Result<(), TxError> {
    if key.is_empty() || key.len() > 128 {
        return Err(TxError::Invalid("a setting key has 1 to 128 bytes".into()));
    }
    conn.prepare_cached(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )?
    .execute(params![key, kordlet_types::canonical::canonical_string(value)])?;
    Ok(())
}

/// Removes a setting.
pub fn delete(conn: &Connection, key: &str) -> Result<(), TxError> {
    conn.prepare_cached("DELETE FROM settings WHERE key = ?1")?
        .execute(params![key])?;
    Ok(())
}
