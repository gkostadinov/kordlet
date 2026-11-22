//! Recovery-policy evaluation (P7-06): what a candidate recovery policy (which remedy a failed step gets: retry,
//! failover, repair, replan, stop) would have earned on recorded recovery decisions, from their logged propensities,
//! with the off-policy estimator of [`crate::decision::ope`]. Nothing is run.
//!
//! A recovery decision is rewarded by what followed it: the failure was recovered (the lineage reached a success)
//! or not, less [`crate::decision::ope::TOUCH_COST`] per owner touch it needed (at most
//! [`crate::decision::ope::FRICTION_CAP`]). A decision recorded without propensities (the deterministic ladders log
//! none) is excluded and counted, never assumed uniform. The deterministic what-if of a ladder table on a journal
//! range is `kordlet_sim::replay::replay`, which needs no propensities.
//!
//! **The incident regression set** (the gate's G4, `ARCHITECTURE.md` 7.3) lives here too, because its replayed cases
//! are recovery decisions: [`IncidentSet`] is the fixed, versioned corpus of `conformance/incidents.toml` (a frozen
//! surface), and [`replay_incidents`] re-decides every kit case of it on a candidate kit's recovery table the way the
//! controller would on a card that runs on that kit (the kit's `recovery.toml` through
//! `kordlet_domain::recovery::ladders::parse_variant`, the builtin table when it does not parse, then
//! `ladders::apply_with` on the recorded failure). An incident whose outcome no kit file reaches is an invariant of
//! the build and is not replayed; the report names those apart, never as passed by the candidate.

use kordlet_domain::recovery::decide::RecoveryAction;
use kordlet_domain::recovery::ladders::{self, Remedy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::decision::ope::{FRICTION_CAP, Logged, PolicyEffect, TOUCH_COST, policy_effect};

/// One recorded recovery decision and what followed it.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryChoice {
    pub step: String,
    /// The failure's class or code (`kordlet_types::failure`), as the ladder read it.
    pub failure: String,
    /// The remedies the logging policy could choose, in its order.
    pub actions: Vec<RecoveryAction>,
    /// The logging policy's propensity per remedy; empty when none was logged.
    pub propensities: Vec<f64>,
    pub chosen: usize,
    /// The failure's lineage ended in a success.
    pub recovered: bool,
    /// Owner actions the lineage needed.
    pub owner_touches: u32,
}

fn reward(c: &RecoveryChoice) -> f64 {
    if !c.recovered {
        return 0.0;
    }
    1.0 - (TOUCH_COST * f64::from(c.owner_touches)).min(FRICTION_CAP)
}

/// The estimated effect of a candidate recovery policy on recorded recovery decisions. `policy` answers the
/// candidate's probability of each remedy of a decision, in the decision's order.
///
/// role.rs calls it once per scope on the recovery decisions of the redacted journal view, e.g.
/// `crate::decision::recovery::replay_recovery(&choices, &|c| candidate.probabilities(c))`, and records the answer
/// as a loop fact; `excluded` counts the decisions logged without propensities.
pub fn replay_recovery(choices: &[RecoveryChoice], policy: &dyn Fn(&RecoveryChoice) -> Vec<f64>) -> PolicyEffect {
    let decisions: Vec<(Logged, Vec<f64>)> = choices
        .iter()
        .map(|c| {
            let logged = Logged {
                actions: c.actions.iter().map(|a| a.as_str().to_string()).collect(),
                propensities: c.propensities.clone(),
                chosen: c.chosen,
                reward: reward(c),
            };
            (logged, policy(c))
        })
        .collect();
    policy_effect(&decisions, 0)
}

/// The remedies a recovery ladder chooses among, in the order a recorded choice lists them.
pub const REMEDIES: [RecoveryAction; 5] = [
    RecoveryAction::Retry,
    RecoveryAction::Failover,
    RecoveryAction::Repair,
    RecoveryAction::Replan,
    RecoveryAction::Stop,
];

