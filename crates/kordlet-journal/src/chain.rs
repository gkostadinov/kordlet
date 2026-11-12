//! The hash chain over the canonical envelope.
//!
//! Each row's `hash` is SHA-256 over its canonical header, which includes `payload_sha256` and the previous row's
//! hash (`kordlet_types::event`). The writer records the newest `seq:hash` as `meta.chain_head` with every group
//! commit and, when the caller passed a key, an HMAC-SHA256 of it as `meta.chain_head_mac`. The database never
//! holds that key.
//!
//! [`verify`] walks every row and checks: sequence numbers rise by one; each `prev_hash` is the previous `hash`;
//! each `hash` matches the header; each payload matches its kept digest, or is a redaction tombstone that a later
//! `system.event_redacted` row audits with the same digest; the newest row is the recorded head (so a removed tail
//! is found); the head's HMAC when a key is given; and an expected checkpoint exported off the machine. This shows
//! that a row was changed or removed, not who did it.

use hmac::{Hmac, Mac};
use kordlet_types::event::{GENESIS_PREV_HASH, is_tombstone};
use kordlet_types::hash::{digest_from_hex, to_hex};
use rusqlite::Connection;
use sha2::Sha256;

use crate::db::{JournalError, meta_get, meta_put};
use crate::events::{COLUMNS, read_row};
use crate::tx::TxError;

/// The `meta` key of the recorded chain head (`<seq>:<hex hash>`).
pub const HEAD_KEY: &str = "chain_head";
/// The `meta` key of the head's HMAC (32 bytes).
pub const HEAD_MAC_KEY: &str = "chain_head_mac";
/// The domain string of the head HMAC.
const MAC_DOMAIN: &[u8] = b"kordlet/chain-head/v1\n";

/// A point of the chain: a sequence number and its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub seq: i64,
    pub hash: [u8; 32],
}

impl Checkpoint {
    /// The exported text form `<seq>:<hex>`.
    pub fn to_text(&self) -> String {
        format!("{}:{}", self.seq, to_hex(&self.hash))
    }

    /// Parses `<seq>:<hex>`.
    pub fn parse(text: &str) -> Option<Checkpoint> {
        let (seq, hash) = text.trim().split_once(':')?;
        Some(Checkpoint {
            seq: seq.parse().ok()?,
            hash: digest_from_hex(hash)?,
        })
    }
}

/// What the head's HMAC check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadMac {
    /// The recorded head carries a valid HMAC under the given key.
    Valid,
    /// No key was given, so the HMAC was not checked.
    NotChecked,
    /// The journal is empty; there is no head to sign.
    Empty,
}

/// The result of verifying the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainReport {
    /// Rows checked.
    pub rows: i64,
    /// Rows whose payload is an audited redaction tombstone.
    pub redacted: i64,
    /// The newest row.
    pub head: Option<Checkpoint>,
    /// The head HMAC check.
    pub head_mac: HeadMac,
}

/// The HMAC-SHA256 of a checkpoint under a key.
pub fn head_mac(key: &[u8], head: &Checkpoint) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(MAC_DOMAIN);
    mac.update(head.to_text().as_bytes());
    mac.finalize().into_bytes().into()
}

/// Records the head (and its HMAC when a key is given). Called by the writer inside the group transaction.
pub(crate) fn record_head(conn: &Connection, key: Option<&[u8]>) -> Result<(), TxError> {
    let (seq, hash) = crate::events::head(conn)?;
    if seq == 0 {
        return Ok(());
    }
    let head = Checkpoint { seq, hash };
    meta_put(conn, HEAD_KEY, head.to_text().as_bytes())?;
    if let Some(key) = key {
        meta_put(conn, HEAD_MAC_KEY, &head_mac(key, &head))?;
    }
    Ok(())
}

fn broken(seq: i64, reason: impl Into<String>) -> JournalError {
    JournalError::ChainBroken {
        seq,
        reason: reason.into(),
    }
}

/// Verifies the whole chain on a connection (see the module documentation).
pub fn verify(
    conn: &Connection,
    expected: Option<&Checkpoint>,
    key: Option<&[u8]>,
) -> Result<ChainReport, JournalError> {
    // One read transaction, so the walk and the recorded head are one snapshot.
    conn.execute_batch("BEGIN")?;
    let result = verify_in(conn, expected, key);
    let _ = conn.execute_batch("COMMIT");
    result
}

