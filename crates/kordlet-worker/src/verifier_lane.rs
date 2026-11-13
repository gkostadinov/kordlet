//! The verifier lane (`ARCHITECTURE.md` 7.4, P7-04). A frozen safety surface (F6).
//!
//! Deterministic oracles need a toolchain, so they run on a worker, but only after the candidate session has ended
//! and its sandbox directory has been destroyed: the agent under test never coexists with hidden material on disk or
//! in time. [`verify`] refuses while the candidate's sandbox directory still exists, then, in a fresh directory, clones
//! the replay repository, applies the candidate's patch, writes the oracle's files (held in memory until now), runs
//! each check through the trusted command runner (no model in the loop; the caller's runner closes egress), keys the
//! results by opaque ids, and wipes the directory whatever happened. A check that could not run is `Unscored`, never
//! a failure; a patch that does not apply fails every check (that is the candidate's output).

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, CollectSink, Runner};
use kordlet_targets::worktree::checkout::Git;
use sha2::{Digest, Sha256};

/// The longest one check runs.
pub const CHECK_DEADLINE: Duration = Duration::from_secs(900);

/// One oracle check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleCheck {
    pub name: String,
    pub argv: Vec<String>,
}

/// The oracle: files to add to the checkout and the checks to run there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleBundle {
    pub files: Vec<(String, Vec<u8>)>,
    pub checks: Vec<OracleCheck>,
}

/// One check's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    Pass,
    Fail,
    Unscored,
}

/// The results, keyed by opaque ids.
pub type CheckResults = BTreeMap<String, CheckOutcome>;

/// Why the lane did not run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error("the candidate's sandbox directory still exists")]
    CandidateAlive,
    #[error("the verifier directory is not fresh")]
    NotFresh,
    #[error("an oracle file path leaves the checkout")]
    OraclePath,
    #[error("the replay repository could not be cloned")]
    Clone,
}

/// The lane's tools.
pub struct Lane {
    pub git: Git,
    pub runner: Arc<dyn Runner>,
    /// Where fresh verifier directories are made.
    pub work_root: PathBuf,
}

/// The opaque id of a check for one run.
pub fn opaque_id(nonce: &str, name: &str) -> String {
    let h = Sha256::digest(format!("{nonce}\0{name}").as_bytes());
    hex::encode(&h[..8])
}

