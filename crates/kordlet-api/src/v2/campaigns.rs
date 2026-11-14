//! `GET /api/v2/campaigns/<id>/brief`: what a session of a campaign is told at its start (`ARCHITECTURE.md` 13,
//! BUILD_PLAN P8-07): the objective, the status, the pointers, every trial not concluded, the open human actions and
//! the invariants. Computed from live state, never written. Owner only.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use serde_json::{Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::AppState;

/// The brief as JSON.
pub fn brief_json(b: &kordlet_domain::campaign::CampaignBrief) -> Value {
    json!({
        "objective": b.objective,
        "status": b.status,
        "pointers": b.pointers,
        "open_trials": b.open_trials.iter().map(|t| json!({
            "id": t.id, "state": t.state, "next_state": t.next_state,
            "last_receipt": t.last_receipt, "arm": t.arm,
        })).collect::<Vec<_>>(),
        "open_human_actions": b.open_human_actions,
        "invariants": b.invariants,
    })
}

async fn get_brief(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let brief = kordlet_domain::campaign::brief(&*live, &id).ok_or(ApiError::NotFound)?;
    Ok(json_reply(StatusCode::OK, &brief_json(&brief)))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new().route("/api/v2/campaigns/{id}/brief", get(get_brief))
}
