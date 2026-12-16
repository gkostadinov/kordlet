//! The disk governor of one node (`ARCHITECTURE.md` 4.12, P4-13). Flag `WarmWorktrees`.
//!
//! Each node has a byte budget for Kordlet's trees, a free-space floor, and protected paths it never touches (the
//! owner's own worktrees). When the trees pass the budget or free space falls under the floor, [`DiskGovernor::plan`]
//! answers what to do, in this order: finished card worktrees past retention; cold dependency and build caches by
//! last use; pool extras. A dirty retained checkout is never deleted by Kordlet: it is bundled with its untracked
//! files into the artifact store and listed for the owner, who alone deletes it. A plan that still leaves the node
//! short is a typed capacity wait with the numbers (`capacity.disk_low`), never a silent stop.
//!
//! The plan is pure: the caller lists the candidates and performs the actions. The one exception is the build
//! directory the cards' Test commands share ([`SharedTarget`], WORKTREE-CLEANUP-01), which the worker trims itself
//! under the lock those commands build under.

use std::path::{Path, PathBuf};

/// What a candidate tree is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TreeKind {
    /// A card's worktree whose card finished, past retention.
    FinishedCard,
    DependencyCache,
    BuildCache,
    PoolExtra,
    /// A card's worktree still in use, a gate checkout in use, a landing worktree: never evicted.
    InUse,
}

/// One tree the governor may act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub kind: TreeKind,
    pub bytes: u64,
    /// Unix seconds of the last use.
    pub last_used: i64,
    /// Uncommitted or untracked work.
    pub dirty: bool,
}

/// What to do with a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Delete(PathBuf),
    /// Bundle its work (untracked files included) into the artifact store and list it for the owner; keep it.
    BundleAndList(PathBuf),
}

/// The governor's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Bytes the deletions free.
    pub frees: u64,
    /// Still short after the plan: `capacity.disk_low` with the numbers.
    pub short: Option<String>,
}

/// The budget, the floor and the protected paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskGovernor {
    pub budget_bytes: u64,
    pub floor_bytes: u64,
    pub protected_paths: Vec<PathBuf>,
}

impl DiskGovernor {
    /// Whether a path is a protected path or inside one (or holds one: deleting a parent would touch it).
    pub fn protects(&self, path: &Path) -> bool {
        self.protected_paths
            .iter()
            .any(|p| path.starts_with(p) || p.starts_with(path))
    }

    /// What to evict so the trees fit the budget and free space stays above the floor. `used` is the bytes of all
    /// Kordlet trees, `free` the free bytes of the volume.
    pub fn plan(&self, candidates: &[Candidate], used: u64, free: u64) -> Plan {
        let over_budget = used.saturating_sub(self.budget_bytes);
        let under_floor = self.floor_bytes.saturating_sub(free);
        let mut need = over_budget.max(under_floor);
        let mut actions = Vec::new();
        let mut frees = 0;
        if need == 0 {
            return Plan {
                actions,
                frees,
                short: None,
            };
        }
        let mut order: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| c.kind != TreeKind::InUse && !self.protects(&c.path))
            .collect();
        order.sort_by(|a, b| (a.kind, a.last_used, &a.path).cmp(&(b.kind, b.last_used, &b.path)));
        for c in order {
            if need == 0 {
                break;
            }
            if c.dirty {
                // Never deleted by Kordlet: kept for the owner, so it frees nothing.
                actions.push(Action::BundleAndList(c.path.clone()));
                continue;
            }
            actions.push(Action::Delete(c.path.clone()));
            frees += c.bytes;
            need = need.saturating_sub(c.bytes);
        }
        let short = (need > 0).then(|| {
            format!(
                "capacity.disk_low: {} MiB free, floor {} MiB; {} MiB used of a {} MiB budget; {} MiB more is needed",
                free / (1 << 20),
                self.floor_bytes / (1 << 20),
                used / (1 << 20),
                self.budget_bytes / (1 << 20),
                need.div_ceil(1 << 20)
            )
        });
        Plan { actions, frees, short }
    }
}