fn verify_in(
    conn: &Connection,
    expected: Option<&Checkpoint>,
    key: Option<&[u8]>,
) -> Result<ChainReport, JournalError> {
    let mut stmt = conn.prepare(&format!("SELECT {COLUMNS} FROM events ORDER BY seq"))?;
    let mut rows = stmt.query([])?;
    let mut prev_seq = 0i64;
    let mut prev_hash = GENESIS_PREV_HASH;
    let mut count = 0i64;
    let mut tombstones: Vec<(i64, Vec<u8>)> = Vec::new();
    let mut audits: Vec<(i64, String)> = Vec::new();
    let mut expected_seen = expected.is_none();
    while let Some(row) = rows.next()? {
        let raw = read_row(row)?;
        let seq = raw.seq;
        if seq != prev_seq + 1 {
            return Err(broken(seq, format!("expected sequence {}", prev_seq + 1)));
        }
        if raw.prev_hash.as_slice() != prev_hash.as_slice() {
            return Err(broken(seq, "prev_hash is not the previous row's hash"));
        }
        let text_ok = raw.payload_text_ok();
        let kind = raw.kind.clone();
        let kept = raw.payload_sha256.clone();
        let env = raw.envelope().map_err(|e| broken(seq, e.to_string()))?;
        if !env.hash_ok() {
            return Err(broken(seq, "hash does not match the envelope"));
        }
        if !text_ok {
            if is_tombstone(&env.payload) {
                tombstones.push((seq, kept));
            } else {
                return Err(broken(seq, "payload does not match its digest"));
            }
        }
        if kind == "system.event_redacted"
            && text_ok
            && let (Some(s), Some(h)) = (
                env.payload.get("seq").and_then(|v| v.as_i64()),
                env.payload.get("payload_sha256").and_then(|v| v.as_str()),
            )
        {
            audits.push((s, h.to_string()));
        }
        if let Some(cp) = expected
            && cp.seq == seq
        {
            if cp.hash != env.hash {
                return Err(broken(seq, "the row does not match the expected checkpoint"));
            }
            expected_seen = true;
        }
        prev_seq = seq;
        prev_hash = env.hash;
        count += 1;
    }
    drop(rows);
    for (seq, kept) in &tombstones {
        let hex = to_hex(kept);
        if !audits.iter().any(|(s, h)| s == seq && *h == hex) {
            return Err(broken(*seq, "a tombstone has no system.event_redacted audit"));
        }
    }
    if !expected_seen {
        return Err(broken(
            expected.map_or(0, |c| c.seq),
            "the expected checkpoint is beyond the end of the journal",
        ));
    }
    let head = (count > 0).then_some(Checkpoint {
        seq: prev_seq,
        hash: prev_hash,
    });
    let recorded = meta_get(conn, HEAD_KEY)?
        .map(|v| String::from_utf8(v).ok().and_then(|t| Checkpoint::parse(&t)))
        .map(|c| c.ok_or_else(|| broken(prev_seq, "the recorded head is unreadable")))
        .transpose()?;
    match (&recorded, &head) {
        (Some(r), Some(h)) if r != h => {
            return Err(broken(
                r.seq,
                if r.seq > h.seq {
                    "rows after the recorded head are missing"
                } else {
                    "the recorded head does not match the newest row"
                },
            ));
        }
        (Some(r), None) => return Err(broken(r.seq, "the journal is empty but a head was recorded")),
        (None, Some(h)) => return Err(broken(h.seq, "no head was recorded")),
        _ => {}
    }
    let head_mac_state = match (&head, key) {
        (None, _) => HeadMac::Empty,
        (Some(_), None) => HeadMac::NotChecked,
        (Some(h), Some(key)) => {
            let stored = meta_get(conn, HEAD_MAC_KEY)?.ok_or_else(|| broken(h.seq, "the head has no HMAC"))?;
            let want = head_mac(key, h);
            if !bool::from(subtle::ConstantTimeEq::ct_eq(stored.as_slice(), want.as_slice())) {
                return Err(broken(h.seq, "the head HMAC does not verify"));
            }
            HeadMac::Valid
        }
    };
    Ok(ChainReport {
        rows: count,
        redacted: tombstones.len() as i64,
        head,
        head_mac: head_mac_state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_text_round_trip() {
        let c = Checkpoint { seq: 42, hash: [7; 32] };
        assert_eq!(Checkpoint::parse(&c.to_text()), Some(c));
        assert_eq!(Checkpoint::parse("x:y"), None);
    }

    #[test]
    fn mac_depends_on_key_and_head() {
        let c = Checkpoint { seq: 1, hash: [1; 32] };
        let d = Checkpoint { seq: 2, hash: [1; 32] };
        assert_ne!(head_mac(b"k1", &c), head_mac(b"k2", &c));
        assert_ne!(head_mac(b"k1", &c), head_mac(b"k1", &d));
        assert_eq!(head_mac(b"k1", &c), head_mac(b"k1", &c));
    }
}
