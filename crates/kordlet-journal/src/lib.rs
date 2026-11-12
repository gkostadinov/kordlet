//! SQLite discipline, the single writer, the hash-chained event journal, entity documents, projections, idempotency, timers, migrations, backup and the content-addressed store.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod backup;
pub mod cas;
pub mod chain;
pub mod db;
pub mod entities;
pub mod events;
pub mod idempotency;
pub mod index;
pub mod lease_state;
pub mod migrate;
pub mod readpool;
pub mod redact;
pub mod reserve;
pub mod retention;
pub mod settings;
pub mod timers;
pub mod transcript;
pub mod tx;
pub mod volatile;
pub mod writer;

pub use backup::BackupManifest;
pub use cas::Cas;
pub use chain::{ChainReport, Checkpoint};
pub use db::{Journal, JournalError, OpenOpts};
pub use readpool::ReadPool;
pub use timers::Timer;
pub use tx::{AsyncProjection, Projection, Tx, TxError};
pub use writer::{Committed, Ticket, WriterHandle};
