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
//!
//! The lane runs only on a worker with a fresh canary pass (`crate::canary`): a lane without one refuses. [`measure`]
//! measures an oracle itself, with no candidate: three runs of each check on the accepted commit and one on the base
//! with the oracle's files in place, in fresh private directories wiped afterwards; a check that could not run makes
//! the whole measurement unscored, never zero. [`SandboxedRunner`] is the trusted runner production uses: every check
//! runs through the `kordlet sandbox-exec` helper under [`trusted_profile`] (writes only under the lane's directory,
//! loopback only with no proxy, so egress is closed), and a node that cannot apply the profile runs nothing.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, CollectSink, OutputSink, RunError, RunResult, Runner, SystemRunner};
use kordlet_proc::sandbox::exec::{ProfileFile, support, wrap};
use kordlet_proc::sandbox::profile::SandboxProfile;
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
    #[error("the worker is refused for evaluation: {0}")]
    Canary(#[from] crate::canary::CanaryRefusal),
    #[error("not a commit id")]
    Revision,
    #[error("the oracle could not run ({0}): unscored")]
    Unscored(String),
}

/// The lane's tools.
pub struct Lane {
    pub git: Git,
    pub runner: Arc<dyn Runner>,
    /// Where fresh verifier directories are made.
    pub work_root: PathBuf,
    /// The worker's last canary result: without a fresh pass the lane refuses.
    pub canary: Option<crate::canary::CanaryResult>,
}

impl Lane {
    fn admitted(&self) -> Result<(), VerifyError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        crate::canary::admits(self.canary.as_ref(), now)?;
        Ok(())
    }
}

/// The profile the lane's checks run under: writes only under `work_root`, loopback only with no proxy (egress
/// closed), and the standard denies plus `deny` (the eval directory, the project mirror).
pub fn trusted_profile(work_root: &Path, deny: &[PathBuf]) -> SandboxProfile {
    let mut profile = SandboxProfile::workspace_write(work_root, Vec::new());
    for d in deny {
        profile = profile.deny(d.clone());
    }
    profile
}

/// The trusted runner: each command runs through the `sandbox-exec` helper under the profile. A profile this node
/// cannot apply refuses the command (the check is then unscored), never runs it unconfined.
pub struct SandboxedRunner {
    pub helper: PathBuf,
    pub profile: SandboxProfile,
}

impl Runner for SandboxedRunner {
    fn run(
        &self,
        cmd: &BoundedCommand,
        sink: &mut dyn OutputSink,
        cancel: &CancelToken,
    ) -> Result<RunResult, RunError> {
        if self.profile.is_bypass() {
            return Err(RunError::Refused("the trusted runner never runs unconfined".into()));
        }
        support(&self.profile).map_err(|e| RunError::Refused(e.to_string()))?;
        let file = ProfileFile::write(&self.profile).map_err(|e| RunError::Refused(e.to_string()))?;
        SystemRunner.run(&wrap(&self.helper, &file, cmd), sink, cancel)
    }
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
    lane.admitted()?;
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
    let mut out = CheckResults::new();
    for check in &oracle.checks {
        out.insert(opaque_id(nonce, &check.name), run_one(lane, &dir, &check.argv));
    }
    Ok(out)
}

/// Runs one check in `dir`.
fn run_one(lane: &Lane, dir: &Path, argv: &[String]) -> CheckOutcome {
    if argv.is_empty() {
        return CheckOutcome::Unscored;
    }
    let cancel = CancelToken::new();
    let cmd = BoundedCommand::new(argv.iter().cloned(), dir, CHECK_DEADLINE);
    let mut sink = CollectSink::default();
    match lane.runner.run(&cmd, &mut sink, &cancel) {
        // Running past the deadline is the code under test hanging.
        Ok(r) if r.timed_out => CheckOutcome::Fail,
        Ok(r) => match r.exit_code {
            Some(0) => CheckOutcome::Pass,
            // The check's own command could not be run: the lane's fault, not the code's.
            Some(126 | 127) | None => CheckOutcome::Unscored,
            Some(_) => CheckOutcome::Fail,
        },
        Err(_) => CheckOutcome::Unscored,
    }
}

