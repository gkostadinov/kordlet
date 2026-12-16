//! The v1 worker protocol (`swarmhub/server.py:314-319, 378-422`): register, heartbeat, claim, complete, events,
//! artifacts and transcript batches, the worker's project and history reads, the release routes, artifact
//! downloads and `/health`. Unchanged Python workers talk to this.
//!
//! The order of v1's checks is kept: `/health` needs no identity; every other route resolves the caller first; a
//! `POST` under `workers/` reads its body (under the artifact limit for `artifacts`) before it checks that the
//! caller is a worker, and a path id that is not the caller's own is a 403, also for an unknown action.
//!
//! Three things go beyond relaying a command:
//!
//! * **Lease tokens.** The journal holds only a token's hash. At each grant the plaintext goes to the
//!   [`TokenVault`] before the worker is answered; if that write fails the claim answers 500 and the lease simply
//!   expires. Once the owner closed the compat window no plaintext is kept at all.
//! * **Pending claims.** When the decision asks the external router (`Reply::ClaimPending`), the request stays
//!   open until the answer commits, at most the router's timeout (v1's 15 s ceiling), and the claim is submitted
//!   again with the ticket. No answer in time is `{"job": null}`, as in v1.
//! * **Artifact bytes.** The facade checks the lease, decodes the upload, puts the bytes in the content store and
//!   only then submits the metadata command with facts it computed from the bytes; a download re-verifies the
//!   stored bytes against the recorded hash.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{any, get};
use kordlet_api::auth::identity::{Identity, Role};
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_controller::bus::StreamItem;
use kordlet_domain::command::worker::Cmd;
use kordlet_domain::complete::{ARTIFACT_KIND, MAX_ARTIFACT, artifact_body};
use kordlet_domain::{Command, Reply, View};
use kordlet_journal::cas::Sha256;
use serde_json::{Map, Value, json};

use crate::dto::worker::{
    WorkerRoute, brain_scope, decode_artifact, domain_config, forbidden, now, ok, reply_response, submit,
};
use crate::render::job::{artifact_file, artifact_json, grant_of, health, release_info};
use crate::tokens::TokenVault;

/// The longest a claim waits for the external router's answer (`ARCHITECTURE.md` D57).
pub const ROUTE_WAIT_CEILING: Duration = Duration::from_secs(15);

fn route_of(path: &str) -> Vec<&str> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    parts.get(2..).map(<[&str]>::to_vec).unwrap_or_default()
}

/// How much longer a claim waits than the router is allowed to take, so that the answer the router service commits when
/// its call runs out (the deterministic fallback) arrives before the claim gives up.
const ROUTE_WAIT_MARGIN: Duration = Duration::from_secs(2);

/// How long a claim waits for the router: what a choice may take (two calls of the configured `router.timeout_s`, from
/// 1 s, and the wait between them, up to the ceiling) and the margin.
fn route_wait(state: &AppState) -> Duration {
    let config = domain_config(state);
    let configured = config
        .domain
        .get("router")
        .or_else(|| config.domain.get("jev"))
        .and_then(|section| section.get("timeout_s"))
        .and_then(Value::as_f64)
        .unwrap_or(ROUTE_WAIT_CEILING.as_secs_f64());
    // Two calls of the configured length and the longest wait between them, as the router service budgets a choice.
    let per_call = configured.clamp(1.0, ROUTE_WAIT_CEILING.as_secs_f64());
    Duration::from_secs_f64((per_call * 2.0 + 5.0).min(ROUTE_WAIT_CEILING.as_secs_f64())) + ROUTE_WAIT_MARGIN
}

type Vaults = Mutex<HashMap<PathBuf, Arc<TokenVault>>>;

/// The vault of this controller's data directory, opened once.
fn vault(state: &AppState) -> Result<Arc<TokenVault>, ApiError> {
    static VAULTS: OnceLock<Vaults> = OnceLock::new();
    let path = TokenVault::default_path(state.controller.journal().dir());
    let mut open = VAULTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(found) = open.get(&path) {
        return Ok(found.clone());
    }
    let opened = TokenVault::open(&path, kordlet_journal::db::Pragmas::default()).map_err(|_| ApiError::Internal)?;
    let opened = Arc::new(opened);
    open.insert(path, opened.clone());
    Ok(opened)
}

