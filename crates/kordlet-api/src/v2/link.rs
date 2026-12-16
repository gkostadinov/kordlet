//! The worker link v2 routes (`ARCHITECTURE.md` 2.2, 4.9). Flag `LinkV2`: with it off every route answers 404, which
//! tells a Rust worker to keep the v1 protocol. A controller started on a journal that was handed back
//! (`kordlet_controller::link_svc::handed_back`) says so explicitly: the link route answers one `use_v1` frame (and
//! an event stream ends after it), and every other link route refuses with 404 and the reason.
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
//! * `POST .../deltas` `{attempt, lease_token, deltas: [{step_id, item_id, text}]}`: ephemeral frames (token deltas);
//!   accepted and not journaled. With `TokenDeltas` only (404 without it), for the one step whose live lease the worker
//!   holds with that token at that attempt, within a per-worker rate; each text is redacted again before any viewer
//!   sees it.
//! * `POST .../attempts/<step>/model-turn` `{attempt, lease_token, body}`: one model turn of a candidate replay session
//!   the worker runs (P5-04, P7-03). The worker must hold the step's live lease with that token, the step must be a
//!   replay attempt ([`REPLAY_STAGE`]) at that attempt, and the body is at most [`MAX_TURN_BYTES`]. The controller
//!   relays it to the custody process on its host (`Services::model_turns`, unavailable while the controller's
//!   custody is not isolated) before the lease's own deadline (a partition grace does not count), one turn per attempt
//!   and a few per worker in flight at a time, the relay giving up at the route's deadline. The custody process
//!   attaches the key, enforces the lease's model allowlist and spend cap, and calls the provider; the answer is the
//!   broker's (`{ok, response, usage}` or `{ok: false, error}`). No key reaches the worker, and the worker needs no
//!   egress to the provider. A turn names its `replicate` (0 when it names none); a replicate the worker reported ended
//!   takes no more turns.
//!
//!   A turn of an API-loop production step (`kordlet_domain::command::system::brokered_step`: an agent stage on the
//!   `api-loop` harness) the worker holds names `provider` instead, the custody provider its enrollment names. The
//!   controller's custody sessions open the attempt's session through that provider's production terms
//!   (`kordlet_controller::fx_sessions::ProductionTerms`: off unless the owner configures them) only while custody is
//!   isolated, with a lease of the model the attempt's first turn names (the attempt keeps that provider and model) and
//!   the lowest of what is left of the step's, the card run's and the account's caps, count the attempt's turns, and
//!   relay it the same way; a turn whose session took the route's whole wait to open is not sent. A refusal before
//!   the custody process (no custody process, shared
//!   custody, no production terms, a cap spent, the turn budget used) is answered as `{ok: false, error}` with the
//!   owner action, so the session ends with that reason.
//! * `POST .../broker-ready` `{provider, model}`: whether production turns of `model` through `provider` could be
//!   brokered now (`{ok: true}` or `{ok: false, error}`), checked without a model turn; a worker attests its brokered
//!   `api-loop` route with it, at most `kordlet_api::state::READY_CHECKS_PER_WINDOW` times a minute (429 beyond).
//! * `POST .../attempts/<step>/replay-case` `{attempt, lease_token}`: what the attempt's session needs of the replay's
//!   hidden case (its brief, base commit, base time, and the accepted commit the runner checks the candidate's
//!   repository does not hold), to the worker that holds the attempt's live lease. The case lives in the controller's
//!   content store apart from the step (`kordlet_controller::admin_sock`); its id and card never reach the worker.
//! * `POST .../attempts/<step>/session-started` `{attempt, lease_token, replicate}`: a replay on the worker's own
//!   harness login (`kordlet_types::model_call::login_replay`) starts a replicate's session; journaled as its start
//!   (as a custody replay's first relayed turn is). A replay on the login relays no model turn (403), has no custody
//!   session, and every route checks again that the worker is one model calls may run on
//!   (`kordlet_domain::model_call::replay_worker`).
//! * `POST .../attempts/<step>/session-ended` `{attempt, lease_token, replicate, workspace_destroyed}`: a replicate's
//!   session ended (its custody session is ended at once and its settled usage kept), and then its workspace is gone.
//! * `POST .../attempts/<step>/oracle` `{attempt, lease_token, replicate}`: the replicate's oracle, once, only after
//!   the worker reported its session ended and its workspace destroyed (the marks journaled on the step, `system::Cmd::RecordReplayGate`).
//!
//!   Each of these routes checks what the model-turn route checks: the live lease and its token, a replay step at
//!   that attempt, the lease's own deadline, and the worker's attestation on isolated custody.
//! * `GET .../kits/<hash>`: the layers above the builtin kit of a kit recorded on a running attempt this worker
//!   holds a live lease for (`kordlet_controller::link_svc::worker_kit`), at most
//!   `kordlet_controller::link_svc::MAX_KIT_BYTES`; 404 for any other kit, 409 when its layers no longer merge to
//!   that hash. The worker checks every hash before it installs the kit (`kordlet_worker::kit_surface`).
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

