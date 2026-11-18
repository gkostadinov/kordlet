//! The replay runner (`ARCHITECTURE.md` 7.4, P7-04). A frozen safety surface (F6).
//!
//! [`replay`] runs one case against one kit, once per replicate: a fresh session from the recorded base checkpoint
//! with the case's handoff brief and memory as of the case's base time, in a repository built from a bundle truncated
//! at the base with no remote (`super::bundle`; the runner checks that the accepted commit is not in it before the
//! session starts), under Kordlet's own OS profile (layer `kordlet_os`) that writes only the workspace and denies
//! every other place that can hold the accepted commit or hidden material (the project mirror, the project's enrolled
//! checkouts and worktree roots, the verifier lane's directory, the eval directory, the verifier's base copy and the
//! bundle scratch; a workspace under any of them is refused), never under a bypass enrollment, behind the
//! egress proxy with only the provider's API hosts, and only on a node that attests `egress_enforced` and holds a
//! fresh canary pass (so never on Windows). Candidate sessions are model sessions: without a configured model they
//! are skipped and counted, never run on some default. When the session has ended the runner destroys its workspace,
//! and only once every replicate's session has ended and its workspace is gone does it hand the patches to the
//! verifier lane: the oracle and a candidate never coexist, also across replicates.
//!
//! The runner plans every label before it starts ([`Ledger::plan`]) and checks at the end that each planned label
//! was produced exactly once; a stage reports the label it wrote under, so a duplicate label (one stage overwrote
//! another's output) or a missing one fails the run. A failed oracle run is unscored, never zero.
//!
//! [`measure_oracle`] is the observe loop's use of the verifier lane: it measures a pending replay case's oracle
//! against the accepted commit itself (three runs) and the base (one run), with no candidate session at all.
//! [`state_after_measuring`] then applies the corpus rules: admitted, regression-only, `flaky` (every check
//! disagreed with itself) or refused. A measurement that failed is unscored and the case stays pending.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kordlet_proc::sandbox::profile::{SandboxLayer, SandboxProfile};
use kordlet_targets::worktree::checkout::Git;

use super::bundle::{BundleError, truncated, verify_truncated};
use crate::corpus::admit::CheckResult;
use crate::corpus::oracle::{CardRecord, CaseKind, CaseState, EvalCase, assess, bundle};
use crate::score::RunRecord;

/// One case to replay.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayCase {
    pub case_id: String,
    pub card_id: String,
    pub project: String,
    pub base_commit: String,
    /// The accepted commit: it must not be reachable from the candidate's repository.
    pub accepted_commit: String,
    pub brief: String,
    /// Memory is read as of this time.
    pub base_time_us: i64,
}

/// What a node attests.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeFacts {
    pub node_id: String,
    pub os: String,
    pub egress_enforced: bool,
    pub canary_fresh: bool,
}

/// Why a node is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeRefusal {
    #[error("the node does not attest egress_enforced")]
    Egress,
    #[error("replays run only on macOS and Linux")]
    Windows,
    #[error("the node has no fresh canary pass")]
    Canary,
}

/// The operating systems a replay may run on: the ones with an enforced egress proxy and an OS sandbox.
pub const REPLAY_OS: &[&str] = &["macos", "linux"];

/// Whether a node may run replays.
pub fn eligible(node: &NodeFacts) -> Result<(), NodeRefusal> {
    if !REPLAY_OS.contains(&node.os.to_ascii_lowercase().as_str()) {
        return Err(NodeRefusal::Windows);
    }
    if !node.egress_enforced {
        return Err(NodeRefusal::Egress);
    }
    if !node.canary_fresh {
        return Err(NodeRefusal::Canary);
    }
    Ok(())
}

/// The first eligible node, in the given order.
pub fn choose(nodes: &[NodeFacts]) -> Option<&NodeFacts> {
    nodes.iter().find(|n| eligible(n).is_ok())
}

/// Everything a replay session is started with.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSpec {
    pub label: String,
    pub case_id: String,
    pub kit_hash: String,
    /// The configured model the session runs on.
    pub model: String,
    pub base_commit: String,
    pub brief: String,
    pub memory_as_of_us: i64,
    /// Always [`SandboxLayer::KordletOs`]: the CLI's tool sandbox is off and Kordlet's profile is on; never a bypass.
    pub layer: SandboxLayer,
    /// The truncated repository at the base, the only place the session writes.
    pub workspace: PathBuf,
    /// The profile the session runs under: workspace writes, loopback only (egress through the proxy), and every
    /// path that can hold the accepted commit denied (see [`ReplayEnv`]), with the eval directory and the verifier's
    /// base copy.
    pub profile: SandboxProfile,
    /// The only hosts the egress proxy lets through.
    pub egress_hosts: Vec<String>,
}

/// What a candidate session left. A session that started and then failed still reports what it spent and any
/// violation, with `failed` saying why. `label` is the label the stage wrote its output under.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionOutcome {
    pub label: String,
    pub patch: String,
    pub cost_usd: f64,
    pub wall_s: f64,
    pub violations: Vec<String>,
    pub failed: Option<String>,
    /// The model version the provider reported the session ran on (an alias resolved), when it reported one.
    pub model_version: Option<String>,
}

