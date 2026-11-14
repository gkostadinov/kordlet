//! The owner's memory API (`BUILD_PLAN` P6-05): `GET /api/v2/memory/search`, `/memory/facts/<id>`,
//! `/memory/disputes` and `/memory/notes`, over the controller's `memory.db`. Owner only; a session reads memory
//! through the MCP tools of its participant token, under its own scope (`crate::mcp::tools_v2`).
//!
//! A controller that opened no memory store answers `memory_unavailable`.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use kordlet_memory::acl::{Principal, Scope};
use kordlet_memory::asof::AsOf;
use kordlet_memory::facts::{Fact, Note};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::{AppState, MemoryStore};

/// The most hits, notes or disputes one answer holds.
pub const MAX_LIMIT: usize = 50;

/// A fact as the API shows it.
pub fn fact_json(f: &Fact) -> Value {
    json!({
        "id": f.id, "scope": f.scope.key(), "subject": f.subject, "statement": f.statement,
        "trust": f.trust.as_str(), "sensitivity": f.sensitivity,
        "believed_from_us": f.system.0, "believed_to_us": f.system.1,
        "holds_from_us": f.world.0, "holds_to_us": f.world.1,
        "supersedes": f.supersedes, "disputed_with": f.disputed_with,
    })
}

/// A note as the API shows it.
pub fn note_json(n: &Note) -> Value {
    json!({"id": n.id, "scope": n.scope.key(), "subject": n.subject, "text": n.text, "author": n.author, "at_us": n.at_us})
}

/// The memory store, or the coded refusal of a controller without one.
pub fn store(state: &AppState) -> Result<MemoryStore, V2Error> {
    state.services.memory.clone().ok_or_else(|| {
        V2Error::coded(
            ApiError::Conflict("Memory is not available on this controller".into()),
            "memory_unavailable",
        )
    })
}

/// A limit from 1 to [`MAX_LIMIT`], `default` when absent.
pub fn limit(raw: Option<usize>, default: usize) -> Result<usize, ApiError> {
    match raw {
        None => Ok(default),
        Some(n) if (1..=MAX_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err(ApiError::BadRequest(format!("limit must be 1–{MAX_LIMIT}"))),
    }
}

/// A search question: 1 to 500 characters, no control character.
pub fn question(raw: &str) -> Result<String, ApiError> {
    let q = raw.trim();
    if q.is_empty() || q.chars().count() > 500 || q.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("q must be 1–500 printable characters".into()));
    }
    Ok(q.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchQuery {
    q: String,
    limit: Option<usize>,
}

async fn get_search(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<SearchQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let (question, limit) = (question(&q.q)?, limit(q.limit, 10)?);
    let now = state.auth.now().0;
    let hits = store(&state)?
        .with(move |m| kordlet_memory::retrieve::search(m, &Principal::Owner, &question, AsOf::now(now), limit))
        .await?;
    let items: Vec<Value> = hits
        .iter()
        .map(|h| json!({"fact": fact_json(&h.fact), "rank": h.rank}))
        .collect();
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
}

async fn get_fact(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let fact = store(&state)?
        .with(move |m| m.get(&id))
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(json_reply(StatusCode::OK, &fact_json(&fact)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<usize>,
    scope: Option<String>,
}

async fn get_disputes(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<ListQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    if q.scope.is_some() {
        return Err(ApiError::BadRequest("disputes take no scope".into()).into());
    }
    let limit = limit(q.limit, MAX_LIMIT)?;
    let pairs = store(&state)?.with(move |m| m.disputes(limit)).await?;
    let items: Vec<Value> = pairs
        .iter()
        .map(|(a, b)| json!({"facts": [fact_json(a), fact_json(b)]}))
        .collect();
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
}

async fn get_notes(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<ListQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let limit = limit(q.limit, MAX_LIMIT)?;
    let scope = match q.scope.as_deref() {
        None => None,
        Some(s) => Some(Scope::parse(s).ok_or_else(|| ApiError::BadRequest("Unknown memory scope".into()))?),
    };
    let notes = store(&state)?
        .with(move |m| m.notes(&Principal::Owner, scope.as_ref(), limit))
        .await?
        .map_err(|_| ApiError::Internal)?;
    let items: Vec<Value> = notes.iter().map(note_json).collect();
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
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
        .route("/api/v2/memory/search", get(get_search))
        .route("/api/v2/memory/facts/{id}", get(get_fact))
        .route("/api/v2/memory/disputes", get(get_disputes))
        .route("/api/v2/memory/notes", get(get_notes))
}
