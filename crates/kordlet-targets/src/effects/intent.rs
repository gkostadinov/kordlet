//! Intent records (`ARCHITECTURE.md` 8.5, P8-02). A frozen safety surface (F4).
//!
//! Before an effect starts, the custody process creates its intent record with an exclusive create, named by the
//! permit's nonce, in a private directory. An existing record means "inspect, do not start again": the effect may
//! have happened, and the answer is an observation, never a second attempt. The record is finished with the outcome
//! receipt's id. The set of records is also the persisted used-nonce set: a replayed permit finds its record.

use std::io::Write;
use std::path::{Path, PathBuf};

/// The intent records of one custody process.
#[derive(Debug, Clone)]
pub struct IntentStore {
    dir: PathBuf,
}

/// Why an intent could not be created.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum IntentError {
    #[error("an intent for this permit exists: inspect, do not start again")]
    Exists,
    #[error("the nonce is not a plain token")]
    Nonce,
    #[error("the intent store: {0:?}")]
    Io(std::io::ErrorKind),
}

fn nonce_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 128 && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

impl IntentStore {
    /// The store under `dir` (created 0700).
    pub fn open(dir: &Path) -> Result<IntentStore, IntentError> {
        std::fs::create_dir_all(dir).map_err(|e| IntentError::Io(e.kind()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| IntentError::Io(e.kind()))?;
        }
        Ok(IntentStore { dir: dir.to_path_buf() })
    }

    fn path(&self, nonce: &str) -> PathBuf {
        self.dir.join(format!("{nonce}.intent"))
    }

    /// Creates the intent of the permit with `nonce`, exclusively; `record` is what is about to run.
    pub fn create(&self, nonce: &str, record: &serde_json::Value) -> Result<(), IntentError> {
        if !nonce_ok(nonce) {
            return Err(IntentError::Nonce);
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path(nonce))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => IntentError::Exists,
                k => IntentError::Io(k),
            })?;
        f.write_all(record.to_string().as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| IntentError::Io(e.kind()))?;
        // The record must survive a power loss, or the nonce could be spent twice.
        #[cfg(unix)]
        std::fs::File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| IntentError::Io(e.kind()))?;
        Ok(())
    }

    /// Whether an intent exists for `nonce`.
    pub fn exists(&self, nonce: &str) -> bool {
        nonce_ok(nonce) && self.path(nonce).exists()
    }

    /// Finishes an intent with its outcome (the receipt id), keeping the record.
    pub fn finish(&self, nonce: &str, receipt_id: &str) -> Result<(), IntentError> {
        if !nonce_ok(nonce) {
            return Err(IntentError::Nonce);
        }
        let done = self.dir.join(format!("{nonce}.done"));
        std::fs::write(done, receipt_id).map_err(|e| IntentError::Io(e.kind()))
    }

    /// The outcome receipt of a finished intent.
    pub fn outcome(&self, nonce: &str) -> Option<String> {
        nonce_ok(nonce)
            .then(|| std::fs::read_to_string(self.dir.join(format!("{nonce}.done"))).ok())
            .flatten()
    }
}
