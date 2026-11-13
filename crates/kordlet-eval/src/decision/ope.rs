//! Off-policy evaluation of routing decisions (P7-06): what a candidate policy would have earned on the recorded
//! decisions, from their logged propensities, without running anything.
//!
//! [`ope`] answers the inverse-propensity estimate and the doubly robust one (with a reward model per action). A
//! decision without a logged propensity for its chosen action is excluded and counted, never assumed uniform.

/// One recorded decision.
#[derive(Debug, Clone, PartialEq)]
pub struct Logged {
    /// The candidates' ids, as the decision listed them.
    pub actions: Vec<String>,
    /// The logging policy's propensity per candidate; empty when none was logged.
    pub propensities: Vec<f64>,
    pub chosen: usize,
    pub reward: f64,
}

/// The estimates.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    pub ips: f64,
    pub doubly_robust: f64,
    pub used: usize,
    /// Decisions without logged propensities.
    pub excluded: usize,
}

/// Evaluates `policy` (the probability it gives each action of a decision) on logged decisions; `model` predicts
/// the reward of an action in a decision for the doubly robust estimate.
pub fn ope(
    decisions: &[Logged],
    policy: &dyn Fn(&Logged, usize) -> f64,
    model: &dyn Fn(&Logged, usize) -> f64,
) -> Estimate {
    let (mut ips, mut dr, mut used, mut excluded) = (0.0, 0.0, 0usize, 0usize);
    for d in decisions {
        let logged = d.propensities.get(d.chosen).copied().filter(|p| *p > 0.0);
        let Some(mu) = logged.filter(|_| d.propensities.len() == d.actions.len()) else {
            excluded += 1;
            continue;
        };
        let pi = policy(d, d.chosen);
        let w = pi / mu;
        ips += w * d.reward;
        let direct: f64 = (0..d.actions.len()).map(|a| policy(d, a) * model(d, a)).sum();
        dr += direct + w * (d.reward - model(d, d.chosen));
        used += 1;
    }
    let n = used.max(1) as f64;
    Estimate {
        ips: ips / n,
        doubly_robust: dr / n,
        used,
        excluded,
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

    #[test]
    fn a_planted_better_action_is_recovered_and_unlogged_decisions_are_excluded() {
        let mut rng = crate::stats::Rng::new(5);
        // Action 1 pays 0.8, action 0 pays 0.3; the logger chose uniformly.
        let decisions: Vec<Logged> = (0..4000)
            .map(|_| {
                let chosen = rng.below(2);
                let reward = if chosen == 1 { 0.8 } else { 0.3 };
                Logged {
                    actions: vec!["a".into(), "b".into()],
                    propensities: vec![0.5, 0.5],
                    chosen,
                    reward,
                }
            })
            .chain(std::iter::once(Logged {
                actions: vec!["a".into()],
                propensities: vec![],
                chosen: 0,
                reward: 1.0,
            }))
            .collect();
        let always_b = |_: &Logged, a: usize| if a == 1 { 1.0 } else { 0.0 };
        let model = |_: &Logged, a: usize| if a == 1 { 0.7 } else { 0.4 };
        let e = ope(&decisions, &always_b, &model);
        assert_eq!(e.excluded, 1, "never assumed uniform");
        assert!((e.ips - 0.8).abs() < 0.05, "{e:?}");
        assert!((e.doubly_robust - 0.8).abs() < 0.05, "{e:?}");
    }
}
