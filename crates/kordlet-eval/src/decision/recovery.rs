//! Recovery-policy evaluation (P7-06): what a candidate recovery policy (which remedy a failed step gets: retry,
//! failover, repair, replan, stop) would have earned on recorded recovery decisions, from their logged propensities,
//! with the off-policy estimator of [`crate::decision::ope`]. Nothing is run.
//!
//! A recovery decision is rewarded by what followed it: the failure was recovered (the lineage reached a success)
//! or not, less [`crate::decision::ope::TOUCH_COST`] per owner touch it needed (at most
//! [`crate::decision::ope::FRICTION_CAP`]). A decision recorded without propensities (the deterministic ladders log
//! none) is excluded and counted, never assumed uniform. The deterministic what-if of a ladder table on a journal
//! range is `kordlet_sim::replay::replay`, which needs no propensities.

use kordlet_domain::recovery::decide::RecoveryAction;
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
}