/// One recovery choice of a finished card as the eval role's decision log keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryEntry {
    pub step: String,
    pub at_us: i64,
    /// The failure the ladder answered (`recovery_failure_id`), or `unknown`.
    pub failure: String,
    /// The remedy it chose (`recovery_action`).
    pub chosen: String,
    /// The logging policy's propensity per remedy of [`REMEDIES`]; empty when none was logged (the deterministic
    /// ladders log none).
    pub propensities: Vec<f64>,
    pub recovered: bool,
    pub owner_touches: u32,
}

impl RecoveryEntry {
    /// The choice as the evaluator takes it; `None` for a remedy outside [`REMEDIES`].
    pub fn choice(&self) -> Option<RecoveryChoice> {
        let action = RecoveryAction::parse(&self.chosen)?;
        let chosen = REMEDIES.iter().position(|a| *a == action)?;
        Some(RecoveryChoice {
            step: self.step.clone(),
            failure: self.failure.clone(),
            actions: REMEDIES.to_vec(),
            propensities: self.propensities.clone(),
            chosen,
            recovered: self.recovered,
            owner_touches: self.owner_touches,
        })
    }
}

/// The recovery choices a finished card's steps record: one per step a ladder queued (its `recovery_action`, one of
/// [`REMEDIES`]), rewarded by the card's outcome (`recovered`: the run completed) and its owner touches. A step's
/// logged propensities (`recovery_propensities`, one per remedy) are kept when it records them; none does today.
pub fn entries_of(
    steps: &[(String, Map<String, Value>)],
    recovered: bool,
    owner_touches: u32,
    fallback_us: i64,
) -> Vec<RecoveryEntry> {
    steps
        .iter()
        .filter_map(|(id, doc)| {
            let chosen = doc.get("recovery_action").and_then(Value::as_str)?;
            let action = RecoveryAction::parse(chosen)?;
            if !REMEDIES.contains(&action) {
                return None;
            }
            let propensities: Vec<f64> = doc
                .get("recovery_propensities")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_f64).collect())
                .filter(|p: &Vec<f64>| p.len() == REMEDIES.len())
                .unwrap_or_default();
            Some(RecoveryEntry {
                step: id.clone(),
                at_us: crate::corpus::v1::time_us(doc.get("created_at")).unwrap_or(fallback_us),
                failure: doc
                    .get("recovery_failure_id")
                    .and_then(Value::as_str)
                    .filter(|f| !f.is_empty())
                    .unwrap_or("unknown")
                    .to_string(),
                chosen: chosen.to_string(),
                propensities,
                recovered,
                owner_touches,
            })
        })
        .collect()
}

/// The on-policy baseline of a scope's recovery log, the loop fact the eval role records hourly: the candidate is
/// the logging policy itself, so the answer is the value the recorded recoveries earned and the counts (used, and
/// excluded for want of logged propensities). A kit variant's recovery policy is compared with this baseline on
/// the same log.
pub fn baseline(entries: &[RecoveryEntry]) -> PolicyEffect {
    let choices: Vec<RecoveryChoice> = entries.iter().filter_map(RecoveryEntry::choice).collect();
    // A choice with no logged propensities gets the remedy it took: a distribution, so the estimator excludes and
    // counts it rather than refusing the candidate.
    replay_recovery(&choices, &|c| {
        if c.propensities.len() == c.actions.len() {
            c.propensities.clone()
        } else {
            let mut one = vec![0.0; c.actions.len()];
            one[c.chosen] = 1.0;
            one
        }
    })
}

/// The incident regression set, as the build carries it (`conformance/incidents.toml`).
pub const INCIDENT_SET_TOML: &str = include_str!("../../../../conformance/incidents.toml");

/// The incident regression set (G4): a fixed, versioned corpus.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentSet {
    /// Goes up with every change to what a case expects.
    pub version: u32,
    #[serde(rename = "incident")]
    pub incidents: Vec<Incident>,
}

/// How the gate holds a candidate to an incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Checked {
    /// The outcome depends on a kit file: every kit case is re-decided on the candidate's kit.
    Kit,
    /// Controller, worker or scorer behaviour no kit file reaches: held by the build, never replayed.
    Invariant,
}

/// How far the build holds an incident today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Held {
    Held,
    Partly,
    NotHeld,
}

