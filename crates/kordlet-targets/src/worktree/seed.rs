//! WARM-BUILD-01: a card worktree starts its first build from another card's build output.
//!
//! Every card of a project gets its own worktree, so its agent's first `cargo` build compiled every dependency from
//! scratch, minutes of a loaded machine for each card, although a finished card worktree of the same project beside it
//! held them all. When a card's worktree is taken, each Cargo build directory (`target` beside a `Cargo.toml`) it does
//! not have yet is cloned from the newest finished card worktree of the same project that has it, by copy-on-write
//! only ([`super::cache::clone_tree`]: APFS clonefile, a reflink): where the filesystem would copy instead, nothing is
//! seeded and the build is as cold as before.
//!
//! A donor is used only while its lock can be taken (no attempt runs in it, nothing of an earlier one is left
//! running), and the lock is held for the clone. Cargo then rebuilds only what changed: every file of the receiving
//! worktree (outside `target`, `.git` and `node_modules`) is stamped with the time of the seed, newer than anything
//! the donor built, so every crate whose sources live in the worktree (its own crates, path dependencies on other
//! crates of the worktree, files a build script watches) always rebuilds from the receiving worktree's own sources,
//! while dependencies, whose sources are outside the worktree, are reused. A crate directory reached through a
//! symbolic link is never seeded, so a seed never writes outside the worktree. Seeding never fails a checkout.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::wtlock::{Holder, WorktreeLock};

/// How deep under a worktree a Cargo build directory is looked for (`target`, `engine/target`, `apps/x/src-tauri/target`).
pub const SEED_DEPTH: usize = 3;

/// Directories never searched or stamped.
const SKIP: [&str; 3] = [".git", "node_modules", "target"];

/// The Cargo build directories under `root` (a `target` directory beside a `Cargo.toml`), relative to it, at most
/// [`SEED_DEPTH`] levels down, never inside `.git`, `node_modules` or another `target`; sorted.
pub fn cargo_targets(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(PathBuf::new(), 0usize)];
    while let Some((rel, depth)) = stack.pop() {
        let dir = root.join(&rel);
        if dir.join("Cargo.toml").is_file() && is_real_dir(&dir.join("target")) {
            out.push(rel.join("target"));
        }
        if depth >= SEED_DEPTH - 1 {
            continue;
        }
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if SKIP.contains(&name) || name.starts_with('.') {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push((rel.join(name), depth + 1));
            }
        }
    }
    out.sort();
    out
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Whether the crate directory `rel` (relative to `root`) is reached through real directories only, none of them a
/// symbolic link, and holds a real `Cargo.toml`: a seed then writes only inside `root`.
fn real_crate_dir(root: &Path, rel: &Path) -> bool {
    let mut at = root.to_path_buf();
    for part in rel.components() {
        let std::path::Component::Normal(part) = part else {
            return false;
        };
        at.push(part);
        if !is_real_dir(&at) {
            return false;
        }
    }
    std::fs::symlink_metadata(at.join("Cargo.toml")).is_ok_and(|m| m.is_file())
}

