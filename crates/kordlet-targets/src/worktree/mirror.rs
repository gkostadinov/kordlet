//! The bare mirror of a project on one node (`ARCHITECTURE.md` 4.12, P4-13). Flag `WarmWorktrees`.
//!
//! `<worker_state>/projects/<project>/mirror.git` is a bare repository every worktree borrows its objects from, so a
//! new worktree costs a checkout, not a clone. It fetches the remote's branches into its own `refs/heads/*` and adds
//! detached worktrees at exact revisions.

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

    /// Fetches every branch of the remote into the mirror's own branches.
    pub fn fetch(&self) -> Result<(), FailureCode> {
        self.git.git(
            &self.path,
            &[
                "fetch",
                "-q",
                "--prune",
                "--no-tags",
                "origin",
                "+refs/heads/*:refs/heads/*",
            ],
        )?;
        Ok(())
    }

    /// The commit a branch of the mirror points at.
    pub fn head(&self, branch: &str) -> Result<String, FailureCode> {
        Ok(self
            .git
            .git(&self.path, &["rev-parse", &format!("refs/heads/{branch}")])?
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

    /// Removes a worktree and forgets it.
    pub fn remove_worktree(&self, dir: &Path) -> Result<(), FailureCode> {
        let _ = self
            .git
            .try_git(&self.path, &["worktree", "remove", "--force", &path_arg(dir)])?;
        let _ = std::fs::remove_dir_all(dir);
        self.git.git(&self.path, &["worktree", "prune"])?;
        Ok(())
    }
}