/// The link hub of a controller that serves link v2.
fn served_hub(state: &AppState) -> Result<Arc<LinkHub>, ApiError> {
    state
        .controller
        .service_state("link")
        .and_then(|s| s.downcast::<LinkHub>().ok())
        .ok_or(ApiError::NotFound)
}

/// The link hub, for a route that does link v2 work: one that tells workers to use v1 refuses with 404 and why,
/// which a worker reads as `use_v1`.
fn hub(state: &AppState) -> Result<Arc<LinkHub>, ApiError> {
    let hub = served_hub(state)?;
    match hub.use_v1() {
        Some(reason) => Err(ApiError::NotFoundText(format!("Use the v1 protocol: {reason}"))),
        None => Ok(hub),
    }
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
    let hub = served_hub(&state)?;
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    let after = header("last-event-id").parse::<u64>().ok().or(query.after).unwrap_or(0);
    if let Some(reason) = hub.use_v1() {
        // Handed back: the one frame down is `use_v1`, on either path.
        let frame = kordlet_controller::link_svc::Down {
            id: after.saturating_add(1),
            kind: "use_v1".into(),
            data: json!({"reason": reason}),
        };
        if header("accept").contains("text/event-stream") {
            return Ok(sse_once(&frame));
        }
        return Ok(json_reply(StatusCode::OK, &json!({"frames": frames_json(&[frame])})));
    }
    if header("accept").contains("text/event-stream") {
        return Ok(sse(hub, id, after));
    }
    let wait = Duration::from_secs(query.wait.unwrap_or(LONG_POLL.as_secs())).min(LONG_POLL);
    let frames = hub.wait_after(&id, query.after.unwrap_or(0), wait).await;
    Ok(json_reply(StatusCode::OK, &json!({"frames": frames_json(&frames)})))
}

