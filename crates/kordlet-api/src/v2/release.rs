//! `GET /api/v2/release/manifest`, `/api/v2/release/artifact/<triple>` and `/api/v2/release/rollbacks`: what a
//! worker's updater downloads (`ARCHITECTURE.md` 10.3). `GET /api/v2/release/key` answers the fleet key's public half
//! and fingerprint (`{public_key, fingerprint}`, 404 before the owner made the key in the custody process), which the
//! owner pins on each worker as `[release] public_key` and compares by fingerprint.
//!
//! `?channel=staging|fleet` picks the channel (`fleet` by default). Workers and the owner may read. The manifest is
//! answered as it was signed; the binary as `application/octet-stream`. Nothing here verifies a signature: the
//! updater does, against the key it pinned at enrollment.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use http::{HeaderValue, StatusCode};
use kordlet_controller::release;
use serde::Deserialize;

use crate::auth::identity::{Identity, Role};
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct ChannelQuery {
    pub channel: Option<String>,
}

fn require_reader(caller: &Identity) -> Result<(), ApiError> {
    match caller.role {
        Role::Admin | Role::Worker => Ok(()),
        Role::Brain => Err(ApiError::Forbidden("Workers and the owner only".to_string())),
    }
}

fn channel(query: &ChannelQuery) -> Result<String, ApiError> {
    let channel = query.channel.clone().unwrap_or_else(|| "fleet".to_string());
    if release::CHANNELS.contains(&channel.as_str()) {
        Ok(channel)
    } else {
        Err(ApiError::BadRequest("channel must be staging or fleet".to_string()))
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, release::ReleaseError> + Send + 'static,
) -> Result<T, ApiError> {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(release::ReleaseError::Channel(_))) => Err(ApiError::NotFound),
        _ => Err(ApiError::Internal),
    }
}

async fn get_manifest(
    State(state): State<AppState>,
    caller: Identity,
    Query(query): Query<ChannelQuery>,
) -> Result<Response, ApiError> {
    require_reader(&caller)?;
    let channel = channel(&query)?;
    let journal = state.journal.clone();
    let signed = blocking(move || release::manifest(&journal, &channel)).await?;
    let signed = signed.ok_or(ApiError::NotFound)?;
    let value = serde_json::to_value(signed).map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &value))
}

async fn get_artifact(
    State(state): State<AppState>,
    caller: Identity,
    Path(triple): Path<String>,
    Query(query): Query<ChannelQuery>,
) -> Result<Response, ApiError> {
    require_reader(&caller)?;
    let channel = channel(&query)?;
    let journal = state.journal.clone();
    let bytes = blocking(move || release::artifact(&journal, &channel, &triple)).await?;
    let bytes = bytes.ok_or(ApiError::NotFound)?;
    let mut response = (StatusCode::OK, bytes).into_response();
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    Ok(response)
}

async fn get_rollbacks(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_reader(&caller)?;
    let journal = state.journal.clone();
    let rollbacks = blocking(move || release::rollbacks(&journal)).await?;
    let value = serde_json::to_value(rollbacks).map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &value))
}

async fn get_key(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_reader(&caller)?;
    let journal = state.journal.clone();
    let key = blocking(move || release::fleet_key(&journal)).await?;
    let key = key.ok_or(ApiError::NotFound)?;
    Ok(json_reply(StatusCode::OK, &key))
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
        .route("/api/v2/release/manifest", get(get_manifest))
        .route("/api/v2/release/artifact/{triple}", get(get_artifact))
        .route("/api/v2/release/rollbacks", get(get_rollbacks))
        .route("/api/v2/release/key", get(get_key))
}
