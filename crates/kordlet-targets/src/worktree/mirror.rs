//! The bare mirror of a project on one node (`ARCHITECTURE.md` 4.12, P4-13). Flag `WarmWorktrees`.
//!
//! `<worker_state>/projects/<project>/mirror.git` is a bare repository every worktree borrows its objects from, so a
//! new worktree costs a checkout, not a clone. It fetches the remote's branches into its remote-tracking refs and adds
//! detached worktrees at exact revisions.
//!
//! Every Git command on the mirror runs hardened ([`Git::harden`]): no hook, no filesystem monitor, and neither the
//! user's global nor the system configuration. A mirror Git can no longer read ([`BareMirror::healthy`]) is moved aside
//! ([`BareMirror::quarantine`]), so its next use makes a fresh one and fetches the project again.

use std::path::{Path, PathBuf};

use kordlet_types::failure::FailureCode;

use super::checkout::{Git, checkout_failed, is_revision, path_arg};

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

    /// Whether the mirror at `path` is one Git can still use: nothing there yet, or a bare repository whose refs and
    /// objects Git reads (`fsck --connectivity-only`). Asked after a mirror command failed, to tell a corrupt mirror
    /// from a failing fetch.
    pub fn healthy(git: &Git, path: &Path) -> bool {
        if std::fs::symlink_metadata(path).is_err() {
            return true;
        }
        git.harden(path, true);
        let ok = |args: &[&str]| git.try_git(path, args).is_ok_and(|o| o.ok());
        path.join("HEAD").is_file()
            && git
                .try_git(path, &["rev-parse", "--is-bare-repository"])
                .is_ok_and(|o| o.ok() && o.text() == "true")
            && ok(&["for-each-ref", "--count=1"])
            && ok(&["fsck", "--connectivity-only", "--no-progress", "--no-dangling"])
    }

    /// Moves a mirror Git cannot use aside, beside it as `<name>.corrupt-<unix seconds>`: kept, never deleted (it may
    /// hold an attempt's branch not yet in the enrolled repository). The next [`BareMirror::open`] makes a fresh
    /// mirror, and its first fetch takes the whole project again.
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
