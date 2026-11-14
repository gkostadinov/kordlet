//! `POST /api/v2/effects/<id>/reconcile`: the owner's "check again" on an effect whose outcome is not provable
//! (`ARCHITECTURE.md` 4.8). It puts an unknown or unverifiable effect back into `reconciling`; the probe service reads
//! the world again on the schedule. Nothing is replayed.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::post;
use http::StatusCode;
use kordlet_domain::command::effect::{Cmd, Reply as EffectReply};
use kordlet_domain::{Actor, Command, Reply, Submission};
use serde_json::json;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

async fn post_reconcile(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let reply = state
        .controller
        .submit(Submission::new(
            Command::Effect(Cmd::Reconcile { effect_id: id }),
            Actor::new("owner"),
        ))
        .await?;
    match reply {
        Reply::Effect(EffectReply::State { effect_id, state }) => Ok(json_reply(
            StatusCode::OK,
            &json!({"ok": true, "effect_id": effect_id, "state": state}),
        )),
        _ => Err(ApiError::Internal),
    }
}

/// `GET /api/v2/runs/<id>`: a run with its steps (`kordlet_types::api::runs::RunView`).
async fn get_run(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, crate::errors::V2Error> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let run = super::cards::run_view(&*live, &id).ok_or(ApiError::NotFound)?;
    Ok(json_reply(
        StatusCode::OK,
        &serde_json::to_value(&run).unwrap_or(serde_json::Value::Null),
    ))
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
    Router::new()
        .route("/api/v2/effects/{id}/reconcile", post(post_reconcile))
        .route("/api/v2/runs/{id}", axum::routing::get(get_run))
}
