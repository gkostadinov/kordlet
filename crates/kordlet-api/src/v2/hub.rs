//! `GET /api/v2/hub/{agents,tasks,locks,messages,report}`: what the read-only indexer of the hub share saw
//! (`BUILD_PLAN` P9-02, stage H0).
//!
//! Served from the hub service's view (`kordlet_controller::hub_svc`); nothing here reads or writes the share. Every
//! answer carries whether the share answers and when the snapshot was taken, so a client shows the last snapshot as
//! old while the share is down. Message bodies, and a session's thread, project and account, go to the owner only;
//! other callers get the rest with those fields null or empty. `404` when this controller does not index a hub.
//!
//! `POST /api/v2/hub/verb` (stage H4, `BUILD_PLAN` P9-03): one hub-v1 call sent by `kordlet hub` in `controller`
//! mode, answered with its exit code and output. A worker machine's token or the owner's; a brain's is refused.
//! `404` unless this controller holds the hub (`authority = true` in its explicit hub configuration). The call is
//! bounded in size: at most [`MAX_ARGV`] arguments of at most [`MAX_ARG`] bytes each.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use kordlet_types::api::hub::{HubStatus, HubView};
use serde_json::{Value, json};

use crate::auth::identity::{Identity, Role};
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

fn service(state: &AppState) -> Result<Arc<kordlet_controller::hub_svc::HubService>, ApiError> {
    state
        .controller
        .service_state(kordlet_controller::hub_svc::SERVICE)
        .and_then(|s| s.downcast::<kordlet_controller::hub_svc::HubService>().ok())
        .ok_or(ApiError::NotFound)
}

pub(crate) fn view(state: &AppState) -> Result<Arc<HubView>, ApiError> {
    Ok(service(state)?.view.clone())
}

/// The most arguments one call may carry.
pub const MAX_ARGV: usize = 64;
/// The longest one argument may be.
pub const MAX_ARG: usize = 64 * 1024;

/// Who sends a verb, as recorded: the owner, or the worker machine by its token's name; a brain may not.
pub fn sender(caller: &Identity) -> Result<String, ApiError> {
    match caller.role {
        Role::Admin => Ok("owner".into()),
        Role::Worker => Ok(format!("worker:{}", caller.name.as_deref().unwrap_or("unnamed"))),
        Role::Brain => Err(ApiError::Forbidden("a brain token cannot send hub verbs".into())),
    }
}

/// Checks a call's shape before it reaches the authority.
pub fn check_request(req: &kordlet_controller::hub_svc::VerbRequest) -> Result<(), ApiError> {
    let short = |t: &str, n: usize| t.len() <= n && !t.contains('\0');
    if req.argv.is_empty() || req.argv.len() > MAX_ARGV || !req.argv.iter().all(|a| short(a, MAX_ARG)) {
        return Err(ApiError::BadRequest(
            "a hub call is a verb with at most 64 arguments".into(),
        ));
    }
    if !(short(&req.root, 4096) && short(&req.host, 255) && !req.root.is_empty()) {
        return Err(ApiError::BadRequest("a hub call names its root and host".into()));
    }
    if !kordlet_controller::hub_svc::is_hub_id(&req.machine) {
        return Err(ApiError::BadRequest("a hub call names its machine by a hub id".into()));
    }
    Ok(())
}

async fn post_verb(
    State(state): State<AppState>,
    caller: Identity,
    axum::Json(req): axum::Json<kordlet_controller::hub_svc::VerbRequest>,
) -> Result<Response, ApiError> {
    let by = sender(&caller)?;
    let authority = service(&state)?.authority.clone().ok_or(ApiError::NotFound)?;
    check_request(&req)?;
    let answer = authority.verb(req, &by).await;
    let body = serde_json::to_value(&answer).map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &body))
}

/// The body of one listing for a caller.
pub fn listing(status: &HubStatus, which: &str, owner: bool) -> Option<Value> {
    let snap = status.snapshot.clone().unwrap_or_default();
    let items = match which {
        "agents" => {
            let mut agents = snap.agents;
            if !owner {
                for a in &mut agents {
                    a.thread = String::new();
                    a.project = String::new();
                    a.account = None;
                }
            }
            serde_json::to_value(&agents).ok()?
        }
        "tasks" => serde_json::to_value(&snap.tasks).ok()?,
        "locks" => serde_json::to_value(&snap.locks).ok()?,
        "messages" => {
            let mut messages = snap.messages;
            if !owner {
                for m in &mut messages {
                    m.text = None;
                }
            }
            serde_json::to_value(&messages).ok()?
        }
        "report" => serde_json::to_value(&snap.report).ok()?,
        _ => return None,
    };
    Some(json!({
        "items": items,
        "available": status.available,
        "scanned_at_us": status.snapshot.as_ref().map(|s| s.scanned_at_us),
        "failures": status.failures,
        "next_attempt_us": status.next_attempt_us,
    }))
}

