//! Dependency trees keyed by lockfile hash (`ARCHITECTURE.md` 4.12, P4-13). Flag `WarmWorktrees`.
//!
//! `<project>/caches/deps/<lock-hash>/` holds a dependency tree installed once per lockfile hash. A slot gets it by
//! copy-on-write where the filesystem has it (APFS clonefile, reflink). Elsewhere (ext4, NTFS) it is shared by hard
//! links only with every file made read-only and its content hash recorded, so a write by one card (a postinstall
//! step, an in-place patch) fails loudly instead of changing every slot's tree, and [`verify`] catches any change at
//! checkout. A project whose tools must write into the tree gets a private copy after a disk-budget check (the
//! caller's [`super::governor::DiskGovernor`]).
//!
//! The first share seals the cached tree: its manifest is written beside it (`<tree>.manifest.json`), and every later
//! share checks the tree against that seal first, so a card that made a linked file writable again and changed it
//! (the change reaches the cache through the shared inode) poisons no other slot: the share is refused. Symbolic links
//! (`node_modules/.bin`) are part of the manifest by their target, recreated in a linked slot, and checked like files.
//!
//! Not yet called by dependency setup (`deps::prepare`), on purpose, even with `WarmWorktrees` on:
//!
//! - The key is the lockfile's hash alone, but an installed tree also depends on the package manager's version, the
//!   Node ABI and the platform (native addons, platform-only optional packages): two slots with the same lockfile on
//!   different toolchains would share a wrong tree. The key needs those inputs first.
//! - Where there is no copy-on-write (ext4, NTFS) the shared tree is read-only hard links, and common build tools
//!   write into it (`node_modules/.cache`, `node_modules/.vite`): such a project would fail until it is marked as
//!   writing into its tree, and no project setting for that exists yet.
//! - A Python virtual environment records absolute paths and is not relocatable, so it cannot be shared at all.
//! - Setup's receipt reports the manifest and lockfile digests checked around a real install; a shared tree needs its
//!   own receipt (the seal checked by [`verify`]) so the evidence does not change silently.
//!
//! A safe first use is narrower: npm trees only, cloned (never linked) on a copy-on-write filesystem, keyed by the
//! lockfile, the Corepack pin, the Node version and the platform.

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

fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, bool)>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        let rel = path.strip_prefix(root).map(Path::to_path_buf).unwrap_or(path.clone());
        if kind.is_symlink() {
            out.push((rel, true));
        } else if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file() {
            out.push((rel, false));
        }
    }
    Ok(())
}

const LINK: &str = "symlink:";

/// The manifest of a tree: a file by its content hash, a symbolic link by `symlink:<target>`.
pub fn manifest(root: &Path) -> io::Result<Manifest> {
    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    let mut out = Manifest::new();
    for (rel, link) in files {
        let value = if link {
            format!("{LINK}{}", std::fs::read_link(root.join(&rel))?.display())
        } else {
            kordlet_types::hash::sha256_hex(&std::fs::read(root.join(&rel))?)
        };
        out.insert(rel, value);
    }
    Ok(out)
}

/// Where a cached tree's seal lives.
pub fn seal_path(src: &Path) -> PathBuf {
    let mut name = src.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".manifest.json");
    src.with_file_name(name)
}

/// The tree's sealed manifest: read from its seal, or (the first time) computed and written.
fn sealed(src: &Path) -> io::Result<Manifest> {
    let path = seal_path(src);
    let now = manifest(src)?;
    match std::fs::read(&path) {
        Ok(bytes) => {
            let seal: BTreeMap<String, String> = serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            let seal: Manifest = seal.into_iter().map(|(k, v)| (PathBuf::from(k), v)).collect();
            if seal != now {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the cached tree changed since it was sealed; reinstall it",
                ));
            }
            Ok(seal)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let out: BTreeMap<String, &String> = now.iter().map(|(k, v)| (k.display().to_string(), v)).collect();
            let json = serde_json::to_vec(&out).map_err(|e| io::Error::other(e.to_string()))?;
            std::fs::write(&path, json)?;
            Ok(now)
        }
        Err(e) => Err(e),
    }
}

/// Shares the cached tree `src` into a slot at `dst`: a clone when `cow` (the filesystem supports it), else hard
/// links with every file read-only. Answers how, and the manifest to check at checkout.
pub fn share(src: &Path, dst: &Path, cow: bool) -> io::Result<(Shared, Manifest)> {
    let recorded = sealed(src)?;
    if cow && let Ok(kordlet_proc::CopyKind::Cloned) = kordlet_proc::clone_or_copy(src, dst) {
        return Ok((Shared::Cloned, recorded));
    }
    if dst.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the slot's tree exists"));
    }
    for (rel, value) in &recorded {
        let (from, to) = (src.join(rel), dst.join(rel));
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(target) = value.strip_prefix(LINK) {
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &to)?;
            #[cfg(windows)]
            {
                let _ = target;
                std::fs::copy(&from, &to)?;
            }
            continue;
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
    fn links_are_kept_and_a_poisoned_cache_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("caches/deps").join(lock_key(b"lockfile v2"));
        tree(&cache);
        #[cfg(unix)]
        {
            std::fs::create_dir_all(cache.join(".bin")).unwrap();
            std::os::unix::fs::symlink("../pkg/lib/index.js", cache.join(".bin/tool")).unwrap();
        }
        let a = tmp.path().join("slot-a");
        let (_, recorded) = share(&cache, &a, false).unwrap();
        #[cfg(unix)]
        {
            assert_eq!(
                std::fs::read_link(a.join(".bin/tool")).unwrap(),
                PathBuf::from("../pkg/lib/index.js")
            );
            assert_eq!(verify(&a, &recorded), Ok(()));
        }
        let _ = recorded;
        // A card makes a linked file writable again and patches it: the shared inode changes the cache too.
        let f = a.join("pkg/lib/index.js");
        let mut perms = std::fs::metadata(&f).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&f, perms).unwrap();
        std::fs::write(&f, "module.exports = 2;\n").unwrap();
        let b = tmp.path().join("slot-b");
        assert!(share(&cache, &b, false).is_err(), "the next share sees the broken seal");
    }

    #[test]
    fn keys_follow_the_lockfile_bytes() {
        assert_eq!(lock_key(b"a"), lock_key(b"a"));
        assert_ne!(lock_key(b"a"), lock_key(b"b"));
    }
}
