//! Lease fencing, heartbeats and worker progress events. Not built yet: P1-02 fills the bodies of `check`,
//! `heartbeat` and `worker_event`; P1-02 or P1-19 fills `transcript` and `steer`.
//!
//! The lease token is in the journal only as `Step::lease_token_sha256`, written with the grant. The `lease_state`
//! row lives only while the step is `running` on that attempt (the engine drops it otherwise), so a check that lets
//! a finished or cancelled step through (`allow_cancelled`, the idempotent completion replay of
//! `controller.py:1327-1337`) compares the token against the step document's hash, not the lease row.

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

/// v1 `live.record` (`swarmhub/live.py:108-137`): a worker's transcript batch under its lease (`check` with
/// `allow_cancelled`), steering settled to `applied` or `rejected` with `job.steer_updated`, and the reply
/// `{ok, cancelled, steer}`. The transcript rows themselves are the live store's (P1-19).
pub fn transcript(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, worker_id, body);
    todo!("P1-02 or P1-19: lease::transcript")
}

/// v1 `live.steer` (`swarmhub/live.py:169-196`): appends to the running step's `steering`, writes the owner's
/// message and emits `job.steer`; idempotent on `idempotency_key`.
pub fn steer(ctx: &mut Ctx<'_>, job_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, job_id, body);
    todo!("P1-02 or P1-19: lease::steer")
}
