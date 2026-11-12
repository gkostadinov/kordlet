//! Nodes over the v1 API: the node list, enrolment, settings, removal and a node's execution permissions
//! (`swarmhub/server.py:342-351, 599-627`).
//!
//! A brain needs `nodes:manage` for every node route, and may only touch nodes whose projects it covers. The
//! listing adds each node's execution profiles to what the domain renders.

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_domain::command::node::Cmd as NodeCmd;
use kordlet_domain::command::operator::Cmd as Op;
use kordlet_domain::entities::node::Node;
use kordlet_domain::entities::run::V1Entity;
use kordlet_domain::{Command, exec_settings};
use serde_json::{Map, Value};

use crate::dto::owner::Caller;
use crate::dto::worker::{domain_config, json_body, now, ok, reply_response, submit};

/// The node list as the owner sees it, with each node's execution profiles.
fn listing(state: &AppState) -> Result<Value, ApiError> {
    let live = state.controller.live();
    let config = domain_config(state);
    let enrolled: Vec<Node> = live.docs_of(&Node::KIND).iter().filter_map(Node::from_doc).collect();
    let mut nodes = kordlet_domain::nodes::list(&*live, &config.domain, now(state), &enrolled)?;
    if let Some(Value::Array(items)) = nodes.get_mut("nodes") {
        for item in items {
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            let profiles = exec_settings::node_profiles(&*live, &id)?;
            if let Value::Object(map) = item {
                map.extend(profiles);
            }
        }
    }
    Ok(nodes)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// v1 `_brain_node`: the node exists and every project it serves is the brain's.
fn brain_node(state: &AppState, caller: &Caller, node_id: &str) -> Result<(), ApiError> {
    if !caller.is_brain() {
        return Ok(());
    }
    let nodes = listing(state)?;
    let node = nodes
        .get("nodes")
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .find(|n| n.get("id").and_then(Value::as_str) == Some(node_id))
        })
        .ok_or(ApiError::NotFound)?;
    let allowed = caller.projects(state);
    if strings(node.get("projects")).iter().all(|p| allowed.contains(p)) {
        Ok(())
    } else {
        Err(ApiError::Forbidden("Node is outside brain project scope".into()))
    }
}

/// The gate of every route of `/api/v1/nodes`: the controller credentials, and a brain needs `nodes:manage`.
fn gate(state: &AppState, identity: &Identity) -> Result<Caller, ApiError> {
    let caller = Caller::of(identity);
    caller.require_controller()?;
    caller.scope(state, "nodes:manage", None)?;
    Ok(caller)
}

async fn list(State(state): State<AppState>, identity: Identity) -> Result<Response, ApiError> {
    let caller = gate(&state, &identity)?;
    let mut nodes = listing(&state)?;
    if caller.is_brain() {
        let allowed = caller.projects(&state);
        if let Some(Value::Array(items)) = nodes.get_mut("nodes") {
            items.retain(|n| strings(n.get("projects")).iter().all(|p| allowed.contains(p)));
        }
    }
    Ok(ok(&nodes))
}

/// Mints a node credential: 48 random bytes as URL-safe text (v1's `secrets.token_urlsafe(48)`).
fn mint_token() -> String {
    use base64::Engine as _;
    use kordlet_types::Entropy;
    let mut bytes = [0u8; 48];
    kordlet_secrets::sign::OsEntropy.fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

type Staged = (std::path::PathBuf, std::path::PathBuf);

/// Writes the credential file `<data dir>/node-credentials/<id>.key` (mode 0600 in a 0700 directory, synced), as
/// v1 does. It is written under a temporary name unique to this request and renamed once the enrolment committed, so a refused enrolment
/// leaves nothing behind. Answers the temporary and the final path.
fn write_credential(root: &std::path::Path, id: &str, token: &str) -> std::io::Result<Staged> {
    use std::io::Write as _;
    let root = root.join("node-credentials");
    std::fs::create_dir_all(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    }
    // Each request stages under its own name, so two enrolments of one id never remove or rename each other's file:
    // the losing enrolment is refused by the decider and removes only its own staged file.
    use kordlet_types::Entropy as _;
    let mut nonce = [0u8; 8];
    kordlet_secrets::sign::OsEntropy.fill(&mut nonce);
    let staged = root.join(format!("{id}.key.{}.new", hex::encode(nonce)));
    let path = root.join(format!("{id}.key"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&staged)?;
    file.write_all(format!("{token}\n").as_bytes())?;
    file.sync_all()?;
    Ok((staged, path))
}

async fn enroll(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = gate(&state, &identity)?;
    let (parts, body) = request.into_parts();
    let body: Map<String, Value> = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() {
        for project in body.get("projects").and_then(Value::as_array).into_iter().flatten() {
            caller.scope_of(&state, "nodes:manage", project)?;
        }
    }
    // The id names a file below, so it is validated here with the decider's own rule.
    let id = kordlet_domain::lease::identifier(body.get("id"), "node id")
        .map_err(ApiError::from)?
        .to_string();
    let token = mint_token();
    let hash = hex::encode(kordlet_types::sha256(token.as_bytes()));
    let root = state.controller.journal().dir().to_path_buf();
    let (staged, path) = tokio::task::spawn_blocking(move || write_credential(&root, &id, &token))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|_| ApiError::Internal)?;
    let command = Command::Node(NodeCmd::Enroll {
        body: kordlet_domain::nodes::enroll_body(body, &hash),
        actor: caller.actor(),
    });
    let reply = match submit(&state, command, &caller.actor()).await {
        Ok(reply) => reply,
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            return Err(error);
        }
    };
    if std::fs::rename(&staged, &path).is_err() {
        let _ = std::fs::remove_file(&staged);
        return Err(ApiError::Internal);
    }
    match reply {
        kordlet_domain::Reply::V1(Value::Object(mut map)) => {
            map.insert("credential_path".into(), Value::String(path.display().to_string()));
            Ok(ok(&Value::Object(map)))
        }
        other => reply_response(other),
    }
}

async fn set(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = gate(&state, &identity)?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    brain_node(&state, &caller, &id)?;
    let command = Command::Node(NodeCmd::Set {
        node_id: id,
        body,
        actor: caller.actor(),
    });
    reply_response(submit(&state, command, &caller.actor()).await?)
}

async fn deregister(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let caller = gate(&state, &identity)?;
    brain_node(&state, &caller, &id)?;
    let command = Command::Node(NodeCmd::Deregister {
        node_id: id,
        actor: caller.actor(),
    });
    reply_response(submit(&state, command, &caller.actor()).await?)
}

/// `POST /api/v1/nodes/<id>/permissions`: owner only, with its own refusal (a worker credential gets it too).
async fn permissions(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    Caller::of(&identity).require_admin("Worker execution settings require owner access")?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let command = Command::Operator(Op::SetNodeProfile { node_id: id, body });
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
        .route("/api/v1/nodes", get(list).post(enroll))
        .route("/api/v1/nodes/{id}", post(set).delete(deregister))
        .route("/api/v1/nodes/{id}/permissions", post(permissions))
}
