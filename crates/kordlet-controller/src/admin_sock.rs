//! The admin socket: `kordlet admin pause|resume|status|redact-event` without a second writer.
//!
//! A Unix socket (a named pipe on Windows) in the controller's private run directory, served by the controller
//! process itself through `kordlet_net::ipc` and independent of the HTTP stack. The peer must run as the same user;
//! its credentials are checked before a request is read. Every mutation is submitted to the one writer, so an admin
//! command never opens `journal.db` a second time.
//!
//! The protocol is one JSON request and one JSON response per connection:
//!
//! | Request | Response |
//! |---|---|
//! | `{"op": "status"}` | `{"ok": true, "paused", "last_seq", "read_only", "clock_failed", "degraded": [...]}` |
//! | `{"op": "pause"}`, `{"op": "resume"}` | `{"ok": true, "reply": <v1 body>}` (v1's `POST /api/v1/control`) |
//! | `{"op": "redact-event", "seq", "reason", "by"?}` | `{"ok": true, "seq": <the system.event_redacted seq>}` |
//! | `{"op": "publish-release", "channel": "staging", "signed", "artifacts"}` | `{"ok": true, "manifest_sha256"}` |
//! | `{"op": "sign-release", "request"}` | `{"ok": true, "signed"}` (`crate::release::sign_fleet`) |
//!
//! A failure answers `{"ok": false, "error": "<cause>"}`.

use std::path::Path;
use std::time::Duration;

use kordlet_domain::command::operator::Cmd as OperatorCmd;
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_net::ipc::{self, Endpoint, IpcError, PeerRule};
use serde_json::{Map, Value, json};

use crate::startup::{Handle, ServiceDeps, ServiceHandle};

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = "admin_sock";
/// The endpoint's name inside the run directory.
pub const ENDPOINT_NAME: &str = "admin";
/// How long an admin command waits for the writer.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// The endpoint of the admin socket in a run directory.
pub fn endpoint(dir: &Path) -> Endpoint {
    Endpoint::in_dir(dir, ENDPOINT_NAME)
}

/// Sends one admin request to a running controller (the client side of `kordlet admin`).
pub fn call(dir: &Path, request: &Value) -> Result<Value, IpcError> {
    ipc::call(&endpoint(dir), request)
}

fn error(message: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": message.to_string()})
}

fn reply_body(reply: Reply) -> Value {
    match reply {
        Reply::V1(body) => body,
        Reply::Empty => Value::Null,
        Reply::RejectedAfterCommit(r) => json!({"rejected_after_commit": r.status()}),
        _ => Value::Null,
    }
}

/// Answers one admin request. Blocking: it runs on the IPC server's connection thread.
pub fn handle_request(handle: &Handle, rt: &tokio::runtime::Handle, req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or_default();
    match op {
        "status" => status(handle),
        "pause" | "resume" => {
            let mut body = Map::new();
            body.insert("paused".into(), Value::Bool(op == "pause"));
            let sub = Submission::new(Command::Operator(OperatorCmd::Control { body }), Actor::new("owner"));
            let submitted =
                rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await });
            match submitted {
                Ok(Ok(reply)) => json!({"ok": true, "reply": reply_body(reply)}),
                Ok(Err(e)) => error(e),
                Err(_) => error("the writer did not answer in time"),
            }
        }
        "redact-event" => {
            let Some(seq) = req.get("seq").and_then(Value::as_i64) else {
                return error("redact-event needs an integer seq");
            };
            let reason = req
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if reason.is_empty() {
                return error("redact-event needs a reason");
            }
            let by = req.get("by").and_then(Value::as_str).unwrap_or("admin").to_string();
            let redacted = rt.block_on(async {
                tokio::time::timeout(COMMAND_TIMEOUT, handle.redact_event(seq, &reason, &by)).await
            });
            match redacted {
                Ok(Ok(seq)) => json!({"ok": true, "seq": seq}),
                Ok(Err(e)) => error(e),
                Err(_) => error("the writer did not answer in time"),
            }
        }
        "publish-release" | "sign-release" => {
            let journal = handle.journal().clone();
            let now = journal.clock().now();
            let req = req.clone();
            match rt.block_on(tokio::time::timeout(
                COMMAND_TIMEOUT,
                tokio::task::spawn_blocking(move || crate::release::admin_op(&journal, &req, now)),
            )) {
                Ok(Ok(reply)) => reply,
                Ok(Err(e)) => error(e),
                Err(_) => error("the release service did not answer in time"),
            }
        }
        "" => error("the request has no op"),
        other => error(format!("unknown admin op {other:?}")),
    }
}

fn status(handle: &Handle) -> Value {
    let live = handle.live();
    let degraded: Vec<Value> = live
        .degraded()
        .into_iter()
        .map(|d| json!({"mode": d.mode, "detail": d.detail}))
        .collect();
    json!({
        "ok": true,
        "paused": live.setting("paused").unwrap_or(Value::Bool(false)),
        "last_seq": live.last_seq(),
        "read_only": handle.read_only(),
        "clock_failed": handle.clock_failed(),
        "degraded": degraded,
    })
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
///
/// It runs when the configuration names a run directory (`Config::run_dir`).
pub fn service(deps: &ServiceDeps) -> Option<ServiceHandle> {
    let dir = deps.config.run_dir.clone()?;
    let ep = endpoint(&dir);
    let listener = match ipc::bind(&ep) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "could not bind the admin socket; admin commands are unavailable");
            return None;
        }
    };
    let stopper = listener.stopper();
    let handle = deps.handle.clone();
    let rt = tokio::runtime::Handle::current();
    // Its own thread, not `spawn_blocking`: a runtime that is dropped without a shutdown never waits for it.
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("kordlet-admin-sock".into())
        .spawn(move || {
            let served = handle.clone();
            ipc::serve(
                listener,
                PeerRule::same_user(),
                move |_peer: &kordlet_proc::PeerCred, req: Value| handle_request(&served, &rt, &req),
            );
            let _ = done_tx.send(());
        });
    let thread = match spawned {
        Ok(t) => std::sync::Mutex::new(Some(t)),
        Err(e) => {
            tracing::error!(error = %e, "could not start the admin socket thread");
            return None;
        }
    };
    deps.handle.on_shutdown(Box::new(move || {
        stopper.stop();
        let t = thread.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(t) = t {
            let _ = t.join();
        }
    }));
    let task = tokio::spawn(async move {
        let _ = done_rx.await;
    });
    Some(ServiceHandle {
        name: SERVICE,
        state: None,
        task,
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
