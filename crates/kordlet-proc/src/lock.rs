//! One lock per state directory.

use std::path::Path;

/// Another process holds the state lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockBusy;

/// Holds the lock of a state directory until dropped.
pub struct StateLock;

impl StateLock {
    /// Takes the lock or fails fast.
    #[allow(unused)]
    pub fn acquire(dir: &Path) -> Result<Self, LockBusy> {
        todo!()
    }
}