/// Stores the plaintext token of a grant, durably, off the async threads. Once the owner closed the compat window
/// nothing is stored: no handback will need it, the journal's hash is the only copy, and the vault is wiped
/// (`crate::tokens::wipe_if_closed`).
async fn keep_token(state: &AppState, job: String, attempt: i64, token: String) -> Result<(), ApiError> {
    if kordlet_journal::settings::window_closed(&state.controller.journal().readers())
        .map_err(|_| ApiError::Internal)?
    {
        return Ok(());
    }
    let vault = vault(state)?;
    tokio::task::spawn_blocking(move || vault.put(&job, attempt, &token))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|_| ApiError::Internal)
}

/// `POST workers/<id>/claim`.
async fn claim(state: &AppState, worker: &str, interactive: bool) -> Result<Response, ApiError> {
    let actor = format!("node:{worker}");
    let deadline = Instant::now() + route_wait(state);
    // Listen before the first claim, so the answer's commit cannot slip between the claim and the wait.
    let mut stream = state.controller.subscribe(state.controller.live().last_seq());
    let mut ticket: Option<String> = None;
    let mut reply = loop {
        let command = Command::Worker(Cmd::Claim {
            worker_id: worker.to_string(),
            interactive,
            ticket: ticket.clone(),
        });
        let reply = submit(state, command, &actor).await?;
        let Reply::ClaimPending { ticket: pending } = &reply else {
            break reply;
        };
        ticket = Some(pending.clone());
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Reply::Claim { job: None };
        }
        let step = left.min(Duration::from_millis(250));
        match tokio::time::timeout(step, stream.next()).await {
            Ok(Some(StreamItem::Event(_))) | Err(_) => {}
            Ok(_) => tokio::time::sleep(step).await,
        }
    };
    if let Reply::Claim { job: Some(job) } = &reply
        && let Some((id, attempt, token)) = grant_of(Some(job))
    {
        keep_token(state, id, attempt, token).await?;
    }
    // With `MemoryBriefs` on, the job carries its scope-checked memory brief (P6-02); otherwise it is unchanged.
    if let Reply::Claim { job: Some(job) } = &mut reply {
        kordlet_controller::memory_svc::attach_brief(&state.controller, job).await;
        // A model call gets its payload from the content store, in this reply to the new lease holder only.
        kordlet_controller::model_calls::attach_payload(&state.controller, job).await;
    }
    reply_response(reply)
}

/// `POST workers/<id>/artifacts`.
async fn upload_artifact(state: &AppState, worker: &str, request: Map<String, Value>) -> Result<Response, ApiError> {
    // v1 checks the lease before it looks at the bytes, so a caller without one stores nothing.
    let live = state.controller.live();
    kordlet_domain::complete::check_artifact_lease(&*live, worker, &request, now(state)).map_err(ApiError::from)?;
    let raw = decode_artifact(&request);
    let body = artifact_body(&request, raw.as_deref());
    // The decoded size (including base64 padding edge cases) is checked before any cancelled upload reaches CAS.
    kordlet_domain::complete::check_artifact_lease(&*live, worker, &body, now(state)).map_err(ApiError::from)?;
    if let Some(raw) = &raw
        && (1..=MAX_ARTIFACT).contains(&(raw.len() as u64))
    {
        let cas = state.controller.journal().cas();
        let bytes = raw.clone();
        tokio::task::spawn_blocking(move || cas.put(&bytes))
            .await
            .map_err(|_| ApiError::Internal)?
            .map_err(|_| ApiError::Internal)?;
    }
    let command = Command::Worker(Cmd::UploadArtifactMeta {
        worker_id: worker.to_string(),
        body,
    });
    reply_response(submit(state, command, &format!("node:{worker}")).await?)
}

