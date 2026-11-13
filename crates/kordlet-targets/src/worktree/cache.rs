//! Dependency trees keyed by lockfile hash (`ARCHITECTURE.md` 4.12, P4-13). Flag `WarmWorktrees`.
//!
//! `<project>/caches/deps/<lock-hash>/` holds a dependency tree installed once per lockfile hash. A slot gets it by
//! copy-on-write where the filesystem has it (APFS clonefile, reflink). Elsewhere (ext4, NTFS) it is shared by hard
//! links only with every file made read-only and its content hash recorded, so a write by one card (a postinstall
//! step, an in-place patch) fails loudly instead of changing every slot's tree, and [`verify`] catches any change at
//! checkout. A project whose tools must write into the tree gets a private copy after a disk-budget check (the
//! caller's [`super::governor::DiskGovernor`]).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// How a slot got its tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shared {
    /// A copy-on-write clone: private to the slot, no shared bytes to protect.
    Cloned,
    /// Hard links, every file read-only, content hashes recorded.
    Linked,
}

/// The cache key of a lockfile: SHA-256 of its bytes, hex.
pub fn lock_key(lockfile: &[u8]) -> String {
    kordlet_types::hash::sha256_hex(lockfile)
}

/// Content hashes of every file under a tree, by relative path.
pub type Manifest = BTreeMap<PathBuf, String>;

fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file() {
            out.push(path.strip_prefix(root).map(Path::to_path_buf).unwrap_or(path));
        }
    }
    Ok(())
}

/// The manifest of a tree.
pub fn manifest(root: &Path) -> io::Result<Manifest> {
    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    let mut out = Manifest::new();
    for rel in files {
        let bytes = std::fs::read(root.join(&rel))?;
        out.insert(rel, kordlet_types::hash::sha256_hex(&bytes));
    }
    Ok(out)
}

/// Shares the cached tree `src` into a slot at `dst`: a clone when `cow` (the filesystem supports it), else hard
/// links with every file read-only. Answers how, and the manifest to check at checkout.
pub fn share(src: &Path, dst: &Path, cow: bool) -> io::Result<(Shared, Manifest)> {
    let recorded = manifest(src)?;
    if cow && let Ok(kordlet_proc::CopyKind::Cloned) = kordlet_proc::clone_or_copy(src, dst) {
        return Ok((Shared::Cloned, recorded));
    }
    if dst.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the slot's tree exists"));
    }
    for rel in recorded.keys() {
        let (from, to) = (src.join(rel), dst.join(rel));
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut perms = std::fs::metadata(&from)?.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&from, perms)?;
        std::fs::hard_link(&from, &to)?;
    }
    Ok((Shared::Linked, recorded))
}

/// Checks a slot's tree against its manifest: every file present with its recorded content, no file added.
pub fn verify(dst: &Path, recorded: &Manifest) -> Result<(), String> {
    let now = manifest(dst).map_err(|e| format!("the tree cannot be read: {e}"))?;
    for (rel, hash) in recorded {
        match now.get(rel) {
            None => return Err(format!("{} is missing", rel.display())),
            Some(h) if h != hash => return Err(format!("{} changed", rel.display())),
            Some(_) => {}
        }
    }
    if let Some(extra) = now.keys().find(|k| !recorded.contains_key(*k)) {
        return Err(format!("{} was added", extra.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("pkg/lib")).unwrap();
        std::fs::write(root.join("pkg/lib/index.js"), "module.exports = 1;\n").unwrap();
        std::fs::write(root.join("pkg/package.json"), "{}\n").unwrap();
    }

    #[test]
    fn without_copy_on_write_a_write_into_a_shared_tree_fails_and_changes_no_other_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("caches/deps").join(lock_key(b"lockfile v1"));
        tree(&cache);
        let (a, b) = (tmp.path().join("slot-a"), tmp.path().join("slot-b"));
        let (how, recorded) = share(&cache, &a, false).unwrap();
        assert_eq!(how, Shared::Linked);
        let (_, recorded_b) = share(&cache, &b, false).unwrap();
        // A postinstall step in slot A tries to patch a file in place.
        let write = std::fs::OpenOptions::new().write(true).open(a.join("pkg/lib/index.js"));
        assert!(write.is_err(), "a shared file is read-only");
        assert_eq!(
            std::fs::read_to_string(b.join("pkg/lib/index.js")).unwrap(),
            "module.exports = 1;\n"
        );
        assert_eq!(verify(&b, &recorded_b), Ok(()));
        // A file added to a slot is caught at checkout.
        std::fs::write(a.join("pkg/extra.js"), "x").unwrap();
        assert_eq!(verify(&a, &recorded), Err("pkg/extra.js was added".into()));
    }

    #[test]
    fn keys_follow_the_lockfile_bytes() {
        assert_eq!(lock_key(b"a"), lock_key(b"a"));
        assert_ne!(lock_key(b"a"), lock_key(b"b"));
    }
}
