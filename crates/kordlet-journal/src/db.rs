//! Opening databases. `open` is the only place in the workspace that creates a SQLite connection.

use std::path::Path;

use crate::backup::BackupManifest;
use crate::cas::Cas;
use crate::chain::{ChainReport, Checkpoint};
use crate::readpool::ReadPool;
use crate::writer::WriterHandle;

/// Why a journal operation failed.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// The operation is a stub.
    #[error("not built yet")]
    NotBuilt,
}

/// The event journal: one writer, many readers, a content-addressed store.
#[derive(Clone)]
pub struct Journal;

/// Options of `Journal::open`.
#[derive(Debug, Clone, Default)]
pub struct OpenOpts;

#[allow(unused)]
impl Journal {
    /// Opens the journal in a directory. Refuses network filesystems.
    pub fn open(dir: &Path, opts: OpenOpts) -> Result<Self, JournalError> {
        todo!()
    }

    /// The handle of the single writer.
    pub fn writer(&self) -> WriterHandle {
        todo!()
    }

    /// The pool of read-only connections.
    pub fn readers(&self) -> ReadPool {
        todo!()
    }

    /// The content-addressed store.
    pub fn cas(&self) -> Cas {
        todo!()
    }

    /// Verifies the hash chain, optionally against an expected checkpoint.
    pub fn verify_chain(&self, expected: Option<Checkpoint>) -> Result<ChainReport, JournalError> {
        todo!()
    }

    /// Writes an online backup with a manifest.
    pub fn backup(&self, dest: &Path) -> Result<BackupManifest, JournalError> {
        todo!()
    }
}

/// Whether a connection may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    ReadWrite,
    ReadOnly,
}

/// Pragmas of a connection; the defaults are the journal's discipline.
#[derive(Debug, Clone, Default)]
pub struct Pragmas;

/// Opens one SQLite connection with the journal's pragmas.
#[allow(unused)]
pub fn open(path: &Path, mode: Mode, pragmas: Pragmas) -> Result<rusqlite::Connection, JournalError> {
    todo!()
}
