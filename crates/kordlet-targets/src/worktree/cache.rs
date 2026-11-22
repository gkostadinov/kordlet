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
//! # What dependency setup uses: npm trees, cloned only
//!
//! With `WarmWorktrees` on, dependency setup (`deps::prepare`) uses only the narrow, safe first step of this cache
//! ([`npm_key`], [`store_npm`], [`clone_npm`]):
//!
//! - npm trees only (`npm ci`), never pnpm, Yarn or a Python environment, and only for a package without workspaces,
//!   linked packages or `file:` dependencies, whose tree holds no link that leaves it;
//! - cloned by copy-on-write (APFS clonefile, a reflink), never hard links and never a plain copy: where the cache and
//!   the worktree are not on one filesystem that clones (a probe file is cloned first), setup installs as before;
//! - keyed by the package's manifest and lockfile digest, the Node version, the npm version and the npm CLI's path,
//!   the platform (OS, architecture, C library), the project's and the user's `.npmrc` and every `npm_config_*`
//!   variable, so two slots share a tree only when a fresh install would build the same one;
//! - stored only from a tree `npm ci` just installed with lifecycle scripts off, before anything else ran in that
//!   worktree, sealed with its manifest; a clone is checked against that seal before it is used, and when it does not
//!   match (the cached tree changed since) the clone and the cached tree are removed and setup installs instead;
//! - at most [`MAX_NPM_TREES`] trees, the least recently used evicted first.
//!
//! Setup's receipt says when a tree came from the cache (status `cloned`, with the key and the seal's digest) and when
//! a fresh install was stored.
//!
//! # What stays unused, and why
//!
//! - Where there is no copy-on-write (ext4, NTFS) a shared tree is read-only hard links ([`share`]), and common build
//!   tools write into it (`node_modules/.cache`, `node_modules/.vite`): such a project would fail until it is marked as
//!   writing into its tree, and no project setting for that exists yet.
//! - pnpm and Yarn trees hold links into a store outside the tree, and a Yarn Plug'n'Play install is not a tree at all.
//! - A Python virtual environment records absolute paths and is not relocatable, so it cannot be shared at all.
//! - A machine-wide npm configuration outside the user's `.npmrc` (the global `npmrc` of the Node install) is not in
//!   the key; the npm CLI's path is, so each Node install keeps its own trees.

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

// ------------------------------------------------------------------------------------------------- npm trees

/// The most npm trees a dependency cache keeps; the least recently used goes first.
pub const MAX_NPM_TREES: usize = 4;
/// A store that crashed half-way leaves its temporary clone; one older than this is removed by the next store.
const STALE_TMP: std::time::Duration = std::time::Duration::from_secs(3600);
/// The version of the key's layout: a change makes every stored tree a miss.
const NPM_KEY_VERSION: u32 = 1;

/// What an installed npm tree depends on besides the package's manifest, lockfile and configuration: the toolchain
/// the install runs with, as the runtime preflight found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpmToolchain {
    /// The Node version ("20.11.1"): native addons and engine-gated packages follow its ABI.
    pub node: String,
    /// The npm version ("10.2.4"): the tree's layout follows it.
    pub npm: String,
    /// The npm CLI's path: each Node install keeps its own trees.
    pub npm_path: String,
    /// `<os>-<arch>-<C library>`: platform-only optional packages follow it ([`platform`]).
    pub platform: String,
}

/// The platform part of the key for a runtime of architecture `arch` on this machine.
pub fn platform(arch: &str) -> String {
    let libc = if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        "system"
    };
    format!("{}-{arch}-{libc}", std::env::consts::OS)
}

/// The key of an npm tree: SHA-256 of the canonical JSON of every input that shapes it. `files` is the digest of the
/// package's manifest and lockfile; `config` names each configuration input (a `.npmrc`, an `npm_config_*` variable)
/// with its bytes, or `None` when it is absent.
pub fn npm_key(files: &str, config: &[(String, Option<Vec<u8>>)], tool: &NpmToolchain) -> String {
    let config: BTreeMap<&str, Option<String>> = config
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_deref().map(kordlet_types::hash::sha256_hex)))
        .collect();
    let inputs = serde_json::json!({"v": NPM_KEY_VERSION, "manager": "npm", "files": files, "node": tool.node,
        "npm": tool.npm, "npm_path": tool.npm_path, "platform": tool.platform, "config": config});
    kordlet_types::hash::sha256_hex(&kordlet_types::canonical_json(&inputs))
}