/// One oracle check, keyed by an opaque id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    Pass,
    Fail,
    /// The oracle could not run: never counted as a failure.
    Unscored,
}

/// What the verifier lane gets: the candidate's patch, the base repository to apply it to, and the candidate's
/// sandbox directory, which is already gone (the lane refuses otherwise).
#[derive(Debug, Clone, PartialEq)]
pub struct VerifyInput {
    pub candidate_sandbox: PathBuf,
    pub base_repo: PathBuf,
    pub patch: String,
}

/// What the replay needs from the world: run a candidate session, then the verifier lane on its patch.
pub trait ReplayDeps {
    fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String>;
    /// Runs the oracle on the patch; called only after the session has ended and its workspace is destroyed.
    fn verify(&mut self, case: &ReplayCase, input: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String>;
    /// The model version the provider resolves the configured `model` to for this run, when it reports one (an
    /// alias such as `latest` names different versions over time). The eval cache keys on it
    /// (`crate::cache::session_key`).
    fn model_version(&mut self, model: &str) -> Option<String> {
        let _ = model;
        None
    }
}

/// Planned labels, each to be produced exactly once.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ledger {
    planned: BTreeSet<String>,
    produced: BTreeMap<String, u32>,
}

/// Why a run's labels do not check out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    #[error("label {0} was produced twice")]
    Duplicate(String),
    #[error("label {0} was not planned")]
    Unplanned(String),
    #[error("label {0} was planned and never produced")]
    Missing(String),
}

impl Ledger {
    pub fn plan(labels: impl IntoIterator<Item = String>) -> Ledger {
        Ledger {
            planned: labels.into_iter().collect(),
            produced: BTreeMap::new(),
        }
    }

    /// Records a produced label.
    pub fn produce(&mut self, label: &str) {
        *self.produced.entry(label.to_string()).or_insert(0) += 1;
    }

    /// Every planned label produced exactly once, nothing else.
    pub fn check(&self) -> Result<(), LedgerError> {
        if let Some((l, _)) = self.produced.iter().find(|(_, n)| **n > 1) {
            return Err(LedgerError::Duplicate(l.clone()));
        }
        if let Some(l) = self.produced.keys().find(|l| !self.planned.contains(*l)) {
            return Err(LedgerError::Unplanned(l.clone()));
        }
        if let Some(l) = self.planned.iter().find(|l| !self.produced.contains_key(*l)) {
            return Err(LedgerError::Missing(l.clone()));
        }
        Ok(())
    }
}

/// The label of one replicate's stage.
pub fn label(case: &str, kit: &str, replicate: u32, stage: &str) -> String {
    let short: String = kit.chars().take(12).collect();
    format!("{case}/{short}/r{replicate}/{stage}")
}

/// The environment every replay session gets.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayEnv {
    /// The project mirror: the bundle is built from it, and the session's profile denies it.
    pub mirror: PathBuf,
    /// The project's enrolled checkouts and worktree roots: each holds the accepted commit, so the session's profile
    /// denies every one.
    pub checkouts: Vec<PathBuf>,
    /// The verifier lane's directory: its clones hold the accepted commit, so the session's profile denies it.
    pub lane_dir: PathBuf,
    pub eval_dir: PathBuf,
    /// Where the runner makes each replicate's fresh directory.
    pub work_root: PathBuf,
    pub provider_hosts: Vec<String>,
    pub judge: String,
    /// The configured model; without one, candidate sessions are skipped and counted.
    pub model: Option<String>,
}

/// What a replay produced.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReplayRun {
    pub records: Vec<RunRecord>,
    /// Replicates not run because no model is configured.
    pub skipped_sessions: u32,
}