/// An SSE answer of one frame that then ends.
fn sse_once(d: &kordlet_controller::link_svc::Down) -> Response {
    let data = json!({"kind": d.kind, "data": d.data}).to_string();
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .body(Body::from(format!("id: {}\nevent: {}\ndata: {data}\n\n", d.id, d.kind)))
        .unwrap_or_else(|_| Response::new(Body::empty()))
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
    let (renewed, until, check) = match reply {
        Reply::Link(LinkReply::Beat {
            renewed,
            lease_until_us,
            computer_use_check,
        }) => (renewed, Some(lease_until_us as f64 / 1_000_000.0), computer_use_check),
        _ => (Vec::new(), None, None),
    };
    let mut answer = json!({"ok": true, "renewed": renewed, "lease_until": until});
    // COMPUTER-USE-01: the owner's pending "Check again" request, as the revision the worker answers back.
    if let Some(rev) = check {
        answer[kordlet_types::link::COMPUTER_USE_CHECK_KEY] = json!(rev);
    }
    // `Slots` (P4-10): the worker's machine governor and power assertion act only while the controller says so; with
    // the flag off the answer is as before.
    if state.controller.config().flags.on(kordlet_types::Flag::Slots) {
        answer["slots"] = json!(true);
    }
    Ok(json_reply(StatusCode::OK, &answer))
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
    // `TokenDeltas`: without the flag the route has nothing to serve (a worker then stops posting a job's deltas).
    if !state.controller.config().flags.on(kordlet_types::Flag::TokenDeltas) {
        return Err(ApiError::NotFound);
    }
    // Ephemeral: fanned out from memory, never journaled (`v2::stream`). One body is one attempt's: the worker holds
    // that step's live lease with this token at this attempt, as every other lease route checks, so a worker cannot
    // write into another card's live view, nor a former attempt's into the current one.
    let attempt = body
        .get("attempt")
        .and_then(Value::as_i64)
        .ok_or_else(|| ApiError::BadRequest("attempt is required".into()))?;
    let token = body
        .get("lease_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ApiError::BadRequest("lease_token is required".into()))?;
    let deltas = body
        .get("deltas")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let step = deltas
        .first()
        .and_then(|d| d.get("step_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    if deltas
        .iter()
        .any(|d| d.get("step_id").and_then(Value::as_str) != Some(step.as_str()))
    {
        return Err(ApiError::BadRequest("A deltas body is one step's".into()));
    }
    let (live, now) = (state.controller.live(), state.auth.now());
    let worker = id.clone();
    let accepted = tokio::task::spawn_blocking(move || -> Result<usize, ApiError> {
        if step.is_empty() {
            return Ok(0);
        }
        let held = kordlet_domain::lease::check(&*live, &worker, &step, &token, now, false)?;
        if held.attempt() != attempt {
            return Err(ApiError::Conflict("The attempt is not the step's current one".into()));
        }
        Ok(super::stream::accept(&worker, &body, &|s| s == step))
    })
    .await
    .map_err(|_| ApiError::Internal)??;
    Ok(json_reply(
        StatusCode::ACCEPTED,
        &json!({"ok": true, "accepted": accepted}),
    ))
}

/// What every replay attempt route checks before anything else: the worker holds the step's live lease with this
/// token (v1's own check of a worker's request), the step is a replay attempt at that attempt, the lease's own
/// deadline has not passed (a partition grace does not count), and what dispatch required still holds (custody
/// isolated, the worker's attestation fresh). Answers the step and the lease's deadline. Blocking: it reads the
/// journal.
fn held_replay(
    live: &kordlet_controller::LiveState,
    config: &kordlet_controller::Config,
    id: &str,
    step: &str,
    token: &str,
    attempt: i64,
    now: kordlet_types::TsUs,
) -> Result<(kordlet_domain::entities::step::Step, i64), ApiError> {
    let held = kordlet_domain::lease::check(live, id, step, token, now, false)?;
    if held.stage() != REPLAY_STAGE {
        return Err(ApiError::Forbidden("The step is not a replay attempt".into()));
    }
    if held.attempt() != attempt {
        return Err(ApiError::Conflict("The attempt is not the step's current one".into()));
    }
    let deadline = kordlet_domain::lease::deadline_us(live, &held);
    if deadline <= now.0 {
        return Err(ApiError::Conflict("The lease's deadline has passed".into()));
    }
    kordlet_domain::sched::eligible::replay_allows(live, id, now)
        .map_err(|why| ApiError::Forbidden(format!("The worker may not run replays now: {why}")))?;
    // A replay on the worker's own login: the worker must still be one model calls may run on, as dispatch required.
    let doc = held.to_v1();
    if kordlet_types::model_call::login_replay(&doc) {
        kordlet_domain::model_call::replay_worker(live, &config.domain, &doc, id, now)
            .map_err(|why| ApiError::Forbidden(format!("The worker may not run replays on its login now: {why}")))?;
    }
    Ok((held, deadline))
}

/// Whether the replay attempt `held` runs on the worker's own login.
fn on_login(held: &kordlet_domain::entities::step::Step) -> bool {
    kordlet_types::model_call::login_replay(&held.to_v1())
}

/// The attempt, lease token and replicate of a replay attempt request (`replicate` 0 when it names none).
fn attempt_request(req: &Value) -> Result<(i64, String, u32), ApiError> {
    let attempt = req
        .get("attempt")
        .and_then(Value::as_i64)
        .ok_or_else(|| ApiError::BadRequest("attempt is required".into()))?;
    let Some(token) = req.get("lease_token").and_then(Value::as_str).map(str::to_string) else {
        return Err(ApiError::Forbidden("Job lease does not belong to worker".into()));
    };
    let replicate = match req.get("replicate") {
        None | Some(Value::Null) => 0,
        Some(r) => r
            .as_u64()
            .and_then(|r| u32::try_from(r).ok())
            .ok_or_else(|| ApiError::BadRequest("replicate is a replicate number".into()))?,
    };
    Ok((attempt, token, replicate))
}

/// Journals a mark on `replicate` of the replay attempt (`system::Cmd::RecordReplayGate`, as the controller's custody
/// actor): the domain decides it in the one writer, so an oracle is released once whatever races or restarts.
async fn record_gate(
    state: &AppState,
    step: &str,
    attempt: i64,
    replicate: u32,
    mark: kordlet_domain::command::system::GateMark,
) -> Result<(), ApiError> {
    use kordlet_domain::command::system::{CUSTODY_ACTOR, Cmd};
    let cmd = Cmd::RecordReplayGate {
        step_id: step.to_string(),
        attempt,
        replicate,
        mark,
    };
    let sub = Submission::new(Command::System(cmd), Actor::new(CUSTODY_ACTOR));
    match state.controller.submit(sub).await? {
        Reply::RejectedAfterCommit(r) => Err(r.into()),
        _ => Ok(()),
    }
}

async fn post_model_turn(
    State(state): State<AppState>,
    caller: Identity,
    Path((id, step)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    if body.len() > MAX_TURN_BYTES {
        return Err(ApiError::BadRequest(format!(
            "A model turn is at most {MAX_TURN_BYTES} bytes"
        )));
    }
    let req: Value = serde_json::from_slice(&body).map_err(|_| ApiError::BadRequest("The turn is not JSON".into()))?;
    let (attempt, token, replicate) = attempt_request(&req)?;
    // A turn of an API-loop production step the worker holds goes through the production relay; anything else (a
    // replay, a step it does not hold) is checked below exactly as a replay's turn.
    let production = {
        let (live, now, id, step, token) = (
            state.controller.live(),
            state.auth.now(),
            id.clone(),
            step.clone(),
            token.clone(),
        );
        tokio::task::spawn_blocking(move || {
            kordlet_domain::lease::check(&*live, &id, &step, &token, now, false).is_ok_and(|held| {
                held.stage() != REPLAY_STAGE && kordlet_domain::command::system::brokered_step(&held.to_v1())
            })
        })
        .await
        .map_err(|_| ApiError::Internal)?
    };
    if production {
        return post_production_turn(state, id, step, attempt, token, req).await;
    }
    let turns = state.services.model_turns.clone().ok_or(ApiError::NotFound)?;
    let turn = req
        .get("body")
        .filter(|b| b.is_object())
        .cloned()
        .ok_or_else(|| ApiError::BadRequest("body is required".into()))?;
    let (live, now, wait) = (state.controller.live(), state.auth.now(), turns.wait);
    let cfg = state.controller.config();
    let checked = {
        let (live, cfg, id, step, token, ready) = (
            live.clone(),
            cfg.clone(),
            id.clone(),
            step.clone(),
            token.clone(),
            turns.ready.clone(),
        );
        tokio::task::spawn_blocking(move || -> Result<bool, ApiError> {
            // The custody fact is read from the journal, here off the async threads.
            if !ready() {
                return Err(ApiError::NotFound);
            }
            let (held, _) = held_replay(&live, &cfg, &id, &step, &token, attempt, now)?;
            // A replay on the worker's own login runs its sessions there: no turn of it is relayed to custody.
            if on_login(&held) {
                return Err(ApiError::Forbidden(
                    "A replay on the worker's login relays no model turns".into(),
                ));
            }
            // The replicate's journaled marks: in order, one at a time, not once ended, and none once an oracle of
            // the attempt is out.
            let doc = held.to_v1();
            let marks = kordlet_domain::command::system::GateMarks::of(&doc, attempt);
            marks.turn_allowed(replicate, kordlet_domain::command::system::replicates_of(&doc))?;
            Ok(!marks.started.contains(&replicate))
        })
    };
    let starts = checked.await.map_err(|_| ApiError::Internal)??;
    if starts {
        // The replicate's first turn: journaled (and decided again in the writer) before anything is relayed.
        record_gate(
            &state,
            &step,
            attempt,
            replicate,
            kordlet_domain::command::system::GateMark::Started,
        )
        .await?;
    }
    let relayed = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let (held, deadline) = held_replay(&live, &cfg, &id, &step, &token, attempt, now)?;
        if on_login(&held) {
            return Err(ApiError::Forbidden(
                "A replay on the worker's login relays no model turns".into(),
            ));
        }
        let doc = held.to_v1();
        kordlet_domain::command::system::GateMarks::of(&doc, attempt)
            .turn_allowed(replicate, kordlet_domain::command::system::replicates_of(&doc))?;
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
        (turns.relay)(&attempt, replicate, &turn, wait)
            .map_err(|_| ApiError::Conflict("The model turn could not be relayed".into()))
    });
    let answer = tokio::time::timeout(wait + Duration::from_secs(5), relayed)
        .await
        .map_err(|_| ApiError::Conflict("The model turn took longer than its timeout".into()))?
        .map_err(|_| ApiError::Internal)??;
    Ok(json_reply(StatusCode::OK, &answer))
}

/// A refusal the worker shows as the turn's error, in plain words naming the owner action: the broker's own answer
/// shape, `{"ok": false, "error"}`.
fn broker_refusal(why: &str) -> Response {
    json_reply(StatusCode::OK, &json!({"ok": false, "error": why}))
}

/// One model turn of an API-loop production step (P5-04): the worker holds the step's live lease with this token at
/// this attempt and before the lease's own deadline, and the turn names the custody provider its enrollment names
/// (`provider`). The controller's custody sessions open the attempt's session through that provider's production terms
/// (custody isolated, the caps, the turn budget) and relay the turn to the custody process
/// (`kordlet_controller::fx_sessions::FxSessions::production_turn`), one turn per attempt and a few per worker in
/// flight, giving up at the route's wait or the lease's deadline. A refusal before anything reached the custody
/// process is answered as the broker answers one, `{"ok": false, "error"}`, so the worker's session ends with the
/// reason; no key and no provider address ever reach the worker.
async fn post_production_turn(
    state: AppState,
    id: String,
    step: String,
    attempt: i64,
    token: String,
    req: Value,
) -> Result<Response, ApiError> {
    let turn = req
        .get("body")
        .filter(|b| b.is_object())
        .cloned()
        .ok_or_else(|| ApiError::BadRequest("body is required".into()))?;
    let provider = req
        .get("provider")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty() && p.len() <= 128)
        .map(str::to_string)
        .ok_or_else(|| ApiError::BadRequest("provider names the custody provider of the worker's enrollment".into()))?;
    let (Some(turns), Some(sessions)) = (state.services.model_turns.clone(), fx_sessions(&state)) else {
        return Ok(broker_refusal(kordlet_controller::fx_sessions::NO_CUSTODY_REFUSAL));
    };
    let (live, now, wait) = (state.controller.live(), state.auth.now(), turns.wait);
    // The whole turn, its session's open included, fits in the wait counted from here: a turn the route stopped
    // waiting for is not sent to the custody process afterwards.
    let started = Instant::now();
    let relayed = tokio::task::spawn_blocking(move || -> Result<Result<Value, String>, ApiError> {
        let held = kordlet_domain::lease::check(&*live, &id, &step, &token, now, false)?;
        if !kordlet_domain::command::system::brokered_step(&held.to_v1()) {
            return Err(ApiError::Forbidden(
                "The step is not an API-loop production step".into(),
            ));
        }
        if held.attempt() != attempt {
            return Err(ApiError::Conflict("The attempt is not the step's current one".into()));
        }
        let deadline = kordlet_domain::lease::deadline_us(&*live, &held);
        if deadline <= now.0 {
            return Err(ApiError::Conflict("The lease's deadline has passed".into()));
        }
        let left = Duration::from_micros(u64::try_from(deadline - now.0).unwrap_or(0));
        let wait = wait.min(left);
        let _slot = turns.begin(&id, &step, attempt).map_err(|busy| match busy {
            Busy::Attempt => ApiError::Conflict("The attempt has a model turn in flight".into()),
            Busy::Worker => ApiError::RateLimited("The worker has as many model turns in flight as it may".into()),
        })?;
        let at = kordlet_types::link::AttemptRef { step_id: step, attempt };
        Ok(sessions.production_turn(&at, &provider, &turn, wait.saturating_sub(started.elapsed())))
    });
    let answer = tokio::time::timeout(wait + Duration::from_secs(5), relayed)
        .await
        .map_err(|_| ApiError::Conflict("The model turn took longer than its timeout".into()))?
        .map_err(|_| ApiError::Internal)??;
    Ok(match answer {
        Ok(answer) => json_reply(StatusCode::OK, &answer),
        Err(why) => broker_refusal(&why),
    })
}

/// `POST .../broker-ready` `{provider, model}`: whether this controller could broker production turns of `model`
/// through custody provider `provider` now, checked without a model turn (no key is lent before a step is claimed):
/// `{"ok": true}`, or `{"ok": false, "error"}` naming the owner action (custody not isolated, no custody process, no
/// production terms, a model off the allowlist, the custody process not answering). A worker attests its brokered
/// `api-loop` route with it.
async fn post_broker_ready(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(req): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    let text = |k: &str| {
        req.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty() && v.len() <= 200)
            .map(str::to_string)
            .ok_or_else(|| ApiError::BadRequest(format!("{k} is required")))
    };
    let (provider, model) = (text("provider")?, text("model")?);
    let (Some(turns), Some(sessions)) = (state.services.model_turns.as_ref(), fx_sessions(&state)) else {
        return Ok(broker_refusal(kordlet_controller::fx_sessions::NO_CUSTODY_REFUSAL));
    };
    // An answer says which providers and models this controller brokers: a worker asks a few times a minute at most.
    if !turns.ready_check(&id, Instant::now()) {
        return Err(ApiError::RateLimited(
            "The worker checked its brokered route too often; try again in a minute".into(),
        ));
    }
    let ready = tokio::task::spawn_blocking(move || sessions.production_ready(&provider, &model))
        .await
        .map_err(|_| ApiError::Internal)?;
    Ok(match ready {
        Ok(()) => json_reply(StatusCode::OK, &json!({"ok": true})),
        Err(why) => broker_refusal(&why),
    })
}
/// The custody sessions of this controller, when it has a custody process.
fn fx_sessions(state: &AppState) -> Option<Arc<kordlet_controller::fx_sessions::FxSessions>> {
    state
        .controller
        .service_state("fx_sessions")
        .and_then(|s| s.downcast::<kordlet_controller::fx_sessions::FxSessions>().ok())
}

