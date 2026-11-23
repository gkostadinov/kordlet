//! The content-addressed store: `cas/sha256/ab/cd/<64 hex>` under the data directory, blobs up to 64 MiB.
//!
//! Ported from v1's artifact discipline (`swarmhub/controller.py:2933-2995`): a blob is written to a temporary file
//! created exclusively with mode 0600, synced, renamed into place, and the directory synced; a blob is trusted only
//! after its hash is verified again on read. `put_link` adds an existing file by hard link (or a copy across
//! filesystems) and verifies the stored bytes' hash before answering; it takes regular files only, never a symlink,
//! so the store owns the bytes it names. A stored blob whose bytes no longer match its name is replaced by the next
//! `put` of the right bytes. Temporary files left by a crash are swept when the store opens.

use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use kordlet_types::hash::{digest_from_hex, to_hex};
use sha2::Digest;

use crate::db::{JournalError, private_dir, sync_dir};

/// The largest blob the store accepts.
pub const MAX_BLOB: u64 = 64 * 1024 * 1024;

/// A SHA-256 digest naming a blob.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sha256(pub [u8; 32]);

impl Sha256 {
    /// The digest of some bytes.
    pub fn of(bytes: &[u8]) -> Self {
        Sha256(kordlet_types::sha256(bytes))
    }

    /// Lower-case hex.
    pub fn hex(&self) -> String {
        to_hex(&self.0)
    }

