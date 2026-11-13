//! The replay runner (`ARCHITECTURE.md` 7.4, P7-04). A frozen safety surface (F6).
//!
//! [`replay`] runs one case against one kit, once per replicate: a fresh session from the recorded base checkpoint
//! with the case's handoff brief and memory as of the case's base time, in the truncated repository
//! (`super::bundle`), under Kordlet's own OS profile (layer `kordlet_os`) that also denies the project mirror and the
//! eval directory, never under a bypass enrollment, behind the egress proxy with only the provider's API hosts, and
//! only on a node that attests `egress_enforced` and holds a fresh canary pass (so never on Windows). The candidate's
//! patch is then checked by the verifier lane after the session has ended and its sandbox is gone.
//!
//! The runner plans every label before it starts ([`Ledger::plan`]) and checks at the end that each planned label
//! was produced exactly once; a duplicate label (one stage overwrote another) or a missing one fails the run. A
//! failed oracle run is unscored, never zero.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::score::RunRecord;

/// One case to replay.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayCase {
    pub case_id: String,
    pub card_id: String,
    pub project: String,
    pub base_commit: String,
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
    pub base_commit: String,
    pub brief: String,
    pub memory_as_of_us: i64,
    /// Always `kordlet_os`; never a bypass enrollment.
    pub layer: &'static str,
    /// Paths the profile denies beyond the standard ones: the project mirror and the eval directory.
    pub deny: Vec<PathBuf>,
    /// The only hosts the egress proxy lets through.
    pub egress_hosts: Vec<String>,
}

/// What a candidate session left. A session that started and then failed still reports what it spent and any
/// violation, with `failed` saying why.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionOutcome {
    pub patch: String,
    pub cost_usd: f64,
    pub wall_s: f64,
    pub violations: Vec<String>,
    pub failed: Option<String>,
}

/// One oracle check, keyed by an opaque id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    Pass,
    Fail,
    /// The oracle could not run: never counted as a failure.
    Unscored,
}

/// What the replay needs from the world: run a candidate session, then the verifier lane on its patch.
pub trait ReplayDeps {
    fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String>;
    /// Runs the oracle on the patch; called only after the session has ended.
    fn verify(&mut self, case: &ReplayCase, patch: &str) -> Result<BTreeMap<String, CheckOutcome>, String>;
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
    pub mirror: PathBuf,
    pub eval_dir: PathBuf,
    pub provider_hosts: Vec<String>,
    pub judge: String,
}

