//! Runs over the v1 API: the snapshot, one run, a new run, follow-up messages, the owner's run actions and the
//! event list.
//!
//! Every route here sits behind v1's controller gate (the owner or a brain credential). A brain must hold the
//! scope for what it asks, and sees only its projects: the checks are `Caller`'s, in the order v1 makes them. The
//! trusted facts of a command (the actor, the terminal permissions, the brain's `source`) come from the
//! credential and never from the body.
//!
//! Owner reconciliation of a publication is decided twice: the first reply names the reads the controller must
//! make; the facade performs them through the registered forge reader with no writer transaction held, and
//! submits the command again with the observation in its own trusted slot.

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_controller::LiveState;
use kordlet_domain::answers::{FOLLOWUP_READ_REPLY, FOLLOWUP_READS_KEY, LIVE_STATUS_KEY};
use kordlet_domain::command::operator::Cmd as Op;
use kordlet_domain::command::run::Cmd as RunCmd;
use kordlet_domain::entities::{message::Message, node::Node, run::Run, run::V1Entity, step::Step};
use kordlet_domain::publication::reconcile::READ_REPLY_KEY;
use kordlet_domain::{Command, Reply};
use kordlet_journal::JournalError;
use kordlet_journal::events::{COLUMNS, read_row};
use kordlet_types::Envelope;
use serde_json::{Map, Value, json};

use crate::dto::owner::{Caller, brain_auto, forge_reader, project_policy, truthy};
use crate::dto::worker::{domain_config, json_body, now, ok, parse_qs, reply_response, submit};
use crate::render::run::{EVENT_LIMIT, Lists, event_json, run_view, scope_snapshot, snapshot as snapshot_of};

fn docs<T: V1Entity>(live: &LiveState) -> Vec<T> {
    live.docs_of(&T::KIND).iter().filter_map(T::from_doc).collect()
}

/// Every run, step, message and node of the live state.
fn lists(live: &LiveState) -> Lists {
    Lists {
        runs: docs::<Run>(live),
        steps: docs::<Step>(live),
        messages: docs::<Message>(live),
        nodes: docs::<Node>(live),
    }
}

fn journal_error(e: JournalError) -> ApiError {
    tracing::error!(error = %e, "reading events failed");
    ApiError::Internal
}

/// The last [`EVENT_LIMIT`] v1 events of a run (oldest first) and how many it has.
async fn run_events(state: &AppState, run_id: &str) -> Result<(Vec<Envelope>, usize), ApiError> {
    let readers = state.controller.journal().readers();
    let stream = kordlet_domain::view::v1_stream(Some(run_id));
    tokio::task::spawn_blocking(move || {
        readers.with(|conn| {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM events WHERE stream = ?1 AND v1_cursor IS NOT NULL \
                 ORDER BY v1_cursor DESC LIMIT {EVENT_LIMIT}"
            ))?;
            let mut events = Vec::new();
            for row in statement.query_map([&stream], read_row)? {
                events.push(row?.envelope().map_err(|e| JournalError::Invalid(e.to_string()))?);
            }
            events.reverse();
            let total: i64 = conn.query_row(
                "SELECT COUNT(*) FROM events WHERE stream = ?1 AND v1_cursor IS NOT NULL",
                [&stream],
                |r| r.get(0),
            )?;
            Ok((events, usize::try_from(total).unwrap_or(0)))
        })
    })
    .await
    .map_err(|_| ApiError::Internal)?
    .map_err(journal_error)
}

/// Python's `int(text)` for a query value.
fn py_int(text: &str) -> Result<i64, ApiError> {
    let trimmed = text.trim();
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    let valid = edge(digits.chars().next())
        && edge(digits.chars().next_back())
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_')
        && !digits.contains("__");
    match trimmed.replace('_', "").parse::<i64>() {
        Ok(n) if valid => Ok(n),
        _ => Err(ApiError::BadRequest(format!(
            "invalid literal for int() with base 10: '{text}'"
        ))),
    }
}