/// Whether every symbolic link of a tree's manifest stays inside the tree: relative, and never above its root.
pub fn links_stay_inside(recorded: &Manifest) -> bool {
    recorded.iter().all(|(rel, value)| {
        let Some(target) = value.strip_prefix(LINK) else {
            return true;
        };
        let target = Path::new(target);
        if target.is_absolute() || target.has_root() {
            return false;
        }
        let mut depth = rel.components().count().saturating_sub(1) as i64;
        for c in target.components() {
            match c {
                std::path::Component::ParentDir => depth -= 1,
                std::path::Component::Normal(_) => depth += 1,
                std::path::Component::CurDir => {}
                _ => return false,
            }
            if depth < 0 {
                return false;
            }
        }
        true
    })
}

fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Whether directories `from` and `to` are on one filesystem that clones: a probe file is cloned from one into the
/// other, so a filesystem that would copy never copies more than the probe.
pub fn clones_between(from: &Path, to: &Path) -> bool {
    if !cfg!(unix) {
        return false;
    }
    let name = format!(".kordlet-clone-probe-{}", unique());
    let (src, dst) = (from.join(&name), to.join(&name));
    if std::fs::write(&src, b"probe").is_err() {
        return false;
    }
    let cloned = matches!(
        kordlet_proc::clone_or_copy(&src, &dst),
        Ok(kordlet_proc::CopyKind::Cloned)
    );
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&dst);
    cloned
}

/// Clones the tree `src` to `dst`, which must not exist, by copy-on-write only. `Ok(false)`, with nothing left at
/// `dst`, where the filesystem would copy instead.
pub fn clone_tree(src: &Path, dst: &Path) -> io::Result<bool> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the destination exists"));
    }
    let (Some(from), Some(to)) = (src.parent(), dst.parent()) else {
        return Ok(false);
    };
    if !clones_between(from, to) {
        return Ok(false);
    }
    match kordlet_proc::clone_or_copy(src, dst) {
        Ok(kordlet_proc::CopyKind::Cloned) => Ok(true),
        Ok(kordlet_proc::CopyKind::Copied) => {
            std::fs::remove_dir_all(dst)?;
            Ok(false)
        }
        Err(e) => {
            if std::fs::symlink_metadata(dst).is_ok() {
                let _ = std::fs::remove_dir_all(dst);
            }
            Err(e)
        }
    }
}

fn write_seal(path: &Path, recorded: &Manifest) -> io::Result<()> {
    let out: BTreeMap<String, &String> = recorded.iter().map(|(k, v)| (k.display().to_string(), v)).collect();
    let json = serde_json::to_vec(&out).map_err(|e| io::Error::other(e.to_string()))?;
    kordlet_proc::atomic_write(path, &json, true)
}

fn read_seal(path: &Path) -> io::Result<(Manifest, String)> {
    let bytes = std::fs::read(path)?;
    let seal: BTreeMap<String, String> =
        serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok((
        seal.into_iter().map(|(k, v)| (PathBuf::from(k), v)).collect(),
        kordlet_types::hash::sha256_hex(&bytes),
    ))
}

