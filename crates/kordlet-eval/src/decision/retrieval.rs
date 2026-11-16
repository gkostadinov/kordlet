//! Needed-fact recall (P7-06): what a candidate retrieval policy (how the context compiler picks what to render for
//! a session) would have earned on recorded sessions, from their logged propensities, with the off-policy estimator
//! of [`crate::decision::ope`]. Nothing is run.
//!
//! A session's retrieval is rewarded by its needed-fact recall: of the facts the session turned out to need (cited by
//! its accepted output or its review), the share the context compiler rendered, read from the session's retrieval
//! row. A session that needed nothing gives no reward and is counted as unscored; a session recorded without
//! propensities is excluded and counted, never assumed uniform.

use crate::decision::ope::{Logged, PolicyEffect, policy_effect};

/// One recorded retrieval decision of a session and what the session turned out to need.
#[derive(Debug, Clone, PartialEq)]
pub struct RetrievalDecision {
    pub session: String,
    /// The retrieval settings the logging policy could choose (`retrieval.tune` variants), in its order.
    pub actions: Vec<String>,
    /// The logging policy's propensity per setting; empty when none was logged.
    pub propensities: Vec<f64>,
    pub chosen: usize,
    /// The facts the chosen setting rendered.
    pub rendered: Vec<String>,
    /// The facts the session needed.
    pub needed: Vec<String>,
}

/// The share of needed facts that were rendered; `None` when nothing was needed.
fn recall(rendered: &[String], needed: &[String]) -> Option<f64> {
    if needed.is_empty() {
        return None;
    }
    let hit = needed.iter().filter(|n| rendered.contains(n)).count();
    Some(hit as f64 / needed.len() as f64)
}

/// The estimated effect of a candidate retrieval policy on recorded sessions, rewarded by needed-fact recall.
/// `policy` answers the candidate's probability of each setting of a decision, in the decision's order.
///
/// role.rs calls it once per scope on the sessions' retrieval rows of the redacted journal view, e.g.
/// `crate::decision::retrieval::needed_fact_recall(&sessions, &|d| candidate.probabilities(d))`, and records the
/// answer as a loop fact; `excluded` counts the sessions logged without propensities and `unscored` those that needed
/// nothing.
pub fn needed_fact_recall(
    sessions: &[RetrievalDecision],
    policy: &dyn Fn(&RetrievalDecision) -> Vec<f64>,
) -> PolicyEffect {
    let mut unscored = 0;
    let mut decisions: Vec<(Logged, Vec<f64>)> = Vec::new();
    for d in sessions {
        let Some(reward) = recall(&d.rendered, &d.needed) else {
            unscored += 1;
            continue;
        };
        let logged = Logged {
            actions: d.actions.clone(),
            propensities: d.propensities.clone(),
            chosen: d.chosen,
            reward,
        };
        decisions.push((logged, policy(d)));
    }
    policy_effect(&decisions, unscored)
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

    fn facts(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn recall_counts_the_needed_facts_that_were_shown() {
        let shown = facts(&["F-1", "F-2"]);
        assert_eq!(recall(&shown, &facts(&["F-1", "F-9"])), Some(0.5));
        assert_eq!(recall(&shown, &[]), None);
    }

    /// A fixture history: every session needs four facts; the narrow setting renders two of them, the wide one all
    /// four 80% of the time and three otherwise; the logger chose the narrow one 70% of the time.
    fn history(n: usize, seed: u64) -> Vec<RetrievalDecision> {
        let mut rng = crate::stats::Rng::new(seed);
        let needed = facts(&["F-1", "F-2", "F-3", "F-4"]);
        (0..n)
            .map(|i| {
                let chosen = usize::from(rng.below(100) >= 70);
                let rendered = if chosen == 0 {
                    facts(&["F-1", "F-2", "F-7"])
                } else if rng.below(100) < 80 {
                    needed.clone()
                } else {
                    facts(&["F-1", "F-2", "F-3", "F-8"])
                };
                RetrievalDecision {
                    session: format!("session-{i}"),
                    actions: vec!["k:4".into(), "k:16".into()],
                    propensities: vec![0.7, 0.3],
                    chosen,
                    rendered,
                    needed: needed.clone(),
                }
            })
            .collect()
    }

    fn always_wide(d: &RetrievalDecision) -> Vec<f64> {
        d.actions.iter().map(|a| if a == "k:16" { 1.0 } else { 0.0 }).collect()
    }

    // The planted effect: the wide setting's recall is 0.8 + 0.2 * 0.75 = 0.95 against the logger's
    // 0.7 * 0.5 + 0.3 * 0.95 = 0.635.
    #[test]
    fn a_planted_better_setting_is_recovered_within_tolerance() {
        let e = needed_fact_recall(&history(4000, 23), &always_wide);
        assert_eq!((e.used, e.excluded, e.unscored), (4000, 0, 0));
        assert!((e.value.unwrap() - 0.95).abs() < 0.03, "{e:?}");
        assert!((e.effect.unwrap() - 0.315).abs() < 0.03, "{e:?}");
    }

    // Sessions without logged propensities are excluded and counted, sessions that needed nothing are unscored, and
    // the estimate is the logged, scored sessions' alone.
    #[test]
    fn sessions_without_propensities_are_excluded_and_counted() {
        let logged = history(400, 29);
        let mut mixed = logged.clone();
        for (i, d) in logged.iter().take(30).enumerate() {
            let mut d = d.clone();
            d.rendered = d.needed.clone();
            if i < 20 {
                d.propensities.clear();
            } else {
                d.needed.clear();
            }
            mixed.push(d);
        }
        let alone = needed_fact_recall(&logged, &always_wide);
        let e = needed_fact_recall(&mixed, &always_wide);
        assert_eq!((e.used, e.excluded, e.unscored), (400, 20, 10));
        assert_eq!((e.value, e.ips, e.effect), (alone.value, alone.ips, alone.effect));
    }
}