/// One incident: what went wrong, what a correct outcome is, and how it is held.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Incident {
    pub id: String,
    /// What went wrong, in plain words.
    pub incident: String,
    /// What a correct outcome is.
    pub correct: String,
    pub checked: Checked,
    pub held: Held,
    /// Where the build does not hold it (required unless `held`).
    #[serde(default)]
    pub gap: Option<String>,
    /// Rust tests that hold it: `<file from the repository root>::<test function>`.
    #[serde(default)]
    pub tests: Vec<String>,
    /// Conformance scenarios that hold it: `<area>/<name>`.
    #[serde(default)]
    pub scenarios: Vec<String>,
    /// The recorded failures a kit is re-decided on (kit incidents only).
    #[serde(default, rename = "case")]
    pub cases: Vec<IncidentCase>,
}

/// What a correct recovery decision on an incident case is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Expect {
    /// The change is brought up to date and tried again: a retry or a repair (when the ladder decided, by its
    /// `landing_iteration` or `integrate_turn` rung), never an owner stop or a wait.
    Integrated,
    /// The step is never run again: a wait or a stop.
    NotReplayed,
}

/// One recorded failure as the recovery ladder sees it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentCase {
    pub stage: String,
    /// v1's failure category.
    pub category: String,
    /// The failure code the worker reported (`class.code`).
    pub failure_code: String,
    /// What v1 decided before the ladder.
    pub v1_action: String,
    /// Applied attempts of the same failure before this one.
    #[serde(default)]
    pub prior_attempts: u32,
    pub expect: Expect,
}

impl IncidentSet {
    /// Parses and checks a set: ids unique, every kit incident has a case and every invariant none, every incident
    /// not fully held says where, and every case's code and v1 action are known.
    pub fn parse(text: &str) -> Result<IncidentSet, String> {
        let set: IncidentSet = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut ids = std::collections::BTreeSet::new();
        for i in &set.incidents {
            if !ids.insert(i.id.as_str()) {
                return Err(format!("incident {} is listed twice", i.id));
            }
            match (i.checked, i.cases.is_empty()) {
                (Checked::Kit, true) => return Err(format!("kit incident {} has no case", i.id)),
                (Checked::Invariant, false) => return Err(format!("invariant incident {} has cases", i.id)),
                _ => {}
            }
            if i.held != Held::Held && i.gap.as_deref().is_none_or(|g| g.trim().is_empty()) {
                return Err(format!("incident {} is not held and does not say where", i.id));
            }
            for c in &i.cases {
                let known = c.failure_code.split_once('.').is_some_and(|(class, code)| {
                    kordlet_types::failure::CODES
                        .iter()
                        .any(|(k, c)| k.as_str() == class && *c == code)
                });
                if !known {
                    return Err(format!("incident {}: unknown failure code {}", i.id, c.failure_code));
                }
                if RecoveryAction::parse(&c.v1_action).is_none_or(|a| !a.is_applied()) {
                    return Err(format!(
                        "incident {}: v1_action {} is not an applied action the ladder rewrites",
                        i.id, c.v1_action
                    ));
                }
            }
        }
        Ok(set)
    }

    /// The set the build carries.
    pub fn builtin() -> Result<IncidentSet, String> {
        IncidentSet::parse(INCIDENT_SET_TOML)
    }
}

/// What the incident set came to on one candidate kit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentReport {
    pub version: u32,
    /// Kit cases re-decided.
    pub cases: usize,
    /// Each failed kit case, in plain words: the incident, what is correct, and what the kit decided.
    pub failed: Vec<String>,
    /// The kit's `recovery.toml` did not parse as a variant, so its cards (and these cases) run on the builtin table.
    pub fell_back: Option<String>,
    /// The invariant incidents: held by the build, not replayed.
    pub invariants: Vec<String>,
}

impl IncidentReport {
    /// Every kit case passed.
    pub fn passed(&self) -> bool {
        self.failed.is_empty()
    }

