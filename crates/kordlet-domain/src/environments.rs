//! Environments, deploy approvals and deployments. Not built yet: P1-08 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `environments.after_completion` (`swarmhub/environments.py:143-153`).
pub fn after_completion(ctx: &mut Ctx<'_>, run: &Run) -> Vec<NewEvent> {
    let _ = (ctx, run);
    todo!("P1-08: environments::after_completion")
}

/// v1 `environments.start` (`swarmhub/environments.py:77-107`): queue a deploy of the exact verified commit.
pub fn start(ctx: &mut Ctx<'_>, run: &Run, name: &str, actor: &str) -> Result<Vec<NewEvent>, Rejection> {
    let _ = (ctx, run, name, actor);
    todo!("P1-08: environments::start")
}

/// v1 `environments.decide` (`swarmhub/environments.py:109-141`).
pub fn decide(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    approval_id: &str,
    body: &Map<String, Value>,
    actor: &str,
) -> Result<Decision, Rejection> {
    let _ = (ctx, run_id, approval_id, body, actor);
    todo!("P1-08: environments::decide")
}

/// v1 `environments.finished`: a deploy step completed.
pub fn finished(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    let _ = (ctx, run, step);
    todo!("P1-08: environments::finished")
}

/// v1 `environments.failed`: a deploy step failed, or its lease was lost.
pub fn failed(ctx: &mut Ctx<'_>, run: &Run, step: &Step, lost: bool) -> Vec<NewEvent> {
    let _ = (ctx, run, step, lost);
    todo!("P1-08: environments::failed")
}