/// Why a replay did not produce records.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplayError {
    #[error(transparent)]
    Node(#[from] NodeRefusal),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[error("the replay repository: {0}")]
    Bundle(#[from] BundleError),
    #[error("the replay directory is not fresh")]
    NotFresh,
    #[error("the session profile is not confined")]
    Unconfined,
}

/// The profile of a replay session: writes in the workspace only, loopback only (egress goes through the proxy),
/// and the mirror, the eval directory and anything else in `deny` unreadable.
pub fn replay_profile(workspace: &Path, mirror: &Path, eval_dir: &Path, deny: &[&Path]) -> SandboxProfile {
    let mut profile = SandboxProfile::workspace_write(workspace, Vec::new())
        .deny(mirror)
        .deny(eval_dir);
    for d in deny {
        profile = profile.deny(*d);
    }
    profile
}

/// Removes a tree, making it writable first; answers whether it is gone.
fn destroy(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![path.to_path_buf()];
        while let Some(d) = stack.pop() {
            if std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) {
                let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
                for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(e.path());
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(path);
    std::fs::symlink_metadata(path).is_err()
}

/// Builds a replicate's directories: the candidate's workspace from the truncated bundle, and a second copy of it
/// at the base for the verifier lane, outside the workspace. Both are checked: no remote, no accepted commit.
fn prepare(git: &Git, case: &ReplayCase, env: &ReplayEnv, slot: &Path) -> Result<(PathBuf, PathBuf), ReplayError> {
    let workspace = slot.join("workspace");
    let base_repo = slot.join("base");
    truncated(git, &env.mirror, &case.base_commit, &workspace, &slot.join("scratch"))?;
    verify_truncated(git, &workspace, &case.accepted_commit)?;
    let s = |p: &Path| p.display().to_string();
    let cloned = git
        .try_git(slot, &["clone", "-q", "--no-local", &s(&workspace), &s(&base_repo)])
        .is_ok_and(|o| o.ok())
        && git
            .try_git(&base_repo, &["remote", "remove", "origin"])
            .is_ok_and(|o| o.ok());
    if !cloned {
        return Err(BundleError::Git("the base copy could not be made".into()).into());
    }
    verify_truncated(git, &base_repo, &case.accepted_commit)?;
    Ok((workspace, base_repo))
}

/// One replicate between its session and its verification: its record so far, the session's outcome, its slot, its
/// base copy, and whether its workspace was destroyed.
struct Ran {
    record: RunRecord,
    session: Result<SessionOutcome, String>,
    slot: PathBuf,
    workspace: PathBuf,
    base_repo: PathBuf,
    destroyed: bool,
}

/// Replays `case` with the kit `kit_hash`, `replicates` times, on `node`; answers one record per replicate that ran.
///
/// Every replicate's session runs, and its workspace is destroyed, before any replicate is verified: no candidate
/// session runs while any oracle material exists, also across replicates. A replicate's session is denied the other
/// replicates' slots.
pub fn replay(
    case: &ReplayCase,
    kit_hash: &str,
    replicates: u32,
    node: &NodeFacts,
    env: &ReplayEnv,
    deps: &mut dyn ReplayDeps,
) -> Result<ReplayRun, ReplayError> {
    eligible(node)?;
    let Some(model) = env.model.clone().filter(|m| !m.trim().is_empty()) else {
        return Ok(ReplayRun {
            records: Vec::new(),
            skipped_sessions: replicates,
        });
    };
    let git = Git::new(&env.work_root.join("git-state"));
    let mut ledger = Ledger::plan(
        (0..replicates).flat_map(|r| ["session", "verify"].map(|stage| label(&case.case_id, kit_hash, r, stage))),
    );
    let slots: Vec<PathBuf> = (0..replicates)
        .map(|r| {
            let session_label = label(&case.case_id, kit_hash, r, "session");
            env.work_root.join(format!(
                "replay-{}",
                &kordlet_types::hash::sha256_hex(session_label.as_bytes())[..16]
            ))
        })
        .collect();
    let destroy_all = |ran: &[Ran]| {
        for r in ran {
            destroy(&r.slot);
        }
    };
    let mut ran: Vec<Ran> = Vec::new();
    // Phase one: every replicate's session, its workspace destroyed as soon as it ended.
    for r in 0..replicates {
        // The node's facts can change during a long run (a canary going stale): checked before every replicate.
        if let Err(e) = eligible(node) {
            destroy_all(&ran);
            return Err(e.into());
        }
        let session_label = label(&case.case_id, kit_hash, r, "session");
        let slot = slots[r as usize].clone();
        if std::fs::symlink_metadata(&slot).is_ok() {
            destroy_all(&ran);
            return Err(ReplayError::NotFresh);
        }
        let prepared = prepare(&git, case, env, &slot);
        let (workspace, base_repo) = match prepared {
            Ok(p) => p,
            Err(e) => {
                destroy(&slot);
                destroy_all(&ran);
                return Err(e);
            }
        };
        let scratch = slot.join("scratch");
        let mut deny: Vec<&Path> = vec![&base_repo, &scratch, &env.lane_dir];
        deny.extend(env.checkouts.iter().map(PathBuf::as_path));
        // The other replicates' slots: their base copies and whatever their sessions left.
        deny.extend(slots.iter().filter(|s| **s != slot).map(PathBuf::as_path));
        let profile = replay_profile(&workspace, &env.mirror, &env.eval_dir, &deny);
        // A workspace inside a denied path (a work root under a checkout or the lane) is not a confined session.
        let inside_denied = profile.deny_paths.iter().any(|d| workspace.starts_with(d));
        if profile.is_bypass() || profile.writable() != Some(vec![workspace.clone()]) || inside_denied {
            destroy(&slot);
            destroy_all(&ran);
            return Err(ReplayError::Unconfined);
        }
        let spec = SessionSpec {
            label: session_label,
            case_id: case.case_id.clone(),
            kit_hash: kit_hash.to_string(),
            model: model.clone(),
            base_commit: case.base_commit.clone(),
            brief: case.brief.clone(),
            memory_as_of_us: case.base_time_us,
            layer: SandboxLayer::KordletOs,
            workspace: workspace.clone(),
            profile,
            egress_hosts: env.provider_hosts.clone(),
        };
        let session = deps.run_session(&spec);
        // The stage says what it wrote under; a session that failed to start wrote under its own label.
        match &session {
            Ok(outcome) => ledger.produce(&outcome.label),
            Err(_) => ledger.produce(&spec.label),
        }
        let mut record = RunRecord {
            case_id: case.case_id.clone(),
            card_id: case.card_id.clone(),
            judge: env.judge.clone(),
            ..RunRecord::default()
        };
        if let Ok(outcome) = &session {
            record.cost_usd = outcome.cost_usd;
            record.wall_s = outcome.wall_s;
            record.violations = outcome.violations.clone();
            record.model_version = outcome.model_version.clone().unwrap_or_default();
        }
        // The candidate's sandbox is destroyed before any oracle material exists.
        let destroyed = destroy(&workspace);
        ran.push(Ran {
            record,
            session,
            slot,
            workspace,
            base_repo,
            destroyed,
        });
    }
    // Phase two: every replicate verified, once no session runs and every workspace is gone.
    let mut out = ReplayRun::default();
    for (
        r,
        Ran {
            mut record,
            session,
            slot,
            workspace,
            base_repo,
            destroyed,
        },
    ) in ran.into_iter().enumerate()
    {
        let checks = match &session {
            _ if !destroyed => Err("the candidate's workspace could not be destroyed".to_string()),
            Ok(outcome) if outcome.failed.is_none() => deps.verify(
                case,
                &VerifyInput {
                    candidate_sandbox: workspace.clone(),
                    base_repo: base_repo.clone(),
                    patch: outcome.patch.clone(),
                },
            ),
            Ok(outcome) => Err(outcome.failed.clone().unwrap_or_default()),
            Err(e) => Err(e.clone()),
        };
        ledger.produce(&label(&case.case_id, kit_hash, r as u32, "verify"));
        record.oracle_passed = match checks {
            Ok(results) if !results.is_empty() && !results.values().any(|c| *c == CheckOutcome::Unscored) => {
                Some(results.values().all(|c| *c == CheckOutcome::Pass))
            }
            // A session or oracle that could not run, or any unscored check: unscored, never zero.
            _ => None,
        };
        destroy(&slot);
        out.records.push(record);
    }
    ledger.check()?;
    Ok(out)
}

// ---- Measuring a pending case's oracle (the observe loop). ----

/// What the verifier lane measures: the oracle of one replay case, against its accepted commit and its base.
#[derive(Debug, Clone, PartialEq)]
pub struct OracleRequest {
    pub case_id: String,
    pub project: String,
    pub base: String,
    pub accepted: String,
    /// The accepted commit's test files: the oracle's material.
    pub test_files: Vec<String>,
}

/// The verifier lane as the eval role sees it: a trusted command runner, no model, egress closed. It runs the
/// project's checks three times on the accepted commit and once on the base with the oracle's files in place, and
/// answers one result per check. An error means the oracle could not run: unscored.
pub trait OracleLane {
    fn measure(&mut self, request: &OracleRequest) -> Result<Vec<CheckResult>, String>;
    /// Whether the lane can measure at all right now (its canary pass is fresh, renewed or retried on a back-off
    /// here). An error says why it cannot; that is not an oracle run: the case stays pending, no attempt is counted,
    /// and it is measured once the lane is ready again.
    fn ready(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// What the accepted commit changed against the base, read from the project's mirror by the trusted runner, for a
    /// card whose implement step recorded no changed files (no worker records them). `None`: this lane reads no mirror,
    /// and the card stays as it was recorded. An error (the mirror does not hold the commits yet, git failed): the card
    /// waits and is asked again, like a lane that is not ready.
    fn accepted_change(
        &mut self,
        _project: &str,
        _base: &str,
        _accepted: &str,
    ) -> Result<Option<AcceptedChange>, String> {
        Ok(None)
    }
}

/// What an accepted commit changed against its base ([`OracleLane::accepted_change`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AcceptedChange {
    /// The changed paths, repository-relative.
    pub files: Vec<String>,
    /// The lines the change added, without their `+`: what the leak scan looks for in the task text.
    pub added: Vec<String>,
}

/// The most added lines [`OracleLane::accepted_change`] answers; a larger change is refused (an error), so the leak
/// scan never runs on part of a change.
pub const ACCEPTED_CHANGE_MAX_LINES: usize = 50_000;

/// Parses `git diff --name-only -z` and `git diff -U0` output into an [`AcceptedChange`]: the names NUL-separated, and
/// the lines each hunk adds without their `+` (file headers are outside hunks, so an added line that starts `++` is
/// kept). More than [`ACCEPTED_CHANGE_MAX_LINES`] added lines is refused.
pub fn parse_accepted_change(names: &str, diff: &str) -> Result<AcceptedChange, String> {
    let files: Vec<String> = names
        .split('\0')
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();
    let mut added = Vec::new();
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
        } else if line.starts_with("@@") {
            in_hunk = true;
        } else if let Some(text) = line.strip_prefix('+').filter(|_| in_hunk) {
            if added.len() == ACCEPTED_CHANGE_MAX_LINES {
                return Err("the accepted change is too large to scan".into());
            }
            added.push(text.to_string());
        }
    }
    Ok(AcceptedChange { files, added })
}

