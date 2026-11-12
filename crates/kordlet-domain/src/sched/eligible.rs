//! Worker eligibility. Not built yet: P1-05 fills the body.

use kordlet_types::TsUs;

use crate::config::Config;
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::view::View;

/// Whether one worker may take one step now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    /// It may; `preferred` is false when the step failed on this worker before (v1 keeps such workers only when no
    /// other is eligible, `controller.py:548-549`).
    Eligible { preferred: bool },
    /// It may not, and why.
    Ineligible { reason: String },
}

/// v1 `_eligible` (`controller.py:483-549`) for one worker.
pub fn eligible(view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> Eligibility {
    let _ = (view, step, worker, config, now);
    todo!("P1-05: sched::eligible::eligible")
}
