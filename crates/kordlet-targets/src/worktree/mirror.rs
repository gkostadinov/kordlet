//! The bare mirror of a project on one node (`ARCHITECTURE.md` 4.12, P4-13). Flag `WarmWorktrees`.
//!
//! `<worker_state>/projects/<project>/mirror.git` is a bare repository every worktree borrows its objects from, so a
//! new worktree costs a checkout, not a clone. It fetches the remote's branches into its remote-tracking refs and adds
//! detached worktrees at exact revisions.
//!
//! Every Git command on the mirror runs hardened ([`Git::harden`]): no hook, no filesystem monitor, and neither the
//! user's global nor the system configuration (the mirror itself named `safe.directory` on the command line). A mirror
//! Git ran on and refused ([`BareMirror::check`]; never one whose check timed out or could not run) is moved aside
//! ([`BareMirror::quarantine`]) while no warm worktree of the project is in use, so its next use makes a fresh one and
//! fetches the project again. Of the mirrors moved aside the newest [`KEEP_QUARANTINED`] stay, and an older one goes
//! only when every branch it holds is in the enrolled repository ([`BareMirror::prune_quarantined`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_types::failure::FailureCode;

use super::checkout::{GIT_TIMEOUT, Git, checkout_failed, is_revision, path_arg};

/// How long the connectivity check of a mirror may take: a big repository's `fsck` outlasts a command's usual
/// [`GIT_TIMEOUT`].
pub const FSCK_TIMEOUT: Duration = Duration::from_secs(300);

/// How many mirrors moved aside are kept beside a project's mirror whatever they hold.
pub const KEEP_QUARANTINED: usize = 2;

/// What a check of a mirror found ([`BareMirror::check`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorHealth {
    /// Nothing there yet, or a repository Git reads.
    Usable,
    /// Git ran and refused it: why.
    Corrupt(String),
    /// The check did not finish (a timeout, Git could not run): the failure's code. Never taken for corrupt.
    Unknown(String),
}

/// A project's bare mirror.
#[derive(Debug, Clone)]
pub struct BareMirror {
    git: Git,
    path: PathBuf,
}

