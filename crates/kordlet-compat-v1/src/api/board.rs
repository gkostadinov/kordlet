//! The board over the v1 API: the board, cards, their lane moves and Trash (`swarmhub/server.py:503-598`).
//!
//! Every route sits behind v1's controller gate. A brain reads inside its projects and, to write, needs
//! `runs:create` for the card's project, plus the merge and deploy scopes for whatever the card would finish
//! with on its own (`Caller::brain_card_check`). The trusted actor and terminal permissions of a new card come
//! from the credential.

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_domain::Command;
use kordlet_domain::board::card::{BoardQuery, Doc};
use kordlet_domain::command::card::Cmd;
use kordlet_domain::command::system::Cmd as SystemCmd;
use serde_json::{Map, Value, json};

use crate::dto::board::{Frame, blocking, strict_query};
use crate::dto::owner::{Caller, action_view, brain_auto, forge_reader, project_policy, truthy};
use crate::dto::worker::{forbidden, json_body, ok, reply_response, submit};
use crate::render::card::{board_view, card_view, drafts_view, trash_view};

fn text(doc: &Doc, key: &str) -> String {
    doc.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// The checks v1 makes before a brain writes a card (`server.py:536-558`). `card` is the stored public card for an
/// existing one.
async fn brain_card_check(
    state: &AppState,
    caller: &Caller,
    body: &Map<String, Value>,
    card: Option<&Doc>,
) -> Result<(), ApiError> {
    if !caller.is_brain() {
        return Ok(());
    }
    let project = match card {
        None => body.get("project").cloned().unwrap_or(Value::Null),
        Some(card) => card.get("project").cloned().unwrap_or(Value::Null),
    };
    match &project {
        Value::String(text) if !text.is_empty() => {}
        _ => return forbidden("Brain requests require an explicit project"),
    }
    caller.scope_of(state, "runs:create", &project)?;
    let autopilot = match (body.get("autopilot"), card) {
        (Some(value), _) => truthy(value),
        (None, None) => true,
        (None, Some(card)) => card.get("autopilot").is_some_and(truthy),
    };
    let action = card.map(|c| {
        c.get("completion_action")
            .and_then(Value::as_str)
            .unwrap_or("merge")
            .to_string()
    });
    brain_auto(state, caller, &project, autopilot, action.as_deref())?;
    if body.get("ci_autofix") == Some(&Value::Bool(true)) {
        let policy = project_policy(state, &project)?;
        let ci_action = action.clone().unwrap_or_else(|| {
            policy
                .get("completion_action")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if policy.get("auto_deploy").is_some_and(truthy) {
                        "deploy"
                    } else {
                        "merge"
                    }
                    .into()
                })
        });
        if matches!(ci_action.as_str(), "merge" | "deploy") {
            caller.scope_of(state, "cards:merge", &project)?;
        }
        if ci_action == "deploy" {
            caller.scope_of(state, "runs:deploy", &project)?;
        }
    }
    if body.get("lane") == Some(&Value::String("done".into())) {
        if matches!(action.as_deref(), Some("merge" | "deploy")) {
            caller.scope_of(state, "cards:merge", &project)?;
        }
        if action.as_deref() == Some("deploy") {
            caller.scope_of(state, "runs:deploy", &project)?;
        }
    }
    Ok(())
}

/// The public card, for the brain checks and the read route.
async fn stored_card(state: &AppState, id: &str) -> Result<Doc, ApiError> {
    let (frame, id) = (Frame::of(state), id.to_string());
    blocking(move || card_view(&frame.reads(), &id)).await
}

/// `GET /api/v1/board`.
async fn board(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let query = strict_query(
        request.uri().query(),
        &["project", "cursor", "limit", "history", "q"],
        "Invalid board query",
    )?;
    let searching = query.get("q").is_some_and(|q| !q.trim().is_empty());
    let history = query
        .get("history")
        .map_or(if searching { "1" } else { "0" }, String::as_str);
    if !matches!(history, "0" | "1") {
        return Err(ApiError::BadRequest("History visibility must be 0 or 1".into()));
    }
    let project = query.get("project").cloned();
    caller.scope(&state, "runs:read", project.as_deref())?;
    let allowed = caller.is_brain().then(|| caller.projects(&state));
    let spec = BoardQuery {
        project: project.clone(),
        cursor: query.get("cursor").map(|c| Value::String(c.clone())),
        limit: query.get("limit").map_or(json!(100), |l| Value::String(l.clone())),
        allowed_projects: allowed.clone(),
        include_history: Value::Bool(history == "1"),
        search: query.get("q").map(|q| Value::String(q.clone())),
    };
    let frame = Frame::of(&state);
    let mut value = blocking(move || {
        let r = frame.reads();
        let drafts = drafts_view(&r, &frame.drafts(), project.as_deref(), allowed.as_deref(), false)?;
        board_view(&r, &spec, &drafts)
    })
    .await?;
    if caller.is_brain() {
        let allowed = caller.projects(&state);
        let inside = |v: &Value| {
            v.get("project")
                .and_then(Value::as_str)
                .is_some_and(|p| allowed.iter().any(|a| a == p))
        };
        if let Some(Value::Array(cards)) = value.get_mut("cards") {
            cards.retain(&inside);
            for card in cards.iter_mut() {
                action_view(&state, &caller, card);
            }
        }
        if let Some(Value::Array(drafts)) = value.get_mut("brainstorms") {
            drafts.retain(&inside);
            for draft in drafts.iter_mut() {
                *draft = crate::dto::board::brain_draft(draft);
            }
        }
    }
    Ok(ok(&value))
}

