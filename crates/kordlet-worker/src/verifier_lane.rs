//! The verifier lane (`ARCHITECTURE.md` 7.4, P7-04). A frozen safety surface (F6).
//!
//! Deterministic oracles need a toolchain, so they run on a worker, but only after the candidate session has ended
//! and its sandbox directory has been destroyed: the agent under test never coexists with hidden material on disk or
//! in time. [`verify`] refuses while the candidate's sandbox directory still exists, then, in a fresh directory, clones
//! the replay repository, applies the candidate's patch, writes the oracle's files (held in memory until now), runs
//! each check through the trusted command runner (no model in the loop; the caller's runner closes egress and runs
//! under the session sandbox profile with a cleaned environment), keys the results by opaque ids, and wipes the
//! directory whatever happened, reporting a directory it could not remove. The directory is private (0700). A patch
//! that creates a symbolic link is refused, and no oracle file is written through a link, so a candidate cannot
//! redirect hidden material out of the directory. A check the lane could not run (spawn failure, exit 126 or 127,
//! no exit code) is `Unscored`, never a failure; a check that ran past its deadline, a non-zero exit and a patch that
//! does not apply are failures (that is the candidate's code). Two checks with one name are refused.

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
    #[error("two oracle checks share a name")]
    DuplicateCheck,
    #[error("the verifier directory could not be wiped; it is quarantined")]
    NotWiped,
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

impl Wipe {
    fn now(&self) -> bool {
        for p in &self.0 {
            if p.is_dir() {
                make_writable(p);
                let _ = std::fs::remove_dir_all(p);
            } else {
                let _ = std::fs::remove_file(p);
            }
        }
        self.0.iter().all(|p| std::fs::symlink_metadata(p).is_err())
    }
}

impl Drop for Wipe {
    fn drop(&mut self) {
        self.now();
    }
}

/// Makes a tree writable again so a read-only directory a check left (a module cache) does not survive the wipe.
fn make_writable(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(e.path());
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Whether a patch creates or changes a symbolic link (git mode 120000).
pub fn patch_makes_links(patch: &str) -> bool {
    patch.lines().any(|l| {
        let l = l.trim_start();
        (l.starts_with("new file mode") || l.starts_with("new mode") || l.starts_with("old mode"))
            && l.ends_with("120000")
            || l.starts_with("index ") && l.ends_with(" 120000")
    })
}

/// Whether any existing component of `rel` under `root` is a symbolic link.
fn through_link(root: &Path, rel: &str) -> bool {
    let mut p = root.to_path_buf();
    for c in Path::new(rel).components() {
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Writes one oracle file without following a link and without replacing anything the patch put there.
fn write_oracle(dir: &Path, rel: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if through_link(dir, rel) {
        return Err(std::io::Error::other("a path component is a symbolic link"));
    }
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if through_link(dir, rel) {
        return Err(std::io::Error::other("a path component is a symbolic link"));
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    f.write_all(bytes)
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
    let names: std::collections::BTreeSet<&str> = oracle.checks.iter().map(|c| c.name.as_str()).collect();
    if names.len() != oracle.checks.len() {
        return Err(VerifyError::DuplicateCheck);
    }
    let dir = lane.work_root.join(format!("verify-{nonce}"));
    let patch_file = lane.work_root.join(format!("verify-{nonce}.patch"));
    if dir.exists() || patch_file.exists() {
        return Err(VerifyError::NotFresh);
    }
    let wipe = Wipe(vec![dir.clone(), patch_file.clone()]);
    std::fs::create_dir_all(&lane.work_root).map_err(|_| VerifyError::Clone)?;
    let results = run_checks(lane, &dir, &patch_file, replay_repo, patch, oracle, nonce);
    if !wipe.now() {
        return Err(VerifyError::NotWiped);
    }
    results
}

fn run_checks(
    lane: &Lane,
    dir: &Path,
    patch_file: &Path,
    replay_repo: &Path,
    patch: &str,
    oracle: &OracleBundle,
    nonce: &str,
) -> Result<CheckResults, VerifyError> {
    let dir = dir.to_path_buf();
    let patch_file = patch_file.to_path_buf();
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let ids = |outcome: CheckOutcome| -> CheckResults {
        oracle
            .checks
            .iter()
            .map(|c| (opaque_id(nonce, &c.name), outcome))
            .collect()
    };
    if patch_makes_links(patch) {
        return Ok(ids(CheckOutcome::Fail));
    }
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
        if write_oracle(&dir, rel, bytes).is_err() {
            // The patch put something in the oracle's way (a link, a file of the same name): the candidate's doing.
            return Ok(ids(CheckOutcome::Fail));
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
                // Running past the deadline is the candidate's code hanging.
                Ok(r) if r.timed_out => CheckOutcome::Fail,
                Ok(r) => match r.exit_code {
                    Some(0) => CheckOutcome::Pass,
                    // The check's own command could not be run: the lane's fault, not the candidate's.
                    Some(126 | 127) | None => CheckOutcome::Unscored,
                    Some(_) => CheckOutcome::Fail,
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
        let mut twice = oracle();
        twice.checks[1].name = twice.checks[0].name.clone();
        assert_eq!(
            verify(&lane, &sandbox, &repo, PATCH, &twice, "n6"),
            Err(VerifyError::DuplicateCheck)
        );
    }

    #[test]
    fn a_patch_that_plants_a_link_never_receives_the_oracle() {
        let tmp = tempfile::tempdir().unwrap();
        let (lane, repo) = setup(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let link_patch = format!(
            "diff --git a/oracle b/oracle\nnew file mode 120000\nindex 0000000..1111111\n--- /dev/null\n+++ b/oracle\n@@ -0,0 +1 @@\n+{}\n\\ No newline at end of file\n",
            outside.display()
        );
        assert!(patch_makes_links(&link_patch));
        let gone = tmp.path().join("gone");
        let results = verify(&lane, &gone, &repo, &link_patch, &oracle(), "l1").unwrap();
        assert!(results.values().all(|c| *c == CheckOutcome::Fail));
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing was written outside"
        );
        assert!(!lane.work_root.join("verify-l1").exists());
    }
}
