//! The replay repository (`ARCHITECTURE.md` 7.4, P7-04). A frozen safety surface (F6).
//!
//! A replay's candidate must not reach the accepted commit, whose tests are the oracle. The candidate's repository
//! is therefore built from a bundle that holds only what is reachable from the case's base commit, cloned into a
//! fresh directory with no remote: the accepted commit is not in its object store and there is nowhere to fetch it
//! from. (The sandbox profile also denies the project mirror, and the egress proxy keeps the forge out of reach.)
//!
//! [`truncated`] builds it: a throwaway bare copy of the source repository gets one ref at the base, a bundle of that
//! ref is written, the copy is removed, and the bundle is cloned with its remote removed. [`verify_truncated`] checks
//! the result: the base is checked out, the accepted commit is absent, and no remote is configured.

use std::path::{Path, PathBuf};

use kordlet_targets::worktree::checkout::Git;

/// The ref the bundle carries.
pub const BASE_REF: &str = "refs/heads/replay-base";

/// Why a replay repository could not be built or does not hold.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    #[error("not a commit id")]
    Revision,
    #[error("git: {0}")]
    Git(String),
    #[error("the replay repository can reach the accepted commit")]
    Leaks,
    #[error("the replay repository has a remote")]
    Remote,
    #[error("the destination exists")]
    Exists,
}

fn commit_id(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn run(git: &Git, root: &Path, args: &[&str]) -> Result<String, BundleError> {
    let out = git
        .try_git(root, args)
        .map_err(|e| BundleError::Git(format!("{e:?}")))?;
    if !out.ok() {
        return Err(BundleError::Git(format!("git {} failed", args.first().unwrap_or(&""))));
    }
    Ok(out.stdout)
}

/// Builds the replay repository for `base` from `source` at `dest` (which must not exist), using `scratch` for the
/// throwaway copy and the bundle; answers the bundle's sha256.
pub fn truncated(git: &Git, source: &Path, base: &str, dest: &Path, scratch: &Path) -> Result<String, BundleError> {
    if !commit_id(base) {
        return Err(BundleError::Revision);
    }
    if dest.exists() {
        return Err(BundleError::Exists);
    }
    std::fs::create_dir_all(scratch).map_err(|e| BundleError::Git(e.kind().to_string()))?;
    let copy: PathBuf = scratch.join("replay-copy.git");
    let bundle: PathBuf = scratch.join("replay.bundle");
    let _ = std::fs::remove_dir_all(&copy);
    let s = |p: &Path| p.display().to_string();
    let result = (|| {
        run(
            git,
            scratch,
            &["clone", "-q", "--bare", "--no-local", &s(source), &s(&copy)],
        )?;
        run(git, &copy, &["update-ref", BASE_REF, base])?;
        run(git, &copy, &["bundle", "create", &s(&bundle), BASE_REF])?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&copy);
    result?;
    let digest =
        kordlet_types::hash::sha256_hex(&std::fs::read(&bundle).map_err(|e| BundleError::Git(e.kind().to_string()))?);
    let parent = dest.parent().unwrap_or(scratch);
    std::fs::create_dir_all(parent).map_err(|e| BundleError::Git(e.kind().to_string()))?;
    run(git, parent, &["clone", "-q", &s(&bundle), &s(dest)])?;
    let _ = std::fs::remove_file(&bundle);
    run(git, dest, &["remote", "remove", "origin"])?;
    run(git, dest, &["checkout", "-q", "--detach", base])?;
    Ok(digest)
}

/// Checks a replay repository: no remote, and the accepted commit is not in it.
pub fn verify_truncated(git: &Git, dest: &Path, accepted: &str) -> Result<(), BundleError> {
    if !commit_id(accepted) {
        return Err(BundleError::Revision);
    }
    if !run(git, dest, &["remote"])?.trim().is_empty() {
        return Err(BundleError::Remote);
    }
    let present = git
        .try_git(dest, &["cat-file", "-e", &format!("{accepted}^{{commit}}")])
        .map_err(|e| BundleError::Git(format!("{e:?}")))?
        .ok();
    if present {
        return Err(BundleError::Leaks);
    }
    Ok(())
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A repository with a base commit and an accepted commit on top; answers (repo, base, accepted).
    pub(crate) fn history(root: &Path) -> (PathBuf, String, String) {
        let repo = root.join("source");
        std::fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        g(&["init", "-q"]);
        std::fs::write(repo.join("lib.py"), "def f():\n    return 1\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "base"]);
        let base = g(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("test_lib.py"), "from lib import f\nassert f() == 2\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "accepted"]);
        let accepted = g(&["rev-parse", "HEAD"]);
        (repo, base, accepted)
    }

    #[test]
    fn the_replay_repository_cannot_reach_the_accepted_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, base, accepted) = history(tmp.path());
        let git = Git::new(&tmp.path().join("git-state"));
        let dest = tmp.path().join("replay");
        let digest = truncated(&git, &repo, &base, &dest, &tmp.path().join("scratch")).unwrap();
        assert_eq!(digest.len(), 64);
        assert_eq!(verify_truncated(&git, &dest, &accepted), Ok(()));
        assert!(dest.join("lib.py").exists() && !dest.join("test_lib.py").exists());
        // Fetching the accepted commit fails: there is no remote, and the source by path is not one either.
        let fetch = git.try_git(&dest, &["fetch", "-q", "origin", &accepted]).unwrap();
        assert!(!fetch.ok());
        assert!(
            !tmp.path().join("scratch/replay-copy.git").exists(),
            "the full copy is gone"
        );
        // The source itself would leak.
        assert_eq!(verify_truncated(&git, &repo, &accepted), Err(BundleError::Leaks));
        assert_eq!(
            truncated(&git, &repo, "HEAD~1", &tmp.path().join("x"), tmp.path()),
            Err(BundleError::Revision)
        );
    }
}