/// `GET /api/v1/trash`.
async fn trash(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let query = strict_query(request.uri().query(), &["project"], "Invalid Trash query")?;
    let project = query.get("project").cloned();
    caller.scope(&state, "runs:read", project.as_deref())?;
    let allowed = caller.is_brain().then(|| caller.projects(&state));
    let frame = Frame::of(&state);
    let mut value = blocking(move || trash_view(&frame.reads(), project.as_deref(), allowed.as_deref())).await?;
    if let Some(Value::Array(cards)) = value.get_mut("cards") {
        for card in cards {
            action_view(&state, &caller, card);
        }
    }
    Ok(ok(&value))
}

/// `GET /api/v1/cards/<id>`.
async fn card_get(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let card = stored_card(&state, &id).await?;
    caller.scope(&state, "runs:read", Some(&text(&card, "project")))?;
    let mut value = Value::Object(card);
    action_view(&state, &caller, &mut value);
    Ok(ok(&value))
}

/// `POST /api/v1/cards`.
async fn card_create(
    State(state): State<AppState>,
    identity: Identity,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    brain_card_check(&state, &caller, &body, None).await?;
    let command = Command::Card(Cmd::Create {
        body,
        actor: caller.actor(),
        terminal_permissions: caller.terminal_permissions(&state),
    });
    reply_response(submit(&state, command, &caller.actor()).await?)
}

/// `POST /api/v1/cards/<id>` and `/move`: the body, then (for a brain) the checks on the stored card.
async fn card_write(
    state: AppState,
    identity: Identity,
    id: String,
    request: Request,
    refresh_branches: bool,
    make: impl FnOnce(String, Map<String, Value>) -> Cmd,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() {
        let card = stored_card(&state, &id).await?;
        brain_card_check(&state, &caller, &body, Some(&card)).await?;
    }
    if refresh_branches && body.get("lane").and_then(Value::as_str) == Some("done") {
        store_branches(&state, &id).await;
    }
    let command = Command::Card(make(id, body));
    reply_response(submit(&state, command, &caller.actor()).await?)
}

/// A move to Done verifies the destination through GitHub (`BoardManager.branches`). v1 reads the branch list on the
/// spot; the decider reads what is stored, so the controller's own read is stored first, as a worker's observation is.
async fn store_branches(state: &AppState, card_id: &str) {
    let Ok(card) = stored_card(state, card_id).await else {
        return;
    };
    let Some(project) = card.get("project").and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    let Some(reader) = forge_reader(state) else {
        return;
    };
    if let Some(record) = reader.branches(project.clone()).await {
        let command = Command::System(SystemCmd::PollerSetting {
            key: format!("github:{project}"),
            data: record,
        });
        let _ = submit(state, command, "system").await;
    }
}

async fn card_update(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    card_write(state, identity, id, request, false, |card_id, body| Cmd::Update {
        card_id,
        body,
    })
    .await
}

async fn card_move(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    card_write(state, identity, id, request, true, |card_id, body| Cmd::Move {
        card_id,
        body,
    })
    .await
}

/// `POST /api/v1/cards/<id>/delete` and `/restore`: the owner's explicit action; the role is checked first.
async fn card_trash(
    state: AppState,
    identity: Identity,
    id: String,
    request: Request,
    make: impl FnOnce(String, Map<String, Value>) -> Cmd,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin("Task deletion and restoration require an explicit owner action")?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    reply_response(submit(&state, Command::Card(make(id, body)), "operator").await?)
}

async fn card_delete(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    card_trash(state, identity, id, request, |card_id, body| Cmd::Delete {
        card_id,
        body,
    })
    .await
}

async fn card_restore(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    card_trash(state, identity, id, request, |card_id, body| Cmd::Restore {
        card_id,
        body,
    })
    .await
}

/// `POST /api/v1/cards/<id>/start-without-waiting` (not v1): the owner lets a card that waits on a prerequisite in
/// Trash or a cancelled one go on without it.
async fn card_start_without_waiting(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin("Starting a task without waiting for an earlier one requires an explicit owner action")?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let command = Command::Card(Cmd::StartWithoutWaiting { card_id: id, body });
    reply_response(submit(&state, command, "operator").await?)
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
        .route("/api/v1/board", get(board))
        .route("/api/v1/trash", get(trash))
        .route("/api/v1/cards", post(card_create))
        .route("/api/v1/cards/{id}", get(card_get).post(card_update))
        .route("/api/v1/cards/{id}/move", post(card_move))
        .route("/api/v1/cards/{id}/delete", post(card_delete))
        .route("/api/v1/cards/{id}/restore", post(card_restore))
        .route(
            "/api/v1/cards/{id}/start-without-waiting",
            post(card_start_without_waiting),
        )
}