// ------------------------------------------------------------------------------------------- shared build target

/// WORKTREE-CLEANUP-01: a Rust build directory the cards' trusted commands share (the `CARGO_TARGET_DIR` a project's
/// Test command builds into), kept under a byte budget by the worker ([`SharedTarget::trim`]).
///
/// Every Test builds the workspace's own crates again, in a checkout of its own and often on another branch or feature
/// set, so their artifacts pile up there (65 GB on one worker on 2026-12-16), as the incremental states do. The
/// commands that build there take an exclusive lock on [`SharedTarget::lock`] for the whole build (`lockf -k <lock>
/// ...`, an `flock(2)` lock); the trim takes the same lock without waiting, so it never runs while a Test builds, and a
/// Test that starts meanwhile waits for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedTarget {
    pub dir: PathBuf,
    /// The lock file the builds hold.
    pub lock: PathBuf,
    /// Past this many bytes, incremental state and then the least recently written stale artifacts go.
    pub budget_bytes: u64,
    /// Nothing written for less than this many seconds is removed.
    pub stale_s: u64,
}

/// What one trim removed, or would remove on a dry run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrimReport {
    pub dry_run: bool,
    /// A build holds the lock: nothing was looked at.
    pub busy: bool,
    /// The directory's bytes before the trim.
    pub bytes_before: u64,
    /// The bytes the removed entries held.
    pub freed: u64,
    /// Stale artifacts of the workspace's own crates, or of checkouts that are gone, removed.
    pub stale: usize,
    /// Incremental compilation states removed for the budget.
    pub incremental: usize,
    /// Other stale artifacts (dependencies) removed for the budget, the least recently written first.
    pub evicted: usize,
}

impl TrimReport {
    /// The directory's bytes after the trim.
    pub fn bytes_after(&self) -> u64 {
        self.bytes_before.saturating_sub(self.freed)
    }

    /// Paths removed (or that would be).
    pub fn removed(&self) -> usize {
        self.stale + self.incremental + self.evicted
    }
}

/// What a group of artifacts was built from, read from its dependency information (`.d` files).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Built {
    /// From sources at least one of which is still there (a registry dependency, a checkout that exists).
    Live,
    /// From a checkout that is gone, or from a workspace's own sources named only relative to the checkout that built
    /// them: the next Test builds those again from its own checkout, so an old one is rarely used again.
    Stale,
    /// No dependency information: a build script's output, an incremental state.
    Unknown,
}

/// One group of artifacts that go together: every entry of a profile's `deps`, `.fingerprint` and `build` with the
/// same 16-hex metadata hash, or one entry of its `incremental`.
#[derive(Debug, Clone)]
struct Artifact {
    entries: Vec<PathBuf>,
    /// Unix seconds of the newest write to it.
    newest: i64,
    built: Built,
    incremental: bool,
}

/// The metadata hash in an artifact's name: the 16 lowercase hex digits after the first `-` that has them, followed by
/// the end of the name or a `.` (`libserde-51e978104f43ba84.rlib`, `kordlet-types-05a9864848563cf2`).
fn unit_hash(name: &str) -> Option<&str> {
    let bytes = name.as_bytes();
    for (at, _) in name.match_indices('-') {
        let start = at + 1;
        let end = start + 16;
        if end > bytes.len() {
            break;
        }
        let hex = bytes[start..end]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b));
        if hex && (end == bytes.len() || bytes[end] == b'.') {
            return Some(&name[start..end]);
        }
    }
    None
}

fn modified_s(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// The newest write to an entry: its own, and for a directory each direct child's.
fn newest_write(path: &Path) -> i64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    let mut newest = modified_s(&meta);
    if meta.is_dir() {
        for child in std::fs::read_dir(path).into_iter().flatten().flatten() {
            if let Ok(m) = child.metadata() {
                newest = newest.max(modified_s(&m));
            }
        }
    }
    newest
}

