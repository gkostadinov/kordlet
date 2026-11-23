//! Controller settings: JSON values by key, as v1's `settings` table holds them. Written in the transaction of the
//! command that changes them; the command's events record the change.

use rusqlite::{Connection, OptionalExtension, params};

use crate::tx::TxError;

/// The setting that keeps the compatibility window open; nothing is pruned while it is true. `false` is the owner's
/// closing of the window; without the setting, the window is open once v1's data was imported ([`V1_IMPORTED`]).
pub const COMPAT_WINDOW_OPEN: &str = "compat_window_open";

/// Whether the owner closed the compatibility window: `compat_window_open` holds `false`, which only the owner's
/// `kordlet admin compat close` writes, together with its `system.compat_window_closed` event. Nothing else counts as
/// closed (an absent setting is open on a journal with v1 data, and a journal without any has no window to close), so
/// what P11-05 stops at the close (the v1 mirror, the plaintext lease-token vault, the handback) stays as it was
/// until the owner's explicit `false`.
pub fn compat_window_closed(value: Option<&serde_json::Value>) -> bool {
    value == Some(&serde_json::Value::Bool(false))
}

/// [`compat_window_closed`] read from a journal's read pool.
pub fn window_closed(read: &crate::ReadPool) -> Result<bool, crate::JournalError> {
    Ok(compat_window_closed(read.setting(COMPAT_WINDOW_OPEN)?.as_ref()))
}

/// The setting a v1 import (the flip) leaves: the import's manifest (`kordlet_compat_v1::manifest::MANIFEST_KEY`).
pub const V1_IMPORTED: &str = "v1.import.manifest";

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_owners_explicit_false_closes_the_compat_window() {
        assert!(compat_window_closed(Some(&json!(false))));
        for open in [
            None,
            Some(json!(true)),
            Some(json!("false")),
            Some(json!(0)),
            Some(json!(null)),
        ] {
            assert!(!compat_window_closed(open.as_ref()), "{open:?}");
        }
    }
}