/// `POST .../attempts/<step>/replay-case` `{attempt, lease_token}`: what the attempt's session needs of its hidden
/// case, to the worker that holds its lease: the brief, the base commit, the time memory is read as of, and the
/// accepted commit (the runner checks that the candidate's repository does not hold it; the session never sees it).
/// Never the case's id or card: the worker names the case by the step's id.
async fn post_replay_case(
    State(state): State<AppState>,
    caller: Identity,
    Path((id, step)): Path<(String, String)>,
    axum::Json(req): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    let (attempt, token, _) = attempt_request(&req)?;
    let (live, cfg, now) = (state.controller.live(), state.controller.config(), state.auth.now());
    let cas = state.controller.journal().cas();
    let answer = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let (held, _) = held_replay(&live, &cfg, &id, &step, &token, attempt, now)?;
        let hidden = kordlet_controller::admin_sock::hidden_of(&cas, &held.to_v1())
            .map_err(|_| ApiError::Conflict("The controller does not hold the replay's case".into()))?;
        let c = &hidden.case;
        Ok(
            json!({"ok": true, "case": {"case_id": step, "brief": c["brief"], "base_commit": c["base_commit"],
            "accepted_commit": c["accepted_commit"], "base_time_us": c["base_time_us"]}}),
        )
    })
    .await
    .map_err(|_| ApiError::Internal)??;
    Ok(json_reply(StatusCode::OK, &answer))
}