/// `GET /api/v1/events?after=&run_id=`: v1 events in cursor order, at most [`EVENT_LIMIT`].
async fn events(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    if caller.is_brain() {
        return Err(ApiError::Forbidden("Use scoped run details for events".into()));
    }
    let query = parse_qs(request.uri().query());
    let first = |key: &str| query.get(key).and_then(|v| v.first()).cloned();
    let after = py_int(&first("after").unwrap_or_else(|| "0".into()))?;
    let run_id = first("run_id");
    let readers = state.controller.journal().readers();
    let found = tokio::task::spawn_blocking(move || {
        readers.with(|conn| match run_id {
            None => Ok(kordlet_journal::events::after_v1(conn, after, EVENT_LIMIT)
                .map_err(|e| JournalError::Invalid(e.to_string()))?),
            Some(run) => {
                let stream = kordlet_domain::view::v1_stream(Some(&run));
                let mut statement = conn.prepare_cached(&format!(
                    "SELECT {COLUMNS} FROM events WHERE v1_cursor > ?1 AND stream = ?2 \
                     ORDER BY v1_cursor LIMIT {EVENT_LIMIT}"
                ))?;
                let mut out = Vec::new();
                for row in statement.query_map(rusqlite::params![after, stream], read_row)? {
                    out.push(row?.envelope().map_err(|e| JournalError::Invalid(e.to_string()))?);
                }
                Ok(out)
            }
        })
    })
    .await
    .map_err(|_| ApiError::Internal)?
    .map_err(journal_error)?;
    Ok(ok(
        &serde_json::json!({"events": found.iter().map(event_json).collect::<Vec<_>>()}),
    ))
}

/// `GET /api/v1/snapshot`.
async fn snapshot(State(state): State<AppState>, identity: Identity) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.scope(&state, "runs:read", None)?;
    let live = state.controller.live();
    let config = domain_config(&state);
    let lists = lists(&live);
    let mut value = snapshot_of(&*live, &config.domain, now(&state), &lists, caller.is_admin());
    if caller.is_brain() {
        scope_snapshot(&config.domain, &lists.steps, &mut value, &caller.projects(&state));
    }
    Ok(ok(&value))
}

/// `GET /api/v1/runs/<id>`.
async fn get_run(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let live = state.controller.live();
    if caller.is_brain() {
        use kordlet_domain::View;
        let run = live.run(&id).ok_or(ApiError::NotFound)?;
        // A model call (`kordlet_domain::model_call`) is no project's: only the owner reads it, never a brain.
        if run.to_v1().get("kind").and_then(serde_json::Value::as_str) == Some(kordlet_domain::model_call::RUN_KIND) {
            return Err(ApiError::NotFound);
        }
        caller.scope(&state, "runs:read", Some(run.project()))?;
    }
    // v1 brings the run's linked actions up to date before it answers; the refresh is a command, and only a run
    // whose actions changed needs one.
    if !kordlet_domain::answers::refresh_actions(&*live, &id).is_empty() {
        let refresh = Command::Run(RunCmd::Refresh { run_id: id.clone() });
        submit(&state, refresh, &caller.actor()).await?;
    }
    let live = state.controller.live();
    let (events, total) = run_events(&state, &id).await?;
    let config = domain_config(&state);
    let mut value = run_view(&*live, &config.domain, now(&state), &id, &events, total)?;
    crate::dto::owner::action_view(&state, &caller, &mut value);
    Ok(ok(&value))
}

/// `POST /api/v1/runs`.
async fn create(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let mut body = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() {
        let project = body.get("project").cloned().unwrap_or(Value::Null);
        caller.scope_of(&state, "runs:create", &project)?;
        brain_auto(&state, &caller, &project, true, None)?;
        if project_policy(&state, &project)?.get("auto_deploy").is_some_and(truthy) {
            caller.scope_of(&state, "runs:deploy", &project)?;
        }
        body.insert("source".into(), Value::String(format!("brain:{}", caller.name)));
    }
    let command = Command::Run(RunCmd::Submit {
        body,
        terminal_permissions: Some(caller.terminal_permissions(&state)),
        lane_context: None,
    });
    reply_response(submit(&state, command, &caller.actor()).await?)
}

