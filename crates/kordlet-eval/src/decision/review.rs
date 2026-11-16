//! Review hindsight (P7-06): what a candidate review policy (which reviewer route or rubric reviews a change) would
//! have earned on recorded reviews, from their logged propensities, with the off-policy estimator of
//! [`crate::decision::ope`]. Nothing is run.
//!
//! A review is rewarded in hindsight, from what happened after it, never from the reviewer's own words: did it flag
//! what later escaped (the share of escaped files it had flagged; 1 when nothing escaped), and did it reject a change
//! that was later accepted unchanged (a false rejection earns 0). A review recorded without propensities is excluded
//! and counted, never assumed uniform.

use crate::decision::ope::{Logged, PolicyEffect, policy_effect};

/// A recorded review and what came after it.
#[derive(Debug, Clone, PartialEq)]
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