fn plain_key(key: &str) -> bool {
    (1..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `trees` holds a sealed npm tree under `key`.
pub fn has_npm(trees: &Path, key: &str) -> bool {
    plain_key(key) && trees.join(key).is_dir() && seal_path(&trees.join(key)).is_file()
}

/// Stores the npm tree `tree` that `npm ci` just installed under `key` in `trees`: a clone of it, sealed with its
/// manifest beside it, then the least recently used trees beyond [`MAX_NPM_TREES`] are evicted. `Ok(false)` when
/// nothing was stored: a tree under the key exists, the filesystem does not clone, a link leaves the tree, or the tree
/// changed while it was cloned.
pub fn store_npm(tree: &Path, trees: &Path, key: &str) -> io::Result<bool> {
    if !plain_key(key) {
        return Ok(false);
    }
    let dst = trees.join(key);
    if std::fs::symlink_metadata(&dst).is_ok() {
        return Ok(false);
    }
    let before = manifest(tree)?;
    if !links_stay_inside(&before) {
        return Ok(false);
    }
    let tmp = trees.join(format!(".tmp-{}", unique()));
    if !clone_tree(tree, &tmp)? {
        return Ok(false);
    }
    let stored = (|| {
        if manifest(&tmp)? != before {
            return Ok(false);
        }
        match std::fs::rename(&tmp, &dst) {
            Ok(()) => {}
            // Another slot stored the same key first: keep its tree and seal.
            Err(_) if std::fs::symlink_metadata(&dst).is_ok() => return Ok(false),
            Err(e) => return Err(e),
        }
        // A tree without its seal is a miss, so a reader never uses it half-stored.
        write_seal(&seal_path(&dst), &before)?;
        Ok(true)
    })();
    if std::fs::symlink_metadata(&tmp).is_ok() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    if matches!(stored, Ok(true)) {
        evict(trees, MAX_NPM_TREES);
    }
    stored
}

/// Clones the npm tree stored under `key` in `trees` into `dst`, which must not exist, and checks the clone against
/// the seal written when it was stored. The seal's digest on a hit; `Ok(None)`, with nothing left at `dst`, on a miss:
/// no sealed tree under the key, no clone here, or a clone that does not match its seal.
pub fn clone_npm(trees: &Path, key: &str, dst: &Path) -> io::Result<Option<String>> {
    if !has_npm(trees, key) {
        return Ok(None);
    }
    let src = trees.join(key);
    let seal = seal_path(&src);
    let (recorded, digest) = match read_seal(&seal) {
        Ok(found) => found,
        Err(_) => return Ok(None),
    };
    if !links_stay_inside(&recorded) || !clone_tree(&src, dst)? {
        return Ok(None);
    }
    if verify(dst, &recorded).is_err() {
        // The stored tree changed since it was sealed: it is dropped, so the next fresh install stores it again.
        std::fs::remove_dir_all(dst)?;
        let _ = std::fs::remove_file(&seal);
        let _ = std::fs::remove_dir_all(&src);
        return Ok(None);
    }
    // Used now: the eviction order is the seal's modification time.
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&seal) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    Ok(Some(digest))
}

/// Removes the least recently used sealed trees beyond `keep`, and what a store that stopped half-way left behind
/// once it is older than [`STALE_TMP`] (so a store still running is never disturbed): a temporary clone, a tree
/// without its seal, a seal without its tree.
fn evict(trees: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(trees) else {
        return;
    };
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let stale = |p: &Path| {
        modified(p)
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_TMP)
    };
    let mut sealed: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_file() {
            let tree = name.strip_suffix(".manifest.json").filter(|k| plain_key(k));
            if tree.is_some_and(|k| !trees.join(k).is_dir()) && stale(&path) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if !kind.is_dir() {
            continue;
        }
        if name.starts_with(".tmp-") {
            if stale(&path) {
                let _ = std::fs::remove_dir_all(&path);
            }
            continue;
        }
        if !plain_key(&name) {
            continue;
        }
        match modified(&seal_path(&path)) {
            Some(at) => sealed.push((at, path)),
            None if stale(&path) => {
                let _ = std::fs::remove_dir_all(&path);
            }
            None => {}
        }
    }
    sealed.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    for (_, path) in sealed.into_iter().skip(keep) {
        let _ = std::fs::remove_file(seal_path(&path));
        let _ = std::fs::remove_dir_all(&path);
    }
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

    fn toolchain() -> NpmToolchain {
        NpmToolchain {
            node: "20.11.1".into(),
            npm: "10.2.4".into(),
            npm_path: "/opt/node/lib/node_modules/npm/bin/npm-cli.js".into(),
            platform: platform("arm64"),
        }
    }

    // STOP-REMINDERS-01 (P4-13 first step): an npm tree's key is wider than the lockfile: it changes with the Node
    // version, the npm version and path, the platform and every configuration input, and only with them.
    #[test]
    fn an_npm_key_follows_the_toolchain_the_platform_and_the_configuration() {
        let config = vec![(".npmrc".to_string(), Some(b"omit=optional\n".to_vec()))];
        let base = npm_key("files-1", &config, &toolchain());
        assert_eq!(base, npm_key("files-1", &config, &toolchain()));
        assert!(plain_key(&base));
        let mut keys = std::collections::BTreeSet::from([base.clone()]);
        let changed = |f: &dyn Fn(&mut NpmToolchain)| {
            let mut t = toolchain();
            f(&mut t);
            npm_key("files-1", &config, &t)
        };
        keys.insert(npm_key("files-2", &config, &toolchain()));
        keys.insert(changed(&|t| t.node = "22.1.0".into()));
        keys.insert(changed(&|t| t.npm = "10.5.0".into()));
        keys.insert(changed(&|t| {
            t.npm_path = "/usr/local/lib/node_modules/npm/bin/npm-cli.js".into()
        }));
        keys.insert(changed(&|t| t.platform = platform("x64")));
        keys.insert(npm_key(
            "files-1",
            &[(".npmrc".to_string(), Some(b"".to_vec()))],
            &toolchain(),
        ));
        keys.insert(npm_key("files-1", &[(".npmrc".to_string(), None)], &toolchain()));
        keys.insert(npm_key("files-1", &[], &toolchain()));
        assert_eq!(keys.len(), 9, "every input changes the key");
        assert!(platform("arm64").starts_with(std::env::consts::OS));
    }

    #[test]
    fn a_link_that_leaves_the_tree_is_refused() {
        let m = |rel: &str, target: &str| Manifest::from([(PathBuf::from(rel), format!("{LINK}{target}"))]);
        assert!(links_stay_inside(&m(".bin/tool", "../pkg/bin/tool.js")));
        assert!(links_stay_inside(&m("a/b/c", "../../d")));
        assert!(!links_stay_inside(&m(".bin/tool", "../../outside")));
        assert!(!links_stay_inside(&m("pkg", "/etc")));
        assert!(!links_stay_inside(&m("pkg", "..")));
    }

    /// A tree as `npm ci` leaves it: packages, a `.bin` link and npm's hidden lockfile.
    #[cfg(unix)]
    fn npm_tree(root: &Path) {
        tree(root);
        std::fs::write(root.join(".package-lock.json"), "{}\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::create_dir_all(root.join(".bin")).unwrap();
            std::os::unix::fs::symlink("../pkg/lib/index.js", root.join(".bin/tool")).unwrap();
        }
    }

    #[cfg(unix)]
    fn links(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().nlink()
    }

    // STOP-REMINDERS-01 (P4-13 first step): a fresh tree is stored by clone and sealed; a slot gets a clone of it,
    // never a hard link; a write into one clone reaches neither the cache nor another slot; a cached tree that changed
    // since it was sealed is a miss and leaves nothing behind. Where the filesystem does not clone, nothing is stored
    // and nothing is copied.
    #[cfg(unix)]
    #[test]
    fn an_npm_tree_is_stored_and_handed_out_by_clone_only() {
        let tmp = tempfile::tempdir().unwrap();
        let trees = tmp.path().join("state/npm-trees");
        std::fs::create_dir_all(&trees).unwrap();
        let fresh = tmp.path().join("wt-a/node_modules");
        npm_tree(&fresh);
        let key = npm_key("files-1", &[], &toolchain());
        if !clones_between(&trees, &tmp.path().join("wt-a")) {
            assert!(!store_npm(&fresh, &trees, &key).unwrap(), "no clone, no store");
            assert!(!has_npm(&trees, &key));
            let dst = tmp.path().join("wt-b/node_modules");
            std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
            assert_eq!(clone_npm(&trees, &key, &dst).unwrap(), None);
            return;
        }
        assert!(store_npm(&fresh, &trees, &key).unwrap());
        assert!(has_npm(&trees, &key));
        assert!(!store_npm(&fresh, &trees, &key).unwrap(), "a stored key is kept");
        let slot = |name: &str| {
            let dst = tmp.path().join(name).join("node_modules");
            std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
            dst
        };
        let (b, c) = (slot("wt-b"), slot("wt-c"));
        let seal = clone_npm(&trees, &key, &b).unwrap().expect("a hit");
        assert_eq!(seal.len(), 64);
        for f in ["pkg/lib/index.js", "pkg/package.json", ".package-lock.json"] {
            assert_eq!(links(&b.join(f)), 1, "{f} is a clone, not a hard link");
            assert_eq!(links(&trees.join(&key).join(f)), 1, "{f}");
        }
        assert_eq!(
            std::fs::read_link(b.join(".bin/tool")).unwrap(),
            PathBuf::from("../pkg/lib/index.js")
        );
        // A postinstall-like write in slot B stays in slot B.
        std::fs::write(b.join("pkg/lib/index.js"), "module.exports = 2;\n").unwrap();
        assert_eq!(clone_npm(&trees, &key, &c).unwrap(), Some(seal.clone()));
        assert_eq!(
            std::fs::read_to_string(c.join("pkg/lib/index.js")).unwrap(),
            "module.exports = 1;\n"
        );
        // The cached tree changed since it was sealed: a miss, the bad clone is removed, and so is the stored tree, so
        // the next fresh install stores it again.
        std::fs::write(trees.join(&key).join("pkg/package.json"), "{\"x\":1}\n").unwrap();
        let d = slot("wt-d");
        assert_eq!(clone_npm(&trees, &key, &d).unwrap(), None);
        assert!(!d.exists());
        assert!(!has_npm(&trees, &key) && !trees.join(&key).exists());
        assert!(store_npm(&fresh, &trees, &key).unwrap());
        // A tree with a link that leaves it is never stored.
        let escaping = tmp.path().join("wt-e/node_modules");
        npm_tree(&escaping);
        std::os::unix::fs::symlink("../../../outside", escaping.join("pkg/out")).unwrap();
        let other = npm_key("files-2", &[], &toolchain());
        assert!(!store_npm(&escaping, &trees, &other).unwrap());
        assert!(!has_npm(&trees, &other));
    }

    // STOP-REMINDERS-01 (P4-13 first step): the cache keeps at most MAX_NPM_TREES trees and evicts the least recently
    // used one; handing a tree out counts as a use.
    #[cfg(unix)]
    #[test]
    fn the_npm_cache_evicts_the_least_recently_used_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let trees = tmp.path().join("npm-trees");
        std::fs::create_dir_all(&trees).unwrap();
        let fresh = tmp.path().join("wt/node_modules");
        npm_tree(&fresh);
        if !clones_between(&trees, &tmp.path().join("wt")) {
            return;
        }
        let keys: Vec<String> = (0..=MAX_NPM_TREES)
            .map(|i| npm_key(&format!("files-{i}"), &[], &toolchain()))
            .collect();
        let now = std::time::SystemTime::now();
        for (i, key) in keys.iter().take(MAX_NPM_TREES).enumerate() {
            assert!(store_npm(&fresh, &trees, key).unwrap());
            let age = std::time::Duration::from_secs(3600 * (10 - i as u64));
            let seal = std::fs::OpenOptions::new()
                .write(true)
                .open(seal_path(&trees.join(key)))
                .unwrap();
            seal.set_modified(now - age).unwrap();
        }
        // The oldest is used again, so the second oldest goes when the fifth tree is stored.
        let dst = tmp.path().join("slot/node_modules");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        assert!(clone_npm(&trees, &keys[0], &dst).unwrap().is_some());
        assert!(store_npm(&fresh, &trees, &keys[MAX_NPM_TREES]).unwrap());
        let kept: Vec<bool> = keys.iter().map(|k| has_npm(&trees, k)).collect();
        assert_eq!(kept, [true, false, true, true, true]);
        assert!(!seal_path(&trees.join(&keys[1])).exists());
    }
}