/// `/api/v1/workers/...`, every method.
async fn workers(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let route = route_of(parts.uri.path());
    let worker_name = identity.name.clone().unwrap_or_default();
    let is_worker = identity.role == Role::Worker;
    let parsed = WorkerRoute::parse(&route);
    if parts.method == axum::http::Method::GET
        && let WorkerRoute::Action { id, action } = &parsed
    {
        let live = state.controller.live();
        let config = domain_config(&state);
        match action.as_str() {
            "history-grants" => {
                if !is_worker || *id != worker_name {
                    return forbidden("Worker credential does not match history enrollment");
                }
                return Ok(ok(&kordlet_domain::session_history::grants(&*live, &config.domain, id)));
            }
            "projects" => {
                if !is_worker || *id != worker_name {
                    return forbidden("Worker credential does not match project enrollment");
                }
                let manifests = kordlet_domain::projects::manifests(&*live, &config.domain, id)?;
                return Ok(ok(&manifests));
            }
            _ => {}
        }
    }
    if parts.method != axum::http::Method::POST || route.first() != Some(&"workers") {
        return other(&identity);
    }
    let limit = if route.last() == Some(&"artifacts") {
        state.cfg.max_artifact_json
    } else {
        state.cfg.max_json
    };
    let request = kordlet_api::server::read_v1_json(&parts.headers, body, limit).await?;
    if !is_worker {
        return forbidden("Worker-scoped credential required");
    }
    let actor = format!("node:{worker_name}");
    let (id, action) = match parsed {
        WorkerRoute::Register => {
            let cmd = Cmd::Register {
                worker_id: worker_name,
                body: request,
            };
            return reply_response(submit(&state, Command::Worker(cmd), &actor).await?);
        }
        WorkerRoute::Action { id, action } if id == worker_name => (id, action),
        _ => return forbidden("Worker credential does not match path"),
    };
    let cmd = match action.as_str() {
        "claim" => {
            let interactive = request.get("lane") == Some(&Value::String("interactive".into()));
            return claim(&state, &id, interactive).await;
        }
        "artifacts" => return upload_artifact(&state, &id, request).await,
        "archive" => return kordlet_api::v2::archive::receive(&state, &id, request).await,
        "heartbeat" => {
            let worker = id.clone();
            let reply = submit(
                &state,
                Command::Worker(Cmd::Heartbeat {
                    worker_id: id,
                    body: request,
                }),
                &actor,
            )
            .await?;
            return reply_response(with_bridge(&state, &worker, reply));
        }
        "complete" => Cmd::Complete {
            worker_id: id,
            body: request,
        },
        "events" => Cmd::Event {
            worker_id: id,
            body: request,
        },
        "transcript" => Cmd::Transcript {
            worker_id: id,
            body: request,
        },
        _ => return Err(ApiError::NotFoundText("Unknown worker route".into())),
    };
    reply_response(submit(&state, Command::Worker(cmd), &actor).await?)
}

/// What v1 answers when a request under `workers/` matches none of the worker routes: it falls through to the
/// controller routes, which refuse a worker credential and otherwise know no such route.
fn other(identity: &Identity) -> Result<Response, ApiError> {
    if matches!(identity.role, Role::Admin | Role::Brain) {
        Err(ApiError::UnknownRoute)
    } else {
        forbidden("Controller credential required")
    }
}

/// `GET /api/v1/artifacts/<id>` and `/<id>/file`.
async fn artifacts(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let path = request.uri().path().to_string();
    let route = route_of(&path);
    let (id, file) = match route.as_slice() {
        ["artifacts", id] => (*id, false),
        ["artifacts", id, "file"] => (*id, true),
        _ => return Err(ApiError::UnknownRoute),
    };
    let live = state.controller.live();
    kordlet_domain::lease::identifier(Some(&json!(id)), "artifact id").map_err(ApiError::from)?;
    // An owner's attachment to a brainstorm (never the owner's `/file` here): only the worker whose running
    // brainstorm job names it.
    if !file && let Some(answer) = crate::api::brainstorms::attachment_for_worker(&state, &identity, id).await? {
        return Ok(ok(&answer));
    }
    let metadata = match live.entity(ARTIFACT_KIND, id) {
        Some(Value::Object(map)) => map,
        _ => return Err(ApiError::NotFound),
    };
    let project = metadata.get("project").and_then(Value::as_str).unwrap_or_default();
    match identity.role {
        Role::Brain => brain_scope(
            &state,
            identity.name.as_deref().unwrap_or_default(),
            "runs:read",
            Some(project),
        )?,
        Role::Worker => {
            let name = identity.name.as_deref().unwrap_or_default();
            let enrolled = live.worker(name).is_some_and(|w| {
                w.to_v1()
                    .get("projects")
                    .and_then(Value::as_array)
                    .is_some_and(|list| list.iter().any(|p| p.as_str() == Some(project)))
            });
            if !enrolled {
                return forbidden("Artifact is outside worker projects");
            }
        }
        Role::Admin => {}
    }
    let digest = metadata
        .get("sha256")
        .and_then(Value::as_str)
        .and_then(Sha256::from_hex)
        .ok_or(ApiError::Internal)?;
    let cas = state.controller.journal().cas();
    let raw = tokio::task::spawn_blocking(move || cas.get(&digest))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|e| match e {
            // The store verifies a blob against its name, so a changed byte is v1's checksum mismatch.
            kordlet_journal::JournalError::Corrupt(_) => ApiError::Conflict("Stored artifact checksum mismatch".into()),
            _ => ApiError::Internal,
        })?
        .ok_or(ApiError::Internal)?;
    if file {
        Ok(artifact_file(&metadata, raw))
    } else {
        Ok(ok(&artifact_json(&metadata, &raw)))
    }
}