/// Whether the caller is the owner (sees message bodies and session details).
pub fn is_owner(caller: &Identity) -> bool {
    caller.role == Role::Admin
}

async fn get_listing(
    State(state): State<AppState>,
    caller: Identity,
    Path(which): Path<String>,
) -> Result<Response, ApiError> {
    let body = listing(&view(&state)?.status(), &which, is_owner(&caller)).ok_or(ApiError::NotFound)?;
    Ok(json_reply(StatusCode::OK, &body))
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
        .route("/api/v2/hub/verb", post(post_verb))
        .route("/api/v2/hub/{which}", get(get_listing))
}

#[cfg(test)]
mod tests {
    use kordlet_types::api::hub::{HubMessage, HubSnapshot, Participant};

    use super::*;

    #[test]
    fn message_bodies_go_to_the_owner_only_and_every_listing_says_how_old_it_is() {
        let status = HubStatus {
            snapshot: Some(HubSnapshot {
                scanned_at_us: 42,
                messages: vec![HubMessage {
                    id: "m1".into(),
                    at: None,
                    sender: "a".into(),
                    recipient: "all".into(),
                    topic: "general".into(),
                    task: None,
                    text: Some("private words".into()),
                }],
                agents: vec![Participant {
                    id: "a1".into(),
                    machine: "m1".into(),
                    tool: "codex".into(),
                    tool_raw: "codex".into(),
                    project: "/private/project".into(),
                    thread: "thread-9".into(),
                    status: "active".into(),
                    heartbeat_at: None,
                    heartbeat_age_s: None,
                    present: false,
                    account: Some("acct-1".into()),
                }],
                ..HubSnapshot::default()
            }),
            available: false,
            failures: 2,
            next_attempt_us: Some(99),
            last_error: Some("down".into()),
        };
        assert!(is_owner(&Identity::admin()));
        for role in [Role::Worker, Role::Brain] {
            assert!(
                !is_owner(&Identity {
                    role,
                    name: Some("w".into())
                }),
                "{role:?}"
            );
        }
        let agents = listing(&status, "agents", false).unwrap();
        assert_eq!(
            (
                agents["items"][0]["thread"].clone(),
                agents["items"][0]["account"].clone()
            ),
            (json!(""), Value::Null)
        );
        assert_eq!(
            listing(&status, "agents", true).unwrap()["items"][0]["thread"],
            "thread-9"
        );
        let owner = listing(&status, "messages", true).unwrap();
        assert_eq!(owner["items"][0]["text"], "private words");
        let other = listing(&status, "messages", false).unwrap();
        assert_eq!(other["items"][0]["text"], Value::Null);
        assert_eq!(other["items"][0]["sender"], "a");
        assert_eq!(
            (other["available"].clone(), other["scanned_at_us"].clone()),
            (json!(false), json!(42))
        );
        for which in ["agents", "tasks", "locks", "report"] {
            assert!(listing(&status, which, false).is_some(), "{which}");
        }
        assert!(listing(&status, "registrations", true).is_none());
        // Verbs: the owner and worker machines, never a brain; a call's shape is checked.
        assert_eq!(sender(&Identity::admin()).unwrap(), "owner");
        let worker = Identity {
            role: Role::Worker,
            name: Some("w1".into()),
        };
        assert_eq!(sender(&worker).unwrap(), "worker:w1");
        assert!(
            sender(&Identity {
                role: Role::Brain,
                name: Some("b".into())
            })
            .is_err()
        );
        let call = |machine: &str, argv: Vec<String>| kordlet_controller::hub_svc::VerbRequest {
            machine: machine.into(),
            root: "/hub".into(),
            host: "h".into(),
            argv,
        };
        assert!(check_request(&call("m1", vec!["agents".into()])).is_ok());
        assert!(check_request(&call("../m1", vec!["agents".into()])).is_err());
        assert!(check_request(&call("m1", vec![])).is_err());
        assert!(check_request(&call("m1", vec!["x".into(); MAX_ARGV + 1])).is_err());
        assert!(
            listing(&HubStatus::default(), "agents", true).unwrap()["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
