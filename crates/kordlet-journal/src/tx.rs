//! The transaction handle that jobs on the writer thread receive, and the projection traits.

use std::marker::PhantomData;

use kordlet_types::{EntityDoc, EntityKind, Envelope, IdemReceipt, IndexArg, LeaseState, NewEvent, TsUs};

use crate::db::JournalError;
use crate::readpool::ReadPool;
use crate::timers::Timer;

/// Why a transaction step failed.
#[derive(Debug, thiserror::Error)]
pub enum TxError {
    /// A job panicked or an invariant broke; the job was rolled back.
    #[error("internal error")]
    Internal,
    /// The operation is a stub.
    #[error("not built yet")]
    NotBuilt,
}

/// A transaction on the writer thread.
pub struct Tx<'c> {
    _conn: PhantomData<&'c ()>,
}

#[allow(unused)]
impl Tx<'_> {
    pub fn entity(&self, kind: EntityKind, id: &str) -> Result<Option<EntityDoc>, TxError> {
        todo!()
    }
    pub fn put_entity(&mut self, doc: &EntityDoc) -> Result<(), TxError> {
        todo!()
    }
    pub fn by_index(&self, index: &str, args: &[IndexArg]) -> Result<Vec<EntityDoc>, TxError> {
        todo!()
    }
    /// Assigns the sequence, the v1 cursor and the chain.
    pub fn append(&mut self, events: Vec<NewEvent>, now: TsUs) -> Result<Vec<Envelope>, TxError> {
        todo!()
    }
    pub fn idem(&self, scope: &str, key: &str) -> Result<Option<IdemReceipt>, TxError> {
        todo!()
    }
    pub fn put_idem(
        &mut self,
        scope: &str,
        key: &str,
        digest: &[u8],
        response: &str,
        expires: Option<TsUs>,
    ) -> Result<(), TxError> {
        todo!()
    }
    pub fn timer_set(&mut self, t: Timer) -> Result<(), TxError> {
        todo!()
    }
    pub fn timer_cancel(&mut self, id: &str) -> Result<(), TxError> {
        todo!()
    }
    pub fn setting(&self, key: &str) -> Result<Option<serde_json::Value>, TxError> {
        todo!()
    }
    pub fn put_setting(&mut self, key: &str, value: &serde_json::Value) -> Result<(), TxError> {
        todo!()
    }
    pub fn lease(&self, step: &str) -> Result<Option<LeaseState>, TxError> {
        todo!()
    }
    pub fn lease_put(&mut self, l: &LeaseState) -> Result<(), TxError> {
        todo!()
    }
    pub fn lease_drop(&mut self, step: &str, attempt: i64) -> Result<(), TxError> {
        todo!()
    }
    pub fn seen_put(&mut self, worker: &str, at: TsUs, telemetry: &str) -> Result<(), TxError> {
        todo!()
    }
    pub fn volatile_put(
        &mut self,
        kind: EntityKind,
        id: &str,
        key: &str,
        value: Option<&serde_json::Value>,
    ) -> Result<(), TxError> {
        todo!()
    }
    /// Replaces one payload with the tombstone and appends `system.event_redacted`.
    pub fn redact_event(&mut self, seq: i64, reason: &str, by: &str, now: TsUs) -> Result<Envelope, TxError> {
        todo!()
    }
}

/// A projection that writes inside the writer's transaction.
pub trait Projection: Send {
    fn name(&self) -> &'static str;
    fn apply(&mut self, tx: &mut Tx<'_>, e: &Envelope) -> Result<(), TxError>;
}

/// A projection with its own database, such as the v1 mirror.
pub trait AsyncProjection: Send {
    fn name(&self) -> &'static str;
    fn watermark(&self) -> Result<i64, JournalError>;
    /// Commits its rows and its new watermark together.
    fn apply_batch(&mut self, events: &[Envelope], read: &ReadPool) -> Result<i64, JournalError>;
}