/// The release version this caller is told: its own, because no release is published yet.
fn own_version(state: &AppState, identity: &Identity) -> String {
    match (identity.role, identity.name.as_deref()) {
        (Role::Worker, Some(name)) => state
            .controller
            .live()
            .worker(name)
            .and_then(|w| w.to_v1().get("version").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn release_caller(identity: &Identity) -> Result<(), ApiError> {
    match identity.role {
        Role::Admin | Role::Worker => Ok(()),
        Role::Brain => forbidden("Release downloads require a worker or owner credential"),
    }
}

/// A selected worker's heartbeat carries the bridge digest, so its v1 self-update installs the bridge
/// (`crate::bridge`); every other heartbeat is unchanged.
fn with_bridge(state: &AppState, worker: &str, reply: Reply) -> Reply {
    match (reply, crate::bridge::offer(&state.journal, worker)) {
        (Reply::V1(Value::Object(mut body)), Some(bridge)) => {
            body.insert("release".into(), Value::String(bridge.version));
            Reply::V1(Value::Object(body))
        }
        (reply, _) => reply,
    }
}

fn offered(state: &AppState, identity: &Identity) -> Option<crate::bridge::BridgeInfo> {
    match (identity.role, identity.name.as_deref()) {
        (Role::Worker, Some(name)) => crate::bridge::offer(&state.journal, name),
        _ => None,
    }
}

/// `GET /api/v1/release`: the bridge for a selected worker, otherwise the caller's own version.
async fn release(State(state): State<AppState>, identity: Identity) -> Result<Response, ApiError> {
    release_caller(&identity)?;
    if let Some(bridge) = offered(&state, &identity) {
        return Ok(ok(
            &json!({"version": bridge.version, "bundle_sha256": bridge.bundle_sha256, "size": bridge.size}),
        ));
    }
    Ok(ok(&release_info(&own_version(&state, &identity))))
}

/// `GET /api/v1/release/bundle`: the bridge bundle for a selected worker; nothing for anyone else.
async fn release_bundle(State(state): State<AppState>, identity: Identity) -> Result<Response, ApiError> {
    release_caller(&identity)?;
    let Some(bridge) = offered(&state, &identity) else {
        return Err(ApiError::Conflict("This controller publishes no release bundle".into()));
    };
    let journal = state.journal.clone();
    let bytes = tokio::task::spawn_blocking(move || crate::bridge::bundle_bytes(&journal, &bridge))
        .await
        .map_err(|_| ApiError::Internal)?
        .ok_or(ApiError::Internal)?;
    let mut response = (axum::http::StatusCode::OK, bytes).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/gzip"),
    );
    Ok(response)
}

/// `GET /health`: no authentication, as in v1.
async fn health_route(State(state): State<AppState>) -> Response {
    let config = domain_config(&state);
    let release = config.domain.get("release").and_then(Value::as_str).unwrap_or_default();
    ok(&health(release))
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
        .route("/health", get(health_route))
        .route("/api/v1/workers/{*rest}", any(workers))
        .route("/api/v1/artifacts/{*rest}", get(artifacts))
        .route("/api/v1/release", get(release))
        .route("/api/v1/release/bundle", get(release_bundle))
}
