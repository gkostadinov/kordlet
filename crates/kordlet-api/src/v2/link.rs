//! The worker link v2 routes (`ARCHITECTURE.md` 2.2, 4.9). Flag `LinkV2`: with it off every route answers 404, which
//! tells a Rust worker to keep the v1 protocol.
//!
//! * `GET /api/v2/workers/<id>/link`: the frames down to the worker (`offer`, `steer`, `cancel`, `permit`,
//!   `key_lease`, `probe`, `use_v1`). With `Accept: text/event-stream` it is an SSE stream that resumes after
//!   `Last-Event-ID` and sends a comment every 15 s; otherwise a long poll that answers `{"frames": [...]}` as soon as
//!   a frame after `?after=` exists, or empty after at most 20 s (`?wait=` seconds, capped).
//! * `POST .../beat` `{boot, sequence, free_slots, telemetry, held: [{job_id, lease_token}]}`: every 5 s; renews
//!   the leases of the jobs it names with their tokens and answers `{renewed, lease_until}` (wall-clock seconds, as
//!   v1's heartbeat). A beat that goes back is refused (409).
//! * `POST .../accept` `{offer_id}`: takes a standing offer; the worker then claims through the v1 claim route, so
//!   routing, fencing and the token vault are v1's. A lapsed or unknown offer is refused (410).
//! * `POST .../frames` `{frames: [{boot, sequence, payload_sha256, kind, body}]}`: journaled frames from the spool,
//!   each acknowledged with the v1 route's `answer`; idempotent on (worker, boot, sequence), except `probe_result`
//!   (below). `POST .../report` is the same for one frame.
//! * `POST .../deltas`: ephemeral frames (token deltas, progress); accepted and not journaled.
//! * `POST .../attempts/<step>/model-turn` `{attempt, lease_token, body}`: one model turn of a candidate replay session
//!   the worker runs (P5-04, P7-03). The worker must hold the step's live lease with that token, the step must be a
//!   replay attempt ([`REPLAY_STAGE`]) at that attempt, and the body is at most [`MAX_TURN_BYTES`]. The controller
//!   relays it to the custody process on its host (`Services::model_turns`, unavailable while the controller's
//!   custody is not isolated) before the lease's own deadline (a partition grace does not count), one turn per attempt
//!   and a few per worker in flight at a time, the relay giving up at the route's deadline. The custody process
//!   attaches the key, enforces the lease's model allowlist and spend cap, and calls the provider; the answer is the
//!   broker's (`{ok, response, usage}` or `{ok: false, error}`). No key reaches the worker, and the worker needs no
//!   egress to the provider.
//! * A `probe_result` frame answers a `probe` the probe service sent this worker (`kordlet_controller::probe_svc`):
//!   it is taken from that worker only, once, and submitted as `effect.observe`; its acknowledgement says whether.
//!   It is not kept under the (worker, boot, sequence) receipt: what makes it once is the probe's own nonce, which
//!   an answer uses up, so the same frame sent again is acknowledged as refused and changes nothing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::{HeaderMap, StatusCode};
use kordlet_controller::link_svc::{LONG_POLL, LinkHub, OfferError};
use kordlet_domain::command::link::{Cmd, Frame, Reply as LinkReply};
use kordlet_domain::{Actor, Command, Reply, Submission};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::identity::{Identity, Role};
use crate::errors::{ApiError, json_reply};
use crate::state::{AppState, Busy};

/// The most frames one request may carry.
pub const MAX_FRAMES: usize = 256;
/// The largest model turn a worker may relay: the broker's own bound on a turn's body
/// (`kordlet_exec::apiloop::transport::MAX_REQUEST_BYTES`, 4 MiB) and room for the request around it.
pub const MAX_TURN_BYTES: usize = 4 * 1024 * 1024 + 64 * 1024;
/// The stage of a candidate replay step: only its sessions' model turns are relayed.
pub use kordlet_domain::entities::step::REPLAY_STAGE;

fn hub(state: &AppState) -> Result<Arc<LinkHub>, ApiError> {
    state
        .controller
        .service_state("link")
        .and_then(|s| s.downcast::<LinkHub>().ok())
        .ok_or(ApiError::NotFound)
}