/// The placeholder a check's argv may hold: the check then runs once per oracle test file.
pub const TEST_FILE: &str = "{test_file}";

/// One measured check of an oracle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measurement {
    pub name: String,
    /// Three runs on the accepted commit.
    pub accepted_runs: [bool; 3],
    /// One run on the base with the oracle's files in place.
    pub base_passed: bool,
}

/// The checks an oracle runs: a check whose argv holds [`TEST_FILE`] once per test file (named `<name>:<file>`),
/// any other check once.
pub fn expand(checks: &[OracleCheck], test_files: &[String]) -> Vec<OracleCheck> {
    let mut out = Vec::new();
    for c in checks {
        if c.argv.iter().any(|a| a.contains(TEST_FILE)) {
            for f in test_files {
                out.push(OracleCheck {
                    name: format!("{}:{f}", c.name),
                    argv: c.argv.iter().map(|a| a.replace(TEST_FILE, f)).collect(),
                });
            }
        } else {
            out.push(c.clone());
        }
    }
    out
}

fn commit_id(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// A fresh private checkout of `rev` from `mirror` at `dir`, with no remote.
fn checkout(lane: &Lane, mirror: &Path, rev: &str, dir: &Path) -> Result<(), VerifyError> {
    let s = |p: &Path| p.display().to_string();
    let ok = |root: &Path, args: &[&str]| lane.git.try_git(root, args).is_ok_and(|o| o.ok());
    if !ok(
        &lane.work_root,
        &["clone", "-q", "--no-local", "--no-checkout", &s(mirror), &s(dir)],
    ) || !ok(dir, &["checkout", "-q", "--detach", rev])
        || !ok(dir, &["remote", "remove", "origin"])
    {
        return Err(VerifyError::Clone);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Measures an oracle with no candidate: each check (after [`expand`]) runs three times on the accepted commit and
/// once on the base with the accepted commit's `test_files` in place. A check that could not run makes the whole
/// measurement [`VerifyError::Unscored`]; the directories are wiped whatever happened.
pub fn measure(
    lane: &Lane,
    mirror: &Path,
    base: &str,
    accepted: &str,
    test_files: &[String],
    checks: &[OracleCheck],
    nonce: &str,
) -> Result<Vec<Measurement>, VerifyError> {
    lane.admitted()?;
    if !commit_id(base) || !commit_id(accepted) {
        return Err(VerifyError::Revision);
    }
    if test_files.iter().any(|f| !safe_rel(f)) {
        return Err(VerifyError::OraclePath);
    }
    let checks = expand(checks, test_files);
    let names: std::collections::BTreeSet<&str> = checks.iter().map(|c| c.name.as_str()).collect();
    if names.len() != checks.len() {
        return Err(VerifyError::DuplicateCheck);
    }
    let on_accepted = lane.work_root.join(format!("measure-{nonce}-accepted"));
    let on_base = lane.work_root.join(format!("measure-{nonce}-base"));
    if on_accepted.exists() || on_base.exists() {
        return Err(VerifyError::NotFresh);
    }
    let wipe = Wipe(vec![on_accepted.clone(), on_base.clone()]);
    std::fs::create_dir_all(&lane.work_root).map_err(|_| VerifyError::Clone)?;
    let result = measure_in(
        lane,
        mirror,
        base,
        accepted,
        test_files,
        &checks,
        &on_accepted,
        &on_base,
    );
    if !wipe.now() {
        return Err(VerifyError::NotWiped);
    }
    result
}

fn outcome_bool(outcome: CheckOutcome, name: &str) -> Result<bool, VerifyError> {
    match outcome {
        CheckOutcome::Pass => Ok(true),
        CheckOutcome::Fail => Ok(false),
        CheckOutcome::Unscored => Err(VerifyError::Unscored(name.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
fn measure_in(
    lane: &Lane,
    mirror: &Path,
    base: &str,
    accepted: &str,
    test_files: &[String],
    checks: &[OracleCheck],
    on_accepted: &Path,
    on_base: &Path,
) -> Result<Vec<Measurement>, VerifyError> {
    checkout(lane, mirror, accepted, on_accepted)?;
    let mut files = Vec::new();
    for f in test_files {
        if through_link(on_accepted, f) {
            return Err(VerifyError::OraclePath);
        }
        // A test file the accepted commit deleted is not part of the oracle.
        if let Ok(bytes) = std::fs::read(on_accepted.join(f)) {
            files.push((f.clone(), bytes));
        }
    }
    // Three rounds over all checks, so a check's runs are not back to back.
    let mut runs: Vec<[bool; 3]> = vec![[false; 3]; checks.len()];
    for round in 0..3 {
        for (run, c) in runs.iter_mut().zip(checks) {
            run[round] = outcome_bool(run_one(lane, on_accepted, &c.argv), &c.name)?;
        }
    }
    checkout(lane, mirror, base, on_base)?;
    for (f, bytes) in &files {
        if through_link(on_base, f) {
            return Err(VerifyError::OraclePath);
        }
        let path = on_base.join(f);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| VerifyError::Clone)?;
        }
        std::fs::write(&path, bytes).map_err(|_| VerifyError::Clone)?;
    }
    let mut out = Vec::new();
    for (c, accepted_runs) in checks.iter().zip(runs) {
        out.push(Measurement {
            name: c.name.clone(),
            accepted_runs,
            base_passed: outcome_bool(run_one(lane, on_base, &c.argv), &c.name)?,
        });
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
            canary: Some(fresh_canary()),
        };
        (lane, repo)
    }

    pub(crate) fn now_us() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as i64
    }

    pub(crate) fn fresh_canary() -> crate::canary::CanaryResult {
        crate::canary::CanaryResult {
            passed: true,
            at_us: now_us(),
            failed: None,
        }
    }

    /// A source repository: the base (`value.txt` = 1), then the accepted commit (`value.txt` = 2 and its test).
    fn history(root: &Path) -> (PathBuf, String, String) {
        let repo = root.join("mirror");
        std::fs::create_dir_all(&repo).unwrap();
        git_cmd(&repo, &["init", "-q"]);
        std::fs::write(repo.join("value.txt"), "1\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-qm", "base"]);
        let base = git_cmd(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        std::fs::write(repo.join("value.txt"), "2\n").unwrap();
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(repo.join("tests/check.sh"), "grep -q '^2$' value.txt\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-qm", "accepted"]);
        let accepted = git_cmd(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        (repo, base, accepted)
    }

    #[test]
    fn measuring_an_oracle_runs_it_three_times_on_the_accepted_commit_and_once_on_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        let (lane, _) = setup(tmp.path());
        let (mirror, base, accepted) = history(tmp.path());
        let files = vec!["tests/check.sh".to_string()];
        let flip = "if [ -e ../flip ]; then rm ../flip; exit 1; else touch ../flip; fi";
        let checks = vec![
            OracleCheck {
                name: "test".into(),
                argv: vec!["sh".into(), TEST_FILE.into()],
            },
            OracleCheck {
                name: "always".into(),
                argv: vec!["true".into()],
            },
            OracleCheck {
                name: "flaky".into(),
                argv: vec!["sh".into(), "-c".into(), flip.into()],
            },
        ];
        let m = measure(&lane, &mirror, &base, &accepted, &files, &checks, "m1").unwrap();
        let by = |n: &str| m.iter().find(|x| x.name == n).unwrap().clone();
        assert_eq!(by("test:tests/check.sh").accepted_runs, [true; 3]);
        assert!(
            !by("test:tests/check.sh").base_passed,
            "the base fails the accepted commit's test"
        );
        assert!(by("always").base_passed);
        let f = by("flaky").accepted_runs;
        assert!(f.iter().any(|r| *r) && f.iter().any(|r| !*r), "{f:?}");
        assert_eq!(
            std::fs::read_dir(&lane.work_root)
                .unwrap()
                .flatten()
                .filter(|e| e.path().is_dir())
                .count(),
            0,
            "every measuring directory is wiped"
        );
        // A check that cannot run is unscored for the whole measurement, never zero.
        let missing = vec![OracleCheck {
            name: "tool".into(),
            argv: vec!["/nonexistent/tool".into()],
        }];
        assert_eq!(
            measure(&lane, &mirror, &base, &accepted, &files, &missing, "m2"),
            Err(VerifyError::Unscored("tool".into()))
        );
        assert_eq!(
            measure(&lane, &mirror, "HEAD", &accepted, &files, &checks, "m3"),
            Err(VerifyError::Revision)
        );
        assert_eq!(
            measure(&lane, &mirror, &base, &accepted, &["../x".to_string()], &checks, "m4"),
            Err(VerifyError::OraclePath)
        );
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
        // A watcher scans the whole test root for the oracle's file for the entire life of the test, and records
        // whether it ever saw it while the candidate was alive.
        let alive = Arc::new(AtomicBool::new(true));
        let seen_alive = Arc::new(AtomicBool::new(false));
        let seen_after = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        // Written by the watcher once it saw the oracle file after the candidate ended; the lane's last check waits for
        // it, so the watcher sees the file however slowly it is scheduled.
        let saw = tmp.path().join("watcher-saw-the-oracle");
        let watcher = {
            let (alive, seen_alive, seen_after, stop, root, saw) = (
                alive.clone(),
                seen_alive.clone(),
                seen_after.clone(),
                stop.clone(),
                tmp.path().to_path_buf(),
                saw.clone(),
            );
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let mut stack = vec![root.clone()];
                    while let Some(d) = stack.pop() {
                        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                            let p = e.path();
                            if p.file_name().is_some_and(|n| n == "check.sh") {
                                if alive.load(Ordering::SeqCst) {
                                    seen_alive.store(true, Ordering::SeqCst);
                                } else {
                                    seen_after.store(true, Ordering::SeqCst);
                                    let _ = std::fs::write(&saw, b"");
                                }
                            }
                            if e.file_type().is_ok_and(|t| t.is_dir()) {
                                stack.push(p);
                            }
                        }
                    }
                }
            })
        };
        // The candidate session: a live process working in its sandbox directory.
        let mut candidate = std::process::Command::new("sh")
            .args(["-c", "for i in 1 2 3 4 5; do echo $i > step; sleep 0.05; done"])
            .current_dir(&sandbox)
            .spawn()
            .unwrap();
        assert_eq!(
            verify(&lane, &sandbox, &repo, PATCH, &oracle(), "n1"),
            Err(VerifyError::CandidateAlive),
            "the lane refuses while the candidate's sandbox exists"
        );
        assert!(candidate.wait().unwrap().success());
        // The candidate has ended; its sandbox is destroyed; only then does it stop counting as alive.
        std::fs::remove_dir_all(&sandbox).unwrap();
        alive.store(false, Ordering::SeqCst);
        // The lane's last check holds its oracle file until the watcher has seen it (at most 30 s), so the check that the
        // watcher is not blind depends on no scheduling.
        let mut slow = oracle();
        slow.checks.push(OracleCheck {
            name: "slow".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "i=0; while [ ! -e \"$0\" ] && [ $i -lt 3000 ]; do sleep 0.01; i=$((i+1)); done".into(),
                saw.to_string_lossy().into_owned(),
            ],
        });
        let results = verify(&lane, &sandbox, &repo, PATCH, &slow, "n2").unwrap();
        stop.store(true, Ordering::SeqCst);
        watcher.join().unwrap();
        assert!(
            !seen_alive.load(Ordering::SeqCst),
            "no oracle file existed anywhere while the candidate was alive"
        );
        assert!(
            seen_after.load(Ordering::SeqCst),
            "the watcher does see the oracle file once the lane runs (it is not blind)"
        );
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
