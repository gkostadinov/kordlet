//! Idempotency receipts, ported from v1's `submissions` table (`swarmhub/controller.py:216-308`).
//!
//! A receipt is keyed by a scope and the SHA-256 of the caller's key, so keys of any length are stored at a fixed
//! size and never as text. It keeps the digest of the input the key was first used with and the response given.
//! Using a key again with the same digest is a replay (the stored response stands); with another digest it is a
//! conflict, as in v1 ("Idempotency key was already used with different input"). Receipts are written in the same
//! transaction as the events of their command, and `seq` records the journal head at that moment.

use kordlet_types::{IdemReceipt, TsUs, sha256};
use rusqlite::{Connection, OptionalExtension, params};

use crate::tx::TxError;

/// The error text of a key reused with different input, as v1 words it.
pub const CONFLICT_TEXT: &str = "Idempotency key was already used with different input";

/// Longest scope accepted.
pub const MAX_SCOPE: usize = 64;

fn key_hash(key: &str) -> [u8; 32] {
    sha256(key.as_bytes())
}

fn check_scope(scope: &str) -> Result<(), TxError> {
    if scope.is_empty() || scope.len() > MAX_SCOPE {
        return Err(TxError::Invalid("an idempotency scope has 1 to 64 bytes".into()));
    }
    Ok(())
}

/// The receipt of a key in a scope, if it was used.
pub fn get(conn: &Connection, scope: &str, key: &str) -> Result<Option<IdemReceipt>, TxError> {
    let row: Option<(Vec<u8>, String, Option<i64>)> = conn
        .query_row(
            "SELECT digest, response, expires_us FROM idempotency WHERE scope = ?1 AND key_hash = ?2",
            params![scope, key_hash(key).as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(row.map(|(digest, response, expires)| IdemReceipt {
        digest,
        response,
        expires: expires.map(TsUs),
    }))
}

/// Records a key's first use. The same key with the same digest is a no-op that keeps the first response; with
/// another digest it is `TxError::Conflict`.
pub fn put(
    conn: &Connection,
    scope: &str,
    key: &str,
    digest: &[u8],
    response: &str,
    expires: Option<TsUs>,
) -> Result<(), TxError> {
    check_scope(scope)?;
    if key.is_empty() {
        return Err(TxError::Invalid("an idempotency key is empty".into()));
    }
    if let Some(prior) = get(conn, scope, key)? {
        if prior.digest.as_slice() == digest {
            return Ok(());
        }
        return Err(TxError::Conflict(CONFLICT_TEXT.into()));
    }
    let (seq, _) = crate::events::head(conn)?;
    conn.execute(
        "INSERT INTO idempotency (scope, key_hash, digest, response, seq, expires_us) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            scope,
            key_hash(key).as_slice(),
            digest,
            response,
            seq,
            expires.map(|t| t.0)
        ],
    )?;
    Ok(())
}

/// Checks a key before a command runs: `Ok(None)` when unused, `Ok(Some(receipt))` for a replay with the same
/// digest, `Conflict` for another digest.
pub fn check(conn: &Connection, scope: &str, key: &str, digest: &[u8]) -> Result<Option<IdemReceipt>, TxError> {
    match get(conn, scope, key)? {
        None => Ok(None),
        Some(r) if r.digest.as_slice() == digest => Ok(Some(r)),
        Some(_) => Err(TxError::Conflict(CONFLICT_TEXT.into())),
    }
}

/// Removes receipts whose expiry is before `now`; returns how many. Receipts without expiry stay forever. The
/// caller checks the retention policy first (nothing is pruned while the compat window is open).
pub fn purge_expired(conn: &Connection, now: TsUs) -> Result<usize, TxError> {
    Ok(conn.execute(
        "DELETE FROM idempotency WHERE expires_us IS NOT NULL AND expires_us < ?1",
        params![now.0],
    )?)
}
