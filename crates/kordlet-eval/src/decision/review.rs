//! Review hindsight (P7-06): what a candidate review policy (which reviewer route or rubric reviews a change) would
//! have earned on recorded reviews, from their logged propensities, with the off-policy estimator of
//! [`crate::decision::ope`]. Nothing is run.
//!
//! A review is rewarded in hindsight, from what happened after it, never from the reviewer's own words: did it flag
//! what later escaped (the share of escaped files it had flagged; 1 when nothing escaped), and did it reject a change
//! that was later accepted unchanged (a false rejection earns 0). A review recorded without propensities is excluded
//! and counted, never assumed uniform.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::decision::ope::{Logged, PolicyEffect, RoutedDecision, policy_effect};

/// A recorded review and what came after it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewCase {
    pub approved: bool,
    /// Files the reviewer flagged.
    pub flagged: Vec<String>,
    /// Files a later defect or revert touched (an escape).
    pub escaped: Vec<String>,
    /// The change was accepted later with no edit after the review.
    pub accepted_unchanged: bool,
}

/// One recorded review decision: which reviewer route or rubric the logging policy chose, and the review's
/// hindsight.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewDecision {
    pub step: String,
    /// The reviewer routes or rubrics the logging policy could choose, in its order.
    pub actions: Vec<String>,
    /// The logging policy's propensity per action; empty when none was logged.
    pub propensities: Vec<f64>,
    pub chosen: usize,
    pub case: ReviewCase,
}

/// The hindsight reward of one review, in `[0, 1]`.
fn hindsight(c: &ReviewCase) -> f64 {
    if !c.approved && c.accepted_unchanged {
        return 0.0;
    }
    if c.escaped.is_empty() {
        return 1.0;
    }
    let caught = c.escaped.iter().filter(|e| c.flagged.contains(e)).count();
    caught as f64 / c.escaped.len() as f64
}

/// The estimated effect of a candidate review policy on recorded reviews, rewarded in hindsight. `policy` answers the
/// candidate's probability of each action of a decision, in the decision's order.
///
/// role.rs calls it once per scope on the review decisions of the redacted journal view whose hindsight is known
/// (the corpus's `review.hindsight` cases), e.g. `crate::decision::review::review_hindsight(&reviews, &|d|
/// candidate.probabilities(d))`, and records the answer as a loop fact; `excluded` counts the reviews logged without
/// propensities.
pub fn review_hindsight(reviews: &[ReviewDecision], policy: &dyn Fn(&ReviewDecision) -> Vec<f64>) -> PolicyEffect {
    let decisions: Vec<(Logged, Vec<f64>)> = reviews
        .iter()
        .map(|d| {
            let logged = Logged {
                actions: d.actions.clone(),
                propensities: d.propensities.clone(),
                chosen: d.chosen,
                reward: hindsight(&d.case),
            };
            (logged, policy(d))
        })
        .collect();
    policy_effect(&decisions, 0)
}

/// One routed review of a finished card as the eval role's decision log keeps it: its routing decision (the
/// reviewer routes, their logged propensities, the chosen one) and its hindsight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewEntry {
    pub decision: RoutedDecision,
    pub case: ReviewCase,
}

