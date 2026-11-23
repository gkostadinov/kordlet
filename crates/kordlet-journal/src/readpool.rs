//! Read-only connections on blocking threads.
//!
//! Reads never take the writer: each call borrows a read-only WAL connection from the pool (opening one when none
//! is idle) and sees the last committed state. The calls block; async callers run them on a blocking thread
//! (`tokio::task::spawn_blocking`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kordlet_types::{EntityDoc, EntityKind, Envelope, IdemReceipt, IndexArg, LeaseState, TsUs};
use rusqlite::{Connection, OptionalExtension as _};

use crate::chain::Checkpoint;
use crate::db::{JournalError, Mode, Pragmas};
use crate::index::Registry;
use crate::timers::Timer;

struct PoolInner {
    path: PathBuf,
    pragmas: Pragmas,
    registry: Arc<Registry>,
    idle: Mutex<Vec<Connection>>,
    keep: usize,
}

/// A pool of read-only connections.
#[derive(Clone)]
pub struct ReadPool {
    inner: Arc<PoolInner>,
}

impl std::fmt::Debug for ReadPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadPool").finish_non_exhaustive()
    }
}

impl ReadPool {
    /// A pool over one database file, keeping at most `keep` idle connections.
    pub fn new(path: PathBuf, pragmas: Pragmas, registry: Arc<Registry>, keep: usize) -> Self {
        ReadPool {
            inner: Arc::new(PoolInner {
                path,
                pragmas,
                registry,
                idle: Mutex::new(Vec::new()),
                keep,
            }),
        }
    }

    /// Runs `f` on a read-only connection.
    pub fn with<R>(&self, f: impl FnOnce(&Connection) -> Result<R, JournalError>) -> Result<R, JournalError> {
        let conn = {
            let mut idle = self.inner.idle.lock().unwrap_or_else(|p| p.into_inner());
            idle.pop()
        };
        let conn = match conn {
            Some(c) => c,
            None => crate::db::open(&self.inner.path, Mode::ReadOnly, self.inner.pragmas.clone())?,
        };
        let result = f(&conn);
        if !conn.is_autocommit() {
            // A reader left a transaction open; do not hand the connection on.
            return result;
        }
        let mut idle = self.inner.idle.lock().unwrap_or_else(|p| p.into_inner());
        if idle.len() < self.inner.keep {
            idle.push(conn);
        }
        result
    }

    /// Events after `after_seq`, oldest first, at most `limit`.
    pub fn events_after(&self, after_seq: i64, limit: usize) -> Result<Vec<Envelope>, JournalError> {
        self.with(|c| Ok(crate::events::after(c, after_seq, limit)?))
    }

    /// v1-visible events after a v1 cursor, in cursor order.
    pub fn events_after_v1(&self, after_cursor: i64, limit: usize) -> Result<Vec<Envelope>, JournalError> {
        self.with(|c| Ok(crate::events::after_v1(c, after_cursor, limit)?))
    }

    /// The event at `seq`.
    pub fn event(&self, seq: i64) -> Result<Option<Envelope>, JournalError> {
        self.with(|c| Ok(crate::events::at(c, seq)?.map(|r| r.envelope()).transpose()?))
    }

    /// The newest row's checkpoint, if any.
    pub fn head(&self) -> Result<Option<Checkpoint>, JournalError> {
        self.with(|c| {
            let (seq, hash) = crate::events::head(c)?;
            Ok((seq > 0).then_some(Checkpoint { seq, hash }))
        })
    }

    /// One entity document.
    pub fn entity(&self, kind: EntityKind, id: &str) -> Result<Option<EntityDoc>, JournalError> {
        self.with(|c| Ok(crate::entities::get(c, &kind, id)?))
    }

    /// Every document of a kind, in insertion order.
    pub fn entities_of(&self, kind: EntityKind) -> Result<Vec<EntityDoc>, JournalError> {
        self.with(|c| Ok(crate::entities::of_kind(c, &kind)?))
    }

    /// Every document, ordered by kind and id.
    pub fn all_entities(&self) -> Result<Vec<EntityDoc>, JournalError> {
        self.with(|c| Ok(crate::entities::all(c)?))
    }

    /// Documents by a declared index.
    pub fn by_index(&self, index: &str, args: &[IndexArg]) -> Result<Vec<EntityDoc>, JournalError> {
        let registry = self.inner.registry.clone();
        self.with(|c| Ok(crate::index::by_index(c, &registry, index, args)?))
    }

    /// A setting.
    pub fn setting(&self, key: &str) -> Result<Option<serde_json::Value>, JournalError> {
        self.with(|c| Ok(crate::settings::get(c, key)?))
    }

    /// An idempotency receipt.
    pub fn idem(&self, scope: &str, key: &str) -> Result<Option<IdemReceipt>, JournalError> {
        self.with(|c| Ok(crate::idempotency::get(c, scope, key)?))
    }

    /// Timers due at `now` that have not fired.
    pub fn due_timers(&self, now: TsUs) -> Result<Vec<Timer>, JournalError> {
        self.with(|c| Ok(crate::timers::due(c, now)?))
    }

    /// The earliest due time of a timer that has not fired.
    pub fn next_timer(&self) -> Result<Option<TsUs>, JournalError> {
        self.with(|c| Ok(crate::timers::next_due(c)?))
    }

    /// The newest lease of a step.
    pub fn lease(&self, step: &str) -> Result<Option<LeaseState>, JournalError> {
        self.with(|c| Ok(crate::lease_state::get(c, step)?))
    }

    /// Every stored lease.
    pub fn leases(&self) -> Result<Vec<LeaseState>, JournalError> {
        self.with(|c| Ok(crate::lease_state::all(c)?))
    }

    /// A worker's last contact and telemetry.
    pub fn worker_seen(&self, worker: &str) -> Result<Option<(TsUs, String)>, JournalError> {
        self.with(|c| Ok(crate::lease_state::seen(c, worker)?))
    }

    /// The authority epoch of the newest commit (0 before any authority was taken).
    pub fn epoch(&self) -> Result<i64, JournalError> {
        self.with(|c| Ok(crate::tx::current_epoch(c)?))
    }

    /// The controller's last-alive time.
    pub fn last_alive(&self) -> Result<Option<TsUs>, JournalError> {
        self.with(|c| Ok(crate::lease_state::last_alive(c)?))
    }

    /// A non-journaled value.
    pub fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Result<Option<serde_json::Value>, JournalError> {
        self.with(|c| Ok(crate::volatile::get(c, &kind, id, key)?))
    }

    /// The latest authority epoch, when it was acquired, and whether it is still held (not released); `None` before
    /// any authority was taken.
    pub fn latest_authority(&self) -> Result<Option<(i64, TsUs, bool)>, JournalError> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT epoch, coalesce(acquired_us, 0), released_us IS NULL FROM authority ORDER BY epoch DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, TsUs(r.get(1)?), r.get(2)?)),
            )
            .optional()?)
        })
    }

    /// The commit time and sequence of the newest event of `kind` (through the `events_type` index).
    pub fn newest_of_kind(&self, kind: &str) -> Result<Option<(TsUs, i64)>, JournalError> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT ts_us, seq FROM events WHERE type = ?1 ORDER BY seq DESC LIMIT 1",
                [kind],
                |r| Ok((TsUs(r.get(0)?), r.get(1)?)),
            )
            .optional()?)
        })
    }
}