/// The bytes an entry takes on disk, links not followed and each file with several names counted once.
fn disk_bytes(path: &Path, seen: &mut std::collections::HashSet<(u64, u64)>) -> u64 {
    let size = |meta: &std::fs::Metadata, seen: &mut std::collections::HashSet<(u64, u64)>| -> u64 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
                return 0;
            }
            meta.blocks().saturating_mul(512)
        }
        #[cfg(not(unix))]
        {
            let _ = seen;
            meta.len()
        }
    };
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return size(&meta, seen);
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(size(&meta, seen));
            }
        }
    }
    total
}

/// The source paths a dependency information file names (Make syntax: `output: source source`, spaces escaped with a
/// backslash), at most `max` of them.
fn dep_sources(text: &str, max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        // The output is everything up to the first unescaped `: `.
        let mut rest = None;
        let mut escaped = false;
        for (at, c) in line.char_indices() {
            if c == ':' && !escaped && line[at + 1..].starts_with(' ') {
                rest = Some(&line[at + 2..]);
                break;
            }
            escaped = c == '\\' && !escaped;
        }
        let Some(rest) = rest else { continue };
        let mut word = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&' ') => {
                    word.push(' ');
                    chars.next();
                }
                ' ' => {
                    if !word.is_empty() && !out.contains(&word) {
                        out.push(std::mem::take(&mut word));
                    }
                    word.clear();
                }
                c => word.push(c),
            }
            if out.len() >= max {
                return out;
            }
        }
        if !word.is_empty() && !out.contains(&word) {
            out.push(word);
        }
        if out.len() >= max {
            break;
        }
    }
    out
}

/// What the dependency information files `infos` say an artifact was built from.
fn built_from(infos: &[PathBuf]) -> Built {
    let mut relative = false;
    let mut absolute = 0usize;
    for info in infos {
        let Ok(bytes) = kordlet_proc::fs::read_regular(info, 4 << 20) else {
            continue;
        };
        for source in dep_sources(&String::from_utf8_lossy(&bytes), 64) {
            if !Path::new(&source).is_absolute() {
                relative = true;
                continue;
            }
            if absolute >= 16 {
                continue;
            }
            absolute += 1;
            if std::fs::symlink_metadata(&source).is_ok() {
                return Built::Live;
            }
        }
    }
    if absolute > 0 || relative {
        Built::Stale
    } else {
        Built::Unknown
    }
}

/// The profile directories under `target` (those holding `deps` and `.fingerprint`: `debug`, `release`,
/// `<triple>/debug`), two levels deep at most.
fn profile_dirs(target: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(target.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if dir.join("deps").is_dir() && dir.join(".fingerprint").is_dir() {
            found.push(dir);
            continue;
        }
        if depth >= 2 {
            continue;
        }
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    found.sort();
    found
}

/// Every artifact group of the profiles under `target`.
fn artifacts(target: &Path) -> Vec<Artifact> {
    let mut out = Vec::new();
    for profile in profile_dirs(target) {
        let mut groups: std::collections::BTreeMap<String, (Artifact, Vec<PathBuf>)> = Default::default();
        for sub in ["deps", ".fingerprint", "build"] {
            for entry in std::fs::read_dir(profile.join(sub)).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(hash) = unit_hash(&name) else { continue };
                let path = entry.path();
                let (artifact, infos) = groups.entry(hash.to_string()).or_insert_with(|| {
                    (
                        Artifact {
                            entries: Vec::new(),
                            newest: 0,
                            built: Built::Unknown,
                            incremental: false,
                        },
                        Vec::new(),
                    )
                });
                artifact.newest = artifact.newest.max(newest_write(&path));
                if sub == "deps" && name.ends_with(".d") {
                    infos.push(path.clone());
                }
                if sub == "build" && entry.file_type().is_ok_and(|t| t.is_dir()) {
                    for file in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                        if file.file_name().to_string_lossy().ends_with(".d") {
                            infos.push(file.path());
                        }
                    }
                }
                artifact.entries.push(path);
            }
        }
        for (_, (mut artifact, infos)) in groups {
            artifact.built = built_from(&infos);
            out.push(artifact);
        }
        for entry in std::fs::read_dir(profile.join("incremental"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            out.push(Artifact {
                newest: newest_write(&path),
                entries: vec![path],
                built: Built::Unknown,
                incremental: true,
            });
        }
    }
    out
}

