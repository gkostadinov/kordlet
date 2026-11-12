//! Command family `worker`: the v1 worker protocol (`swarmhub/server.py:378-401`).
//!
//! The facade checks the worker credential and that the path id is the caller's own; the commands carry the v1
//! request body verbatim so the deciders validate it with v1's exact rules and error texts.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// Commands of the `worker` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/workers/register`.
    Register {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/heartbeat`.
    Heartbeat {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/claim`; `ticket` is set when the claim comes back after the external router answered.
    Claim {
        worker_id: String,
        interactive: bool,
        ticket: Option<String>,
    },
    /// The external router's answer to an `Outbound::RouteChoice`.
    RouteAnswered { ticket: String, answer: Value },
    /// `POST /api/v1/workers/<id>/complete`.
    Complete {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/events`.
    Event {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/artifacts`: the metadata; the bytes went to the content store first.
    UploadArtifactMeta {
        worker_id: String,
        body: Map<String, Value>,
    },
}

/// Replies of the `worker` family. v1's answers are `Reply::V1`, `Reply::Claim` and `Reply::ClaimPending`.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
///
/// Register and heartbeat also record the worker's project enrollment and history paths, as the v1 route does after
/// the controller call (`server.py:383-385, 396-398`); each later part reads the state the earlier part left.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Register { worker_id, body } => {
            crate::worker_reg::register(ctx, &worker_id, &body)?.then(ctx, |ctx| record_status(ctx, &worker_id, &body))
        }
        Cmd::Heartbeat { worker_id, body } => {
            crate::lease::heartbeat(ctx, &worker_id, &body)?.then(ctx, |ctx| record_status(ctx, &worker_id, &body))
        }
        Cmd::Claim {
            worker_id,
            interactive,
            ticket,
        } => crate::claim::claim(ctx, &worker_id, interactive, ticket.as_deref()),
        Cmd::RouteAnswered { ticket, answer } => crate::claim::route_answered(ctx, &ticket, &answer),
        Cmd::Complete { worker_id, body } => crate::complete::complete(ctx, &worker_id, &body),
        Cmd::Event { worker_id, body } => crate::lease::worker_event(ctx, &worker_id, &body),
        Cmd::UploadArtifactMeta { worker_id, body } => crate::complete::upload_artifact(ctx, &worker_id, &body),
    }
}

fn record_status(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let enrollment = body
        .get("project_enrollment")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let paths = body.get("history_paths").cloned().unwrap_or(Value::Array(Vec::new()));
    let events = crate::projects::record_worker_status(ctx, worker_id, &enrollment);
    let more = crate::engine::on_top(ctx, &events, |ctx| {
        crate::session_history::record_paths(ctx, worker_id, &paths)
    });
    let mut decision = Decision::events(events);
    decision.events.extend(more);
    Ok(decision)
}
