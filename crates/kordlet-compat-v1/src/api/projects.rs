//! Projects over the v1 API: the list, setup, preview, import, archive and restore, history directories and the
//! branch list (`swarmhub/server.py:352-366, 487-517, 520-531`).
//!
//! Setup is the owner's. A brain may read the list (of its own projects) and nothing else. A project preview or a
//! connection needs what the forge says about the repository: it comes from the registered reader
//! ([`crate::dto::board::RepositoryPreview`]) and goes to the decision in its own trusted slot, replacing anything
//! a client put there; with no reader the decision answers v1's "no GitHub command" preview.

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_domain::Command;
use kordlet_domain::command::project::Cmd;
use kordlet_domain::projects::{GITHUB_PREVIEW_KEY, normalize_repo, with_github_preview};
use serde_json::{Map, Value, json};

use crate::dto::board::{blocking, preview_reader};
use crate::dto::owner::Caller;
use crate::dto::worker::{domain_config, json_body, now, ok, parse_qs, reply_response, submit};

const SETUP_REFUSAL: &str = "Project setup requires owner access";

/// The body with the forge's read of its repository in the reserved slot, if there is a reader and the repository
/// name is valid. A value a client put in the slot is never passed on.
async fn with_preview(state: &AppState, mut body: Map<String, Value>) -> Map<String, Value> {
    body.remove(GITHUB_PREVIEW_KEY);
    let repo = body.get("github_repo").and_then(|v| normalize_repo(v).ok());
    match (preview_reader(state), repo) {
        (Some(reader), Some(repo)) => {
            let preview = reader.preview(repo).await;
            with_github_preview(body, preview)
        }
        _ => body,
    }
}

fn listing(state: &AppState, archived: bool) -> Value {
    let live = state.controller.live();
    kordlet_domain::projects::list(&*live, &domain_config(state).domain, now(state), archived)
}

/// What a brain may read of the list: its own projects.
fn scoped_listing(state: &AppState, caller: &Caller) -> Result<Response, ApiError> {
    caller.scope(state, "runs:read", None)?;
    let allowed = caller.projects(state);
    let mut value = listing(state, false);
    if let Some(Value::Array(projects)) = value.get_mut("projects") {
        projects.retain(|p| {
            p.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| allowed.iter().any(|a| a == id))
        });
    }
    Ok(ok(&value))
}

/// `GET /api/v1/projects`.
async fn list(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    if !caller.is_admin() {
        return scoped_listing(&state, &caller);
    }
    let query = parse_qs(request.uri().query());
    let archived = query.get("archived").and_then(|v| v.first()).is_some_and(|v| v == "1");
    Ok(ok(&listing(&state, archived)))
}

/// `GET /api/v1/projects/<id>`: v1 has no such route for the owner, and shows a brain the list.
async fn show(State(state): State<AppState>, identity: Identity) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    if caller.is_admin() {
        return Err(ApiError::UnknownRoute);
    }
    scoped_listing(&state, &caller)
}

/// An owner-only write: the role is checked before the body is read.
async fn setup(
    state: AppState,
    identity: Identity,
    request: Request,
    make: impl FnOnce(Map<String, Value>) -> Cmd,
    preview: bool,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin(SETUP_REFUSAL)?;
    let (parts, body) = request.into_parts();
    let mut body = json_body(&state, &parts.headers, body).await?;
    if preview {
        body = with_preview(&state, body).await;
    }
    reply_response(submit(&state, Command::Project(make(body)), "operator").await?)
}

async fn create(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    setup(state, identity, request, |body| Cmd::Create { body }, true).await
}

async fn preview(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    setup(state, identity, request, |body| Cmd::Preview { body }, true).await
}

async fn import(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let woken = state.clone();
    let answered = setup(state, identity, request, |body| Cmd::Import { body }, false).await?;
    wake_history(&woken);
    Ok(answered)
}

/// v1 lets the history poller run at once after a catalog import or a directory mapping
/// (`swarmhub/server.py:362-366, 510-513`), instead of waiting for its next turn.
fn wake_history(state: &AppState) {
    if let Some(any) = state
        .controller
        .service_state(kordlet_controller::session_history::SERVICE)
        && let Ok(poller) = any.downcast::<kordlet_controller::session_history::HistoryPoller>()
    {
        poller.wake();
    }
}

async fn update(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    setup(
        state,
        identity,
        request,
        |body| Cmd::Update { project_id: id, body },
        false,
    )
    .await
}

/// `POST /api/v1/projects/<id>/delete` and `/restore`: the body is read after the owner check and then ignored.
async fn archive(
    state: AppState,
    identity: Identity,
    request: Request,
    make: impl FnOnce() -> Cmd,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin("Only the owner may delete or restore a project")?;
    let (parts, body) = request.into_parts();
    json_body(&state, &parts.headers, body).await?;
    reply_response(submit(&state, Command::Project(make()), "operator").await?)
}

async fn delete(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    archive(state, identity, request, || Cmd::Archive { project_id: id }).await
}

async fn restore(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    archive(state, identity, request, || Cmd::Restore { project_id: id }).await
}

/// `GET|POST /api/v1/projects/<id>/directories`: the owner's own refusal comes before the controller gate.
async fn directories(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    Caller::of(&identity).require_admin("Directory mappings require owner access")?;
    let policy = crate::dto::owner::project_policy(&state, &Value::String(id.clone()))?;
    if request.method() == axum::http::Method::POST {
        let (parts, body) = request.into_parts();
        let body = json_body(&state, &parts.headers, body).await?;
        let command = Command::Project(Cmd::AddHistoryBinding { project_id: id, body });
        let answered = reply_response(submit(&state, command, "operator").await?)?;
        wake_history(&state);
        return Ok(answered);
    }
    Ok(ok(
        &json!({"bindings": policy.get("history_directories").cloned().unwrap_or_else(|| json!([]))}),
    ))
}

/// `GET /api/v1/projects/<id>/branches`.
async fn branches(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.scope(&state, "runs:read", Some(&id))?;
    let (live, config, at) = (state.controller.live(), state.controller.config(), now(&state));
    let value = blocking(move || kordlet_domain::board::card::branches(&*live, &config.domain, &id, at)).await?;
    Ok(ok(&value))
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
        .route("/api/v1/projects", get(list).post(create))
        .route("/api/v1/projects/preview", post(preview))
        .route("/api/v1/projects/import", post(import))
        .route("/api/v1/projects/{id}", get(show).post(update))
        .route("/api/v1/projects/{id}/delete", post(delete))
        .route("/api/v1/projects/{id}/restore", post(restore))
        .route("/api/v1/projects/{id}/directories", get(directories).post(directories))
        .route("/api/v1/projects/{id}/branches", get(branches))
}
