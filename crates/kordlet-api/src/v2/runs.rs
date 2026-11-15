//! `POST /api/v2/effects/<id>/reconcile`: the owner's "check again" on an effect whose outcome is not provable
//! (`ARCHITECTURE.md` 4.8). It puts an unknown or unverifiable effect back into `reconciling`; the probe service reads
//! the world again on the schedule. Nothing is replayed.
//!
//! `GET /api/v2/effects/<id>`: the effect, where its read-back runs (`origin`, `kordlet_controller::probe_svc::
//! origin_of`), and its primary action: for a health address that refused the probing address, "check from" the
//! allowlisted origin.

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

/// `GET /api/v2/effects/<id>`.
async fn get_effect(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    use kordlet_controller::probe_svc::{Origin, origin_of, primary_action};
    require_owner(&caller)?;
    let doc = state
        .controller
        .live()
        .doc(&kordlet_domain::entities::effect::KIND, &id)
        .map(|d| d.doc)
        .ok_or(ApiError::NotFound)?;
    let expect: Option<kordlet_types::events::effect::Expect> =
        doc.get("expect").cloned().and_then(|e| serde_json::from_value(e).ok());
    let origin = match &expect {
        Some(expect) => {
            let live = state.controller.live();
            origin_of(&*live, &state.controller.config().domain, &doc, expect)
        }
        None => Origin::Unresolved("the effect expects nothing readable".into()),
    };
    let (origin_text, why) = match &origin {
        Origin::Unresolved(why) => (None, Some(why.clone())),
        other => (Some(other.label()), None),
    };
    Ok(json_reply(
        StatusCode::OK,
        &json!({"effect": doc, "origin": origin_text, "origin_unresolved": why,
            "primary_action": primary_action(&doc, &origin)}),
    ))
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
        .route("/api/v2/effects/{id}", axum::routing::get(get_effect))
        .route("/api/v2/runs/{id}", axum::routing::get(get_run))
}
