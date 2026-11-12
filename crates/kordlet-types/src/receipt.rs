//! Receipts and non-journaled state shared by the journal and the domain.
//!
//! Contract note: declared here because both the journal (which stores them) and the domain (whose `View`
//! returns them) need the types and neither depends on the other.

use crate::time::TsUs;

/// What an idempotency key resolved to the first time it was used.
#[derive(Debug, Clone, PartialEq)]
pub struct IdemReceipt {
    pub digest: Vec<u8>,
    pub response: String,
    pub expires: Option<TsUs>,
}

/// A lease: stored by the writer, never journaled.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseState {
    pub step: String,
    pub attempt: i64,
    pub token_hash: Vec<u8>,
    pub lease_until_us: u64,
    pub last_beat_us: u64,
}