impl SharedTarget {
    /// Trims the directory under its lock, which it takes without waiting, and under Cargo's own locks in it: while a
    /// build holds any of them nothing is looked at ([`TrimReport::busy`]). First every stale artifact group of the workspace's own crates, or of a checkout that is
    /// gone ([`Built::Stale`]), that nothing wrote for [`SharedTarget::stale_s`]; then, while the directory is still over
    /// [`SharedTarget::budget_bytes`], incremental states and after them the other groups (dependencies, build script
    /// output) not written for as long, the least recently written first. A group goes whole (its library, metadata,
    /// objects, fingerprint and build directory), so Cargo rebuilds it rather than trusting a fingerprint whose output
    /// is gone. `now_s` is the wall clock in Unix seconds.
    pub fn trim(&self, now_s: i64, dry_run: bool) -> std::io::Result<TrimReport> {
        let mut report = TrimReport {
            dry_run,
            ..TrimReport::default()
        };
        if !std::fs::symlink_metadata(&self.dir).is_ok_and(|m| m.is_dir()) {
            return Ok(report);
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(&self.lock)?;
        if !kordlet_proc::lock::try_lock_settled(&lock)? || !kordlet_proc::lock::still_at(&lock, &self.lock) {
            report.busy = true;
            return Ok(report);
        }
        // Cargo's own locks too: a build that did not go through the Test command's lock holds them while it builds.
        let Some(cargo_locks) = cargo_locks(&self.dir)? else {
            report.busy = true;
            return Ok(report);
        };
        let mut seen = std::collections::HashSet::new();
        report.bytes_before = disk_bytes(&self.dir, &mut seen);
        let cutoff = now_s.saturating_sub(i64::try_from(self.stale_s).unwrap_or(i64::MAX));
        let mut groups = artifacts(&self.dir);
        groups.retain(|g| g.newest <= cutoff);
        groups.sort_by(|a, b| (a.newest, &a.entries).cmp(&(b.newest, &b.entries)));
        let mut freed = 0u64;
        let remove = |group: &Artifact, freed: &mut u64| {
            let mut seen = std::collections::HashSet::new();
            for entry in &group.entries {
                *freed = freed.saturating_add(disk_bytes(entry, &mut seen));
                if dry_run {
                    continue;
                }
                let gone = match std::fs::symlink_metadata(entry) {
                    Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(entry),
                    Ok(_) => std::fs::remove_file(entry),
                    Err(_) => Ok(()),
                };
                if let Err(e) = gone {
                    tracing::warn!(target: "kordlet::worktree", path = %entry.display(), error = %e, "a shared build artifact could not be removed");
                }
            }
        };
        let (stale, rest): (Vec<Artifact>, Vec<Artifact>) = groups
            .into_iter()
            .partition(|g| !g.incremental && g.built == Built::Stale);
        for group in &stale {
            remove(group, &mut freed);
            report.stale += 1;
        }
        let (before, budget) = (report.bytes_before, self.budget_bytes);
        let over = |freed: u64| before.saturating_sub(freed) > budget;
        let (incremental, others): (Vec<Artifact>, Vec<Artifact>) = rest.into_iter().partition(|g| g.incremental);
        let by_budget = |groups: &[Artifact], freed: &mut u64| -> usize {
            let mut n = 0;
            for group in groups {
                if !over(*freed) {
                    break;
                }
                remove(group, freed);
                n += 1;
            }
            n
        };
        report.incremental = by_budget(&incremental, &mut freed);
        report.evicted = by_budget(&others, &mut freed);
        report.freed = freed;
        drop(cargo_locks);
        drop(lock);
        Ok(report)
    }
}

/// The lock files Cargo holds while it builds in a target directory (`.cargo-lock`, `.cargo-build-lock`,
/// `.cargo-artifact-lock`: every `.cargo-*lock` it made in the directory and in each profile), each taken without
/// waiting; `None` when any is held. None is ever made here. Held for the trim, so a build that starts meanwhile waits
/// ("Blocking waiting for file lock on build directory").
fn cargo_locks(target: &Path) -> std::io::Result<Option<Vec<std::fs::File>>> {
    let mut dirs = vec![target.to_path_buf()];
    dirs.extend(profile_dirs(target));
    let mut held = Vec::new();
    for dir in dirs {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with(".cargo-") && name.ends_with("lock")) || !entry.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            let path = entry.path();
            let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            if !kordlet_proc::lock::try_lock_settled(&file)? {
                return Ok(None);
            }
            held.push(file);
        }
    }
    Ok(Some(held))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const MIB: u64 = 1 << 20;

    fn cand(path: &str, kind: TreeKind, mib: u64, last_used: i64, dirty: bool) -> Candidate {
        Candidate {
            path: PathBuf::from(path),
            kind,
            bytes: mib * MIB,
            last_used,
            dirty,
        }
    }

    fn governor() -> DiskGovernor {
        DiskGovernor {
            budget_bytes: 1000 * MIB,
            floor_bytes: 500 * MIB,
            protected_paths: vec![PathBuf::from("/owner/worktrees")],
        }
    }

    #[test]
    fn eviction_follows_the_order_and_keeps_dirty_work_for_the_owner() {
        let candidates = vec![
            cand("/k/pool/wt-03", TreeKind::PoolExtra, 100, 1, false),
            cand("/k/caches/deps/b", TreeKind::DependencyCache, 100, 50, false),
            cand("/k/caches/deps/a", TreeKind::DependencyCache, 100, 10, false),
            cand("/k/cards/c1", TreeKind::FinishedCard, 100, 90, true),
            cand("/k/cards/c2", TreeKind::FinishedCard, 100, 99, false),
            cand("/k/cards/c3", TreeKind::InUse, 100, 1, false),
        ];
        let plan = governor().plan(&candidates, 1250 * MIB, 10_000 * MIB);
        assert_eq!(
            plan.actions,
            [
                Action::BundleAndList("/k/cards/c1".into()),
                Action::Delete("/k/cards/c2".into()),
                Action::Delete("/k/caches/deps/a".into()),
                Action::Delete("/k/caches/deps/b".into()),
            ]
        );
        assert_eq!(plan.frees, 300 * MIB);
        assert!(plan.short.is_none());
        // Under the floor with nothing left to free: a typed wait with the numbers.
        let plan = governor().plan(
            &[cand("/k/cards/c3", TreeKind::InUse, 100, 1, false)],
            100 * MIB,
            100 * MIB,
        );
        assert!(
            plan.short
                .as_deref()
                .is_some_and(|s| s.starts_with("capacity.disk_low: 100 MiB free"))
        );
    }

    proptest! {
        /// Whatever the candidates and the pressure, nothing under (or above) a protected path is ever an action,
        /// nothing in use is touched, and nothing dirty is deleted.
        #[test]
        fn protected_paths_are_never_touched(
            entries in proptest::collection::vec((0usize..6, 0u8..5, 1u64..500, 0i64..100, any::<bool>()), 0..40),
            used in 0u64..5000,
            free in 0u64..2000,
        ) {
            let roots = ["/owner/worktrees/app", "/owner/worktrees", "/owner", "/k/cards", "/k/caches/deps", "/k/pool"];
            let kinds = [TreeKind::FinishedCard, TreeKind::DependencyCache, TreeKind::BuildCache, TreeKind::PoolExtra, TreeKind::InUse];
            let candidates: Vec<Candidate> = entries
                .iter()
                .enumerate()
                .map(|(n, (root, kind, mib, last, dirty))| cand(&format!("{}/t{n}", roots[*root]), kinds[*kind as usize], *mib, *last, *dirty))
                .collect();
            let g = governor();
            let plan = g.plan(&candidates, used * MIB, free * MIB);
            for action in &plan.actions {
                let (path, deleted) = match action {
                    Action::Delete(p) => (p, true),
                    Action::BundleAndList(p) => (p, false),
                };
                prop_assert!(!g.protects(path), "touched {}", path.display());
                let c = candidates.iter().find(|c| &c.path == path).expect("a candidate");
                prop_assert!(c.kind != TreeKind::InUse);
                prop_assert!(!(deleted && c.dirty));
            }
        }
    }

    // ---------------------------------------------------------------------------------- WORKTREE-CLEANUP-01

    fn write(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    /// One unit of a profile: its library, dependency information naming `sources`, and fingerprint.
    fn unit(profile: &Path, name: &str, hash: &str, sources: &[&str], bytes: usize) {
        let deps = profile.join("deps");
        write(&deps.join(format!("lib{name}-{hash}.rlib")), bytes);
        let out = deps.join(format!("{name}-{hash}.d"));
        std::fs::write(
            &out,
            format!(
                "{}: {}\n",
                out.display(),
                sources.join(" ").replace("my dir", "my\\ dir")
            ),
        )
        .unwrap();
        write(
            &profile
                .join(".fingerprint")
                .join(format!("{name}-{hash}"))
                .join("lib-x"),
            10,
        );
    }

    fn present(profile: &Path, name: &str, hash: &str) -> bool {
        profile.join("deps").join(format!("lib{name}-{hash}.rlib")).exists()
            || profile.join(".fingerprint").join(format!("{name}-{hash}")).exists()
    }

    #[test]
    fn artifact_names_and_dependency_information_are_read_as_cargo_writes_them() {
        assert_eq!(unit_hash("libserde-51e978104f43ba84.rlib"), Some("51e978104f43ba84"));
        assert_eq!(unit_hash("kordlet-types-05a9864848563cf2"), Some("05a9864848563cf2"));
        assert_eq!(
            unit_hash("build_script_build-0e2d115e9d8ba05d.d"),
            Some("0e2d115e9d8ba05d")
        );
        assert_eq!(
            unit_hash("kordlet_types-05a9864848563cf2.kordlet_types.abc-cgu.0.rcgu.o"),
            Some("05a9864848563cf2")
        );
        assert_eq!(unit_hash("serde-1.0.230"), None);
        assert_eq!(unit_hash("libfoo-0123456789abcdefg.rlib"), None);
        assert_eq!(unit_hash("libfoo-0123456789ABCDEF.rlib"), None);
        let text =
            "/t/deps/a-0123456789abcdef.d: /src/my\\ dir/lib.rs src/main.rs\n\n/src/my\\ dir/lib.rs:\nsrc/main.rs:\n";
        assert_eq!(dep_sources(text, 64), ["/src/my dir/lib.rs", "src/main.rs"]);
    }

    // The worker trims the cards' shared build directory as the owner's script did, under the lock the Test commands
    // build under: never while a build holds it; first the stale artifacts of workspace crates and of checkouts that
    // are gone; then, while over the budget, incremental states and other artifacts, the least recently written first;
    // nothing written recently; and on a dry run nothing at all.
    #[test]
    fn the_shared_target_is_trimmed_under_the_builds_lock_stale_first_then_to_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("card-target");
        let profile = target.join("debug");
        let live_src = dir.path().join("my dir/registry/serde/src/lib.rs");
        write(&live_src, 1);
        let gone_src = dir.path().join("worktrees/cards/run-1/crates/a/src/lib.rs");
        // Workspace crates (sources relative to the checkout) and a crate of a checkout that is gone: stale.
        unit(
            &profile,
            "kordlet_a",
            "00000000000000a1",
            &["crates/a/src/lib.rs"],
            4096,
        );
        unit(
            &profile,
            "kordlet_b",
            "00000000000000b2",
            &[&gone_src.to_string_lossy()],
            4096,
        );
        // A registry dependency whose sources are there: live.
        unit(
            &profile,
            "serde",
            "00000000000000c3",
            &[&live_src.to_string_lossy()],
            64 * 1024,
        );
        write(
            &profile.join("incremental/kordlet_a-1x2y/s-abc/dep-graph.bin"),
            64 * 1024,
        );
        let lock = dir.path().join("card-target.lock");
        let shared = SharedTarget {
            dir: target.clone(),
            lock: lock.clone(),
            budget_bytes: 1 << 40,
            stale_s: 3600,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // A build holds the lock: nothing is looked at.
        let held = std::fs::OpenOptions::new().read(true).write(true).open(&lock).ok();
        assert!(held.is_none(), "no lock file yet");
        std::fs::write(&lock, "").unwrap();
        let build = std::fs::File::open(&lock).unwrap();
        assert!(kordlet_proc::lock::try_lock_settled(&build).unwrap());
        let report = shared.trim(now + 7200, false).unwrap();
        assert!(report.busy && report.removed() == 0, "{report:?}");
        drop(build);

        // Written recently: nothing goes.
        let report = shared.trim(now, false).unwrap();
        assert!(
            !report.busy && report.removed() == 0 && report.bytes_before > 0,
            "{report:?}"
        );

        // A dry run reports the stale units and removes nothing.
        let report = shared.trim(now + 7200, true).unwrap();
        assert_eq!(
            (report.stale, report.incremental, report.evicted),
            (2, 0, 0),
            "{report:?}"
        );
        assert!(report.freed >= 8192 && present(&profile, "kordlet_a", "00000000000000a1"));

        // Under the budget: only the stale units go, whole.
        let report = shared.trim(now + 7200, false).unwrap();
        assert_eq!(
            (report.stale, report.incremental, report.evicted),
            (2, 0, 0),
            "{report:?}"
        );
        assert!(!present(&profile, "kordlet_a", "00000000000000a1"));
        assert!(!profile.join("deps/kordlet_a-00000000000000a1.d").exists());
        assert!(!present(&profile, "kordlet_b", "00000000000000b2"));
        assert!(present(&profile, "serde", "00000000000000c3"));
        assert!(profile.join("incremental/kordlet_a-1x2y").is_dir());
        assert!(report.bytes_after() < report.bytes_before);

        // Over the budget: incremental states first, then the rest, until it fits.
        let over = SharedTarget {
            budget_bytes: 100 * 1024,
            ..shared.clone()
        };
        let report = over.trim(now + 7200, false).unwrap();
        assert_eq!(
            (report.stale, report.incremental, report.evicted),
            (0, 1, 0),
            "{report:?}"
        );
        assert!(!profile.join("incremental/kordlet_a-1x2y").exists());
        assert!(present(&profile, "serde", "00000000000000c3"));
        let tight = SharedTarget {
            budget_bytes: 1024,
            ..shared
        };
        let report = tight.trim(now + 7200, false).unwrap();
        assert_eq!(report.evicted, 1, "{report:?}");
        assert!(!present(&profile, "serde", "00000000000000c3"));
        assert!(live_src.exists(), "sources are never touched");
    }

    // A build that did not take the Test command's lock still holds Cargo's own locks in the directory: the trim does not
    // run then either, and once they are free it does, holding them so a build that starts meanwhile waits.
    #[test]
    fn the_shared_target_is_not_trimmed_while_cargo_holds_its_own_lock() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("card-target");
        let profile = target.join("debug");
        unit(
            &profile,
            "kordlet_a",
            "00000000000000a1",
            &["crates/a/src/lib.rs"],
            4096,
        );
        let shared = SharedTarget {
            dir: target.clone(),
            lock: dir.path().join("card-target.lock"),
            budget_bytes: 1 << 40,
            stale_s: 3600,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        for name in [".cargo-lock", ".cargo-build-lock"] {
            let path = profile.join(name);
            std::fs::write(&path, "").unwrap();
            let cargo = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
            assert!(kordlet_proc::lock::try_lock_settled(&cargo).unwrap());
            let report = shared.trim(now + 7200, false).unwrap();
            assert!(report.busy && report.removed() == 0, "{name}: {report:?}");
            assert!(present(&profile, "kordlet_a", "00000000000000a1"));
            drop(cargo);
        }
        let report = shared.trim(now + 7200, false).unwrap();
        assert!(!report.busy && report.stale == 1, "{report:?}");
        assert!(profile.join(".cargo-lock").is_file(), "Cargo's lock files stay");
    }
}
