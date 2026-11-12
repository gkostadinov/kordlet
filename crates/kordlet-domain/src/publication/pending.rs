//! Pending pull requests: waiting on a known PR and stopping. Not built yet: P1-07 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `_publication_wait` (`controller.py:1206-1255`): queue the same known PR again. A `Decision`, because the
/// poll counters are volatile in v2.
pub fn wait(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    result: Option<&Map<String, Value>>,
    operator: bool,
) -> Result<Decision, Rejection> {
    let _ = (ctx, run, step, result, operator);
    todo!("P1-07: publication::pending::wait")
}

/// v1 `_publication_stop` (`controller.py:1197-1204`).
pub fn stop(ctx: &mut Ctx<'_>, run: &Run, step: &Step, summary: &str) -> Vec<NewEvent> {
    let _ = (ctx, run, step, summary);
    todo!("P1-07: publication::pending::stop")
}