    /// The decision's G4 line when every kit case passed; it starts with [`G4_PASSED`].
    pub fn summary(&self) -> String {
        let fell_back = if self.fell_back.is_some() { FELL_BACK } else { "" };
        format!(
            "{G4_PASSED} incident set v{}, {} kit cases re-decided on the candidate's kit{fell_back}; {} incidents are \
             controller, worker or scorer behaviour no kit reaches, held by the build and not replayed ({})",
            self.version,
            self.cases,
            self.invariants.len(),
            self.invariants.join(", ")
        )
    }
}

/// How a gate decision's reasons say that G4 was evaluated on the candidate and passed.
pub const G4_PASSED: &str = "G4 passed:";

/// What the G4 line adds when the kit's ladder table did not parse.
const FELL_BACK: &str =
    " (the kit's recovery.toml does not parse as a variant, so its cards and these cases run on the builtin table)";

/// The ladder rungs that integrate a moved destination.
const INTEGRATING: [Remedy; 2] = [Remedy::LandingIteration, Remedy::IntegrateTurn];

/// v1's decision on an incident case, as the ladder gets it.
fn recorded(id: &str, case: &IncidentCase) -> kordlet_domain::recovery::decide::RecoveryDecision {
    use kordlet_domain::recovery::classify::py::PyNum;
    use kordlet_domain::recovery::decide::{Counts, RecoveryDecision};
    RecoveryDecision {
        run_id: format!("run-incident-{id}"),
        job_id: format!("job-incident-{id}"),
        execution_identity: format!("job-incident-{id}:1"),
        failure_id: format!("failure-incident-{id}"),
        fingerprint: format!("incident:{id}"),
        source_head: None,
        category: case.category.clone(),
        action: RecoveryAction::parse(&case.v1_action).unwrap_or(RecoveryAction::Retry),
        reason: String::new(),
        budget: None,
        at: PyNum::Int(0),
        attempt_cost_usd: None,
        origin_worker_id: None,
        origin_harness: None,
        stage: case.stage.clone(),
        counts: Counts {
            infrastructure: 0,
            code: PyNum::Int(0),
            replan: 0,
        },
        elapsed_s: PyNum::Int(0),
        observed_cost_usd: None,
        cost_complete: true,
        retry_after_s: None,
        target: None,
        checkpoint: None,
    }
}

/// What a case's decision came to, when it is wrong: in plain words.
fn judged(table: &ladders::Table, incident: &Incident, case: &IncidentCase) -> Option<String> {
    let mut decision = recorded(&incident.id, case);
    let history: Vec<Value> = (0..case.prior_attempts)
        .map(|_| serde_json::json!({"fingerprint": decision.fingerprint, "action": case.v1_action}))
        .collect();
    let by_ladder = ladders::apply_with(
        table,
        &mut decision,
        &history,
        Some(&case.failure_code),
        ladders::ParkHints::default(),
    );
    let rung = by_ladder
        .then(|| decision.reason.rsplit_once(':'))
        .flatten()
        .and_then(|(_, r)| r.parse::<usize>().ok());
    let (class, code) = ladders::code_of(Some(&case.failure_code), &case.category);
    let remedy = rung.and_then(|r| table.ladder_for(class, &code)?.remedies.get(r).copied());
    let action = decision.action;
    let ok = match case.expect {
        Expect::Integrated => {
            matches!(action, RecoveryAction::Retry | RecoveryAction::Repair)
                && remedy.is_none_or(|r| INTEGRATING.contains(&r))
        }
        Expect::NotReplayed => !action.is_applied(),
    };
    if ok {
        return None;
    }
    let decided = match remedy {
        Some(r) => format!("{} (the ladder's {} rung)", action.as_str(), r.name()),
        None => action.as_str().to_string(),
    };
    let after = match case.prior_attempts {
        0 => String::new(),
        n => format!(" after {n} earlier attempts"),
    };
    Some(format!(
        "incident {}: {} On the candidate's kit a {} step that failed with {}{after} was decided {decided}. \
         Correct: {}",
        incident.id, incident.incident, case.stage, case.failure_code, incident.correct
    ))
}