fn safe_rel(path: &str) -> bool {
    let p = Path::new(path);
    !path.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

struct Wipe(Vec<PathBuf>);

impl Drop for Wipe {
    fn drop(&mut self) {
        for p in &self.0 {
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(p);
            } else {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// Runs the oracle on the candidate's patch. `candidate_sandbox` is the candidate session's sandbox directory, which
/// must be gone; `replay_repo` is the truncated repository at the base; `nonce` is fresh per run.
pub fn verify(
    lane: &Lane,
    candidate_sandbox: &Path,
    replay_repo: &Path,
    patch: &str,
    oracle: &OracleBundle,
    nonce: &str,
) -> Result<CheckResults, VerifyError> {
    if candidate_sandbox.exists() {
        return Err(VerifyError::CandidateAlive);
    }
    if oracle.files.iter().any(|(p, _)| !safe_rel(p)) {
        return Err(VerifyError::OraclePath);
    }
    let dir = lane.work_root.join(format!("verify-{nonce}"));
    let patch_file = lane.work_root.join(format!("verify-{nonce}.patch"));
    if dir.exists() || patch_file.exists() {
        return Err(VerifyError::NotFresh);
    }
    let _wipe = Wipe(vec![dir.clone(), patch_file.clone()]);
    std::fs::create_dir_all(&lane.work_root).map_err(|_| VerifyError::Clone)?;
    let s = |p: &Path| p.display().to_string();
    let cloned = lane
        .git
        .try_git(
            &lane.work_root,
            &["clone", "-q", "--no-local", &s(replay_repo), &s(&dir)],
        )
        .is_ok_and(|o| o.ok());
    if !cloned {
        return Err(VerifyError::Clone);
    }
    let _ = lane.git.try_git(&dir, &["remote", "remove", "origin"]);
    let ids = |outcome: CheckOutcome| -> CheckResults {
        oracle
            .checks
            .iter()
            .map(|c| (opaque_id(nonce, &c.name), outcome))
            .collect()
    };
    if !patch.trim().is_empty() {
        if std::fs::write(&patch_file, patch).is_err() {
            return Ok(ids(CheckOutcome::Unscored));
        }
        let applied = lane
            .git
            .try_git(&dir, &["apply", "--whitespace=nowarn", &s(&patch_file)])
            .is_ok_and(|o| o.ok());
        if !applied {
            return Ok(ids(CheckOutcome::Fail));
        }
    }
    for (rel, bytes) in &oracle.files {
        let path = dir.join(rel);
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, bytes));
        if written.is_err() {
            return Ok(ids(CheckOutcome::Unscored));
        }
    }
    let cancel = CancelToken::new();
    let mut out = CheckResults::new();
    for check in &oracle.checks {
        let outcome = if check.argv.is_empty() {
            CheckOutcome::Unscored
        } else {
            let cmd = BoundedCommand::new(check.argv.iter().cloned(), &dir, CHECK_DEADLINE);
            let mut sink = CollectSink::default();
            match lane.runner.run(&cmd, &mut sink, &cancel) {
                Ok(r) if r.timed_out => CheckOutcome::Unscored,
                Ok(r) => match r.exit_code {
                    Some(0) => CheckOutcome::Pass,
                    Some(_) => CheckOutcome::Fail,
                    None => CheckOutcome::Unscored,
                },
                Err(_) => CheckOutcome::Unscored,
            }
        };
        out.insert(opaque_id(nonce, &check.name), outcome);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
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
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn setup(root: &Path) -> (Lane, PathBuf) {
        let repo = root.join("replay");
        std::fs::create_dir_all(&repo).unwrap();
        git_cmd(&repo, &["init", "-q"]);
        std::fs::write(repo.join("value.txt"), "1\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-qm", "base"]);
        let lane = Lane {
            git: Git::new(&root.join("git-state")),
            runner: Arc::new(kordlet_proc::run::SystemRunner),
            work_root: root.join("lane"),
        };
        (lane, repo)
    }

    fn oracle() -> OracleBundle {
        OracleBundle {
            files: vec![("oracle/check.sh".into(), b"grep -q '^2$' value.txt\n".to_vec())],
            checks: vec![
                OracleCheck {
                    name: "value is two".into(),
                    argv: vec!["sh".into(), "oracle/check.sh".into()],
                },
                OracleCheck {
                    name: "toolchain".into(),
                    argv: vec!["/nonexistent/tool".into()],
                },
            ],
        }
    }

    const PATCH: &str = "diff --git a/value.txt b/value.txt\n--- a/value.txt\n+++ b/value.txt\n@@ -1 +1 @@\n-1\n+2\n";

    #[test]
    fn oracle_files_never_exist_while_the_candidate_is_alive_and_the_lane_wipes_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (lane, repo) = setup(tmp.path());
        let sandbox = tmp.path().join("candidate-sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        // While the candidate is alive, a watcher looks for the oracle's file anywhere under the test root.
        let seen = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (seen, stop, root) = (seen.clone(), stop.clone(), tmp.path().to_path_buf());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let mut stack = vec![root.clone()];
                    while let Some(d) = stack.pop() {
                        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                            let p = e.path();
                            if p.file_name().is_some_and(|n| n == "check.sh") {
                                seen.store(true, Ordering::SeqCst);
                            }
                            if e.file_type().is_ok_and(|t| t.is_dir()) {
                                stack.push(p);
                            }
                        }
                    }
                }
            })
        };
        assert_eq!(
            verify(&lane, &sandbox, &repo, PATCH, &oracle(), "n1"),
            Err(VerifyError::CandidateAlive),
            "the lane refuses while the candidate's sandbox exists"
        );
        std::thread::sleep(Duration::from_millis(50));
        stop.store(true, Ordering::SeqCst);
        watcher.join().unwrap();
        assert!(
            !seen.load(Ordering::SeqCst),
            "no oracle file existed while the candidate was alive"
        );
        // The candidate ends and its sandbox is destroyed: now the lane runs.
        std::fs::remove_dir_all(&sandbox).unwrap();
        let results = verify(&lane, &sandbox, &repo, PATCH, &oracle(), "n2").unwrap();
        assert_eq!(results[&opaque_id("n2", "value is two")], CheckOutcome::Pass);
        assert_eq!(
            results[&opaque_id("n2", "toolchain")],
            CheckOutcome::Unscored,
            "never zero"
        );
        assert!(!results.keys().any(|k| k.contains("value")), "ids are opaque");
        assert!(!lane.work_root.join("verify-n2").exists(), "the directory is wiped");
        // A patch that does not apply fails every check; a reused nonce is refused.
        let bad = verify(&lane, &sandbox, &repo, "not a patch\n", &oracle(), "n3").unwrap();
        assert!(bad.values().all(|c| *c == CheckOutcome::Fail));
        std::fs::create_dir_all(lane.work_root.join("verify-n4")).unwrap();
        assert_eq!(
            verify(&lane, &sandbox, &repo, PATCH, &oracle(), "n4"),
            Err(VerifyError::NotFresh)
        );
        let mut escape = oracle();
        escape.files[0].0 = "../outside.sh".into();
        assert_eq!(
            verify(&lane, &sandbox, &repo, PATCH, &escape, "n5"),
            Err(VerifyError::OraclePath)
        );
    }
}