fn probes(state: &AppState) -> Option<Arc<kordlet_controller::probe_svc::Probes>> {
    state
        .controller
        .service_state("probe")
        .and_then(|s| s.downcast::<kordlet_controller::probe_svc::Probes>().ok())
}

fn require_worker(caller: &Identity, id: &str) -> Result<(), ApiError> {
    if caller.role == Role::Worker && caller.name.as_deref() == Some(id) {
        Ok(())
    } else {
        Err(ApiError::Forbidden("Worker credential does not match path".into()))
    }
}

fn frames_json(frames: &[kordlet_controller::link_svc::Down]) -> Value {
    Value::Array(
        frames
            .iter()
            .map(|d| json!({"id": d.id, "kind": d.kind, "data": d.data}))
            .collect(),
    )
}

/// The query of the long poll.
#[derive(Debug, Deserialize, Default)]
pub struct LinkQuery {
    pub after: Option<u64>,
    pub wait: Option<u64>,
}

async fn get_link(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LinkQuery>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    let hub = hub(&state)?;
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    if header("accept").contains("text/event-stream") {
        let after = header("last-event-id").parse::<u64>().ok().or(query.after).unwrap_or(0);
        return Ok(sse(hub, id, after));
    }
    let wait = Duration::from_secs(query.wait.unwrap_or(LONG_POLL.as_secs())).min(LONG_POLL);
    let frames = hub.wait_after(&id, query.after.unwrap_or(0), wait).await;
    Ok(json_reply(StatusCode::OK, &json!({"frames": frames_json(&frames)})))
}