/// The newest change time of a build directory (its own modification time), for ordering donors.
fn built_at(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Seeds the Cargo build directories `dir` (a card worktree being taken) lacks from the newest other card worktree
/// under `cards` (the project's card directory) that has them and whose lock `holder` can take. Answers the build
/// directories seeded, relative to `dir`. Only a build directory whose crate `dir` has too (its `Cargo.toml`, reached
/// through real directories) is seeded, and every file of `dir` is then stamped (see the module).
pub fn seed_builds(cards: &Path, dir: &Path, holder: &Holder) -> Vec<PathBuf> {
    let mut donors: Vec<(SystemTime, PathBuf, Vec<PathBuf>)> = std::fs::read_dir(cards)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p != dir && p.join(".git").exists() && is_real_dir(p))
        .filter_map(|p| {
            let targets = cargo_targets(&p);
            let newest = targets.iter().map(|t| built_at(&p.join(t))).max()?;
            Some((newest, p, targets))
        })
        .collect();
    donors.sort_by_key(|d| std::cmp::Reverse(d.0));
    let mut seeded = Vec::new();
    for (_, donor, targets) in donors {
        let wanted: Vec<&PathBuf> = targets
            .iter()
            .filter(|t| !seeded.contains(*t))
            .filter(|t| {
                real_crate_dir(dir, t.parent().unwrap_or(Path::new("")))
                    && std::fs::symlink_metadata(dir.join(t)).is_err()
            })
            .collect();
        if wanted.is_empty() {
            continue;
        }
        // The donor's lock, held for the clone: nothing builds there meanwhile. A busy donor is passed over.
        let Ok(guard) = WorktreeLock::acquire(&donor, holder.clone()) else {
            continue;
        };
        for target in wanted {
            match super::cache::clone_tree(&donor.join(target), &dir.join(target)) {
                Ok(true) => seeded.push(target.clone()),
                // The filesystem would copy instead: no donor can be cloned onto this one.
                Ok(false) => {
                    drop(guard);
                    return finish(dir, seeded);
                }
                Err(e) => {
                    tracing::warn!(target: "kordlet::worktree", donor = %donor.display(), target = %target.display(), error = %e, "a build directory could not be seeded; the build starts cold");
                }
            }
        }
        drop(guard);
    }
    finish(dir, seeded)
}

fn finish(dir: &Path, seeded: Vec<PathBuf>) -> Vec<PathBuf> {
    if !seeded.is_empty() {
        stamp(dir, SystemTime::now());
    }
    seeded
}