/// `POST .../attempts/<step>/session-ended` `{attempt, lease_token, replicate, workspace_destroyed}`: the worker
/// reports that a replicate's session ended, and then that its workspace is destroyed. The first report ends the
/// attempt's custody session at once (`FxSessions::end_replicate`: the replicate's settled usage is kept) and refuses
/// any further turn of that replicate.
async fn post_session_ended(
    State(state): State<AppState>,
    caller: Identity,
    Path((id, step)): Path<(String, String)>,
    axum::Json(req): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    let (attempt, token, replicate) = attempt_request(&req)?;
    let destroyed = req.get("workspace_destroyed").and_then(Value::as_bool).unwrap_or(false);
    let (live, cfg, now) = (state.controller.live(), state.controller.config(), state.auth.now());
    let checked = {
        let (id, step, token) = (id.clone(), step.clone(), token.clone());
        tokio::task::spawn_blocking(move || {
            held_replay(&live, &cfg, &id, &step, &token, attempt, now).map(|(held, _)| on_login(&held))
        })
    };
    let login = checked.await.map_err(|_| ApiError::Internal)??;
    use kordlet_domain::command::system::GateMark;
    let mark = if destroyed {
        GateMark::Destroyed
    } else {
        GateMark::Ended
    };
    record_gate(&state, &step, attempt, replicate, mark).await?;
    // Ended once, also when the report is sent again: the custody process keeps the replicate's usage. A replay on
    // the worker's login has no custody session.
    if !login && let Some(sessions) = fx_sessions(&state) {
        let attempt = kordlet_types::link::AttemptRef { step_id: step, attempt };
        tokio::task::spawn_blocking(move || sessions.end_replicate(&attempt, replicate))
            .await
            .map_err(|_| ApiError::Internal)?;
    }
    Ok(json_reply(StatusCode::OK, &json!({"ok": true})))
}