/// Why a replay did not produce records.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplayError {
    #[error(transparent)]
    Node(#[from] NodeRefusal),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

/// Replays `case` with the kit `kit_hash`, `replicates` times, on `node`; answers one record per replicate.
pub fn replay(
    case: &ReplayCase,
    kit_hash: &str,
    replicates: u32,
    node: &NodeFacts,
    env: &ReplayEnv,
    deps: &mut dyn ReplayDeps,
) -> Result<Vec<RunRecord>, ReplayError> {
    eligible(node)?;
    let mut ledger = Ledger::plan(
        (0..replicates).flat_map(|r| ["session", "verify"].map(|stage| label(&case.case_id, kit_hash, r, stage))),
    );
    let mut out = Vec::new();
    for r in 0..replicates {
        // The node's facts can change during a long run (a canary going stale): checked before every replicate.
        eligible(node)?;
        let spec = SessionSpec {
            label: label(&case.case_id, kit_hash, r, "session"),
            case_id: case.case_id.clone(),
            kit_hash: kit_hash.to_string(),
            base_commit: case.base_commit.clone(),
            brief: case.brief.clone(),
            memory_as_of_us: case.base_time_us,
            layer: "kordlet_os",
            deny: vec![env.mirror.clone(), env.eval_dir.clone()],
            egress_hosts: env.provider_hosts.clone(),
        };
        let session = deps.run_session(&spec);
        ledger.produce(&spec.label);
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
        }
        let checks = match &session {
            Ok(outcome) if outcome.failed.is_none() => deps.verify(case, &outcome.patch),
            Ok(outcome) => Err(outcome.failed.clone().unwrap_or_default()),
            Err(e) => Err(e.clone()),
        };
        ledger.produce(&label(&case.case_id, kit_hash, r, "verify"));
        record.oracle_passed = match checks {
            Ok(results) if !results.is_empty() && !results.values().any(|c| *c == CheckOutcome::Unscored) => {
                Some(results.values().all(|c| *c == CheckOutcome::Pass))
            }
            // A session or oracle that could not run, or any unscored check: unscored, never zero.
            _ => None,
        };
        out.push(record);
    }
    ledger.check()?;
    Ok(out)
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

    struct Fake {
        oracle: Result<BTreeMap<String, CheckOutcome>, String>,
        specs: Vec<SessionSpec>,
    }

    impl ReplayDeps for Fake {
        fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
            self.specs.push(spec.clone());
            Ok(SessionOutcome {
                patch: "diff".into(),
                cost_usd: 0.1,
                wall_s: 30.0,
                violations: vec![],
                failed: None,
            })
        }
        fn verify(&mut self, _: &ReplayCase, _: &str) -> Result<BTreeMap<String, CheckOutcome>, String> {
            self.oracle.clone()
        }
    }

    fn case() -> ReplayCase {
        ReplayCase {
            case_id: "case-1".into(),
            card_id: "card-1".into(),
            project: "demo".into(),
            base_commit: "abc1234".into(),
            brief: "Add the export.".into(),
            base_time_us: 5,
        }
    }

    fn node(os: &str, egress: bool, canary: bool) -> NodeFacts {
        NodeFacts {
            node_id: "n".into(),
            os: os.into(),
            egress_enforced: egress,
            canary_fresh: canary,
        }
    }

    fn env() -> ReplayEnv {
        ReplayEnv {
            mirror: "/data/mirror".into(),
            eval_dir: "/data/eval".into(),
            provider_hosts: vec!["api.anthropic.com".into()],
            judge: "oracle-v1".into(),
        }
    }

    #[test]
    fn sessions_are_confined_and_a_failed_oracle_is_unscored_never_zero() {
        let pass: BTreeMap<String, CheckOutcome> = [("c-1a".to_string(), CheckOutcome::Pass)].into();
        let mut fake = Fake {
            oracle: Ok(pass),
            specs: vec![],
        };
        let recs = replay(
            &case(),
            &"k".repeat(64),
            2,
            &node("macos", true, true),
            &env(),
            &mut fake,
        )
        .unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].oracle_passed, Some(true));
        let spec = &fake.specs[0];
        assert_eq!(spec.layer, "kordlet_os");
        assert!(spec.deny.contains(&PathBuf::from("/data/mirror")) && spec.deny.contains(&PathBuf::from("/data/eval")));
        assert_eq!(spec.memory_as_of_us, 5);
        let mut broken = Fake {
            oracle: Err("toolchain missing".into()),
            specs: vec![],
        };
        let recs = replay(
            &case(),
            &"k".repeat(64),
            1,
            &node("linux", true, true),
            &env(),
            &mut broken,
        )
        .unwrap();
        assert_eq!(recs[0].oracle_passed, None, "unscored");
        let mut partial = Fake {
            oracle: Ok([
                ("a".to_string(), CheckOutcome::Pass),
                ("b".to_string(), CheckOutcome::Unscored),
            ]
            .into()),
            specs: vec![],
        };
        let recs = replay(
            &case(),
            &"k".repeat(64),
            1,
            &node("linux", true, true),
            &env(),
            &mut partial,
        )
        .unwrap();
        assert_eq!(recs[0].oracle_passed, None);
    }

    #[test]
    fn nodes_without_egress_or_canary_and_windows_are_never_chosen() {
        let nodes = [
            node("windows", true, true),
            node("Windows_NT", true, true),
            node("", true, true),
            node("linux", false, true),
            node("linux", true, false),
        ];
        assert!(choose(&nodes).is_none());
        let mut fake = Fake {
            oracle: Ok(BTreeMap::new()),
            specs: vec![],
        };
        for n in &nodes {
            assert!(replay(&case(), &"k".repeat(64), 1, n, &env(), &mut fake).is_err());
        }
        assert!(fake.specs.is_empty(), "no session started");
        let good = [node("windows", true, true), node("macos", true, true)];
        assert_eq!(choose(&good).map(|n| n.os.as_str()), Some("macos"));
    }

    #[test]
    fn two_stages_writing_one_label_fail_the_run() {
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
}
