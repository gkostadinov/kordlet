//! The transaction handle that jobs on the writer thread receive, and the projection traits.
//!
//! A `Tx` is a view of the writer's group transaction inside the job's own savepoint: everything a job does through
//! it commits with the group, or rolls back alone when the job returns an error or panics. The methods delegate to
//! the module that owns each table.

use std::cell::Cell;

use kordlet_types::{EntityDoc, EntityKind, Envelope, IdemReceipt, IndexArg, LeaseState, NewEvent, TsUs};
use rusqlite::Connection;

use crate::db::{JournalError, Shared};
use crate::readpool::ReadPool;
use crate::timers::Timer;

/// Why a transaction step failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TxError {
    /// A job panicked or an invariant broke; the job was rolled back.
    #[error("internal error")]
    Internal,
    /// The request conflicts with what is stored (an idempotency key reused with other input, a second redaction).
    #[error("conflict: {0}")]
    Conflict(String),
    /// The thing asked for does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// The request is malformed (an unknown index, a bad stream name).
    #[error("invalid: {0}")]
    Invalid(String),
    /// SQLite reported an error.
    #[error("sqlite: {0}")]
    Sqlite(String),
    /// A stored value has the wrong shape.
    #[error("corrupt: {0}")]
    Corrupt(String),
    /// The disk is full: the reserve was released and the caller should enter read-only mode.
    #[error("the disk is full")]
    DiskFull,
    /// The writer thread has stopped; the job did not run.
    #[error("the writer has stopped")]
    WriterGone,
}

impl From<rusqlite::Error> for TxError {
    fn from(e: rusqlite::Error) -> Self {
        if crate::db::is_disk_full(&e) {
            TxError::DiskFull
        } else {
            TxError::Sqlite(e.to_string())
        }
    }
}

impl From<serde_json::Error> for TxError {
    fn from(e: serde_json::Error) -> Self {
        TxError::Corrupt(e.to_string())
    }
}

/// A transaction on the writer thread.
pub struct Tx<'c> {
    conn: &'c Connection,
    shared: &'c Shared,
    appended: Vec<Envelope>,
    epoch: Cell<Option<i64>>,
}

impl<'c> Tx<'c> {
    pub(crate) fn new(conn: &'c Connection, shared: &'c Shared) -> Self {
        Tx {
            conn,
            shared,
            appended: Vec::new(),
            epoch: Cell::new(None),
        }
    }

    pub(crate) fn conn(&self) -> &'c Connection {
        self.conn
    }

    pub(crate) fn shared(&self) -> &'c Shared {
        self.shared
    }

    pub(crate) fn take_appended(&mut self) -> Vec<Envelope> {
        std::mem::take(&mut self.appended)
    }

    /// The authority epoch new events carry: the highest epoch in the `authority` table, or 0.
    pub(crate) fn epoch(&self) -> Result<i64, TxError> {
        if let Some(e) = self.epoch.get() {
            return Ok(e);
        }
        let e: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(epoch), 0) FROM authority", [], |r| r.get(0))?;
        self.epoch.set(Some(e));
        Ok(e)
    }
}

impl Tx<'_> {
    pub fn entity(&self, kind: EntityKind, id: &str) -> Result<Option<EntityDoc>, TxError> {
        crate::entities::get(self.conn, &kind, id)
    }

    pub fn put_entity(&mut self, doc: &EntityDoc) -> Result<(), TxError> {
        crate::entities::put(self.conn, &self.shared.registry, doc)
    }

    pub fn by_index(&self, index: &str, args: &[IndexArg]) -> Result<Vec<EntityDoc>, TxError> {
        crate::index::by_index(self.conn, &self.shared.registry, index, args)
    }

    /// Assigns the sequence, the v1 cursor and the chain.
    pub fn append(&mut self, events: Vec<NewEvent>, now: TsUs) -> Result<Vec<Envelope>, TxError> {
        let epoch = self.epoch()?;
        let out = crate::events::append(self.conn, events, now, epoch)?;
        self.appended.extend(out.iter().cloned());
        Ok(out)
    }

    pub fn idem(&self, scope: &str, key: &str) -> Result<Option<IdemReceipt>, TxError> {
        crate::idempotency::get(self.conn, scope, key)
    }

    pub fn put_idem(
        &mut self,
        scope: &str,
        key: &str,
        digest: &[u8],
        response: &str,
        expires: Option<TsUs>,
    ) -> Result<(), TxError> {
        crate::idempotency::put(self.conn, scope, key, digest, response, expires)
    }

    pub fn timer_set(&mut self, t: Timer) -> Result<(), TxError> {
        crate::timers::set(self.conn, &t)
    }

    pub fn timer_cancel(&mut self, id: &str) -> Result<(), TxError> {
        crate::timers::cancel(self.conn, id)
    }

    /// Timers due at `now` that have not fired, earliest first.
    pub fn timers_due(&self, now: TsUs) -> Result<Vec<Timer>, TxError> {
        crate::timers::due(self.conn, now)
    }

    /// Marks a timer as fired by the event at `seq`; it is no longer due.
    pub fn timer_fired(&mut self, id: &str, seq: i64) -> Result<(), TxError> {
        crate::timers::mark_fired(self.conn, id, seq)
    }

    pub fn setting(&self, key: &str) -> Result<Option<serde_json::Value>, TxError> {
        crate::settings::get(self.conn, key)
    }

    pub fn put_setting(&mut self, key: &str, value: &serde_json::Value) -> Result<(), TxError> {
        crate::settings::put(self.conn, key, value)
    }

    pub fn lease(&self, step: &str) -> Result<Option<LeaseState>, TxError> {
        crate::lease_state::get(self.conn, step)
    }

    pub fn lease_put(&mut self, l: &LeaseState) -> Result<(), TxError> {
        crate::lease_state::put(self.conn, l)
    }

    pub fn lease_drop(&mut self, step: &str, attempt: i64) -> Result<(), TxError> {
        crate::lease_state::drop_lease(self.conn, step, attempt)
    }

    /// Every stored lease, by step and attempt.
    pub fn leases(&self) -> Result<Vec<LeaseState>, TxError> {
        crate::lease_state::all(self.conn)
    }

    pub fn seen_put(&mut self, worker: &str, at: TsUs, telemetry: &str) -> Result<(), TxError> {
        crate::lease_state::seen_put(self.conn, worker, at, telemetry)
    }

    /// A worker's last contact and telemetry.
    pub fn seen(&self, worker: &str) -> Result<Option<(TsUs, String)>, TxError> {
        crate::lease_state::seen(self.conn, worker)
    }

    pub fn volatile_put(
        &mut self,
        kind: EntityKind,
        id: &str,
        key: &str,
        value: Option<&serde_json::Value>,
    ) -> Result<(), TxError> {
        crate::volatile::put(self.conn, &kind, id, key, value)
    }

    /// A non-journaled value (a throttle stamp, a poll counter).
    pub fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Result<Option<serde_json::Value>, TxError> {
        crate::volatile::get(self.conn, &kind, id, key)
    }

    /// Replaces one payload with the tombstone and appends `system.event_redacted`.
    pub fn redact_event(&mut self, seq: i64, reason: &str, by: &str, now: TsUs) -> Result<Envelope, TxError> {
        let e = crate::redact::redact(self, seq, reason, by, now)?;
        self.appended.push(e.clone());
        Ok(e)
    }

    /// Events committed or appended in this transaction after `after_seq`, oldest first, at most `limit`.
    pub fn events_after(&self, after_seq: i64, limit: usize) -> Result<Vec<Envelope>, TxError> {
        crate::events::after(self.conn, after_seq, limit)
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
