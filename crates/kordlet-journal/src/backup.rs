//! Online backups with a manifest (ported from `swarmhub/portable.py:17-147`, without pausing admission).
//!
//! The databases are copied with SQLite's backup API from a separate read-only connection, so the writer keeps
//! committing while a backup runs and the copy is one consistent snapshot. CAS blobs are immutable and copied as
//! files, each verified by its hash. `manifest.json` lists every file with its size and SHA-256, the schema version
//! and the chain head of the copied journal. The destination must not exist.

use std::path::Path;

use kordlet_types::TsUs;
use kordlet_types::hash::to_hex;
use serde::{Deserialize, Serialize};

use crate::db::{JOURNAL_FILE, Journal, JournalError, Mode, Pragmas, private_dir};

/// The manifest's format name.
pub const FORMAT: &str = "kordlet-backup/1";

/// One file of a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupFile {
    /// Path inside the backup directory, with `/` separators.
    pub path: String,
    pub size: u64,
    /// SHA-256, lower-case hex.
    pub sha256: String,
}

/// The manifest written next to a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format: String,
    pub created_us: i64,
    pub schema_version: i64,
    /// The chain head of the copied journal as `<seq>:<hex>`, if it has events.
    pub head: Option<String>,
    pub files: Vec<BackupFile>,
}

fn file_entry(root: &Path, rel: &str) -> Result<BackupFile, JournalError> {
    let bytes = std::fs::read(root.join(rel))?;
    Ok(BackupFile {
        path: rel.to_string(),
        size: bytes.len() as u64,
        sha256: to_hex(&kordlet_types::sha256(&bytes)),
    })
}

fn copy_db(src: &Path, dest: &Path, pragmas: Pragmas) -> Result<(), JournalError> {
    let conn = crate::db::open(src, Mode::ReadOnly, pragmas.clone())?;
    crate::migrate::backup_file(&conn, dest, pragmas)
}

/// Writes an online backup of a journal's data directory into `dest`.
pub fn backup(journal: &Journal, dest: &Path) -> Result<BackupManifest, JournalError> {
    if dest.exists() {
        return Err(JournalError::Invalid("the backup destination already exists".into()));
    }
    private_dir(dest)?;
    let dir = journal.dir();
    let pragmas = journal.pragmas();
    let mut files = Vec::new();
    copy_db(&dir.join(JOURNAL_FILE), &dest.join(JOURNAL_FILE), pragmas.clone())?;
    files.push(JOURNAL_FILE.to_string());
    let transcript = dir.join(crate::transcript::TRANSCRIPT_FILE);
    if transcript.exists() {
        copy_db(
            &transcript,
            &dest.join(crate::transcript::TRANSCRIPT_FILE),
            pragmas.clone(),
        )?;
        files.push(crate::transcript::TRANSCRIPT_FILE.to_string());
    }
    let cas = journal.cas();
    for digest in cas.list()? {
        let hex = digest.hex();
        let rel = format!("cas/sha256/{}/{}/{}", &hex[0..2], &hex[2..4], hex);
        let target = dest.join(&rel);
        if let Some(parent) = target.parent() {
            private_dir(parent)?;
        }
        let bytes = cas
            .get(&digest)?
            .ok_or_else(|| JournalError::Corrupt(format!("blob {hex} vanished during the backup")))?;
        std::fs::write(&target, bytes)?;
        files.push(rel);
    }
    let copied = crate::db::open(&dest.join(JOURNAL_FILE), Mode::ReadOnly, pragmas)?;
    let (seq, hash) = crate::events::head(&copied)?;
    let schema_version = crate::migrate::user_version(&copied)?;
    drop(copied);
    let mut entries = Vec::with_capacity(files.len());
    for rel in &files {
        entries.push(file_entry(dest, rel)?);
    }
    let manifest = BackupManifest {
        format: FORMAT.into(),
        created_us: journal.clock().now().0,
        schema_version,
        head: (seq > 0).then(|| crate::chain::Checkpoint { seq, hash }.to_text()),
        files: entries,
    };
    let text = serde_json::to_vec_pretty(&manifest).map_err(|e| JournalError::Invalid(e.to_string()))?;
    std::fs::write(dest.join("manifest.json"), text)?;
    Ok(manifest)
}

/// Checks a backup directory against its manifest: every file is present with its size and hash.
pub fn verify_backup(dest: &Path) -> Result<BackupManifest, JournalError> {
    let text = std::fs::read(dest.join("manifest.json"))?;
    let manifest: BackupManifest =
        serde_json::from_slice(&text).map_err(|e| JournalError::Corrupt(format!("manifest: {e}")))?;
    for f in &manifest.files {
        let now = file_entry(dest, &f.path)?;
        if now != *f {
            return Err(JournalError::Corrupt(format!("{} does not match the manifest", f.path)));
        }
    }
    Ok(manifest)
}

/// The creation time of a manifest.
pub fn created(manifest: &BackupManifest) -> TsUs {
    TsUs(manifest.created_us)
}
