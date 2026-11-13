//! The pool of prepared worktrees and the card and gate worktrees taken from it (`ARCHITECTURE.md` 4.12, P4-13). Flag
//! `WarmWorktrees`.
//!
//! ```text
//! <project>/pool/wt-01 ... wt-0k     prepared worktrees at the tracked head
//! <project>/cards/<card>/            the card's worktree: lives for the whole card on this machine
//! <project>/gates/<card>-<commit>/   a clean checkout of an exact checkpoint for the trusted commands
//! ```
//!
//! A card takes a prepared worktree (a rename and a checkout of its base: well under 2 seconds on a fixture
//! repository) or keeps its own. Trusted gates run in a clean checkout of exactly the checkpoint commit, never in the
//! agent's working directory. Every use of a card worktree goes through the worktree lock (`wtlock`), which the
//! caller holds.

use std::path::{Path, PathBuf};

use kordlet_types::failure::FailureCode;

use super::checkout::{checkout_failed, is_identifier, is_revision, path_arg};
use super::mirror::BareMirror;

/// A project's worktrees on one node.
#[derive(Debug, Clone)]
pub struct Pool {
    mirror: BareMirror,
    root: PathBuf,
    size: usize,
}

impl Pool {
    /// The pool under `root` (the project's directory) with `size` prepared worktrees.
    pub fn new(mirror: BareMirror, root: &Path, size: usize) -> Pool {
        Pool {
            mirror,
            root: root.to_path_buf(),
            size,
        }
    }

    fn pool_dir(&self) -> PathBuf {
        self.root.join("pool")
    }

    /// The card's worktree directory.
    pub fn card_dir(&self, card_id: &str) -> PathBuf {
        self.root.join("cards").join(card_id)
    }

    /// The prepared worktrees now.
    pub fn prepared(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(self.pool_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(".git").exists())
            .collect();
        out.sort();
        out
    }

    /// Prepares worktrees at `rev` until the pool holds its size; answers how many were made.
    pub fn prepare(&self, rev: &str) -> Result<usize, FailureCode> {
        std::fs::create_dir_all(self.pool_dir()).map_err(|e| checkout_failed(&format!("Cannot make the pool: {e}")))?;
        let mut made = 0;
        let mut n = 0;
        while self.prepared().len() < self.size {
            n += 1;
            let dir = self.pool_dir().join(format!("wt-{n:02}"));
            if dir.exists() {
                continue;
            }
            self.mirror.add_worktree(&dir, rev)?;
            made += 1;
        }
        Ok(made)
    }

    fn checkout(&self, dir: &Path, rev: &str) -> Result<(), FailureCode> {
        let git = self.mirror.git();
        git.git(dir, &["checkout", "-q", "--force", "--detach", rev])?;
        git.git(dir, &["clean", "-q", "-fdx"])?;
        Ok(())
    }

    /// The card's worktree checked out at `rev`: its own when it has one, else a prepared one moved into place, else
    /// a new one.
    pub fn allocate(&self, card_id: &str, rev: &str) -> Result<PathBuf, FailureCode> {
        if !is_identifier(card_id) || !is_revision(rev) {
            return Err(checkout_failed("Invalid card or revision for a worktree"));
        }
        let dir = self.card_dir(card_id);
        if dir.join(".git").exists() {
            self.checkout(&dir, rev)?;
            return Ok(dir);
        }
        std::fs::create_dir_all(self.root.join("cards"))
            .map_err(|e| checkout_failed(&format!("Cannot make the card directory: {e}")))?;
        // Another allocation may take the same warm worktree first: a move that fails because its source is gone
        // tries the next one, and with none left a new worktree is made.
        for warm in self.prepared() {
            let moved = self
                .mirror
                .git()
                .try_git(
                    self.mirror.path(),
                    &["worktree", "move", &path_arg(&warm), &path_arg(&dir)],
                )?
                .ok();
            if moved {
                self.checkout(&dir, rev)?;
                return Ok(dir);
            }
            if warm.exists() && !dir.exists() {
                return Err(checkout_failed("A prepared worktree could not be moved into place"));
            }
            if dir.join(".git").exists() {
                self.checkout(&dir, rev)?;
                return Ok(dir);
            }
        }
        self.mirror.add_worktree(&dir, rev)?;
        Ok(dir)
    }

    /// A clean checkout of exactly `checkpoint` for the trusted commands; never the card's own directory.
    pub fn gate_checkout(&self, card_id: &str, checkpoint: &str) -> Result<PathBuf, FailureCode> {
        if !is_identifier(card_id) || !is_revision(checkpoint) {
            return Err(checkout_failed("Invalid card or checkpoint for a gate"));
        }
        let dir = self.root.join("gates").join(format!("{card_id}-{}", &checkpoint[..12]));
        if dir.exists() {
            self.mirror.remove_worktree(&dir)?;
        }
        std::fs::create_dir_all(self.root.join("gates"))
            .map_err(|e| checkout_failed(&format!("Cannot make the gate directory: {e}")))?;
        self.mirror.add_worktree(&dir, checkpoint)?;
        Ok(dir)
    }

    /// Removes a gate checkout after use, or a finished card's worktree.
    pub fn remove(&self, dir: &Path) -> Result<(), FailureCode> {
        self.mirror.remove_worktree(dir)
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::worktree::checkout::Git;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@localhost",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_card_takes_a_warm_worktree_fast_and_a_gate_never_shares_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, project) = (tmp.path().join("origin"), tmp.path().join("project"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        for n in 0..50 {
            std::fs::write(origin.join(format!("f{n}.txt")), format!("{n}\n")).unwrap();
        }
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "base"]);
        let base = git(&origin, &["rev-parse", "HEAD"]);
        std::fs::write(origin.join("f0.txt"), "changed\n").unwrap();
        git(&origin, &["commit", "-q", "-am", "next"]);
        let next = git(&origin, &["rev-parse", "HEAD"]);
        let mirror = BareMirror::open(
            Git::new(&tmp.path().join("state")),
            &project.join("mirror.git"),
            &origin.to_string_lossy(),
        )
        .unwrap();
        mirror.fetch().unwrap();
        assert_eq!(mirror.head("main").unwrap(), next);
        let pool = Pool::new(mirror, &project, 2);
        assert_eq!(pool.prepare(&base).unwrap(), 2);
        let started = Instant::now();
        let card = pool.allocate("card-1", &base).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(pool.prepared().len(), 1, "it took a prepared worktree");
        assert_eq!(git(&card, &["rev-parse", "HEAD"]), base);
        // The agent edits; the card keeps its worktree and moves to a new base.
        std::fs::write(card.join("scratch.txt"), "work in progress").unwrap();
        let again = pool.allocate("card-1", &next).unwrap();
        assert_eq!(again, card);
        assert_eq!(git(&card, &["rev-parse", "HEAD"]), next);
        // The gate is a clean checkout of exactly the checkpoint, apart from the agent's directory.
        std::fs::write(card.join("dirty.txt"), "agent").unwrap();
        let gate = pool.gate_checkout("card-1", &next).unwrap();
        assert_ne!(gate, card);
        assert!(!gate.starts_with(&card) && !card.starts_with(&gate));
        assert_eq!(git(&gate, &["rev-parse", "HEAD"]), next);
        assert!(!gate.join("dirty.txt").exists());
        pool.remove(&gate).unwrap();
        assert!(!gate.exists());
        assert!(pool.allocate("../escape", &base).is_err());
    }
}
