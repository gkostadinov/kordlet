//! Recovery-policy evaluation (P7-06): a candidate ladder table replayed on a recorded journal range, through the
//! counterfactual replay of the simulator (`kordlet_sim::replay`).

use kordlet_sim::replay::{Policy, Range, ReplayReport, replay};
use kordlet_types::Envelope;

/// The candidate's replay report on `events` in `range`.
pub fn replay_recovery(policy: &Policy, events: &[Envelope], range: Range) -> ReplayReport {
    replay(events, range, policy)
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
    fn an_empty_range_is_an_empty_report() {
        let r = replay_recovery(&Policy::Recorded, &[], Range::default());
        assert_eq!((r.decisions, r.diverged_at), (0, None));
    }
}