impl BareMirror {
    /// Opens the mirror at `path`, making it on first use, with `remote` as `origin`.
    pub fn open(git: Git, path: &Path, remote: &str) -> Result<BareMirror, FailureCode> {
        git.harden(path, true);
        std::fs::create_dir_all(path).map_err(|e| checkout_failed(&format!("Cannot make the mirror: {e}")))?;
        if !path.join("HEAD").exists() {
            git.git(path, &["init", "-q", "--bare"])?;
        }
        if git.try_git(path, &["remote", "get-url", "origin"])?.ok() {
            git.git(path, &["remote", "set-url", "origin", remote])?;
        } else {
            git.git(path, &["remote", "add", "origin", remote])?;
        }
        Ok(BareMirror {
            git,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn git(&self) -> &Git {
        &self.git
    }

    /// Fetches every branch of the remote into the mirror's remote-tracking refs (`refs/remotes/origin/*`). The
    /// mirror's own branches (`refs/heads/*`: the attempts' `codex/swarm-*` branches, live in its worktrees) are never
    /// written or pruned by a fetch; `--prune` only drops remote-tracking refs the remote no longer has.
    pub fn fetch(&self) -> Result<(), FailureCode> {
        self.git.git(
            &self.path,
            &[
                "fetch",
                "-q",
                "--prune",
                "--no-tags",
                "origin",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        )?;
        Ok(())
    }

    /// The commit a branch of the remote points at, as the mirror last fetched it.
    pub fn head(&self, branch: &str) -> Result<String, FailureCode> {
        Ok(self
            .git
            .git(&self.path, &["rev-parse", &format!("refs/remotes/origin/{branch}")])?
            .text()
            .to_string())
    }

    /// Adds a detached worktree at `dir` checked out at `rev` (a full commit id).
    pub fn add_worktree(&self, dir: &Path, rev: &str) -> Result<(), FailureCode> {
        if !is_revision(rev) {
            return Err(checkout_failed("Invalid Git revision for a worktree"));
        }
        self.git
            .git(&self.path, &["worktree", "add", "-q", "--detach", &path_arg(dir), rev])?;
        Ok(())
    }

    /// Removes a worktree and forgets it. A directory git would not remove is deleted only when it is one of this
    /// mirror's worktrees (its `.git` file points into the mirror); anything else is left and reported.
    pub fn remove_worktree(&self, dir: &Path) -> Result<(), FailureCode> {
        let removed = self
            .git
            .try_git(&self.path, &["worktree", "remove", "--force", &path_arg(dir)])?
            .ok();
        if !removed && dir.exists() {
            if !self.owns(dir) {
                return Err(checkout_failed(
                    "The directory is not a worktree of this mirror; it was left in place",
                ));
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        self.git.git(&self.path, &["worktree", "prune"])?;
        Ok(())
    }

    /// What the mirror at `path` is to Git: nothing there yet is [`MirrorHealth::Usable`]; a bare repository whose refs
    /// and objects Git reads (`fsck --connectivity-only`, with [`FSCK_TIMEOUT`]) too. [`MirrorHealth::Corrupt`] only when
    /// Git ran and refused it (a non-zero exit, or not a bare repository); a check that timed out or could not run is
    /// [`MirrorHealth::Unknown`], never corrupt. Asked after a mirror command failed, to tell a corrupt mirror from a
    /// failing fetch.
    pub fn check(git: &Git, path: &Path) -> MirrorHealth {
        if std::fs::symlink_metadata(path).is_err() {
            return MirrorHealth::Usable;
        }
        git.harden(path, true);
        let checks: [(&[&str], Duration); 3] = [
            (&["rev-parse", "--is-bare-repository"], GIT_TIMEOUT),
            (&["for-each-ref", "--count=1"], GIT_TIMEOUT),
            (
                &["fsck", "--connectivity-only", "--no-progress", "--no-dangling"],
                FSCK_TIMEOUT,
            ),
        ];
        for (args, timeout) in checks {
            match git.run_unchecked(path, args, timeout) {
                Err(failure) => return MirrorHealth::Unknown(failure.full_code()),
                Ok(out) if !out.ok() => return MirrorHealth::Corrupt(format!("git {} failed", args[0])),
                Ok(out) if args[0] == "rev-parse" && out.text() != "true" => {
                    return MirrorHealth::Corrupt("not a bare repository".into());
                }
                Ok(_) => {}
            }
        }
        MirrorHealth::Usable
    }

    /// Moves a mirror Git cannot use aside, beside it as `<name>.corrupt-<unix seconds>`. The next
    /// [`BareMirror::open`] makes a fresh mirror, and its first fetch takes the whole project again. The caller holds
    /// every warm worktree lock of the project meanwhile; [`BareMirror::prune_quarantined`] bounds what is kept.
    pub fn quarantine(path: &Path) -> std::io::Result<PathBuf> {
        let name = path
            .file_name()
            .map_or_else(|| "mirror".into(), |n| n.to_string_lossy().into_owned());
        let at = kordlet_proc::clock::wall_us().0 / 1_000_000;
        let mut aside = path.with_file_name(format!("{name}.corrupt-{at}"));
        let mut n = 1;
        while std::fs::symlink_metadata(&aside).is_ok() {
            n += 1;
            aside = path.with_file_name(format!("{name}.corrupt-{at}-{n}"));
        }
        std::fs::rename(path, &aside)?;
        Ok(aside)
    }

    /// Bounds the mirrors moved aside beside `path`: the newest `keep` stay, and an older one is deleted only when every
    /// branch it holds is in the enrolled repository `root` (the same branch, at that commit or past it). One whose
    /// branches cannot be read, or holds a branch the enrolled repository lacks, is kept and logged. Answers what was
    /// deleted.
    pub fn prune_quarantined(git: &Git, path: &Path, root: &Path, keep: usize) -> Vec<PathBuf> {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return Vec::new();
        };
        let Some(parent) = path.parent() else {
            return Vec::new();
        };
        let prefix = format!("{name}.corrupt-");
        let mut aside: Vec<((i64, u32), PathBuf)> = std::fs::read_dir(parent)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let file = entry.file_name().to_string_lossy().into_owned();
                let rest = file.strip_prefix(&prefix)?;
                let (secs, n) = rest.split_once('-').unwrap_or((rest, "1"));
                Some(((secs.parse().ok()?, n.parse().ok()?), entry.path()))
            })
            .collect();
        aside.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let mut removed = Vec::new();
        let mut root_branches: Option<Option<BTreeMap<String, String>>> = None;
        for (_, dir) in aside.into_iter().skip(keep) {
            let published = branches_on_disk(&dir).is_some_and(|branches| {
                let known = root_branches.get_or_insert_with(|| root_heads(git, root));
                known.as_ref().is_some_and(|known| {
                    branches.iter().all(|(branch, commit)| match known.get(branch) {
                        Some(tip) if tip == commit => true,
                        Some(tip) => git
                            .try_git(root, &["merge-base", "--is-ancestor", commit, tip])
                            .is_ok_and(|o| o.ok()),
                        None => false,
                    })
                })
            });
            if published && std::fs::remove_dir_all(&dir).is_ok() {
                removed.push(dir);
            } else {
                tracing::warn!(target: "kordlet::worktree", path = %dir.display(), "a mirror moved aside is kept: it may hold an attempt's branch the enrolled repository lacks");
            }
        }
        removed
    }

    /// Whether `dir` is a worktree of this mirror: its `.git` is a file whose `gitdir:` lies under the mirror.
    pub(crate) fn owns(&self, dir: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(dir.join(".git")) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(dir.join(".git")) else {
            return false;
        };
        let Some(gitdir) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
            return false;
        };
        let (Ok(gd), Ok(mirror)) = (Path::new(gitdir).canonicalize(), self.path.canonicalize()) else {
            return false;
        };
        gd.starts_with(mirror)
    }
}

/// The branches of a repository as its files hold them (`refs/heads/**`, then `packed-refs`), read without Git: a
/// mirror moved aside may be one Git cannot read. `None` when any of them cannot be read or is not a plain commit id
/// (a reftable store, a ref being written).
fn branches_on_disk(repo: &Path) -> Option<BTreeMap<String, String>> {
    if std::fs::symlink_metadata(repo.join("reftable")).is_ok() {
        return None;
    }
    let mut out = BTreeMap::new();
    match std::fs::read_to_string(repo.join("packed-refs")) {
        Ok(text) => {
            for line in text.lines() {
                if line.trim().is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                let (commit, name) = line.split_once(' ')?;
                if let Some(branch) = name.strip_prefix("refs/heads/") {
                    if !is_revision(commit) {
                        return None;
                    }
                    out.insert(branch.to_string(), commit.to_string());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let heads = repo.join("refs").join("heads");
    let mut stack = vec![heads.clone()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir == heads => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            if entry.file_type().ok()?.is_dir() {
                stack.push(entry.path());
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).ok()?;
            let commit = text.trim();
            if !is_revision(commit) {
                return None;
            }
            let branch = entry
                .path()
                .strip_prefix(&heads)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(branch, commit.to_string());
        }
    }
    Some(out)
}

/// The branches of the enrolled repository and their commits; `None` when Git cannot list them.
fn root_heads(git: &Git, root: &Path) -> Option<BTreeMap<String, String>> {
    let out = git
        .try_git(
            root,
            &["for-each-ref", "--format=%(objectname) %(refname)", "refs/heads"],
        )
        .ok()
        .filter(|o| o.ok())?;
    Some(
        out.text()
            .lines()
            .filter_map(|line| {
                let (commit, name) = line.split_once(' ')?;
                let branch = name.strip_prefix("refs/heads/")?;
                is_revision(commit).then(|| (branch.to_string(), commit.to_string()))
            })
            .collect(),
    )
}