/// The routed reviews of a finished card (`status`, its run's terminal status), each with its hindsight read from
/// the card's later steps: what escaped is every later step that failed (by stage), and the change was accepted
/// unchanged when the card completed with no implementation after the review. The locations a reviewer flagged are
/// not journaled yet, so a review that let anything escape earns nothing. A review without a logged routing decision
/// (pinned, unlogged, unfinished) is not a decision here.
pub fn entries_of(steps: &[(String, Map<String, Value>)], status: &str, fallback_us: i64) -> Vec<ReviewEntry> {
    let records: Vec<_> = steps
        .iter()
        .map(|(id, doc)| crate::corpus::v1::step_record(id, doc))
        .collect();
    let after = |a: &crate::corpus::oracle::StepRecord, b: &crate::corpus::oracle::StepRecord| match (
        a.started_us,
        b.started_us,
    ) {
        (Some(x), Some(y)) => x > y,
        _ => a.cycle > b.cycle,
    };
    steps
        .iter()
        .zip(&records)
        .filter(|(_, r)| r.stage == "review")
        .filter_map(|((id, doc), review)| {
            let decision = crate::decision::ope::routed_entry(id, doc, 0, fallback_us)?.decision?;
            let later: Vec<_> = records.iter().filter(|r| after(r, review)).collect();
            let escaped: Vec<String> = later
                .iter()
                .filter(|r| r.stage != "review" && r.status == "failed")
                .map(|r| format!("{}:{}", r.stage, r.id))
                .collect();
            let case = ReviewCase {
                approved: review.approved,
                flagged: Vec::new(),
                escaped,
                accepted_unchanged: status == "completed" && !later.iter().any(|r| r.stage == "implement"),
            };
            Some(ReviewEntry { decision, case })
        })
        .collect()
}

