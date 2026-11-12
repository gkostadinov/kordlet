//! The two-phase claim. Not built yet: P1-02 fills the bodies.

use serde_json::Value;

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `claim` (`controller.py:685-886`). Answers `Reply::Claim`, or `Reply::ClaimPending` with an
/// `Outbound::RouteChoice` while the external router chooses; the claim then comes back with the ticket.
pub fn claim(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    interactive: bool,
    ticket: Option<&str>,
) -> Result<Decision, Rejection> {
    let _ = (ctx, worker_id, interactive, ticket);
    todo!("P1-02: claim::claim")
}

/// Records the external router's answer for a routing ticket.
pub fn route_answered(ctx: &mut Ctx<'_>, ticket: &str, answer: &Value) -> Result<Decision, Rejection> {
    let _ = (ctx, ticket, answer);
    todo!("P1-02: claim::route_answered")
}
