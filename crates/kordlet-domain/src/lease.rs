//! Lease fencing, heartbeats and worker progress events. Not built yet: P1-02 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::step::Step;
use crate::view::View;
use kordlet_types::TsUs;

/// v1 `_lease` (`controller.py:446-454`): the step that `worker_id` holds with `token` on a live lease, or the
/// rejection v1 answers. `allow_cancelled` lets a completion on a cancelled step through to its acknowledgement.
pub fn check(
    view: &dyn View,
    worker_id: &str,
    job_id: &str,
    token: &str,
    now: TsUs,
    allow_cancelled: bool,
) -> Result<Step, Rejection> {
    let _ = (view, worker_id, job_id, token, now, allow_cancelled);
    todo!("P1-02: lease::check")
}

/// v1 `heartbeat` (`controller.py:456-481`): renews without an event (`LeaseOp::Renew`, `LeaseOp::Seen`).
pub fn heartbeat(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, worker_id, body);
    todo!("P1-02: lease::heartbeat")
}

/// v1 `worker_event` (`controller.py:2506-2532`).
pub fn worker_event(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, worker_id, body);
    todo!("P1-02: lease::worker_event")
}