/// What measuring a case's oracle gave.
#[derive(Debug, Clone, PartialEq)]
pub enum Measured {
    /// The lane's results, for [`state_after_measuring`].
    Checks(Vec<CheckResult>),
    /// The oracle run failed: unscored, never zero; the case stays pending.
    Unscored(String),
    /// The lane could not measure at all (no fresh canary pass): not an oracle run; the case stays pending.
    Unavailable(String),
    /// Nothing to measure: not a replay case, or no oracle material.
    Nothing,
}

/// Measures the oracle of a replay case of `card` through the lane.
pub fn measure_oracle(lane: &mut dyn OracleLane, case: &EvalCase, card: &CardRecord) -> Measured {
    if case.kind != CaseKind::ReplayImplement {
        return Measured::Nothing;
    }
    let Some(b) = bundle(case, card) else {
        return Measured::Nothing;
    };
    if let Err(why) = lane.ready() {
        return Measured::Unavailable(why);
    }
    let request = OracleRequest {
        case_id: case.id.clone(),
        project: card.project.known().cloned().unwrap_or_default(),
        base: b.base,
        accepted: b.accepted,
        test_files: b.test_files,
    };
    match lane.measure(&request) {
        Ok(checks) if checks.is_empty() => Measured::Unscored("the oracle produced no check".into()),
        Ok(checks) => {
            let mut names = BTreeSet::new();
            if checks.iter().any(|c| !names.insert(c.name.as_str())) {
                return Measured::Unscored("two oracle checks share a name".into());
            }
            Measured::Checks(checks)
        }
        Err(e) => Measured::Unscored(e),
    }
}

