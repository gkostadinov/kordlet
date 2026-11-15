//! Transcript archive ingestion, the controller's half (P6-06, `ARCHITECTURE.md` 6.6).
//!
//! * `POST /api/v2/archive/import` `{machine?, project?, since?, budget?}` (owner): queues the `archive` step on the
//!   machine that hosts the private reader (`kordlet_domain::command::system::queue_archive`). Nothing is read here.
//! * `POST /api/v1/workers/<id>/archive` `{job_id, lease_token, frames}` (the worker holding that lease, through the
//!   v1 worker routes, [`receive`]): the frames of summarised sessions. Each is validated and stored as an episode by
//!   `kordlet_memory::import::archive`: only summaries, entities and locators are accepted, and a frame with any
//!   other field is refused whole. Nothing of a frame is journaled; the step's completion carries only counts.

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::post;
use http::{HeaderMap, StatusCode};
use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::{Actor, Command, Reply, Submission};
use serde_json::{Map, Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::AppState;

async fn post_import(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let body = body
        .as_object()
        .cloned()
        .ok_or_else(|| ApiError::BadRequest("An archive import is a JSON object".into()))?;
    let reply = state
        .controller
        .submit(Submission::new(
            Command::System(SystemCmd::QueueArchive { body }),
            Actor::new("owner"),
        ))
        .await
        .map_err(ApiError::from)?;
    match reply {
        Reply::V1(answer) => Ok(json_reply(StatusCode::OK, &answer)),
        _ => Err(ApiError::Internal.into()),
    }
}

/// `POST /api/v1/workers/<id>/archive`: stores the frames of the archive step `worker` holds. The lease is checked
/// first (a caller without one stores nothing), then the step must be an `archive` step; frames for another project
/// than the step's are refused.
pub async fn receive(state: &AppState, worker: &str, request: Map<String, Value>) -> Result<Response, ApiError> {
    let now = state.controller.journal().clock().now();
    let step = {
        let live = state.controller.live();
        kordlet_domain::lease::check_body(&*live, worker, &request, now, false).map_err(ApiError::from)?
    };
    let step = kordlet_domain::entities::run::V1Entity::to_v1(&step);
    if step.get("stage").and_then(Value::as_str) != Some("archive") {
        return Err(ApiError::Forbidden("Archive frames belong to an archive step".into()));
    }
    let project = step
        .get("project")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let frames = request
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| ApiError::BadRequest("An archive request carries frames".into()))?;
    if frames.len() > kordlet_memory::import::archive::MAX_FRAMES {
        return Err(ApiError::BadRequest("Too many archive frames in one request".into()));
    }
    let store = state
        .services
        .memory
        .clone()
        .ok_or_else(|| ApiError::Conflict("Memory is not available on this controller".into()))?;
    let received = store
        .with(move |m| kordlet_memory::import::archive::receive(m.conn(), &project, &frames, now.0))
        .await?
        .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(
        StatusCode::OK,
        &json!({"ok": true, "stored": received.stored, "unchanged": received.unchanged,
            "refused": received.refused}),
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
    Router::new().route("/api/v2/archive/import", post(post_import))
}
