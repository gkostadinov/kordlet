//! `GET /api/v2/hub/{agents,tasks,locks,messages,report}`: what the read-only indexer of the hub share saw
//! (`BUILD_PLAN` P9-02, stage H0).
//!
//! Served from the hub service's view (`kordlet_controller::hub_svc`); nothing here reads or writes the share. Every
//! answer carries whether the share answers and when the snapshot was taken, so a client shows the last snapshot as
//! old while the share is down. Message bodies, and a session's thread, project and account, go to the owner only;
//! other callers get the rest with those fields null or empty. `404` when this controller does not index a hub.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use kordlet_types::api::hub::{HubStatus, HubView};
use serde_json::{Value, json};

use crate::auth::identity::{Identity, Role};
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

fn view(state: &AppState) -> Result<Arc<HubView>, ApiError> {
    state
        .controller
        .service_state(kordlet_controller::hub_svc::SERVICE)
        .and_then(|s| s.downcast::<HubView>().ok())
        .ok_or(ApiError::NotFound)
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
    Router::new().route("/api/v2/hub/{which}", get(get_listing))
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
        assert!(
            listing(&HubStatus::default(), "agents", true).unwrap()["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