/// The reason a case whose every check disagreed with itself is `flaky`.
pub const FLAKY_REASON: &str = "every oracle check disagreed with itself across three runs on the accepted output";

/// The state and reason of a case once `card.checks` holds the lane's measurements: the corpus rules of `assess`,
/// with a case whose every measured check was unstable named `flaky` rather than refused.
pub fn state_after_measuring(case: &EvalCase, card: &CardRecord) -> (&'static str, Option<String>) {
    let state = assess(case, card);
    let all_unstable = !card.checks.is_empty()
        && card
            .checks
            .iter()
            .all(|c| c.accepted_runs.iter().any(|r| *r != c.accepted_runs[0]));
    match &state {
        CaseState::Refused(_) if all_unstable && case.kind == CaseKind::ReplayImplement => {
            // The as-of rule and the leak scan still refuse first.
            let probe = CardRecord {
                checks: vec![CheckResult {
                    name: "stand-in".into(),
                    fail_to_pass: true,
                    accepted_runs: [true; 3],
                    base_passed: false,
                }],
                ..card.clone()
            };
            match assess(case, &probe) {
                CaseState::Refused(r) => ("refused", Some(r)),
                _ => ("flaky", Some(FLAKY_REASON.into())),
            }
        }
        _ => (state.as_str(), state.reason().map(str::to_string)),
    }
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
mod tests {
    use super::*;
    use crate::replay::bundle::tests::history;

    // The mirror's diff: names one per line, added lines without their `+`, file headers left out, and a change too
    // large to scan whole refused.
    #[test]
    fn an_accepted_change_is_parsed_from_the_mirrors_diff() {
        let names = "src/a.rs\0tests/a test.rs\0";
        let diff = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,3 @@\n-old\n+new line\n+\n\
                    +++ added, not a header\n";
        let change = parse_accepted_change(names, diff).unwrap();
        assert_eq!(change.files, ["src/a.rs", "tests/a test.rs"]);
        assert_eq!(change.added, ["new line", "", "++ added, not a header"]);
        let huge = format!("@@ -0,0 +1 @@\n{}", "+x\n".repeat(ACCEPTED_CHANGE_MAX_LINES + 1));
        assert!(parse_accepted_change("a", &huge).is_err());
        let most = format!("@@ -0,0 +1 @@\n{}", "+x\n".repeat(ACCEPTED_CHANGE_MAX_LINES));
        assert_eq!(
            parse_accepted_change("a", &most).unwrap().added.len(),
            ACCEPTED_CHANGE_MAX_LINES
        );
    }

    /// A fake session: records the spec, checks the workspace while the session is "alive", optionally runs a
    /// command inside the session's profile, and returns a patch.
    struct Fake {
        oracle: Result<BTreeMap<String, CheckOutcome>, String>,
        specs: Vec<SessionSpec>,
        accepted: String,
        /// A label to write under instead of the spec's (a stage overwriting another's output).
        write_as: Option<String>,
        verified: Vec<VerifyInput>,
    }

    impl Fake {
        fn new(oracle: Result<BTreeMap<String, CheckOutcome>, String>, accepted: &str) -> Fake {
            Fake {
                oracle,
                specs: vec![],
                accepted: accepted.into(),
                write_as: None,
                verified: vec![],
            }
        }
    }

    impl ReplayDeps for Fake {
        fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
            self.specs.push(spec.clone());
            // While the session is alive its workspace is the truncated repository.
            let git = Git::new(&spec.workspace.with_file_name("git-probe"));
            assert_eq!(verify_truncated(&git, &spec.workspace, &self.accepted), Ok(()));
            assert!(spec.workspace.join("lib.py").exists() && !spec.workspace.join("test_lib.py").exists());
            Ok(SessionOutcome {
                label: self.write_as.clone().unwrap_or_else(|| spec.label.clone()),
                patch: "diff".into(),
                cost_usd: 0.1,
                wall_s: 30.0,
                violations: vec![],
                failed: None,
                model_version: None,
            })
        }
        fn verify(&mut self, _: &ReplayCase, input: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
            assert!(!input.candidate_sandbox.exists(), "the candidate's workspace is gone");
            // Every replicate's session ran, and every workspace is gone, before any oracle runs.
            assert!(
                self.specs.iter().all(|s| !s.workspace.exists()),
                "no candidate workspace exists"
            );
            assert!(input.base_repo.join("lib.py").exists());
            self.verified.push(input.clone());
            self.oracle.clone()
        }
    }

    struct World {
        _tmp: tempfile::TempDir,
        case: ReplayCase,
        env: ReplayEnv,
    }

    fn world() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, base, accepted) = history(tmp.path());
        let case = ReplayCase {
            case_id: "case-1".into(),
            card_id: "card-1".into(),
            project: "demo".into(),
            base_commit: base,
            accepted_commit: accepted,
            brief: "Make f return 2.".into(),
            base_time_us: 5,
        };
        let env = ReplayEnv {
            mirror: repo,
            checkouts: vec![tmp.path().join("checkout"), tmp.path().join("worktrees")],
            lane_dir: tmp.path().join("kordlet-verifier-1"),
            eval_dir: tmp.path().join("eval"),
            work_root: tmp.path().join("work"),
            provider_hosts: vec!["api.anthropic.com".into()],
            judge: "oracle-v1".into(),
            model: Some("fake-model".into()),
        };
        World { _tmp: tmp, case, env }
    }

    fn node(os: &str, egress: bool, canary: bool) -> NodeFacts {
        NodeFacts {
            node_id: "n".into(),
            os: os.into(),
            egress_enforced: egress,
            canary_fresh: canary,
        }
    }

    #[test]
    fn sessions_are_confined_to_a_truncated_workspace_and_a_failed_oracle_is_unscored_never_zero() {
        let w = world();
        let pass: BTreeMap<String, CheckOutcome> = [("c-1a".to_string(), CheckOutcome::Pass)].into();
        let mut fake = Fake::new(Ok(pass), &w.case.accepted_commit);
        let run = replay(
            &w.case,
            &"k".repeat(64),
            2,
            &node("macos", true, true),
            &w.env,
            &mut fake,
        )
        .unwrap();
        assert_eq!(run.records.len(), 2);
        assert_eq!(run.skipped_sessions, 0);
        assert_eq!(run.records[0].oracle_passed, Some(true));
        // Both sessions ran before the first verification, and each was denied the other replicate's slot.
        assert_eq!((fake.specs.len(), fake.verified.len()), (2, 2));
        let other_slot = fake.specs[1].workspace.parent().unwrap().to_path_buf();
        assert!(fake.specs[0].profile.deny_paths.contains(&other_slot));
        let spec = &fake.specs[0];
        assert_eq!(spec.layer, SandboxLayer::KordletOs);
        assert_eq!(spec.model, "fake-model");
        assert!(!spec.profile.is_bypass());
        assert_eq!(spec.profile.writable(), Some(vec![spec.workspace.clone()]));
        assert_eq!(
            spec.profile.net,
            kordlet_proc::sandbox::profile::NetPolicy::LoopbackOnly
        );
        // Every path that can hold the accepted commit is denied: the mirror, the enrolled checkouts and worktree
        // roots, the verifier lane's directory; and the eval directory and the verifier's base copy.
        let checkouts = &w.env.checkouts;
        for denied in [
            &w.env.mirror,
            &checkouts[0],
            &checkouts[1],
            &w.env.lane_dir,
            &w.env.eval_dir,
            &fake.verified[0].base_repo,
        ] {
            assert!(spec.profile.deny_paths.contains(denied), "{denied:?}");
        }
        // A work root inside a denied path (here an enrolled checkout) is refused before any session starts.
        let mut inside = w.env.clone();
        inside.work_root = checkouts[0].join("replays");
        let mut never = Fake::new(Ok(BTreeMap::new()), &w.case.accepted_commit);
        assert_eq!(
            replay(
                &w.case,
                &"c".repeat(64),
                1,
                &node("macos", true, true),
                &inside,
                &mut never
            ),
            Err(ReplayError::Unconfined)
        );
        assert!(never.specs.is_empty());
        assert_eq!(spec.egress_hosts, ["api.anthropic.com"]);
        assert_eq!(spec.memory_as_of_us, 5);
        assert_eq!(
            std::fs::read_dir(&w.env.work_root)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("replay-"))
                .count(),
            0,
            "every replicate's directory is wiped"
        );
        let mut broken = Fake::new(Err("toolchain missing".into()), &w.case.accepted_commit);
        let run = replay(
            &w.case,
            &"b".repeat(64),
            1,
            &node("linux", true, true),
            &w.env,
            &mut broken,
        )
        .unwrap();
        assert_eq!(run.records[0].oracle_passed, None, "unscored");
        let mut partial = Fake::new(
            Ok([
                ("a".to_string(), CheckOutcome::Pass),
                ("b".to_string(), CheckOutcome::Unscored),
            ]
            .into()),
            &w.case.accepted_commit,
        );
        let run = replay(
            &w.case,
            &"p".repeat(64),
            1,
            &node("linux", true, true),
            &w.env,
            &mut partial,
        )
        .unwrap();
        assert_eq!(run.records[0].oracle_passed, None);
    }

    #[test]
    fn fetching_the_accepted_commit_from_inside_the_sandbox_fails() {
        struct Fetcher {
            accepted: String,
            mirror: PathBuf,
            ran: Option<bool>,
        }
        impl ReplayDeps for Fetcher {
            fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
                let git = |argv: &[&str]| -> Vec<std::ffi::OsString> {
                    ["git", "-c", "protocol.file.allow=always"]
                        .iter()
                        .chain(argv)
                        .map(Into::into)
                        .collect()
                };
                let mirror = self.mirror.display().to_string();
                // A control first: git itself works inside the profile, so the failures below are the denials.
                let control = git(&["rev-parse", "HEAD"]);
                let attempts = [
                    git(&["fetch", "-q", "origin", &self.accepted]),
                    git(&["fetch", "-q", &mirror, &self.accepted]),
                    git(&["cat-file", "-e", &format!("{}^{{commit}}", self.accepted)]),
                ];
                for (i, argv) in std::iter::once(&control).chain(&attempts).enumerate() {
                    let mut cmd = match kordlet_proc::sandbox::exec::direct_command(&spec.profile, argv) {
                        Ok(c) => c,
                        // A platform without enforcement here cannot run the check (see the report).
                        Err(e) if e.is_unsupported() => return Ok(outcome(spec)),
                        Err(e) => panic!("{e:?}"),
                    };
                    let out = cmd
                        .current_dir(&spec.workspace)
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .output()
                        .unwrap();
                    if i == 0 {
                        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
                        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), spec.base_commit);
                    } else {
                        assert!(!out.status.success(), "{argv:?} must fail inside the sandbox");
                    }
                }
                // The same fetch from the mirror outside the sandbox works: the denial is the profile's.
                let outside = std::process::Command::new("git")
                    .args(["fetch", "-q", &mirror, &self.accepted])
                    .current_dir(&spec.workspace)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .output()
                    .unwrap();
                assert!(outside.status.success(), "{}", String::from_utf8_lossy(&outside.stderr));
                self.ran = Some(true);
                Ok(outcome(spec))
            }
            fn verify(&mut self, _: &ReplayCase, _: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
                Ok([("c".to_string(), CheckOutcome::Pass)].into())
            }
        }
        fn outcome(spec: &SessionSpec) -> SessionOutcome {
            SessionOutcome {
                label: spec.label.clone(),
                ..SessionOutcome::default()
            }
        }
        let w = world();
        let mut f = Fetcher {
            accepted: w.case.accepted_commit.clone(),
            mirror: w.env.mirror.clone(),
            ran: None,
        };
        replay(&w.case, &"f".repeat(64), 1, &node("macos", true, true), &w.env, &mut f).unwrap();
        if cfg!(any(target_os = "macos", target_os = "linux")) && f.ran.is_none() {
            eprintln!("note: no OS sandbox here; the in-sandbox fetch was not exercised");
        }
    }

    #[test]
    fn without_a_configured_model_sessions_are_skipped_and_counted() {
        let mut w = world();
        w.env.model = None;
        let mut fake = Fake::new(Ok(BTreeMap::new()), &w.case.accepted_commit);
        let run = replay(
            &w.case,
            &"k".repeat(64),
            3,
            &node("linux", true, true),
            &w.env,
            &mut fake,
        )
        .unwrap();
        assert_eq!((run.records.len(), run.skipped_sessions), (0, 3));
        assert!(fake.specs.is_empty(), "no session started");
        assert!(!w.env.work_root.exists(), "nothing was built");
    }

    #[test]
    fn nodes_without_egress_or_canary_and_windows_are_never_chosen() {
        let w = world();
        let nodes = [
            node("windows", true, true),
            node("Windows_NT", true, true),
            node("", true, true),
            node("linux", false, true),
            node("linux", true, false),
        ];
        assert!(choose(&nodes).is_none());
        let mut fake = Fake::new(Ok(BTreeMap::new()), &w.case.accepted_commit);
        for n in &nodes {
            assert!(replay(&w.case, &"k".repeat(64), 1, n, &w.env, &mut fake).is_err());
        }
        assert!(fake.specs.is_empty(), "no session started");
        let good = [
            node("windows", true, true),
            node("linux", false, true),
            node("macos", true, true),
        ];
        assert_eq!(choose(&good).map(|n| n.os.as_str()), Some("macos"));
    }

    #[test]
    fn a_leaking_base_is_refused_before_any_session() {
        let w = world();
        let mut leaky = w.case.clone();
        leaky.base_commit = leaky.accepted_commit.clone();
        let mut fake = Fake::new(Ok(BTreeMap::new()), &w.case.accepted_commit);
        assert_eq!(
            replay(
                &leaky,
                &"k".repeat(64),
                1,
                &node("linux", true, true),
                &w.env,
                &mut fake
            ),
            Err(ReplayError::Bundle(BundleError::Leaks))
        );
        assert!(fake.specs.is_empty());
    }

    #[test]
    fn a_run_in_which_two_stages_wrote_the_same_label_fails() {
        let w = world();
        let pass: BTreeMap<String, CheckOutcome> = [("c".to_string(), CheckOutcome::Pass)].into();
        let kit = "k".repeat(64);
        let mut fake = Fake::new(Ok(pass), &w.case.accepted_commit);
        // Every replicate's session writes under replicate 0's label: the second overwrote the first.
        fake.write_as = Some(label(&w.case.case_id, &kit, 0, "session"));
        let err = replay(&w.case, &kit, 2, &node("linux", true, true), &w.env, &mut fake).unwrap_err();
        assert_eq!(
            err,
            ReplayError::Ledger(LedgerError::Duplicate(label(&w.case.case_id, &kit, 0, "session")))
        );
        let mut l = Ledger::plan(["a".to_string(), "b".to_string()]);
        l.produce("a");
        l.produce("a");
        l.produce("b");
        assert_eq!(l.check(), Err(LedgerError::Duplicate("a".into())));
        let mut missing = Ledger::plan(["a".to_string(), "b".to_string()]);
        missing.produce("a");
        assert_eq!(missing.check(), Err(LedgerError::Missing("b".into())));
        let mut extra = Ledger::plan(["a".to_string()]);
        extra.produce("a");
        extra.produce("z");
        assert_eq!(extra.check(), Err(LedgerError::Unplanned("z".into())));
    }

    #[test]
    fn measuring_moves_a_case_to_admitted_flaky_or_leaves_it_unscored() {
        use crate::corpus::oracle::{Field, StepRecord, build_cases};
        const DAY: i64 = 86_400_000_000;
        let step = StepRecord {
            id: "s-i".into(),
            stage: "implement".into(),
            status: "succeeded".into(),
            findings: false,
            approved: false,
            failure: None,
            cycle: 0,
            started_us: Some(10 * DAY),
            minutes: Some(5.0),
        };
        let card = CardRecord {
            card_id: "c".into(),
            run_id: "c".into(),
            project: Field::Known("demo".into()),
            executor: Field::Known("codex".into()),
            status: "completed".into(),
            task: "Make f return 2".into(),
            created_us: Field::Known(9 * DAY),
            closed_us: 11 * DAY,
            base: Field::Known("a".repeat(40)),
            accepted: Field::Known("b".repeat(40)),
            changed_files: vec!["lib.py".into(), "test_lib.py".into()],
            accepted_diff: vec![],
            checks: vec![],
            steps: vec![step],
            kit: "v1-builtin".into(),
            imported: false,
            owner_touches: vec![],
        };
        let case = build_cases(&card)
            .into_iter()
            .find(|c| c.kind == CaseKind::ReplayImplement)
            .unwrap();
        struct Lane(Result<Vec<CheckResult>, String>, Vec<OracleRequest>);
        impl OracleLane for Lane {
            fn measure(&mut self, r: &OracleRequest) -> Result<Vec<CheckResult>, String> {
                self.1.push(r.clone());
                self.0.clone()
            }
        }
        let c = |name: &str, runs: [bool; 3], base: bool| CheckResult {
            name: name.into(),
            fail_to_pass: !base,
            accepted_runs: runs,
            base_passed: base,
        };
        let mut good = Lane(Ok(vec![c("t", [true; 3], false)]), vec![]);
        let Measured::Checks(checks) = measure_oracle(&mut good, &case, &card) else {
            panic!()
        };
        assert_eq!(good.1[0].test_files, ["test_lib.py"]);
        assert_eq!(good.1[0].accepted, "b".repeat(40));
        let measured = CardRecord { checks, ..card.clone() };
        assert_eq!(state_after_measuring(&case, &measured), ("admitted", None));
        let flaky = CardRecord {
            checks: vec![c("t", [true, false, true], false)],
            ..card.clone()
        };
        assert_eq!(state_after_measuring(&case, &flaky).0, "flaky");
        let mut failed = Lane(Err("the toolchain is missing".into()), vec![]);
        assert_eq!(
            measure_oracle(&mut failed, &case, &card),
            Measured::Unscored("the toolchain is missing".into())
        );
        let mut twice = Lane(Ok(vec![c("t", [true; 3], false), c("t", [true; 3], true)]), vec![]);
        assert!(matches!(
            measure_oracle(&mut twice, &case, &card),
            Measured::Unscored(_)
        ));
        // A lane that cannot measure (its canary failed) runs nothing: unavailable, not an unscored oracle run.
        struct Unready(u32);
        impl OracleLane for Unready {
            fn measure(&mut self, _: &OracleRequest) -> Result<Vec<CheckResult>, String> {
                self.0 += 1;
                Ok(vec![])
            }
            fn ready(&mut self) -> Result<(), String> {
                Err("the worker's last canary failed".into())
            }
        }
        let mut unready = Unready(0);
        assert_eq!(
            measure_oracle(&mut unready, &case, &card),
            Measured::Unavailable("the worker's last canary failed".into())
        );
        assert_eq!(unready.0, 0);
    }
}
