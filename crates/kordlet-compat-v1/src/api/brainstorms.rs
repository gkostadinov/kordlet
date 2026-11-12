//! Brainstorms over the v1 API: listing, starting and editing a draft, messaging the planner, and the owner's
//! commit, retry, delete and restore (`swarmhub/server.py:423-486`).
//!
//! A brain may read drafts inside its projects, start one (with no automatic task settings), edit only the plan
//! and revision of one, and message it; it sees every draft as one it cannot commit or retry. Committing,
//! retrying, deleting and restoring are the owner's, and their role check comes before the body is read.

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_domain::command::brainstorm::Cmd;
use kordlet_domain::{Command, Reply};
use serde_json::{Map, Value, json};

use crate::dto::board::{Frame, blocking, brain_draft, strict_query};
use crate::dto::owner::Caller;
use crate::dto::worker::{forbidden, json_body, ok, reply_response, submit};
use crate::render::card::drafts_view;

/// The project of a stored draft: v1's `_raw` (an invalid id is a 400, an unknown draft a 404).
fn project_of(state: &AppState, id: &str) -> Result<String, ApiError> {
    kordlet_domain::brainstorm::identifier(Some(&Value::String(id.to_string())), "brainstorm id")
        .map_err(ApiError::BadRequest)?;
    let live = state.controller.live();
    live.docs_of(&kordlet_domain::entities::brainstorm::KIND)
        .into_iter()
        .find(|d| d.id == id)
        .and_then(|d| d.doc.get("project").and_then(Value::as_str).map(str::to_string))
        .ok_or(ApiError::NotFound)
}

/// A reply that is a draft, as the caller may see it.
fn draft_reply(caller: &Caller, reply: Reply) -> Result<Response, ApiError> {
    match reply {
        Reply::V1(draft) if caller.is_brain() => Ok(ok(&brain_draft(&draft))),
        other => reply_response(other),
    }
}

/// `GET /api/v1/brainstorms?project=&deleted=`.
async fn list(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let query = strict_query(
        request.uri().query(),
        &["project", "deleted"],
        "Invalid brainstorm query",
    )?;
    let project = query.get("project").cloned();
    caller.scope(&state, "runs:read", project.as_deref())?;
    let allowed = caller.is_brain().then(|| caller.projects(&state));
    let deleted = query.get("deleted").is_some_and(|d| d == "1");
    let frame = Frame::of(&state);
    let drafts = blocking(move || {
        drafts_view(
            &frame.reads(),
            &frame.drafts(),
            project.as_deref(),
            allowed.as_deref(),
            deleted,
        )
    })
    .await?;
    let drafts: Vec<Value> = if caller.is_brain() {
        drafts.iter().map(brain_draft).collect()
    } else {
        drafts
    };
    Ok(ok(&json!({"drafts": drafts})))
}

/// `POST /api/v1/brainstorms`.
async fn create(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() {
        let project = body.get("project").cloned().unwrap_or(Value::Null);
        if !matches!(&project, Value::String(text) if !text.is_empty()) {
            return forbidden("Brain requests require an explicit project");
        }
        caller.scope_of(&state, "runs:create", &project)?;
        if body.get("autopilot").is_some_and(|a| a != &Value::Bool(false)) {
            return forbidden("Automatic task settings require owner access");
        }
    }
    let command = Command::Brainstorm(Cmd::Create {
        body,
        context: caller.brainstorm_context(),
    });
    draft_reply(&caller, submit(&state, command, &caller.actor()).await?)
}

/// `GET /api/v1/brainstorms/<id>`.
async fn show(State(state): State<AppState>, identity: Identity, Path(id): Path<String>) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let project = project_of(&state, &id)?;
    caller.scope(&state, "runs:read", Some(&project))?;
    let frame = Frame::of(&state);
    let doc = frame
        .drafts()
        .into_iter()
        .find(|d| d.get("id").and_then(Value::as_str) == Some(id.as_str()))
        .ok_or(ApiError::NotFound)?;
    let draft = blocking(move || crate::render::card::draft_view(&frame.reads(), &doc)).await?;
    Ok(ok(&if caller.is_brain() { brain_draft(&draft) } else { draft }))
}

/// `POST /api/v1/brainstorms/<id>`: a brain may change only the plan and its revision.
async fn update(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let project = project_of(&state, &id)?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() {
        caller.scope(&state, "runs:create", Some(&project))?;
        if body
            .keys()
            .any(|k| !matches!(k.as_str(), "plan" | "revision" | "idempotency_key"))
        {
            return forbidden("Brain credentials can edit draft plans; task settings require the owner");
        }
    }
    let command = Command::Brainstorm(Cmd::Update { draft_id: id, body });
    draft_reply(&caller, submit(&state, command, &caller.actor()).await?)
}

/// `POST /api/v1/brainstorms/<id>/messages`.
async fn message(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let project = project_of(&state, &id)?;
    caller.scope(&state, "runs:message", Some(&project))?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let command = Command::Brainstorm(Cmd::Message { draft_id: id, body });
    draft_reply(&caller, submit(&state, command, &caller.actor()).await?)
}

/// An owner's action on a draft: the role is checked first, with the action's own refusal.
async fn owner_action(
    state: AppState,
    identity: Identity,
    request: Request,
    refusal: &str,
    make: impl FnOnce(Map<String, Value>, crate::dto::owner::Caller) -> Cmd,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin(refusal)?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let command = Command::Brainstorm(make(body, caller));
    reply_response(submit(&state, command, "operator").await?)
}

async fn commit(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner can explicitly add a brainstorm plan to To do";
    owner_action(state, identity, request, refusal, |body, caller| Cmd::Commit {
        draft_id: id,
        body,
        context: caller.brainstorm_context(),
    })
    .await
}

async fn retry(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner may explicitly retry a failed planning round";
    owner_action(state, identity, request, refusal, |body, caller| Cmd::Retry {
        draft_id: id,
        body,
        context: caller.brainstorm_context(),
    })
    .await
}

async fn delete(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner may delete or restore a brainstorm";
    owner_action(state, identity, request, refusal, |_, caller| Cmd::Delete {
        draft_id: id,
        context: caller.brainstorm_context(),
    })
    .await
}

async fn restore(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner may delete or restore a brainstorm";
    owner_action(state, identity, request, refusal, |_, caller| Cmd::Restore {
        draft_id: id,
        context: caller.brainstorm_context(),
    })
    .await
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
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/brainstorms", get(list).post(create))
        .route("/api/v1/brainstorms/{id}", get(show).post(update))
        .route("/api/v1/brainstorms/{id}/messages", post(message))
        .route("/api/v1/brainstorms/{id}/commit", post(commit))
        .route("/api/v1/brainstorms/{id}/retry", post(retry))
        .route("/api/v1/brainstorms/{id}/delete", post(delete))
        .route("/api/v1/brainstorms/{id}/restore", post(restore))
}