/// Re-decides every kit case of `set` on the kit whose `recovery.toml` is `recovery` (`None`: the kit carries
/// none, so its cards run on the builtin table). A kit file that does not parse as a variant leaves the cards on the
/// builtin table, as the controller does, and the report says so.
pub fn replay_incidents(set: &IncidentSet, recovery: Option<&str>) -> IncidentReport {
    let mut fell_back = None;
    let variant = recovery.and_then(|text| match ladders::parse_variant(text) {
        Ok(table) => Some(table),
        Err(e) => {
            fell_back = Some(e);
            None
        }
    });
    let table = variant.as_ref().unwrap_or_else(|| ladders::builtin());
    let mut report = IncidentReport {
        version: set.version,
        cases: 0,
        failed: Vec::new(),
        fell_back,
        invariants: Vec::new(),
    };
    for incident in &set.incidents {
        match incident.checked {
            Checked::Invariant => report.invariants.push(incident.id.clone()),
            Checked::Kit => {
                for case in &incident.cases {
                    report.cases += 1;
                    report.failed.extend(judged(table, incident, case));
                }
            }
        }
    }
    report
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

    /// A fixture history: a retry recovers 30% of failures and a repair 75%; the logger chose a retry 60% of the time.
    fn history(n: usize, seed: u64) -> Vec<RecoveryChoice> {
        let mut rng = crate::stats::Rng::new(seed);
        (0..n)
            .map(|i| {
                let chosen = usize::from(rng.below(100) >= 60);
                let chance = if chosen == 1 { 75 } else { 30 };
                RecoveryChoice {
                    step: format!("job-{i}"),
                    failure: "tests_failed".into(),
                    actions: vec![RecoveryAction::Retry, RecoveryAction::Repair],
                    propensities: vec![0.6, 0.4],
                    chosen,
                    recovered: rng.below(100) < chance,
                    owner_touches: 0,
                }
            })
            .collect()
    }

    fn always_repair(c: &RecoveryChoice) -> Vec<f64> {
        c.actions
            .iter()
            .map(|a| if *a == RecoveryAction::Repair { 1.0 } else { 0.0 })
            .collect()
    }

    // The planted effect: always repairing recovers 75% against the logger's 0.6 * 30% + 0.4 * 75% = 48%.
    #[test]
    fn a_planted_better_remedy_is_recovered_within_tolerance() {
        let e = replay_recovery(&history(4000, 3), &always_repair);
        assert_eq!((e.used, e.excluded, e.unsupported), (4000, 0, 0));
        assert!((e.value.unwrap() - 0.75).abs() < 0.04, "{e:?}");
        assert!((e.ips.unwrap() - 0.75).abs() < 0.06, "{e:?}");
        assert!((e.effect.unwrap() - 0.27).abs() < 0.04, "{e:?}");
        // The logger itself has no effect on its own decisions: its inverse-propensity value is what it earned.
        let logger = replay_recovery(&history(4000, 3), &|_| vec![0.6, 0.4]);
        assert!(
            (logger.ips.unwrap() - logger.logged_value.unwrap()).abs() < 1e-9,
            "{logger:?}"
        );
        assert!(logger.effect.unwrap().abs() < 0.01, "{logger:?}");
    }

    // A decision without logged propensities, or with fewer than its remedies, is excluded and counted, and the
    // estimate is the one of the logged decisions alone: never assumed uniform.
    #[test]
    fn decisions_without_propensities_are_excluded_and_counted() {
        let logged = history(500, 7);
        let mut mixed = logged.clone();
        for (i, c) in logged.iter().enumerate().take(40) {
            let mut c = c.clone();
            c.recovered = true;
            c.propensities = if i % 2 == 0 { vec![] } else { vec![1.0] };
            mixed.push(c);
        }
        let alone = replay_recovery(&logged, &always_repair);
        let e = replay_recovery(&mixed, &always_repair);
        assert_eq!((e.used, e.excluded), (500, 40));
        assert_eq!(
            (e.value, e.ips, e.logged_value),
            (alone.value, alone.ips, alone.logged_value)
        );
        let none = replay_recovery(&mixed[500..], &always_repair);
        assert_eq!((none.used, none.excluded, none.value, none.effect), (0, 40, None, None));
    }

    // The log reads one choice per step a ladder queued; the deterministic ladders log no propensities, so the
    // baseline counts every choice as excluded until one does.
    #[test]
    fn a_cards_recovery_steps_become_logged_choices() {
        let step = |v: serde_json::Value| v.as_object().cloned().unwrap();
        let steps = vec![
            (
                "job-1".to_string(),
                step(serde_json::json!({"stage": "test", "status": "failed"})),
            ),
            (
                "job-2".to_string(),
                step(serde_json::json!({"stage": "test", "recovery_action": "retry",
                    "recovery_failure_id": "tests_failed", "created_at": "2026-01-01T00:00:00+00:00"})),
            ),
            (
                "job-3".to_string(),
                step(serde_json::json!({"stage": "implement", "recovery_action": "repair",
                    "recovery_propensities": [0.2, 0.1, 0.5, 0.1, 0.1]})),
            ),
            (
                "job-4".to_string(),
                step(serde_json::json!({"recovery_action": "wait"})),
            ),
        ];
        let entries = entries_of(&steps, true, 1, 42);
        assert_eq!(entries.len(), 2, "a step no ladder queued, and a wait, are not choices");
        assert_eq!(
            (entries[0].failure.as_str(), entries[0].chosen.as_str()),
            ("tests_failed", "retry")
        );
        assert!(entries[0].at_us > 42 && entries[1].at_us == 42);
        let choice = entries[1].choice().unwrap();
        assert_eq!(choice.actions[choice.chosen], RecoveryAction::Repair);
        let b = baseline(&entries);
        assert_eq!((b.used, b.excluded), (1, 1));
        assert!(
            (b.logged_value.unwrap() - 0.85).abs() < 1e-9,
            "recovered, one owner touch"
        );
    }

    // Owner touches cost a recovery, and an unrecovered failure earns nothing.
    #[test]
    fn a_recovery_that_needed_the_owner_earns_less() {
        let mut c = history(1, 1).remove(0);
        c.recovered = true;
        assert_eq!(reward(&c), 1.0);
        c.owner_touches = 2;
        assert!((reward(&c) - 0.7).abs() < 1e-9);
        c.owner_touches = 9;
        assert!((reward(&c) - (1.0 - FRICTION_CAP)).abs() < 1e-9);
        c.recovered = false;
        assert_eq!(reward(&c), 0.0);
    }

    // The incident set the build carries parses, and the builtin kit (with or without its own recovery.toml) passes
    // every kit case of it; the invariants are named apart, never as replayed.
    #[test]
    fn the_builtin_kit_passes_every_incident_case_and_invariants_are_not_replayed() {
        let set = IncidentSet::builtin().unwrap();
        assert_eq!(set.version, 1);
        assert_eq!(set.incidents.len(), 7, "the seven incidents of ARCHITECTURE.md 7.3");
        let builtin_text = include_str!("../../../../kits/builtin/recovery.toml");
        for recovery in [None, Some(builtin_text)] {
            let report = replay_incidents(&set, recovery);
            assert!(report.passed(), "{:?}", report.failed);
            assert_eq!(report.cases, 4);
            assert_eq!(report.fell_back, None);
            assert_eq!(
                report.invariants,
                [
                    "zero-tests-collected",
                    "blocked-final-message",
                    "sandbox-denial-without-edits",
                    "unchanged-base",
                    "mocked-capture-labelled"
                ]
            );
            assert!(report.summary().starts_with("G4 passed: incident set v1, 4 kit cases"));
        }
    }

    // A kit whose ladder stops a moved destination for the owner (an admissible variant: same budget class, no wait)
    // fails G4, and the reason names the incident and what the kit decided in plain words.
    #[test]
    fn a_kit_that_stops_a_moved_destination_for_the_owner_fails_with_the_incident_named() {
        let set = IncidentSet::builtin().unwrap();
        let stops = r#"
[[ladder]]
code = "destination.moved"
remedies = ["owner_item:owner.decision"]
budget = "quick"
default = "landing_iteration"
default_after_s = 3600
"#;
        assert!(
            ladders::parse_variant(stops).is_ok(),
            "the controller would run cards on it"
        );
        let report = replay_incidents(&set, Some(stops));
        assert!(!report.passed());
        assert_eq!(report.failed.len(), 2, "both moved-destination cases");
        let first = &report.failed[0];
        assert!(first.starts_with("incident moved-destination-integrated: "), "{first}");
        assert!(
            first.contains("was decided stop (the ladder's owner_item:owner.decision rung)"),
            "{first}"
        );
        assert!(
            first.ends_with("Correct: A moved destination is integrated, not reported as failed."),
            "{first}"
        );
        assert!(
            report.failed[1].contains("after 3 earlier attempts"),
            "{}",
            report.failed[1]
        );
        // An integration turn instead of a landing iteration still integrates.
        let turn = "[[ladder]]\ncode = \"destination.moved\"\nremedies = [\"integrate_turn\"]\nbudget = \"quick\"\n";
        assert!(replay_incidents(&set, Some(turn)).passed());
    }

    // No admissible ladder can replay an uncertain deploy (the frozen rules turn an applied remedy on a zero budget
    // into a wait or a stop), and a kit file the controller would refuse leaves the cases on the builtin table.
    #[test]
    fn no_kit_ladder_replays_an_uncertain_deploy_and_a_refused_file_falls_back_to_the_builtin() {
        let set = IncidentSet::builtin().unwrap();
        let replays = r#"
[[ladder]]
code = "effect.outcome_unknown"
remedies = ["new_session_from_checkpoint", "owner_item:owner.unverifiable"]
budget = "none"
"#;
        assert!(ladders::parse_variant(replays).is_ok());
        let report = replay_incidents(&set, Some(replays));
        assert!(report.passed(), "{:?}", report.failed);
        assert_eq!(report.fell_back, None);
        // A ladder that moves the code to a budget class the builtin does not give it is refused by the controller:
        // the builtin table decides, and the report says why.
        let refused = "[[ladder]]\ncode = \"effect.outcome_unknown\"\nremedies = [\"new_session_from_checkpoint\"]\n\
                       budget = \"infrastructure\"\n";
        let report = replay_incidents(&set, Some(refused));
        assert!(report.passed());
        assert!(report.fell_back.is_some_and(|e| e.contains("effect.outcome_unknown")));
        let report = replay_incidents(&set, Some("not toml ["));
        assert!(report.passed() && report.fell_back.is_some());
    }

    // A set that cannot be held as written is refused.
    #[test]
    fn an_incident_set_that_cannot_be_held_as_written_is_refused() {
        let base =
            |extra: &str| format!("version = 1\n[[incident]]\nid = \"a\"\nincident = \"x\"\ncorrect = \"y\"\n{extra}");
        let case = |code: &str, action: &str| {
            format!(
                "[[incident.case]]\nstage = \"merge\"\ncategory = \"unknown\"\nfailure_code = \"{code}\"\n\
                 v1_action = \"{action}\"\nexpect = \"integrated\"\n"
            )
        };
        let kit = |c: String| base(&format!("checked = \"kit\"\nheld = \"held\"\n{c}"));
        let ok = kit(case("destination.moved", "retry"));
        assert!(IncidentSet::parse(&ok).is_ok());
        let twice = format!(
            "{ok}[[incident]]\nid = \"a\"\nincident = \"x\"\ncorrect = \"y\"\nchecked = \"invariant\"\nheld = \"held\"\n"
        );
        for (bad, why) in [
            (base("checked = \"kit\"\nheld = \"held\"\n"), "no case"),
            (
                base(&format!(
                    "checked = \"invariant\"\nheld = \"held\"\n{}",
                    case("destination.moved", "retry")
                )),
                "has cases",
            ),
            (
                base("checked = \"invariant\"\nheld = \"partly\"\n"),
                "does not say where",
            ),
            (kit(case("destination.gone", "retry")), "unknown failure code"),
            (kit(case("destination.moved", "wait")), "not an applied action"),
            (twice, "twice"),
            (
                base("checked = \"kit\"\nheld = \"held\"\nwhatever = 1\n"),
                "unknown field",
            ),
        ] {
            let e = IncidentSet::parse(&bad).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
        }
    }
}