/// `POST /api/v1/runs/<id>/messages`.
async fn message(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    use kordlet_domain::View;
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let intent = kordlet_domain::board::deps::request_kind(&body).map_err(ApiError::from)?;
    let live = state.controller.live();
    let run = live.run(&id).ok_or(ApiError::NotFound)?;
    let project = Value::String(run.project().to_string());
    if caller.is_brain() {
        caller.scope(&state, "runs:message", Some(run.project()))?;
        match intent {
            "task" => {
                caller.scope(&state, "runs:create", Some(run.project()))?;
                brain_auto(&state, &caller, &project, true, None)?;
            }
            "merge" => caller.scope(&state, "cards:merge", Some(run.project()))?,
            _ => {}
        }
    }
    // The reads of a merge follow-up's destination and the live feed's reading of a question are the controller's
    // own: a client can never supply them.
    let mut body = body;
    body.remove(FOLLOWUP_READS_KEY);
    body.remove(LIVE_STATUS_KEY);
    let asked = body.get("text").and_then(Value::as_str).map(str::to_string);
    if intent == "question"
        && let Some(text) = asked
        && let Some(live) = crate::api::live::live_slot(&state, Some(&run.to_v1()), run.project(), &text).await
    {
        body.insert(LIVE_STATUS_KEY.to_string(), live);
    }
    let command = |body: Map<String, Value>| {
        Command::Run(RunCmd::Message {
            run_id: id.clone(),
            body,
            context: caller.action_context(&state),
        })
    };
    let first = submit(&state, command(body.clone()), &caller.actor()).await?;
    let request = match &first {
        Reply::V1(Value::Object(map)) if map.contains_key(FOLLOWUP_READ_REPLY) => map[FOLLOWUP_READ_REPLY].clone(),
        _ => return reply_response(first),
    };
    // v1 caught every failure of this preparation and recorded the action as blocked; the second pass does the same
    // for reads that did not happen.
    let reads = match forge_reader(&state) {
        Some(reader) => reader
            .followup(request)
            .await
            .unwrap_or_else(|_| json!({"failed": true})),
        None => json!({"failed": true}),
    };
    body.insert(FOLLOWUP_READS_KEY.to_string(), reads);
    reply_response(submit(&state, command(body), &caller.actor()).await?)
}

/// One of the owner's actions on a run: the role check comes after the body is read, as in v1.
async fn owner_action(
    state: AppState,
    identity: Identity,
    id: String,
    request: Request,
    refusal: &str,
    make: impl FnOnce(String, Map<String, Value>) -> Op,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    caller.require_admin(refusal)?;
    let command = Command::Operator(make(id, body));
    reply_response(submit(&state, command, &caller.actor()).await?)
}

async fn cancel(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    owner_action(
        state,
        identity,
        id,
        request,
        "Controller credential required",
        |run_id, _| Op::Cancel { run_id },
    )
    .await
}

/// `POST /api/v1/runs/<id>/restart-step` (RESTART-STEP-01): the owner restarts a running agent step on the current
/// execution settings and keeps its work; the body may name the step (`job_id`).
async fn restart_step(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    owner_action(
        state,
        identity,
        id,
        request,
        "Administrator credential required to restart a step",
        |run_id, body| Op::RestartStep { run_id, body },
    )
    .await
}

/// `POST /api/v1/runs/<id>/move-step` (CHAT-PROPOSALS-01): the owner runs a queued agent step on another machine, or
/// restarts a running one there keeping its work; the body names the step and the machine (`job_id`, `machine`).
async fn move_step(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    owner_action(
        state,
        identity,
        id,
        request,
        "Administrator credential required to move a step",
        |run_id, body| Op::MoveStep { run_id, body },
    )
    .await
}

/// `POST /api/v1/runs/<id>/proposals/<proposal_id>/apply` and `.../cancel` (CHAT-PROPOSALS-01): the owner applies or
/// dismisses a task change an answer proposed. Only the owner: a brain or a worker never applies one, and the actor
/// is the credential's, never the body's.
async fn proposal_action(
    state: AppState,
    identity: Identity,
    id: String,
    proposal: String,
    apply: bool,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin(if apply {
        "Only the owner can apply a proposal"
    } else {
        "Only the owner can dismiss a proposal"
    })?;
    let actor = caller.actor();
    let command = Command::Operator(if apply {
        Op::ApplyProposal {
            run_id: id,
            proposal_id: proposal,
            actor: actor.clone(),
        }
    } else {
        Op::CancelProposal {
            run_id: id,
            proposal_id: proposal,
            actor: actor.clone(),
        }
    });
    reply_response(submit(&state, command, &actor).await?)
}