/// Sets the modification time of every regular file under `dir`, outside `.git`, `node_modules` and `target`, to `at`.
/// Symbolic links are neither followed nor stamped.
fn stamp(dir: &Path, at: SystemTime) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                if entry.file_name().to_str().is_some_and(|n| SKIP.contains(&n)) {
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() {
                // Setting an explicit time needs only ownership, not write access.
                if let Ok(file) = std::fs::File::open(&path) {
                    let _ = file.set_modified(at);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn worktree(root: &Path) {
        write(&root.join(".git"), "gitdir: elsewhere\n");
        write(&root.join("engine/Cargo.toml"), "[package]\nname = \"engine\"\n");
        write(&root.join("engine/src/lib.rs"), "pub fn f() {}\n");
        write(&root.join("app/package.json"), "{}\n");
    }

    #[test]
    fn build_directories_are_found_beside_a_manifest_and_not_inside_skipped_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("Cargo.toml"), "[workspace]\n");
        write(&root.join("target/debug/x"), "x");
        write(&root.join("engine/Cargo.toml"), "[package]\n");
        write(&root.join("engine/target/debug/x"), "x");
        write(&root.join("a/b/c/Cargo.toml"), "[package]\n");
        write(&root.join("a/b/c/target/x"), "too deep");
        write(&root.join("node_modules/p/Cargo.toml"), "[package]\n");
        write(&root.join("node_modules/p/target/x"), "skipped");
        write(&root.join("docs/target/x"), "no manifest beside it");
        assert_eq!(
            cargo_targets(root),
            [PathBuf::from("engine/target"), PathBuf::from("target")]
        );
    }

    // WARM-BUILD-01: a new card worktree gets the newest free donor's build output by copy-on-write, and its own crate's
    // files are stamped newer than anything the donor built, so Cargo rebuilds them from this worktree's sources.
    #[test]
    fn a_new_card_worktree_is_seeded_from_a_finished_one_where_the_filesystem_clones() {
        let dir = tempfile::tempdir().unwrap();
        let cards = dir.path().join("cards");
        let (old, new, taker) = (cards.join("run-old"), cards.join("run-new"), cards.join("run-taker"));
        for wt in [&old, &new, &taker] {
            worktree(wt);
        }
        write(&old.join("engine/target/debug/libdep.rlib"), "old");
        write(&new.join("engine/target/debug/libdep.rlib"), "new");
        let past = SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::open(old.join("engine/target"))
            .unwrap()
            .set_modified(past)
            .unwrap();
        for source in ["engine/src/lib.rs", "app/package.json"] {
            std::fs::File::open(taker.join(source))
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
        let holder = Holder::current("job-1", 1, 1);
        let clones = super::super::cache::clones_between(&new, &taker);
        let seeded = seed_builds(&cards, &taker, &holder);
        if !clones {
            assert!(seeded.is_empty(), "nothing is copied where the filesystem cannot clone");
            assert!(!taker.join("engine/target").exists());
            return;
        }
        assert_eq!(seeded, [PathBuf::from("engine/target")]);
        assert_eq!(
            std::fs::read_to_string(taker.join("engine/target/debug/libdep.rlib")).unwrap(),
            "new"
        );
        for source in ["engine/src/lib.rs", "app/package.json"] {
            let stamped = std::fs::metadata(taker.join(source)).unwrap().modified().unwrap();
            assert!(
                stamped > past + std::time::Duration::from_secs(1800),
                "every source of the worktree is stamped: {source}"
            );
        }
        // The donor's lock was given back, and a worktree that has its build directory is not seeded again.
        assert!(WorktreeLock::acquire(&new, Holder::current("job-2", 1, 1)).is_ok());
        assert!(seed_builds(&cards, &taker, &holder).is_empty());
    }

    // A donor in use (its lock held) is passed over for the next one; with none free nothing is seeded.
    #[test]
    fn a_donor_in_use_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let cards = dir.path().join("cards");
        let (busy, taker) = (cards.join("run-busy"), cards.join("run-taker"));
        worktree(&busy);
        worktree(&taker);
        write(&busy.join("engine/target/debug/libdep.rlib"), "busy");
        let _held = WorktreeLock::acquire(&busy, Holder::current("job-busy", 1, 1)).unwrap();
        let seeded = seed_builds(&cards, &taker, &Holder::current("job-1", 1, 1));
        assert!(seeded.is_empty());
        assert!(!taker.join("engine/target").exists());
    }

    // A crate directory reached through a symbolic link is never seeded: the seed would write outside the worktree.
    #[cfg(unix)]
    #[test]
    fn a_crate_reached_through_a_symbolic_link_is_not_seeded() {
        let dir = tempfile::tempdir().unwrap();
        let cards = dir.path().join("cards");
        let (donor, taker) = (cards.join("run-donor"), cards.join("run-taker"));
        worktree(&donor);
        write(&donor.join("engine/target/debug/libdep.rlib"), "x");
        write(&taker.join(".git"), "gitdir: elsewhere\n");
        let outside = dir.path().join("outside");
        write(&outside.join("Cargo.toml"), "[package]\n");
        std::os::unix::fs::symlink(&outside, taker.join("engine")).unwrap();
        assert!(seed_builds(&cards, &taker, &Holder::current("job-1", 1, 1)).is_empty());
        assert!(!outside.join("target").exists());
        assert!(!real_crate_dir(&taker, Path::new("engine")));
        assert!(real_crate_dir(&donor, Path::new("engine")));
    }

    // A build directory whose crate the new worktree does not have is not seeded.
    #[test]
    fn only_crates_the_worktree_has_are_seeded() {
        let dir = tempfile::tempdir().unwrap();
        let cards = dir.path().join("cards");
        let (donor, taker) = (cards.join("run-donor"), cards.join("run-taker"));
        worktree(&donor);
        write(&taker.join(".git"), "gitdir: elsewhere\n");
        write(&donor.join("engine/target/debug/libdep.rlib"), "x");
        assert!(seed_builds(&cards, &taker, &Holder::current("job-1", 1, 1)).is_empty());
    }
}
