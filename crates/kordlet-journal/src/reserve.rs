//! The disk reserve (`ARCHITECTURE.md` 4.9): a 64 MiB file created at open. When SQLite reports a full disk the
//! writer releases it, so the controller has room to record that it entered read-only mode and to serve reads; the
//! mode itself belongs to the controller shell. `free_bytes` answers free space for the writer's pre-commit check.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::db::FreeBytes;

/// The default reserve size.
pub const RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// The reserve file's name in the data directory.
pub const RESERVE_FILE: &str = "reserve";

/// The reserve file.
#[derive(Debug)]
pub struct Reserve {
    path: PathBuf,
    size: u64,
}

impl Reserve {
    /// Creates the reserve file (written out, not sparse) when it is missing or short.
    pub fn create(dir: &Path, size: u64) -> std::io::Result<Self> {
        let r = Reserve {
            path: dir.join(RESERVE_FILE),
            size,
        };
        r.fill()?;
        Ok(r)
    }

    fn fill(&self) -> std::io::Result<()> {
        if self.size == 0 {
            return Ok(());
        }
        if std::fs::metadata(&self.path)
            .map(|m| m.len() >= self.size)
            .unwrap_or(false)
        {
            return Ok(());
        }
        crate::db::private_file(&self.path)?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        let chunk = vec![0u8; 1024 * 1024];
        let mut left = self.size;
        while left > 0 {
            let n = left.min(chunk.len() as u64) as usize;
            f.write_all(&chunk[..n])?;
            left -= n as u64;
        }
        f.sync_all()?;
        Ok(())
    }

    /// Deletes the reserve file; returns the bytes freed (0 when it was already gone).
    pub fn release(&mut self) -> std::io::Result<u64> {
        match std::fs::metadata(&self.path) {
            Ok(m) => {
                std::fs::remove_file(&self.path)?;
                Ok(m.len())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// Recreates the reserve file after space was freed.
    pub fn restore(&mut self) -> std::io::Result<()> {
        self.fill()
    }

    /// Whether the reserve file is in place at its full size.
    pub fn is_present(&self) -> bool {
        self.size == 0
            || std::fs::metadata(&self.path)
                .map(|m| m.len() >= self.size)
                .unwrap_or(false)
    }
}

/// Free bytes on the filesystem of `dir` through the configured probe; `None` when no probe is configured.
pub fn free_bytes(dir: &Path, probe: Option<FreeBytes>) -> Option<std::io::Result<u64>> {
    probe.map(|p| p(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_release_restore() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Reserve::create(dir.path(), 4096).unwrap();
        assert!(r.is_present());
        assert_eq!(std::fs::metadata(dir.path().join(RESERVE_FILE)).unwrap().len(), 4096);
        assert_eq!(r.release().unwrap(), 4096);
        assert!(!r.is_present());
        assert_eq!(r.release().unwrap(), 0);
        r.restore().unwrap();
        assert!(r.is_present());
    }
}