/// An SSE stream of the worker's frames after `after`, with a keep-alive comment every 15 s.
fn sse(hub: Arc<LinkHub>, worker: String, after: u64) -> Response {
    let stream = futures_util::stream::unfold((hub, worker, after), |(hub, worker, after)| async move {
        let frames = hub.wait_after(&worker, after, Duration::from_secs(15)).await;
        let mut text = String::new();
        let mut last = after;
        if frames.is_empty() {
            text.push_str(": keep-alive\n\n");
        }
        for d in &frames {
            let data = json!({"kind": d.kind, "data": d.data}).to_string();
            text.push_str(&format!("id: {}\nevent: {}\ndata: {data}\n\n", d.id, d.kind));
            last = d.id;
        }
        Some((Ok::<_, std::io::Error>(text), (hub, worker, last)))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

async fn submit(state: &AppState, worker: &str, cmd: Cmd) -> Result<Reply, ApiError> {
    Ok(state
        .controller
        .submit(Submission::new(
            Command::Link(cmd),
            Actor::new(&format!("node:{worker}")),
        ))
        .await?)
}

async fn post_beat(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    let hub = hub(&state)?;
    let number = |k: &str| body.get(k).and_then(Value::as_u64);
    let (Some(boot), Some(sequence)) = (number("boot"), number("sequence")) else {
        return Err(ApiError::BadRequest("boot and sequence are required".into()));
    };
    let free = u32::try_from(number("free_slots").unwrap_or(0)).unwrap_or(u32::MAX);
    let telemetry = body.get("telemetry").cloned().unwrap_or(Value::Null);
    let held: Vec<(String, String)> = body
        .get("held")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|h| {
                    Some((
                        h.get("job_id")?.as_str()?.to_string(),
                        h.get("lease_token")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let reply = submit(
        &state,
        &id,
        Cmd::Beat {
            worker_id: id.clone(),
            boot,
            sequence,
            telemetry,
            held,
        },
    )
    .await?;
    hub.beat(&id, free, Instant::now());
    let (renewed, until) = match reply {
        Reply::Link(LinkReply::Beat {
            renewed,
            lease_until_us,
        }) => (renewed, Some(lease_until_us as f64 / 1_000_000.0)),
        _ => (Vec::new(), None),
    };
    Ok(json_reply(
        StatusCode::OK,
        &json!({"ok": true, "renewed": renewed, "lease_until": until}),
    ))
}

async fn post_accept(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    let hub = hub(&state)?;
    let offer = body.get("offer_id").and_then(Value::as_str).unwrap_or("");
    match hub.take_offer(&id, offer, Instant::now()) {
        Ok(()) => Ok(json_reply(
            StatusCode::OK,
            &json!({"ok": true, "claim": format!("/api/v1/workers/{id}/claim")}),
        )),
        Err(OfferError::Expired) => Ok(json_reply(StatusCode::GONE, &json!({"error": "The offer lapsed"}))),
        Err(OfferError::Unknown) => Ok(json_reply(StatusCode::GONE, &json!({"error": "No such offer"}))),
    }
}

/// Applies journaled frames in order; answers each acknowledgement. A frame the v1 route refuses (a decision:
/// forbidden, conflict, bad request, not found) is acknowledged with its refusal, so the spool moves on: the refusal
/// is the answer the v1 route would have given. A failure that is not a decision (the journal could not write, a
/// rate limit) stops the batch unacknowledged from that frame on, so the worker sends it again.
async fn apply_frames(state: &AppState, id: &str, frames: &[Value]) -> Result<Value, ApiError> {
    if frames.len() > MAX_FRAMES {
        return Err(ApiError::BadRequest(format!("At most {MAX_FRAMES} frames per request")));
    }
    let mut acks = Vec::new();
    for f in frames {
        let number = |k: &str| f.get(k).and_then(Value::as_u64);
        let (Some(boot), Some(sequence)) = (number("boot"), number("sequence")) else {
            return Err(ApiError::BadRequest("Every frame needs boot and sequence".into()));
        };
        let hash = f
            .get("payload_sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        // A probe's answer is no v1 request: the probe service takes it, from the node it asked only, once.
        if f.get("kind").and_then(Value::as_str) == Some("probe_result") {
            let body = f.get("body").cloned().unwrap_or(Value::Null);
            let answered = match probes(state) {
                Some(probes) => kordlet_controller::probe_svc::answer(&state.controller, &probes, id, &body).await,
                None => Err("No probe is waiting for an answer".into()),
            };
            acks.push(match answered {
                Ok(()) => json!({"sequence": sequence, "ok": true}),
                Err(e) => json!({"sequence": sequence, "ok": false, "error": e}),
            });
            continue;
        }
        let frame = Frame::parse(f).ok_or_else(|| ApiError::BadRequest("Unknown frame kind".into()))?;
        let cmd = Cmd::Frame {
            worker_id: id.to_string(),
            boot,
            sequence,
            payload_sha256: hash,
            frame,
        };
        match submit(state, id, cmd).await {
            Ok(Reply::Link(LinkReply::Frame {
                sequence,
                duplicate,
                answer,
            })) => {
                // The v1 route's answer goes back with the acknowledgement: a transcript batch's `cancelled` and
                // `steer` reach the worker exactly as v1's transcript route returns them.
                let mut ack = json!({"sequence": sequence, "duplicate": duplicate, "ok": true});
                if let Reply::V1(answer) = *answer {
                    ack["answer"] = answer;
                }
                acks.push(ack);
            }
            Ok(_) => acks.push(json!({"sequence": sequence, "ok": true})),
            Err(ApiError::Conflict(e)) if e.contains("Another frame") => return Err(ApiError::Conflict(e)),
            Err(e @ (ApiError::Internal | ApiError::RateLimited(_))) => {
                let _ = e;
                return Ok(json!({"acks": acks, "incomplete": true}));
            }
            Err(e) => acks.push(json!({"sequence": sequence, "ok": false, "error": format!("{e:?}")})),
        }
    }
    Ok(json!({"acks": acks}))
}

async fn post_frames(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    let frames = body
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(json_reply(StatusCode::OK, &apply_frames(&state, &id, &frames).await?))
}

async fn post_report(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    Ok(json_reply(StatusCode::OK, &apply_frames(&state, &id, &[body]).await?))
}

async fn post_deltas(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    // Ephemeral: fanned out from memory, never journaled (`v2::stream`).
    // Only deltas of steps this worker runs now: a worker cannot write into another card's live view.
    let live = state.controller.live();
    let worker = id.clone();
    let accepted = tokio::task::spawn_blocking(move || {
        let runs = |step: &str| {
            kordlet_domain::view::View::step(&*live, step).is_some_and(|s| {
                let row = s.to_v1();
                row.get("status").and_then(Value::as_str) == Some("running")
                    && row.get("worker_id").and_then(Value::as_str) == Some(worker.as_str())
            })
        };
        super::stream::accept(&worker, &body, &runs)
    })
    .await
    .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(
        StatusCode::ACCEPTED,
        &json!({"ok": true, "accepted": accepted}),
    ))
}

async fn post_model_turn(
    State(state): State<AppState>,
    caller: Identity,
    Path((id, step)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    let turns = state.services.model_turns.clone().ok_or(ApiError::NotFound)?;
    if body.len() > MAX_TURN_BYTES {
        return Err(ApiError::BadRequest(format!(
            "A model turn is at most {MAX_TURN_BYTES} bytes"
        )));
    }
    let req: Value = serde_json::from_slice(&body).map_err(|_| ApiError::BadRequest("The turn is not JSON".into()))?;
    let attempt = req
        .get("attempt")
        .and_then(Value::as_i64)
        .ok_or_else(|| ApiError::BadRequest("attempt is required".into()))?;
    let Some(token) = req.get("lease_token").and_then(Value::as_str).map(str::to_string) else {
        return Err(ApiError::Forbidden("Job lease does not belong to worker".into()));
    };
    let turn = req
        .get("body")
        .filter(|b| b.is_object())
        .cloned()
        .ok_or_else(|| ApiError::BadRequest("body is required".into()))?;
    let (live, now, wait) = (state.controller.live(), state.auth.now(), turns.wait);
    let relayed = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        // The custody fact is read from the journal, here off the async threads.
        if !(turns.ready)() {
            return Err(ApiError::NotFound);
        }
        // The worker holds the step's lease, live, with this token: v1's own check of a worker's request.
        let held = kordlet_domain::lease::check(&*live, &id, &step, &token, now, false)?;
        if held.stage() != REPLAY_STAGE {
            return Err(ApiError::Forbidden("The step is not a replay attempt".into()));
        }
        if held.attempt() != attempt {
            return Err(ApiError::Conflict("The attempt is not the step's current one".into()));
        }
        // Not within a partition grace either: a turn is relayed only before the lease's own deadline.
        let deadline = kordlet_domain::lease::deadline_us(&*live, &held);
        if deadline <= now.0 {
            return Err(ApiError::Conflict("The lease's deadline has passed".into()));
        }
        // What dispatch required still holds for every turn: custody isolated, and the worker's attestation fresh,
        // on a registered replay system, with egress enforced, a fresh canary and a dedicated user.
        kordlet_domain::sched::eligible::replay_allows(&*live, &id, now)
            .map_err(|why| ApiError::Forbidden(format!("The worker may not run replays now: {why}")))?;
        // The relay gives up at the lease's own deadline at the latest.
        let left = Duration::from_micros(u64::try_from(deadline - now.0).unwrap_or(0));
        let wait = wait.min(left);
        // One turn of an attempt at a time, and a few per worker; the slot is held until the relay answers or gives
        // up, also when the route stopped waiting first.
        let _slot = turns.begin(&id, &step, attempt).map_err(|busy| match busy {
            Busy::Attempt => ApiError::Conflict("The attempt has a model turn in flight".into()),
            Busy::Worker => ApiError::RateLimited("The worker has as many model turns in flight as it may".into()),
        })?;
        let attempt = kordlet_types::link::AttemptRef { step_id: step, attempt };
        (turns.relay)(&attempt, &turn, wait)
            .map_err(|_| ApiError::Conflict("The model turn could not be relayed".into()))
    });
    let answer = tokio::time::timeout(wait + Duration::from_secs(5), relayed)
        .await
        .map_err(|_| ApiError::Conflict("The model turn took longer than its timeout".into()))?
        .map_err(|_| ApiError::Internal)??;
    Ok(json_reply(StatusCode::OK, &answer))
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
        .route("/api/v2/workers/{id}/link", get(get_link))
        .route("/api/v2/workers/{id}/beat", post(post_beat))
        .route("/api/v2/workers/{id}/accept", post(post_accept))
        .route("/api/v2/workers/{id}/frames", post(post_frames))
        .route("/api/v2/workers/{id}/report", post(post_report))
        .route("/api/v2/workers/{id}/deltas", post(post_deltas))
        .route(
            "/api/v2/workers/{id}/attempts/{step}/model-turn",
            post(post_model_turn).layer(axum::extract::DefaultBodyLimit::max(MAX_TURN_BYTES + 1)),
        )
}