/// `POST .../attempts/<step>/session-started` `{attempt, lease_token, replicate}`: a replay on the worker's own login
/// is about to start `replicate`'s session (it relays no turn whose first would mark it). Journaled as the replicate's
/// start before the worker runs anything (`system::Cmd::RecordReplayGate`), so replicates start in order, one at a time,
/// and none once an oracle of the attempt is out, as with relayed turns. Refused (403) for a custody replay.
async fn post_session_started(
    State(state): State<AppState>,
    caller: Identity,
    Path((id, step)): Path<(String, String)>,
    axum::Json(req): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    let (attempt, token, replicate) = attempt_request(&req)?;
    let (live, cfg, now) = (state.controller.live(), state.controller.config(), state.auth.now());
    let checked = {
        let (id, step, token) = (id.clone(), step.clone(), token.clone());
        tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
            let (held, _) = held_replay(&live, &cfg, &id, &step, &token, attempt, now)?;
            if !on_login(&held) {
                return Err(ApiError::Forbidden(
                    "A custody replay's session starts with its first relayed turn".into(),
                ));
            }
            let doc = held.to_v1();
            kordlet_domain::command::system::GateMarks::of(&doc, attempt)
                .turn_allowed(replicate, kordlet_domain::command::system::replicates_of(&doc))?;
            Ok(())
        })
    };
    checked.await.map_err(|_| ApiError::Internal)??;
    record_gate(
        &state,
        &step,
        attempt,
        replicate,
        kordlet_domain::command::system::GateMark::Started,
    )
    .await?;
    Ok(json_reply(StatusCode::OK, &json!({"ok": true})))
}