/// The builtin routing table's effect on a scope's reviews, rewarded in hindsight: the loop fact the eval role
/// records hourly. The candidate's probability of each reviewer route is the table's, as the routing replay computes
/// it (`crate::decision::ope`).
pub fn builtin_effect(entries: &[ReviewEntry]) -> PolicyEffect {
    let policy = kordlet_domain::routing_policy::builtin();
    let pis: std::collections::BTreeMap<&str, Vec<f64>> = entries
        .iter()
        .map(|e| {
            (
                e.decision.step.as_str(),
                crate::decision::ope::target(&e.decision, policy),
            )
        })
        .collect();
    let reviews: Vec<ReviewDecision> = entries
        .iter()
        .map(|e| ReviewDecision {
            step: e.decision.step.clone(),
            actions: e.decision.ids.clone(),
            propensities: e.decision.propensities.clone(),
            chosen: e.decision.chosen,
            case: e.case.clone(),
        })
        .collect();
    review_hindsight(&reviews, &|d| pis.get(d.step.as_str()).cloned().unwrap_or_default())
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

    #[test]
    fn escapes_and_false_rejections_are_scored_from_later_outcomes() {
        let half = ReviewCase {
            approved: true,
            flagged: vec!["a.py".into()],
            escaped: vec!["a.py".into(), "b.py".into()],
            accepted_unchanged: false,
        };
        assert_eq!(hindsight(&half), 0.5);
        let false_rejection = ReviewCase {
            approved: false,
            flagged: vec![],
            escaped: vec![],
            accepted_unchanged: true,
        };
        assert_eq!(hindsight(&false_rejection), 0.0);
        let clean = ReviewCase {
            approved: true,
            flagged: vec![],
            escaped: vec![],
            accepted_unchanged: true,
        };
        assert_eq!(hindsight(&clean), 1.0);
    }

    /// A fixture history: every change lets one file escape; the strict rubric flags it 90% of the time, the lenient
    /// one 30%; the logger chose each half the time.
    fn history(n: usize, seed: u64) -> Vec<ReviewDecision> {
        let mut rng = crate::stats::Rng::new(seed);
        (0..n)
            .map(|i| {
                let chosen = rng.below(2);
                let chance = if chosen == 1 { 90 } else { 30 };
                let flagged = if rng.below(100) < chance {
                    vec!["src/parse.rs".to_string()]
                } else {
                    vec![]
                };
                ReviewDecision {
                    step: format!("review-{i}"),
                    actions: vec!["rubric:lenient".into(), "rubric:strict".into()],
                    propensities: vec![0.5, 0.5],
                    chosen,
                    case: ReviewCase {
                        approved: true,
                        flagged,
                        escaped: vec!["src/parse.rs".into()],
                        accepted_unchanged: false,
                    },
                }
            })
            .collect()
    }

    fn routed_review(started: f64, approved: bool) -> Map<String, Value> {
        let cand = |id: &str, provider: &str| {
            serde_json::json!({"id": id, "executor": id, "provider": provider, "model": "unknown",
                "account": "unknown", "node": "unknown"})
        };
        serde_json::json!({"run_id": "r1", "stage": "review", "status": "succeeded", "created_at": started,
            "started_at": started, "completed_at": started + 600.0, "result": {"ok": true, "approved": approved},
            "role_route": {"role": "reviewer", "pinned": false, "explored": false,
                "decision": {"candidates": [cand("codex", "codex"), cand("claude", "claude-code")],
                    "propensities": [0.975, 0.025], "chosen": 0, "policy_version": "builtin-1"},
                "outcomes": [{"attempt": 1, "outcome": "succeeded", "route": "codex"}]}})
        .as_object()
        .unwrap()
        .clone()
    }

    fn plain(stage: &str, status: &str, started: f64) -> Map<String, Value> {
        serde_json::json!({"run_id": "r1", "stage": stage, "status": status, "started_at": started})
            .as_object()
            .unwrap()
            .clone()
    }

    // The log reads a card's routed reviews with their hindsight from the later steps, and the builtin table is
    // estimated on them with the logged propensities.
    #[test]
    fn a_cards_routed_reviews_become_hindsight_decisions() {
        let t = 1_700_000_000.0;
        let steps = vec![
            ("impl-1".to_string(), plain("implement", "succeeded", t)),
            ("rev-1".to_string(), routed_review(t + 100.0, true)),
            ("test-1".to_string(), plain("test", "failed", t + 200.0)),
            ("impl-2".to_string(), plain("implement", "succeeded", t + 300.0)),
            ("rev-2".to_string(), routed_review(t + 400.0, true)),
            ("unrouted".to_string(), plain("review", "succeeded", t + 500.0)),
        ];
        let entries = entries_of(&steps, "completed", 0);
        assert_eq!(entries.len(), 2, "an unrouted review is no decision");
        assert_eq!(entries[0].case.escaped, ["test:test-1"]);
        assert!(!entries[0].case.accepted_unchanged, "an implementation followed it");
        assert!(entries[1].case.escaped.is_empty() && entries[1].case.accepted_unchanged);
        let e = builtin_effect(&entries);
        assert_eq!((e.used, e.excluded), (2, 0));
        assert_eq!(e.logged_value, Some(0.5), "one escape, one clean");
    }

    fn always_strict(d: &ReviewDecision) -> Vec<f64> {
        d.actions
            .iter()
            .map(|a| if a == "rubric:strict" { 1.0 } else { 0.0 })
            .collect()
    }

    // The planted effect: the strict rubric catches 90% of escapes against the logger's 60%.
    #[test]
    fn a_planted_better_rubric_is_recovered_within_tolerance() {
        let e = review_hindsight(&history(4000, 13), &always_strict);
        assert_eq!((e.used, e.excluded, e.unsupported), (4000, 0, 0));
        assert!((e.value.unwrap() - 0.9).abs() < 0.04, "{e:?}");
        assert!((e.effect.unwrap() - 0.3).abs() < 0.04, "{e:?}");
        assert!(e.ess > 1000.0, "{e:?}");
    }

    // Reviews without logged propensities are excluded and counted; the estimate is the logged reviews' alone.
    #[test]
    fn reviews_without_propensities_are_excluded_and_counted() {
        let logged = history(400, 17);
        let mut mixed = logged.clone();
        for d in logged.iter().take(25) {
            let mut d = d.clone();
            d.propensities.clear();
            d.case.flagged = d.case.escaped.clone();
            mixed.push(d);
        }
        let alone = review_hindsight(&logged, &always_strict);
        let e = review_hindsight(&mixed, &always_strict);
        assert_eq!((e.used, e.excluded), (400, 25));
        assert_eq!((e.value, e.ips, e.effect), (alone.value, alone.ips, alone.effect));
    }
}