    /// Parses 64 hex characters.
    pub fn from_hex(text: &str) -> Option<Self> {
        digest_from_hex(text).map(Sha256)
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256({})", self.hex())
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

/// A handle on the content-addressed store.
#[derive(Clone, Debug)]
pub struct Cas {
    root: PathBuf,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How many taken temporary names are skipped before giving up.
const TMP_TRIES: u32 = 1000;

/// Refuses anything but a regular file: a symlink would leave the store naming bytes it does not own.
fn regular_file(path: &Path) -> Result<(), JournalError> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(JournalError::Invalid(
            "only a regular file can be added to the store, not a symlink or a directory".into(),
        ));
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<(Sha256, u64), JournalError> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > MAX_BLOB {
            return Err(too_big());
        }
        hasher.update(&buf[..n]);
    }
    Ok((Sha256(hasher.finalize().into()), size))
}

fn too_big() -> JournalError {
    JournalError::Invalid("a blob is larger than 64 MiB".into())
}

impl Cas {
    /// Opens (and creates) the store under `dir` (the data directory's `cas`) and removes temporary files a crash
    /// left behind. The journal opens it once per data directory, before any writer uses it.
    pub fn open(dir: &Path) -> Result<Self, JournalError> {
        let root = dir.join("sha256");
        private_dir(dir)?;
        private_dir(&root)?;
        let tmp = dir.join("tmp");
        private_dir(&tmp)?;
        for entry in std::fs::read_dir(&tmp)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "tmp")
                && let Err(e) = std::fs::remove_file(&path)
            {
                tracing::warn!(error = %e, "could not remove a stale store temporary file");
            }
        }
        Ok(Cas { root })
    }

    /// A handle on the store under `dir` for reading only: nothing is created and no temporary file is swept, so a
    /// reader (the transcript readers of compacted entries) never disturbs a `put` the journal's store is making.
    /// Reading a blob verifies its hash as [`Cas::get`] always does.
    pub fn reader(dir: &Path) -> Self {
        Cas {
            root: dir.join("sha256"),
        }
    }

    /// Where a blob lives.
    pub fn path_of(&self, digest: &Sha256) -> PathBuf {
        let hex = digest.hex();
        self.root.join(&hex[0..2]).join(&hex[2..4]).join(hex)
    }

    fn tmp_path(&self) -> PathBuf {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = self
            .root
            .parent()
            .map(|p| p.join("tmp"))
            .unwrap_or_else(|| self.root.clone());
        dir.join(format!("{}-{n}.tmp", std::process::id()))
    }

    /// Creates a fresh temporary file. A name taken by a file another process with the same id left behind is
    /// skipped, not reused.
    fn new_tmp(&self) -> Result<(PathBuf, std::fs::File), JournalError> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut tries = 0;
        loop {
            let path = self.tmp_path();
            match o.open(&path) {
                Ok(f) => return Ok((path, f)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < TMP_TRIES => tries += 1,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Hard-links `src` to a fresh temporary name; `Ok(None)` when linking is impossible (another filesystem).
    fn link_tmp(&self, src: &Path) -> Result<Option<PathBuf>, JournalError> {
        let mut tries = 0;
        loop {
            let path = self.tmp_path();
            match std::fs::hard_link(src, &path) {
                Ok(()) => return Ok(Some(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < TMP_TRIES => tries += 1,
                Err(_) => return Ok(None),
            }
        }
    }

    fn place(&self, tmp: &Path, digest: &Sha256) -> Result<(), JournalError> {
        let dest = self.path_of(digest);
        let parent = dest
            .parent()
            .ok_or_else(|| JournalError::Invalid("bad blob path".into()))?;
        private_dir(parent)?;
        std::fs::rename(tmp, &dest)?;
        sync_dir(parent);
        Ok(())
    }

    /// Stores bytes and returns their digest. Storing the same bytes again is a no-op.
    pub fn put(&self, bytes: &[u8]) -> Result<Sha256, JournalError> {
        if bytes.len() as u64 > MAX_BLOB {
            return Err(too_big());
        }
        let digest = Sha256::of(bytes);
        if self.intact(&digest)? {
            return Ok(digest);
        }
        let (tmp, mut f) = self.new_tmp()?;
        let written = f.write_all(bytes).and_then(|_| f.sync_all());
        drop(f);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        let placed = self.place(&tmp, &digest);
        if placed.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        placed.map(|_| digest)
    }

    /// Adds an existing file by hard link (a copy when linking is impossible) and verifies the stored bytes.
    pub fn put_link(&self, path: &Path) -> Result<Sha256, JournalError> {
        regular_file(path)?;
        let (digest, _) = hash_file(path)?;
        self.link_verified(path, &digest)
    }

    /// Like `put_link`, but refuses a file whose hash is not `expected`.
    pub fn put_link_verified(&self, path: &Path, expected: &Sha256) -> Result<Sha256, JournalError> {
        regular_file(path)?;
        let (digest, _) = hash_file(path)?;
        if digest != *expected {
            return Err(JournalError::Invalid(format!(
                "the file's hash is {digest}, not the expected {expected}"
            )));
        }
        self.link_verified(path, expected)
    }

    fn link_verified(&self, path: &Path, digest: &Sha256) -> Result<Sha256, JournalError> {
        if self.intact(digest)? {
            return Ok(*digest);
        }
        let tmp = match self.link_tmp(path)? {
            Some(t) => t,
            None => {
                let (t, f) = self.new_tmp()?;
                drop(f);
                regular_file(path)?;
                std::fs::copy(path, &t)?;
                t
            }
        };
        // The path may have been swapped for a symlink since it was checked: the stored entry must be a file.
        if let Err(e) = regular_file(&tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // The file may have changed between hashing and linking: hash what will be stored.
        match hash_file(&tmp) {
            Ok((stored, _)) if stored == *digest => {}
            Ok(_) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(JournalError::Invalid("the file changed while it was added".into()));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
        let placed = self.place(&tmp, digest);
        if placed.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        placed.map(|_| *digest)
    }

    /// Whether a blob with this digest is stored and intact.
    pub fn contains(&self, digest: &Sha256) -> Result<bool, JournalError> {
        self.verified(digest)
    }

    /// Whether an intact blob is stored; a damaged one counts as absent, so the caller replaces it.
    fn intact(&self, digest: &Sha256) -> Result<bool, JournalError> {
        match self.verified(digest) {
            Err(JournalError::Corrupt(_)) => {
                tracing::warn!(blob = %digest, "a stored blob does not match its name; replacing it");
                Ok(false)
            }
            other => other,
        }
    }

    fn verified(&self, digest: &Sha256) -> Result<bool, JournalError> {
        let path = self.path_of(digest);
        if !path.exists() {
            return Ok(false);
        }
        let (stored, _) = hash_file(&path)?;
        if stored != *digest {
            return Err(JournalError::Corrupt(format!(
                "the stored blob {digest} does not match its name"
            )));
        }
        Ok(true)
    }

    /// Reads a blob, verifying its hash; `None` when it is not stored.
    pub fn get(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, JournalError> {
        let path = self.path_of(digest);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if Sha256::of(&bytes) != *digest {
            return Err(JournalError::Corrupt(format!(
                "the stored blob {digest} does not match its name"
            )));
        }
        Ok(Some(bytes))
    }

    /// Every stored blob's digest, sorted (for backups).
    pub fn list(&self) -> Result<Vec<Sha256>, JournalError> {
        let mut out = Vec::new();
        for a in std::fs::read_dir(&self.root)? {
            let a = a?.path();
            if !a.is_dir() {
                continue;
            }
            for b in std::fs::read_dir(&a)? {
                let b = b?.path();
                if !b.is_dir() {
                    continue;
                }
                for f in std::fs::read_dir(&b)? {
                    let f = f?;
                    if let Some(d) = f.file_name().to_str().and_then(Sha256::from_hex) {
                        out.push(d);
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_round_trip_and_layout() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(&dir.path().join("cas")).unwrap();
        let d = cas.put(b"hello").unwrap();
        assert_eq!(
            d.hex(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let p = cas.path_of(&d);
        assert!(p.ends_with(format!("sha256/2c/f2/{}", d.hex())));
        assert_eq!(cas.get(&d).unwrap().unwrap(), b"hello");
        assert_eq!(cas.put(b"hello").unwrap(), d);
        assert_eq!(cas.list().unwrap(), vec![d]);
        assert!(cas.get(&Sha256::of(b"other")).unwrap().is_none());
    }

    #[test]
    fn a_changed_blob_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(&dir.path().join("cas")).unwrap();
        let d = cas.put(b"hello").unwrap();
        std::fs::write(cas.path_of(&d), b"tampered").unwrap();
        assert!(matches!(cas.get(&d), Err(JournalError::Corrupt(_))));
        assert!(matches!(cas.contains(&d), Err(JournalError::Corrupt(_))));
        // Putting the right bytes again heals the store.
        assert_eq!(cas.put(b"hello").unwrap(), d);
        assert_eq!(cas.get(&d).unwrap().unwrap(), b"hello");
    }

    #[test]
    fn a_damaged_blob_is_replaced_by_put_link() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(&dir.path().join("cas")).unwrap();
        let src = dir.path().join("src.bin");
        std::fs::write(&src, b"payload").unwrap();
        let d = cas.put(b"payload").unwrap();
        std::fs::write(cas.path_of(&d), b"tampered").unwrap();
        assert_eq!(cas.put_link(&src).unwrap(), d);
        assert_eq!(cas.get(&d).unwrap().unwrap(), b"payload");
    }

    #[test]
    fn stale_temporary_files_are_swept_and_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cas");
        let cas = Cas::open(&root).unwrap();
        // A crashed process with this process's id left the next names behind.
        let next = TEMP_COUNTER.load(Ordering::Relaxed);
        for n in next..next + 8 {
            std::fs::write(root.join("tmp").join(format!("{}-{n}.tmp", std::process::id())), b"x").unwrap();
        }
        let d = cas.put(b"after a crash").unwrap();
        assert_eq!(cas.get(&d).unwrap().unwrap(), b"after a crash");
        let _ = Cas::open(&root).unwrap();
        assert_eq!(
            std::fs::read_dir(root.join("tmp")).unwrap().count(),
            0,
            "stale files are swept at open"
        );
    }

    #[cfg(unix)]
    #[test]
    fn put_link_refuses_symlinks_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(&dir.path().join("cas")).unwrap();
        let target = dir.path().join("real.bin");
        std::fs::write(&target, b"bytes").unwrap();
        let link = dir.path().join("link.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(cas.put_link(&link), Err(JournalError::Invalid(_))));
        assert!(matches!(
            cas.put_link_verified(&link, &Sha256::of(b"bytes")),
            Err(JournalError::Invalid(_))
        ));
        assert!(matches!(cas.put_link(dir.path()), Err(JournalError::Invalid(_))));
        let d = cas.put_link(&target).unwrap();
        let stored = std::fs::symlink_metadata(cas.path_of(&d)).unwrap();
        assert!(stored.file_type().is_file());
    }
}