/// `POST .../attempts/<step>/oracle` `{attempt, lease_token, replicate}`: the replicate's oracle
/// (`kordlet_types::link::ReplayOracle`), once, to the worker that holds the attempt's lease, and only after it reported
/// the replicate's session ended and its workspace destroyed (409 before that, and after the oracle went out).
async fn post_oracle(
    State(state): State<AppState>,
    caller: Identity,
    Path((id, step)): Path<(String, String)>,
    axum::Json(req): axum::Json<Value>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    hub(&state)?;
    let (attempt, token, replicate) = attempt_request(&req)?;
    let (live, cfg, now) = (state.controller.live(), state.controller.config(), state.auth.now());
    let cas = state.controller.journal().cas();
    let read = {
        let (id, step, token) = (id.clone(), step.clone(), token.clone());
        tokio::task::spawn_blocking(move || -> Result<(kordlet_types::link::ReplayOracle, bool), ApiError> {
            let (held, _) = held_replay(&live, &cfg, &id, &step, &token, attempt, now)?;
            let doc = held.to_v1();
            // Checked before the attempt is closed to turns; the writer decides it again.
            if replicate >= kordlet_domain::command::system::replicates_of(&doc) {
                return Err(ApiError::BadRequest("The replicate is not one of the replay's".into()));
            }
            kordlet_domain::command::system::GateMarks::of(&doc, attempt).may_release(replicate)?;
            let hidden = kordlet_controller::admin_sock::hidden_of(&cas, &doc)
                .map_err(|_| ApiError::Conflict("The controller does not hold the replay's oracle".into()))?;
            Ok((hidden.oracle, on_login(&held)))
        })
    };
    let (oracle, login) = read.await.map_err(|_| ApiError::Internal)??;
    // The attempt is closed to turns before its oracle goes out, under the lock the relay's session check takes, so a
    // turn that passed the route's checks just before cannot run alongside it; one in flight now refuses the release.
    // A replay on the worker's login has no custody session to close: its marks alone order it.
    if !login && let Some(sessions) = fx_sessions(&state) {
        let at = kordlet_types::link::AttemptRef {
            step_id: step.clone(),
            attempt,
        };
        tokio::task::spawn_blocking(move || sessions.close_attempt(&at))
            .await
            .map_err(|_| ApiError::Internal)?;
    }
    if state
        .services
        .model_turns
        .as_ref()
        .is_some_and(|t| t.in_flight(&step, attempt))
    {
        return Err(ApiError::Conflict("A model turn of the attempt is in flight".into()));
    }
    // Released in the journal before it is answered: a second ask, also after a restart, is refused (409).
    record_gate(
        &state,
        &step,
        attempt,
        replicate,
        kordlet_domain::command::system::GateMark::Released,
    )
    .await?;
    Ok(json_reply(
        StatusCode::OK,
        &json!({"ok": true, "oracle": oracle.to_json()}),
    ))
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
        .route("/api/v2/workers/{id}/broker-ready", post(post_broker_ready))
        .route(
            "/api/v2/workers/{id}/attempts/{step}/replay-case",
            post(post_replay_case),
        )
        .route(
            "/api/v2/workers/{id}/attempts/{step}/session-started",
            post(post_session_started),
        )
        .route(
            "/api/v2/workers/{id}/attempts/{step}/session-ended",
            post(post_session_ended),
        )
        .route("/api/v2/workers/{id}/attempts/{step}/oracle", post(post_oracle))
        .route("/api/v2/workers/{id}/kits/{hash}", get(get_kit))
}

/// `GET /api/v2/workers/<id>/kits/<hash>`: a kit this worker's leased attempt runs on.
async fn get_kit(
    State(state): State<AppState>,
    caller: Identity,
    Path((id, hash)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    use kordlet_controller::link_svc::{KitRefusal, worker_kit};
    require_worker(&caller, &id)?;
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ApiError::NotFound);
    }
    let (handle, now) = (state.controller.clone(), state.auth.now());
    let answer = tokio::task::spawn_blocking(move || worker_kit(&handle, &id, &hash, now))
        .await
        .map_err(|_| ApiError::Internal)?;
    match answer {
        Ok(kit) => Ok(json_reply(StatusCode::OK, &kit)),
        Err(KitRefusal::NotLeased) => Err(ApiError::NotFound),
        Err(KitRefusal::Unavailable(why)) => Err(ApiError::Conflict(why)),
        Err(KitRefusal::TooLarge) => Err(ApiError::Conflict("the kit is larger than a worker may be sent".into())),
    }
}