async fn apply_proposal(
    State(state): State<AppState>,
    identity: Identity,
    Path((id, proposal)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    proposal_action(state, identity, id, proposal, true).await
}

async fn cancel_proposal(
    State(state): State<AppState>,
    identity: Identity,
    Path((id, proposal)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    proposal_action(state, identity, id, proposal, false).await
}

async fn retry(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    owner_action(
        state,
        identity,
        id,
        request,
        "Administrator credential required for explicit retry",
        |run_id, body| Op::Retry { run_id, body },
    )
    .await
}

async fn repair(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    owner_action(
        state,
        identity,
        id,
        request,
        "Administrator credential required for explicit repair",
        |run_id, body| Op::Repair { run_id, body },
    )
    .await
}

/// `POST /api/v1/runs/<id>/update-destination`: the decider names the reads (`destination::update_reads`), the
/// controller's forge reader makes them, and the decider gets what they saw beside the owner's unchanged body. The
/// observation slot is the controller's own: a body that names it is refused by `update_reads`.
async fn update_destination(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    caller.require_admin("Administrator credential required to bring a task up to date")?;
    let reads = {
        let (live, config, at) = (state.controller.live(), state.controller.config(), now(&state));
        let (run_id, body) = (id.clone(), body.clone());
        crate::dto::board::blocking(move || {
            Ok(kordlet_domain::destination::update_reads(
                &*live,
                &config.domain,
                &run_id,
                &body,
                at,
            ))
        })
        .await?
        .map_err(ApiError::from)?
    };
    let forge =
        forge_reader(&state).ok_or_else(|| ApiError::BadRequest("GitHub repository is not configured".to_string()))?;
    let observed = forge
        .destination(id.clone(), reads)
        .await
        .map_err(ApiError::BadRequest)?;
    let mut body = body;
    body.insert("github".to_string(), observed);
    let command = Command::Operator(Op::UpdateDestination { run_id: id, body });
    reply_response(submit(&state, command, &caller.actor()).await?)
}

/// `POST /api/v1/runs/<id>/reconcile-publication`: the first submission answers the reads to make, the second
/// carries what the forge reader saw.
async fn reconcile(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    caller.require_admin("Administrator credential required for publication reconciliation")?;
    let command = |observation: Option<Map<String, Value>>| {
        Command::Operator(Op::ReconcilePublication {
            run_id: id.clone(),
            body: body.clone(),
            observation,
        })
    };
    let first = submit(&state, command(None), &caller.actor()).await?;
    let request = match &first {
        Reply::V1(Value::Object(map)) if map.contains_key(READ_REPLY_KEY) => map[READ_REPLY_KEY].clone(),
        _ => return reply_response(first),
    };
    let reader = forge_reader(&state)
        .ok_or_else(|| ApiError::Conflict("This controller has no forge reader to check the pull request".into()))?;
    let observed_at = {
        let at = now(&state).0 as f64 / 1_000_000.0;
        Value::from(at)
    };
    let mut seen = reader.read(request.clone()).await.map_err(ApiError::Conflict)?;
    seen.insert("observed_at".into(), observed_at);
    seen.insert(
        "expected".into(),
        request.get("expected").cloned().unwrap_or(Value::Null),
    );
    reply_response(submit(&state, command(Some(seen)), &caller.actor()).await?)
}

/// `POST /api/v1/runs/<id>/approvals/<approval_id>`.
async fn approve(
    State(state): State<AppState>,
    identity: Identity,
    Path((id, approval)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin("Only the owner can approve deployments")?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let command = Command::Operator(Op::DecideApproval {
        run_id: id,
        approval_id: approval,
        body,
        actor: "operator".into(),
    });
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
        .route("/api/v1/snapshot", get(snapshot))
        .route("/api/v1/events", get(events))
        .route("/api/v1/runs", post(create))
        .route("/api/v1/runs/{id}", get(get_run))
        .route("/api/v1/runs/{id}/messages", post(message))
        .route("/api/v1/runs/{id}/cancel", post(cancel))
        .route("/api/v1/runs/{id}/restart-step", post(restart_step))
        .route("/api/v1/runs/{id}/move-step", post(move_step))
        .route("/api/v1/runs/{id}/proposals/{proposal}/apply", post(apply_proposal))
        .route("/api/v1/runs/{id}/proposals/{proposal}/cancel", post(cancel_proposal))
        .route("/api/v1/runs/{id}/retry", post(retry))
        .route("/api/v1/runs/{id}/repair", post(repair))
        .route("/api/v1/runs/{id}/update-destination", post(update_destination))
        .route("/api/v1/runs/{id}/reconcile-publication", post(reconcile))
        .route("/api/v1/runs/{id}/approvals/{approval}", post(approve))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_routes_coexist_with_the_live_feed_routes_of_the_same_prefix() {
        // The transcript routes (another module) share the prefix and name their parameter differently.
        let live = Router::<AppState>::new()
            .route("/api/v1/runs/{run}/transcript", get(|| async { "" }))
            .route("/api/v1/jobs/{job}/steer", post(|| async { "" }));
        let _ = routes().merge(live);
    }

    #[test]
    fn query_integers_follow_python() {
        assert_eq!(py_int(" 5 ").unwrap(), 5);
        assert_eq!(py_int("-3").unwrap(), -3);
        assert_eq!(py_int("1_0").unwrap(), 10);
        for bad in ["x", "", "1.5", "_1"] {
            assert_eq!(
                py_int(bad),
                Err(ApiError::BadRequest(format!(
                    "invalid literal for int() with base 10: '{bad}'"
                ))),
                "{bad}"
            );
        }
    }
}
