//! Audited redaction (`ARCHITECTURE.md` 3.4, D43): one payload is replaced by a tombstone
//! (`{"redacted": true, "reason", "at", "by"}`) in the same transaction as a `system.event_redacted` event that names
//! the sequence number and the kept payload hash. The chain covers `payload_sha256`, not the text, so verification
//! still passes, and the verifier requires the audit event for every tombstone.
//!
//! The append-only trigger allows the update only while `meta.redact_gate` names the row; this module opens the
//! gate, replaces the payload and closes the gate, all inside the caller's transaction.

use kordlet_types::event::{is_tombstone, tombstone};
use kordlet_types::events::system::{EventRedacted, SystemEvent};
use kordlet_types::hash::to_hex;
use kordlet_types::{Envelope, Event, NewEvent, TsUs};
use rusqlite::params;

use crate::db::{meta_delete, meta_put};
use crate::events::REDACT_GATE;
use crate::tx::{Tx, TxError};

/// The stream audit events of redactions go to.
pub const REDACTION_STREAM: &str = "system:redaction";

/// Replaces the payload of the event at `seq` with a tombstone and appends the audit event.
pub(crate) fn redact(tx: &Tx<'_>, seq: i64, reason: &str, by: &str, now: TsUs) -> Result<Envelope, TxError> {
    if reason.trim().is_empty() || by.trim().is_empty() {
        return Err(TxError::Invalid("a redaction needs a reason and an actor".into()));
    }
    let conn = tx.conn();
    let row = crate::events::at(conn, seq)?.ok_or_else(|| TxError::NotFound(format!("event {seq}")))?;
    if row.kind == "system.event_redacted" {
        return Err(TxError::Invalid("a redaction audit event cannot be redacted".into()));
    }
    let current: serde_json::Value = serde_json::from_str(&row.payload)?;
    if !row.payload_text_ok() && is_tombstone(&current) {
        return Err(TxError::Conflict(format!("event {seq} is already redacted")));
    }
    let kept = to_hex(&row.payload_sha256);
    let text = kordlet_types::canonical::canonical_string(&tombstone(reason, now, by));
    meta_put(conn, REDACT_GATE, seq.to_string().as_bytes())?;
    let updated = conn.execute("UPDATE events SET payload = ?2 WHERE seq = ?1", params![seq, text]);
    meta_delete(conn, REDACT_GATE)?;
    if updated? != 1 {
        return Err(TxError::Internal);
    }
    let audit = NewEvent {
        stream: REDACTION_STREAM.into(),
        event: Event::System(SystemEvent::EventRedacted(EventRedacted {
            seq,
            payload_sha256: kept,
            reason: reason.into(),
            by: by.into(),
        })),
        actor: by.into(),
        cause: Some(row.id),
        corr: None,
    };
    let epoch = tx.epoch()?;
    let mut out = crate::events::append(conn, vec![audit], now, epoch)?;
    out.pop().ok_or(TxError::Internal)
}
