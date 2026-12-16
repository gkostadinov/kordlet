//! `GET /api/v2/machines`: every worker and enrolled node with what mission control's Machines view shows (BUILD_PLAN
//! P10-04): its status (`enabled`, `disabled`, `revoked`, or `pending` before its worker registers), whether it is
//! online, its total slots per class, the harnesses it runs and the permission mode each runs in, so a machine
//! whose agents run without permission checks carries a visible badge. Owner only.
//!
//! With `Slots` on, `slots` are the counts the scheduler places work by: the worker's own, else what its last beat
//! reported (`command::link::MACHINE`), and the answer adds `in_use` (its running steps per class) and `closed` (each
//! class its governor closed, with why, as the beats or its document say). With `Slots` off the answer is unchanged.
//!
//! `computer_use` (COMPUTER-USE-01) is what each advertised harness can do on the machine, as its worker's last report
//! reads now: `{"<harness>": {"level": "desktop" | "browser" | "none", "reason", "verified_at", "checked_at"}}`, times
//! in Unix seconds or null. Only a passed check gives a level: a harness with no report is none ("Not checked yet"),
//! and a malformed report, or a passed check older than 36 hours, reads as none with its reason. `computer_use_check`
//! is `{"requested_at": <Unix s> | null, "pending": bool}`: the owner's last "Check again" request
//! (`POST /api/v2/machines/<id>/computer-use-check`) and whether the worker has yet to handle it. A node that has not
//! registered has `computer_use` `{}`.
//!
//! `routes` are the routes the node attested (P5-01, journaled with `QuotaDispatch`), keyed
//! `account|provider|model|effort`, each with whether it is eligible and why not; `null` when it never attested any,
//! rather than an empty list.
//!
//! `screen` (SCREEN-GUARD-01) is the machine's screen as its worker's last beat reported it and the owner set it:
//! [`screen_json`]. The worker reads the owner's settings for its own screen with `GET /api/v2/workers/<id>/screen`
//! ([`get_worker_screen`]).
//!
//! `apps` (COMPUTER-USE-REQUEST-01) is the owner's app allow-list for the machine (`POST /api/v2/machines/<id>/apps`;
//! an app approval is decided with `POST /api/v2/machines/<id>/apps/decide`), and `computer_use_settle` how its
//! worker settles a step's computer-use request per agent (`{}` for an older worker). The worker reads its
//! allow-list with `GET /api/v2/workers/<id>/apps`, settles a claimed step with `POST
//! /api/v2/workers/<id>/computer-use/settle` and records what a session declined with `POST
//! /api/v2/workers/<id>/computer-use/notes`.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use http::{HeaderMap, StatusCode};
use kordlet_domain::View;
use kordlet_domain::sched::lanes::{SlotClass, governor_closed, node_doc, slot_of, slots_of};
use kordlet_types::{Flag, Flags};
use serde_json::{Map, Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// Permission modes that skip the agent's own checks.
pub const BYPASS_MODES: [&str; 2] = ["bypass_permissions", "full_access"];

/// The title the Machines view shows for the card a screen report names: the run's `title`, else the first line of its
/// `idea`, else the run id.
fn card_title(view: &dyn View, run_id: &str) -> String {
    let run = view.run(run_id).map(|r| r.to_v1()).unwrap_or(Value::Null);
    let text = |k: &str| {
        run.get(k)
            .and_then(Value::as_str)
            .and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty()))
            .map(str::to_string)
    };
    text("title")
        .or_else(|| text("idea"))
        .unwrap_or_else(|| run_id.to_string())
}

/// A machine's `screen` (SCREEN-GUARD-01): `{"state", "card", "lent", "lent_until", "idle_threshold_s", "idle_s",
/// "display", "reported_at"}`. `state` is, in order: `unknown` for a machine offline or without a fresh report;
/// `locked`; `in_use` (with `card` `{run_id, job_id, title}` of the session holding the screen); `lent` while the
/// owner's lend holds; `owner_active`; `free`; else `unknown`. `lent`, `lent_until` (wall seconds, null until taken
/// back) and `idle_threshold_s` are the owner's settings; `idle_s`, `display` and `reported_at` the last report's.
pub fn screen_json(
    view: &dyn View,
    config: &kordlet_domain::config::Config,
    now: kordlet_types::TsUs,
    id: &str,
    online: bool,
) -> Value {
    use kordlet_domain::command::system::{screen_lend, screen_report, screen_threshold_s};
    let report = screen_report(view, config, id, now).filter(|_| online);
    let lend = screen_lend(view, id, now);
    let reported = |k: &str| report.as_ref().and_then(|r| r.get(k)).cloned().unwrap_or(Value::Null);
    let mut card = Value::Null;
    let state = match report.as_ref().and_then(|r| r.get("state")).and_then(Value::as_str) {
        None => "unknown",
        Some("locked") => "locked",
        Some("in_use") => {
            let job_id = reported("job_id");
            let run_id = match reported("run_id") {
                Value::String(r) => Some(r),
                _ => job_id
                    .as_str()
                    .and_then(|j| view.step(j))
                    .map(|s| s.run_id().to_string()),
            };
            if let Some(run_id) = run_id {
                card = json!({"run_id": run_id, "job_id": job_id, "title": card_title(view, &run_id)});
            }
            "in_use"
        }
        Some(_) if lend.is_some() => "lent",
        Some("owner_active") => "owner_active",
        Some("free") => "free",
        Some(_) => "unknown",
    };
    json!({
        "state": state,
        "card": card,
        "lent": lend.is_some(),
        "lent_until": lend.flatten().map(|u| u as f64 / 1e6),
        "idle_threshold_s": screen_threshold_s(view, id),
        "idle_s": reported("idle_s"),
        "display": reported("display"),
        "reported_at": report.as_ref().and_then(|r| r.get("at")).and_then(Value::as_i64).map(|at| at as f64 / 1e6),
    })
}

/// One worker as the view answers it.
pub fn machine_json(
    view: &dyn View,
    config: &kordlet_domain::config::Config,
    flags: &Flags,
    now: kordlet_types::TsUs,
    doc: &Value,
) -> Value {
    let id = doc.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let harnesses: Vec<String> = doc
        .get("harnesses")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    // A harness the controller has no settings for, or settings it cannot read, is `unknown`: never a claim either
    // way about its checks. omp and Paseo run with the worker's own settings: the mode it reported, else their
    // default, full access.
    let mut modes = Map::new();
    for h in &harnesses {
        let mode = if kordlet_domain::exec_settings::HARNESS_NAMES.contains(&h.as_str()) {
            kordlet_domain::exec_settings::effective_profile(view, &id, h)
                .ok()
                .and_then(|p| p.get("permission_mode").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "unknown".to_string())
        } else if let Some(mode) = kordlet_domain::exec_settings::unprofiled_mode(doc, h) {
            mode
        } else {
            "unknown".to_string()
        };
        modes.insert(h.clone(), json!(mode));
    }
    // RUN-MODE-01: the machine's run mode, the owner's override or what its worker's configuration says, decides the
    // badge; a worker that says nothing (an older one) is badged by the permission modes its harnesses run in.
    let run_mode = kordlet_domain::command::system::machine_run_mode(view, &id, doc);
    let bypass = match run_mode {
        Some((mode, _)) => mode == "bypass",
        None => modes
            .values()
            .any(|m| m.as_str().is_some_and(|m| BYPASS_MODES.contains(&m))),
    };
    // `Slots`: the document the scheduler reads, with what the worker's last beat said about its machine.
    let slotted = flags.on(Flag::Slots);
    let sched_doc = if slotted {
        kordlet_domain::entities::worker::Worker::from_v1(doc)
            .ok()
            .map_or_else(|| doc.clone(), |w| node_doc(view, &w))
    } else {
        doc.clone()
    };
    let slots = slots_of(&sched_doc);
    let mut slot_map = Map::new();
    for class in SlotClass::ALL {
        slot_map.insert(class.as_str().into(), json!(slots.get(&class).copied().unwrap_or(0)));
    }
    // An enrolled node's own record decides whether it may take work at all: a revoked or disabled one is never
    // shown online, however fresh its heartbeat.
    let node = view.node(&id).map(|n| n.to_v1());
    let flag = |k: &str| node.as_ref().and_then(|n| n.get(k)).and_then(Value::as_bool);
    let status = if flag("revoked") == Some(true) {
        "revoked"
    } else if flag("enabled") == Some(false) {
        "disabled"
    } else if doc.get("harnesses").is_none() {
        "pending"
    } else {
        "enabled"
    };
    let online = status == "enabled" && kordlet_domain::projects::is_fresh(view, config, now, &id);
    // COMPUTER-USE-01: per advertised harness, read at the controller's now; a request is pending while it is fresh
    // and above the revision the worker reports handled.
    let computer_use = kordlet_domain::worker_reg::computer_use_view(doc, now.0 / 1_000_000);
    let request = kordlet_domain::command::system::computer_use_request(view, &id);
    let handled = doc
        .get(kordlet_domain::command::system::COMPUTER_USE_HANDLED)
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let computer_use_check = json!({
        "requested_at": request.map(|(_, at)| at / 1_000_000),
        "pending": kordlet_domain::command::system::pending_computer_use_check(view, &id, handled, now).is_some(),
    });
    let mut answer = json!({
        "id": id,
        "machine": doc.get("machine").and_then(Value::as_str).unwrap_or(&id),
        "status": status,
        "online": online,
        "version": doc.get("version").and_then(Value::as_str),
        "harnesses": harnesses,
        "permission_modes": modes,
        "bypass": bypass,
        // RUN-MODE-01: `bypass` or `system` (null when the worker says nothing), where it comes from (`owner` or
        // `worker`), the owner's override (null when none) and the mode the worker's configuration names.
        "run_mode": run_mode.map(|m| m.0),
        "run_mode_source": run_mode.map(|m| m.1),
        "run_mode_override": kordlet_domain::command::system::owner_run_mode(view, &id),
        "configured_run_mode": doc.get("run_mode").and_then(Value::as_str),
        // SCREEN-GUARD-01: the machine's screen, as its worker reports it and the owner set it.
        "screen": screen_json(view, config, now, &id, online),
        "slots": slot_map,
        "computer_use": computer_use,
        "computer_use_check": computer_use_check,
        // COMPUTER-USE-REQUEST-01: the owner's app allow-list for the machine, and how its worker settles computer-use
        // requests per agent (`{}` for an older worker, which never receives a computer-use step).
        "apps": kordlet_domain::command::system::machine_apps(view, &id),
        "computer_use_settle": doc
            .get(kordlet_types::link::COMPUTER_USE_SETTLE_KEY)
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
        "projects": doc.get("projects").cloned().unwrap_or_else(|| json!([])),
        // P5-01: the routes the node attested (`node.route_attested`, journaled with `QuotaDispatch`), by
        // `account|provider|model|effort`; null when it never attested any.
        "routes": node
            .as_ref()
            .and_then(|n| n.get("routes"))
            .filter(|r| r.as_object().is_some_and(|m| !m.is_empty()))
            .cloned()
            .unwrap_or(Value::Null),
    });
    if slotted {
        let mut in_use: Map<String, Value> = SlotClass::ALL.iter().map(|c| (c.as_str().into(), json!(0))).collect();
        for step in view.running_steps() {
            let step = step.to_v1();
            if step.get("worker_id").and_then(Value::as_str) == Some(id.as_str())
                && let Some(n) = in_use.get_mut(slot_of(&step).as_str())
            {
                *n = json!(n.as_u64().unwrap_or(0) + 1);
            }
        }
        let closed: Map<String, Value> = SlotClass::ALL
            .into_iter()
            .filter_map(|c| governor_closed(&sched_doc, c).map(|why| (c.as_str().to_string(), json!(why))))
            .collect();
        answer["in_use"] = Value::Object(in_use);
        answer["closed"] = Value::Object(closed);
    }
    answer
}

async fn get_machines(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let (live, config) = (state.controller.live(), state.controller.config());
    let now = state.auth.now();
    let pool = state.journal.readers();
    let items = tokio::task::spawn_blocking(move || {
        let enrolled = pool
            .entities_of(kordlet_domain::entities::node::KIND)
            .unwrap_or_default();
        let mut docs: Vec<Value> = live.workers().iter().map(|w| w.to_v1()).collect();
        // An enrolled node that has not registered a worker yet is listed too, as pending.
        let known: std::collections::BTreeSet<String> = docs
            .iter()
            .filter_map(|d| d.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        for node in enrolled {
            let n = node.doc;
            let id = n.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            if !id.is_empty() && !known.contains(&id) {
                docs.push(
                    json!({"id": id, "machine": n.get("machine").cloned().unwrap_or(json!(id)),
                    "projects": n.get("projects").cloned().unwrap_or(json!([]))}),
                );
            }
        }
        docs.sort_by(|a, b| {
            a.get("id")
                .and_then(Value::as_str)
                .cmp(&b.get("id").and_then(Value::as_str))
        });
        docs.iter()
            .map(|d| machine_json(&*live, &config.domain, &config.flags, now, d))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// `POST /api/v2/machines/<worker id>/replay-owner` `{"uid": <number> | null}`: the owner records (or forgets) their
/// login uid on that enrolled worker's host, which no replay worker there may run as
/// (`kordlet_domain::sched::eligible::REPLAY_OWNER_UIDS`). Owner only, a mutation (exact `Origin` for a browser, an
/// `Idempotency-Key`). The record is keyed by the enrolled worker id, which its credential binds: the machine name a
/// worker registers with is its own claim.
async fn post_replay_owner(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, crate::errors::V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let uid = match body.get("uid") {
        Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|u| u32::try_from(u).ok())
                .ok_or_else(|| ApiError::BadRequest("uid is a user id or null".into()))?,
        ),
        None => return Err(ApiError::BadRequest("uid is required".into()).into()),
    };
    use kordlet_domain::command::system::{Cmd, OWNER_ACTOR};
    let cmd = Cmd::SetReplayOwnerUid { worker_id: id, uid };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(OWNER_ACTOR),
        ))
        .await?;
    match reply {
        kordlet_domain::Reply::V1(answer) => Ok(json_reply(StatusCode::OK, &answer)),
        _ => Err(ApiError::Internal.into()),
    }
}

/// `POST /api/v2/machines/<worker id>/run-mode` `{"mode": "bypass" | "system" | null}` (RUN-MODE-01): the owner sets
/// how that enrolled worker's machine runs its sessions, or clears the override (null) so its configured default
/// holds. The controller sends the mode with the worker's next claim and the worker applies it from that job's
/// sessions on, without a restart. Owner only, a mutation (exact `Origin` for a browser, an `Idempotency-Key`), decided
/// as the owner's command (no worker, brain, participant or hub principal can submit it) and journaled as
/// `system.machine_run_mode`. Answers `{ok, worker_id, run_mode, override, previous}`.
async fn post_run_mode(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, crate::errors::V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let mode = match body.get("mode") {
        Some(Value::Null) => None,
        Some(Value::String(mode)) if kordlet_domain::command::system::RUN_MODES.contains(&mode.as_str()) => {
            Some(mode.clone())
        }
        Some(_) => return Err(ApiError::BadRequest("mode is \"bypass\", \"system\" or null".into()).into()),
        None => return Err(ApiError::BadRequest("mode is required".into()).into()),
    };
    use kordlet_domain::command::system::{Cmd, OWNER_ACTOR};
    let cmd = Cmd::SetMachineRunMode { worker_id: id, mode };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(OWNER_ACTOR),
        ))
        .await?;
    match reply {
        kordlet_domain::Reply::V1(answer) => Ok(json_reply(StatusCode::OK, &answer)),
        _ => Err(ApiError::Internal.into()),
    }
}

/// `POST /api/v2/machines/<worker id>/screen` (SCREEN-GUARD-01): the owner lends that enrolled worker's screen to
/// computer-use cards, `{"action": "lend", "until": <wall seconds> | null}` (null: until taken back; otherwise in the
/// future and at most 7 days ahead), takes it back, `{"action": "take_back"}`, or sets the owner idle time after
/// which the screen may be used, `{"action": "idle_threshold", "seconds": <60..=86400> | null}` (null: the default,
/// 600). The worker reads it after its next beat (`GET /api/v2/workers/<id>/screen`). A lent screen is still never used while locked, and the
/// owner's input still stops a session at once. Owner only, a mutation (exact `Origin` for a browser, an
/// `Idempotency-Key` for every client), decided as the owner's command and journaled as `system.machine_screen`.
/// The durable receipt replays the original answer without reapplying a delayed lend; key reuse for another change
/// is a conflict. Answers `{ok,
/// worker_id, screen}`, `screen` being what the worker reads next.
async fn post_screen(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, crate::errors::V2Error> {
    use kordlet_domain::command::system::{Cmd, OWNER_ACTOR, ScreenChange};
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let bad = |why: &str| -> crate::errors::V2Error { ApiError::BadRequest(why.into()).into() };
    let key = headers
        .get(kordlet_types::api::common::IDEMPOTENCY_HEADER)
        .and_then(|k| k.to_str().ok())
        .filter(|k| kordlet_types::api::common::valid_idempotency_key(k))
        .ok_or_else(|| bad("An Idempotency-Key header of 8–128 plain characters is required"))?;
    let change = match body.get("action").and_then(Value::as_str) {
        Some("lend") => ScreenChange::Lend {
            until_us: match body.get("until") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_f64()
                        .filter(|s| s.is_finite() && *s > 0.0 && *s < 1e11)
                        .map(|s| (s * 1e6) as i64)
                        .ok_or_else(|| bad("until is a time in wall-clock seconds or null"))?,
                ),
            },
        },
        Some("take_back") => ScreenChange::TakeBack,
        Some("idle_threshold") => ScreenChange::IdleThreshold {
            seconds: match body.get("seconds") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| bad("seconds is a whole number or null"))?),
            },
        },
        _ => return Err(bad("action is \"lend\", \"take_back\" or \"idle_threshold\"")),
    };
    let cmd = Cmd::SetMachineScreen {
        worker_id: id,
        change,
        key: Some(key.to_string()),
    };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(OWNER_ACTOR),
        ))
        .await?;
    match reply {
        kordlet_domain::Reply::V1(answer) => Ok(json_reply(StatusCode::OK, &answer)),
        _ => Err(ApiError::Internal.into()),
    }
}

/// `POST /api/v2/machines/<worker id>/computer-use-check` (COMPUTER-USE-01): the owner asks that enrolled worker to run
/// its computer-use checks again, the live ones included. Owner only, a mutation (exact `Origin` for a browser, an
/// `Idempotency-Key`), decided as the owner's command (no worker, brain, participant or hub principal can submit it).
/// The request reaches the worker only in the answer to its next beat (`computer_use_check`, the request's revision),
/// never by waking a conversation; it lapses after 15 minutes. Answers `{ok, worker_id, rev, requested_at}`; 404 for
/// a worker the controller does not know.
async fn post_computer_use_check(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, crate::errors::V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    use kordlet_domain::command::system::{Cmd, OWNER_ACTOR};
    let cmd = Cmd::RequestComputerUseCheck { worker_id: id };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(OWNER_ACTOR),
        ))
        .await?;
    match reply {
        kordlet_domain::Reply::V1(answer) => Ok(json_reply(StatusCode::OK, &answer)),
        _ => Err(ApiError::Internal.into()),
    }
}

/// `GET /api/v2/machines/queue` (`Slots`, P4-10): the lane scheduler's pass over the live state, so the owner sees
/// why each ready step waits. `{"slots": true, "assignments": [{step_id, worker_id, slot, lane}], "waiting":
/// [{step_id, code, detail, lifts}]}`: where each step would go now, and for every ready step left unassigned the
/// binding constraint and what would lift it. With `Slots` off the scheduler does not dispatch, so the answer is
/// `{"slots": false, "assignments": [], "waiting": []}`. Owner only.
pub fn queue_json(
    view: &dyn View,
    config: &kordlet_domain::config::Config,
    flags: &kordlet_types::Flags,
    now: kordlet_types::TsUs,
) -> Value {
    use kordlet_domain::sched::lanes::{Policy, schedule};
    if !flags.on(kordlet_types::Flag::Slots) {
        return json!({"slots": false, "assignments": [], "waiting": []});
    }
    let (assigned, explains) = schedule(view, now, config, flags, &Policy::default());
    let assignments: Vec<Value> = assigned
        .iter()
        .map(|a| {
            json!({"step_id": a.step_id, "worker_id": a.worker_id, "slot": a.slot.as_str(),
            "lane": format!("{:?}", a.lane).to_lowercase()})
        })
        .collect();
    let waiting: Vec<Value> = explains.iter().map(|e| e.to_json()).collect();
    json!({"slots": true, "assignments": assignments, "waiting": waiting})
}

async fn get_queue(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let (live, config) = (state.controller.live(), state.controller.config());
    let now = state.auth.now();
    let answer = tokio::task::spawn_blocking(move || queue_json(&*live, &config.domain, &config.flags, now))
        .await
        .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &answer))
}

/// `GET /api/v2/workers/<worker id>/screen` (SCREEN-GUARD-01): the owner's settings for that worker's own screen,
/// `{"idle_threshold_s": n, "lent": bool, "lent_until": <wall seconds> | null}`
/// (`kordlet_domain::command::system::machine_screen`), which its screen guard applies from then on. The worker reads
/// it after each beat. Only that worker's own credential may read it (the owner sees it in `GET /api/v2/machines`); it
/// changes nothing.
async fn get_worker_screen(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    if caller.role != crate::auth::identity::Role::Worker || caller.name.as_deref() != Some(id.as_str()) {
        return Err(ApiError::Forbidden("Worker credential does not match path".into()));
    }
    let answer = kordlet_domain::command::system::machine_screen(&*state.controller.live(), &id, state.auth.now());
    Ok(json_reply(StatusCode::OK, &answer))
}

/// Whether `caller` is the worker `id` itself (its own credential); the owner and every other worker are refused.
fn require_worker(caller: &Identity, id: &str) -> Result<(), ApiError> {
    if caller.role != crate::auth::identity::Role::Worker || caller.name.as_deref() != Some(id) {
        return Err(ApiError::Forbidden("Worker credential does not match path".into()));
    }
    Ok(())
}

/// The answer of a decided command, or 500 when it answered nothing.
fn v1_answer(reply: kordlet_domain::Reply) -> Result<Response, crate::errors::V2Error> {
    match reply {
        kordlet_domain::Reply::V1(answer) => Ok(json_reply(StatusCode::OK, &answer)),
        _ => Err(ApiError::Internal.into()),
    }
}

/// The idempotency key an owner mutation of an allow-list carries: required, 8–128 plain characters.
fn required_key(headers: &HeaderMap) -> Result<String, crate::errors::V2Error> {
    headers
        .get(kordlet_types::api::common::IDEMPOTENCY_HEADER)
        .and_then(|k| k.to_str().ok())
        .filter(|k| kordlet_types::api::common::valid_idempotency_key(k))
        .map(str::to_string)
        .ok_or_else(|| {
            ApiError::BadRequest("An Idempotency-Key header of 8–128 plain characters is required".into()).into()
        })
}

/// `POST /api/v2/machines/<worker id>/apps` (COMPUTER-USE-REQUEST-01) `{"action": "add" | "remove" | "set", "apps":
/// [...]}`: the owner's app allow-list for that enrolled worker's machine (macOS app names or bundle ids, at most 64).
/// An app on the list needs no approval there for any card. Owner only, a mutation (exact `Origin` for a browser, an
/// `Idempotency-Key` for every client), decided as the owner's command and journaled as `system.machine_apps` when
/// the list changed; the same key replays the first answer. Answers `{ok, worker_id, apps}`.
async fn post_apps(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, crate::errors::V2Error> {
    use kordlet_domain::command::system::{AppsChange, Cmd, OWNER_ACTOR};
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let key = required_key(&headers)?;
    let bad = |why: &str| -> crate::errors::V2Error { ApiError::BadRequest(why.into()).into() };
    if body
        .as_object()
        .is_some_and(|m| m.keys().any(|k| k != "action" && k != "apps"))
    {
        return Err(bad("The body is {\"action\", \"apps\"}"));
    }
    let apps: Vec<String> = match body.get("apps") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad("apps is a list of app names or bundle ids"))?,
        _ => return Err(bad("apps is a list of app names or bundle ids")),
    };
    let change = match body.get("action").and_then(Value::as_str) {
        Some("add") => AppsChange::Add(apps),
        Some("remove") => AppsChange::Remove(apps),
        Some("set") => AppsChange::Set(apps),
        _ => return Err(bad("action is \"add\", \"remove\" or \"set\"")),
    };
    let cmd = Cmd::SetMachineApps {
        worker_id: id,
        change,
        key: Some(key),
    };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(OWNER_ACTOR),
        ))
        .await?;
    v1_answer(reply)
}

/// `POST /api/v2/machines/<worker id>/apps/decide` (COMPUTER-USE-REQUEST-01) `{"approval_id", "accepted": bool,
/// "allow_on_machine": bool, "channel": "web" | "mobile" | "cli"}`: the owner decides an app approval of that machine
/// (Approve once, Approve and allow on this machine, Decline); allowing adds the app to the machine's allow-list in
/// the same decision. Owner only, a mutation. Answers `{id, status, apps}`.
async fn post_apps_decide(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, crate::errors::V2Error> {
    use kordlet_domain::command::system::{Cmd, OWNER_ACTOR};
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    required_key(&headers)?;
    let bad = |why: &str| -> crate::errors::V2Error { ApiError::BadRequest(why.into()).into() };
    if body.as_object().is_some_and(|m| {
        m.keys()
            .any(|k| !matches!(k.as_str(), "approval_id" | "accepted" | "allow_on_machine" | "channel"))
    }) {
        return Err(bad(
            "The body is {\"approval_id\", \"accepted\", \"allow_on_machine\", \"channel\"}",
        ));
    }
    let approval_id = body
        .get("approval_id")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| bad("approval_id is required"))?
        .to_string();
    let accepted = body
        .get("accepted")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("accepted is true or false"))?;
    let allow_on_machine = match body.get("allow_on_machine") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| bad("allow_on_machine is true or false"))?,
    };
    let channel = body
        .get("channel")
        .and_then(Value::as_str)
        .and_then(kordlet_domain::approval::Channel::parse)
        .ok_or_else(|| bad("channel is web, mobile or cli"))?;
    let doc = state
        .controller
        .live()
        .entity(kordlet_domain::entities::approval::KIND, &approval_id)
        .ok_or(ApiError::NotFound)?;
    let of_machine = doc
        .get("payload")
        .and_then(|p| p.get("params"))
        .and_then(|p| p.get("worker_id"))
        .and_then(Value::as_str)
        == Some(id.as_str());
    if !of_machine {
        return Err(ApiError::NotFound.into());
    }
    let cmd = Cmd::DecideComputerUseApp {
        approval_id,
        accepted,
        allow_on_machine,
        channel,
    };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(OWNER_ACTOR),
        ))
        .await?;
    v1_answer(reply)
}

/// `GET /api/v2/workers/<worker id>/apps` (COMPUTER-USE-REQUEST-01): the owner's app allow-list for that worker's own
/// machine, `{"apps": [...]}`. Only that worker's own credential may read it; it changes nothing.
async fn get_worker_apps(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    require_worker(&caller, &id)?;
    let apps = kordlet_domain::command::system::machine_apps(&*state.controller.live(), &id);
    Ok(json_reply(StatusCode::OK, &json!({"apps": apps})))
}

/// `POST /api/v2/workers/<worker id>/computer-use/settle` (COMPUTER-USE-REQUEST-01) `{"job_id"}`: before anything
/// starts, the worker that claimed the step learns which of its request's apps are allowed, approved, declined or
/// waiting; an app not decided yet becomes an app approval for the owner. Only that worker's own credential, for a
/// step running on it. Answers `{"status": "settled" | "waiting" | "declined", "request", "apps", "allow_list"}`.
async fn post_worker_settle(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, crate::errors::V2Error> {
    require_worker(&caller, &id)?;
    let job_id = body
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|j| !j.is_empty())
        .ok_or_else(|| ApiError::BadRequest("job_id is required".into()))?
        .to_string();
    let cmd = kordlet_domain::command::system::Cmd::SettleComputerUse {
        worker_id: id.clone(),
        job_id,
    };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(&format!("worker:{id}")),
        ))
        .await?;
    v1_answer(reply)
}

/// `POST /api/v2/workers/<worker id>/computer-use/notes` (COMPUTER-USE-REQUEST-01) `{"job_id", "notes": [{"kind": "app"
/// | "site", "name"}]}`: what a session declined because the card's request does not list it, recorded on the card.
/// Only that worker's own credential, for a step running on it; at most 8 notes per call. Answers `{ok}`.
async fn post_worker_notes(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, crate::errors::V2Error> {
    require_worker(&caller, &id)?;
    let bad = |why: &str| -> crate::errors::V2Error { ApiError::BadRequest(why.into()).into() };
    let job_id = body
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|j| !j.is_empty())
        .ok_or_else(|| bad("job_id is required"))?
        .to_string();
    let notes = body
        .get("notes")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("notes is a list of {kind, name}"))?
        .iter()
        .map(|n| {
            Some((
                n.get("kind")?.as_str()?.to_string(),
                n.get("name")?.as_str()?.to_string(),
            ))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| bad("notes is a list of {kind, name}"))?;
    let cmd = kordlet_domain::command::card::Cmd::NoteComputerUse {
        worker_id: id.clone(),
        job_id,
        notes,
    };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::Card(cmd),
            kordlet_domain::Actor::new(&format!("worker:{id}")),
        ))
        .await?;
    v1_answer(reply)
}

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new()
        .route("/api/v2/machines", get(get_machines))
        .route("/api/v2/machines/queue", get(get_queue))
        .route(
            "/api/v2/machines/{id}/replay-owner",
            axum::routing::post(post_replay_owner),
        )
        .route("/api/v2/machines/{id}/run-mode", axum::routing::post(post_run_mode))
        .route("/api/v2/machines/{id}/screen", axum::routing::post(post_screen))
        .route("/api/v2/workers/{id}/screen", get(get_worker_screen))
        .route(
            "/api/v2/machines/{id}/computer-use-check",
            axum::routing::post(post_computer_use_check),
        )
        .route("/api/v2/machines/{id}/apps", axum::routing::post(post_apps))
        .route(
            "/api/v2/machines/{id}/apps/decide",
            axum::routing::post(post_apps_decide),
        )
        .route("/api/v2/workers/{id}/apps", get(get_worker_apps))
        .route(
            "/api/v2/workers/{id}/computer-use/settle",
            axum::routing::post(post_worker_settle),
        )
        .route(
            "/api/v2/workers/{id}/computer-use/notes",
            axum::routing::post(post_worker_notes),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_domain::view::MemView;

    #[test]
    fn a_machine_running_agents_without_checks_carries_the_bypass_badge() {
        let view = MemView::default();
        let config = kordlet_domain::config::Config::default();
        let doc =
            json!({"id": "mac", "machine": "MacBook", "harnesses": ["claude", "codex"], "capacity": 2, "cores": 8});
        let m = machine_json(&view, &config, &Flags::none(), kordlet_types::TsUs(0), &doc);
        assert_eq!(m["machine"], "MacBook");
        assert_eq!(m["permission_modes"]["claude"], "bypass_permissions");
        assert_eq!(m["bypass"], true);
        assert!(m["slots"]["agent"].as_u64().is_some());
        assert!(m["routes"].is_null(), "a node that never attested has null routes");
        // P5-01: an attesting node shows its routes, with eligibility and why not.
        let mut attested = MemView::default();
        let routes = json!({"default|claude|default|default": {"eligible": false,
            "reasons": ["the micro-request failed: env.tool_missing"]}});
        attested.put(&kordlet_domain::entities::node::Node::from_v1(&json!({"id": "mac", "routes": routes})).unwrap());
        let m = machine_json(&attested, &config, &Flags::none(), kordlet_types::TsUs(0), &doc);
        assert_eq!(m["routes"], routes);
        let none = machine_json(
            &view,
            &config,
            &Flags::none(),
            kordlet_types::TsUs(0),
            &json!({"id": "w", "harnesses": []}),
        );
        assert_eq!(none["bypass"], false);
        let other = machine_json(
            &view,
            &config,
            &Flags::none(),
            kordlet_types::TsUs(0),
            &json!({"id": "g", "harnesses": ["gemini"]}),
        );
        assert_eq!(other["permission_modes"]["gemini"], "unknown");
        assert_eq!(
            other["bypass"], false,
            "a harness the controller has no settings for is no bypass claim"
        );
        let pending = machine_json(
            &view,
            &config,
            &Flags::none(),
            kordlet_types::TsUs(0),
            &json!({"id": "n"}),
        );
        assert_eq!(
            (pending["status"].as_str(), pending["online"].as_bool()),
            (Some("pending"), Some(false))
        );
    }

    // RUN-MODE-01: the machine's run mode decides the badge: the owner's override, else what the worker says; only a
    // worker that says nothing is badged by its harnesses' permission modes.
    #[test]
    fn the_run_mode_decides_the_bypass_badge() {
        let config = kordlet_domain::config::Config::default();
        let at = kordlet_types::TsUs(0);
        let view = MemView::default();
        let system = json!({"id": "mac", "harnesses": ["claude"], "run_mode": "system"});
        let m = machine_json(&view, &config, &Flags::none(), at, &system);
        assert_eq!(m["permission_modes"]["claude"], "bypass_permissions");
        assert_eq!(
            (&m["run_mode"], &m["run_mode_source"], &m["bypass"]),
            (&json!("system"), &json!("worker"), &json!(false))
        );
        let bypass = json!({"id": "mac", "harnesses": ["codex"], "run_mode": "bypass"});
        assert_eq!(
            machine_json(&view, &config, &Flags::none(), at, &bypass)["bypass"],
            true
        );
        let mut owned = MemView::default();
        owned.put_setting(
            kordlet_domain::command::system::MACHINE_RUN_MODES,
            json!({"mac": "bypass"}),
        );
        let m = machine_json(&owned, &config, &Flags::none(), at, &system);
        assert_eq!(
            (
                &m["run_mode"],
                &m["run_mode_source"],
                &m["run_mode_override"],
                &m["configured_run_mode"],
                &m["bypass"]
            ),
            (
                &json!("bypass"),
                &json!("owner"),
                &json!("bypass"),
                &json!("system"),
                &json!(true)
            )
        );
        let silent = machine_json(
            &view,
            &config,
            &Flags::none(),
            at,
            &json!({"id": "old", "harnesses": ["claude"]}),
        );
        assert!(silent["run_mode"].is_null());
        assert_eq!(
            silent["bypass"], true,
            "an older worker keeps the badge of its permission modes"
        );
    }

    // COMPUTER-USE-01: every advertised harness shows its level and reason, read now: a passed check holds its level, a
    // stale one, a malformed one and a missing one read as none, and a node that never registered shows none at all.
    #[test]
    fn a_machine_shows_the_computer_use_of_every_harness_with_a_stale_check_reading_as_none() {
        let config = kordlet_domain::config::Config::default();
        let view = MemView::default();
        let now_s: i64 = 1_800_000_000;
        let at = kordlet_types::TsUs::from_secs(now_s);
        let doc = json!({"id": "mac", "harnesses": ["codex", "claude", "omp", "paseo"], "computer_use": {
            "codex": {"level": "desktop", "verified_at": now_s - 60, "checked_at": now_s - 30, "reason": null},
            "claude": {"level": "browser", "verified_at": now_s - 40 * 3600, "checked_at": now_s - 40 * 3600, "reason": null},
            "omp": {"level": "desktop"}}});
        let m = machine_json(&view, &config, &Flags::none(), at, &doc);
        assert_eq!(
            m["computer_use"]["codex"],
            json!({"level": "desktop", "reason": null, "verified_at": now_s - 60, "checked_at": now_s - 30})
        );
        assert_eq!(m["computer_use"]["claude"]["level"], "none");
        assert_eq!(
            m["computer_use"]["claude"]["reason"],
            "The last passed check is more than 36 hours old"
        );
        assert_eq!(m["computer_use"]["omp"]["level"], "none");
        assert_eq!(m["computer_use"]["omp"]["reason"], "The worker's report was malformed");
        assert_eq!(
            m["computer_use"]["paseo"],
            json!({"level": "none", "reason": "Not checked yet", "verified_at": null, "checked_at": null})
        );
        assert_eq!(m["computer_use_check"], json!({"requested_at": null, "pending": false}));
        let pending = machine_json(&view, &config, &Flags::none(), at, &json!({"id": "n"}));
        assert_eq!(pending["computer_use"], json!({}));
    }

    // COMPUTER-USE-REQUEST-01: a machine shows the owner's app allow-list for it and how its worker settles
    // computer-use requests per agent; an older worker shows `{}` and a machine without a list `[]`.
    #[test]
    fn a_machine_shows_its_app_allow_list_and_how_its_worker_settles_requests() {
        let config = kordlet_domain::config::Config::default();
        let mut view = MemView::default();
        view.put_setting(
            kordlet_domain::command::system::MACHINE_APPS,
            json!({"mac": ["Safari", "com.apple.Notes"]}),
        );
        let doc = json!({"id": "mac", "harnesses": ["codex"],
            "computer_use_settle": {"codex": {"apps": true, "sites": false}}});
        let m = machine_json(&view, &config, &Flags::none(), kordlet_types::TsUs(0), &doc);
        assert_eq!(
            (&m["apps"], &m["computer_use_settle"]),
            (
                &json!(["Safari", "com.apple.Notes"]),
                &json!({"codex": {"apps": true, "sites": false}})
            )
        );
        let older = machine_json(
            &view,
            &config,
            &Flags::none(),
            kordlet_types::TsUs(0),
            &json!({"id": "pc"}),
        );
        assert_eq!(
            (&older["apps"], &older["computer_use_settle"]),
            (&json!([]), &json!({}))
        );
    }

    // COMPUTER-USE-01: a request shows when it was made and is pending while it is fresh and above what the worker
    // reports handled.
    #[test]
    fn a_machine_shows_whether_the_owners_check_request_is_pending() {
        let config = kordlet_domain::config::Config::default();
        let now_s: i64 = 1_800_000_000;
        let at = kordlet_types::TsUs::from_secs(now_s);
        let mut view = MemView::default();
        view.put_setting(
            kordlet_domain::command::system::COMPUTER_USE_CHECK_REQUESTS,
            json!({"mac": {"rev": 2, "at": (now_s - 120) * 1_000_000}}),
        );
        let doc = json!({"id": "mac", "harnesses": ["codex"]});
        let check =
            |doc: &Value, at| machine_json(&view, &config, &Flags::none(), at, doc)["computer_use_check"].clone();
        assert_eq!(check(&doc, at), json!({"requested_at": now_s - 120, "pending": true}));
        let handled = json!({"id": "mac", "harnesses": ["codex"], "computer_use_handled": 2});
        assert_eq!(
            check(&handled, at),
            json!({"requested_at": now_s - 120, "pending": false})
        );
        let later = kordlet_types::TsUs::from_secs(now_s + 3600);
        assert_eq!(check(&doc, later)["pending"], false, "a lapsed request is not pending");
    }

    // omp and Paseo run with the worker's own settings: their default full access counts toward the badge, and a
    // mode the worker reported is shown instead of `unknown`.
    #[test]
    fn omp_and_paseo_show_the_workers_own_mode_and_count_toward_the_bypass_badge() {
        let view = MemView::default();
        let config = kordlet_domain::config::Config::default();
        let at = kordlet_types::TsUs(0);
        let m = machine_json(
            &view,
            &config,
            &Flags::none(),
            at,
            &json!({"id": "p", "harnesses": ["paseo"]}),
        );
        assert_eq!(m["permission_modes"]["paseo"], "full_access");
        assert_eq!(m["bypass"], true);
        let doc = json!({"id": "o", "harnesses": ["omp", "paseo"],
            "local_harness_profiles": {"omp": {"permission_mode": "read_only"}, "paseo": {"permission_mode": "read_only"}}});
        let m = machine_json(&view, &config, &Flags::none(), at, &doc);
        assert_eq!(m["permission_modes"], json!({"omp": "read_only", "paseo": "read_only"}));
        assert_eq!(m["bypass"], false);
    }

    // P4-10: with `Slots` on a machine shows the slots its beats report (the scheduler's counts), the steps it runs per
    // class and the classes its governor closed with why; off, the registration's counts and nothing more.
    #[test]
    fn with_slots_on_a_machine_shows_the_slots_its_beats_report_what_runs_and_what_its_governor_closed() {
        use kordlet_domain::command::link::{LINK, MACHINE};
        let mut view = MemView::default();
        let config = kordlet_domain::config::Config::default();
        let doc = json!({"id": "worker-1", "machine": "host-a", "harnesses": ["claude"], "capacity": 2, "cores": 8});
        view.put(&kordlet_domain::entities::worker::Worker::from_v1(&doc).unwrap());
        view.volatile.insert(
            (LINK.as_str().into(), "worker-1".into(), MACHINE.into()),
            json!({"classes": {"agent": "capacity.memory_pressure"},
                "slots": {"interactive": 1, "agent": 4, "command": 3, "heavy": 1, "landing": 1},
                "sleep_watch": true, "at": 1}),
        );
        for (id, stage, worker) in [
            ("s1", "implement", "worker-1"),
            ("s2", "test", "worker-1"),
            ("s3", "implement", "worker-2"),
        ] {
            view.put(
                &kordlet_domain::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-1",
                    "project": "demo", "stage": stage, "status": "running", "harness": "claude",
                    "worker_id": worker, "depends_on": [], "attempt": 1, "cycle": 0, "result": {}}))
                .unwrap(),
            );
        }
        let at = kordlet_types::TsUs(0);
        let off = machine_json(&view, &config, &Flags::none(), at, &doc);
        assert_eq!(
            off["slots"]["agent"], 2,
            "the registration: four agent slots for eight cores, capped by capacity 2"
        );
        assert!(off.get("closed").is_none() && off.get("in_use").is_none(), "{off}");

        let on = machine_json(&view, &config, &Flags::from_iter([Flag::Slots]), at, &doc);
        assert_eq!(
            on["slots"],
            json!({"interactive": 1, "agent": 4, "command": 3, "heavy": 1, "landing": 1})
        );
        assert_eq!(
            on["in_use"],
            json!({"interactive": 0, "agent": 1, "command": 1, "heavy": 0, "landing": 0})
        );
        assert_eq!(on["closed"], json!({"agent": "capacity.memory_pressure"}));

        // A worker that has not beaten on link v2 keeps its registration's counts and has nothing closed.
        let quiet = json!({"id": "worker-2", "harnesses": ["claude"], "capacity": 1});
        let on = machine_json(&view, &config, &Flags::from_iter([Flag::Slots]), at, &quiet);
        assert_eq!(on["slots"]["agent"], 1);
        assert_eq!(on["in_use"]["agent"], 1);
        assert_eq!(on["closed"], json!({}));
    }

    // P4-10: the queue answer shows where each ready step would go and, for every ready step left waiting, why and what
    // would lift it; with `Slots` off it is empty, since the scheduler does not dispatch then.
    #[test]
    fn the_queue_shows_why_each_ready_step_waits_only_with_slots_on() {
        let mut view = MemView::default();
        let config = kordlet_domain::config::Config::from_v1(
            &json!({"projects": {"demo": {"allowed_harnesses": ["codex", "claude"]}}}),
        );
        view.put(
            &kordlet_domain::entities::run::Run::from_v1(&json!({"id": "run-1", "project": "demo",
                "status": "implementing", "created_at": "2026-01-01T00:00:00+00:00"}))
            .unwrap(),
        );
        view.put(
            &kordlet_domain::entities::step::Step::from_v1(&json!({"id": "s1", "run_id": "run-1",
                "project": "demo", "stage": "implement", "status": "queued", "harness": "claude",
                "depends_on": [], "requirements": {}, "attempt": 0, "cycle": 0, "result": {}}))
            .unwrap(),
        );
        let now = kordlet_types::TsUs::from_secs(1_800_000_000);
        let off = queue_json(&view, &config, &kordlet_types::Flags::none(), now);
        assert_eq!(off, json!({"slots": false, "assignments": [], "waiting": []}));
        let on = kordlet_types::Flags::from_iter([kordlet_types::Flag::Slots]);
        let answer = queue_json(&view, &config, &on, now);
        assert_eq!(answer["slots"], true);
        assert_eq!(answer["assignments"], json!([]));
        assert_eq!(answer["waiting"][0]["step_id"], "s1");
        assert_eq!(answer["waiting"][0]["code"], "queued.provider_unavailable");
        assert!(answer["waiting"][0]["lifts"].as_str().is_some_and(|l| !l.is_empty()));
    }

    // SCREEN-GUARD-01: the Machines view's `screen`, in its order: offline or no fresh report is unknown; then locked;
    // in use with the card holding it (its title, else the first line of its idea, else its id); lent while the
    // owner's lend holds (until a time or until taken back); owner active; free. The owner's threshold and lend and
    // the report's idle time, display and time come with it.
    #[test]
    fn a_machines_screen_shows_its_state_the_card_using_it_and_the_owners_lend() {
        use kordlet_domain::entities::run::Run;
        let config = kordlet_domain::config::Config::default();
        let now = kordlet_types::TsUs(1_800_000_000_000_000);
        let doc = json!({"id": "mac", "machine": "MacBook", "harnesses": ["claude"], "capacity": 1});
        let mut view = MemView::default();
        for (id, title, idea) in [
            ("run-t", json!("Check the login page"), json!("ignored")),
            ("run-i", Value::Null, json!("\n  Click through the settings\nthen more")),
            ("run-n", Value::Null, Value::Null),
        ] {
            view.put(
                &Run::from_v1(
                    &json!({"id": id, "project": "demo", "status": "implementing", "title": title,
                    "idea": idea, "created_at": "2027-01-15T07:59:00+00:00"}),
                )
                .unwrap(),
            );
        }
        let screen_of = |view: &MemView| machine_json(view, &config, &Flags::none(), now, &doc)["screen"].clone();
        let report = |view: &mut MemView, state: &str, job: Value, run: Value, age_s: i64| {
            view.volatile.insert(
                ("link".into(), "mac".into(), "screen".into()),
                json!({"display": "main", "state": state, "idle_s": 700, "job_id": job, "run_id": run,
                       "threshold_s": 600, "lent": false, "at": now.0 - age_s * 1_000_000}),
            );
        };
        // Offline, and online without a report: unknown, with the owner's default threshold.
        report(&mut view, "free", Value::Null, Value::Null, 0);
        assert_eq!(
            screen_of(&view),
            json!({"state": "unknown", "card": null, "lent": false, "lent_until": null, "idle_threshold_s": 600,
                   "idle_s": null, "display": null, "reported_at": null})
        );
        view.seen.insert("mac".into(), now);
        view.volatile.clear();
        assert_eq!(screen_of(&view)["state"], "unknown");
        // A fresh report of each state.
        report(&mut view, "free", Value::Null, Value::Null, 0);
        assert_eq!(
            screen_of(&view),
            json!({"state": "free", "card": null, "lent": false, "lent_until": null, "idle_threshold_s": 600,
                   "idle_s": 700, "display": "main", "reported_at": now.0 as f64 / 1e6})
        );
        report(&mut view, "free", Value::Null, Value::Null, config.fresh_seconds + 1);
        assert_eq!(screen_of(&view)["state"], "unknown", "a stale report");
        report(&mut view, "owner_active", Value::Null, Value::Null, 0);
        assert_eq!(screen_of(&view)["state"], "owner_active");
        report(&mut view, "locked", Value::Null, Value::Null, 0);
        assert_eq!(screen_of(&view)["state"], "locked");
        report(&mut view, "unknown", Value::Null, Value::Null, 0);
        assert_eq!(screen_of(&view)["state"], "unknown");
        for (run, title) in [
            ("run-t", "Check the login page"),
            ("run-i", "Click through the settings"),
            ("run-n", "run-n"),
            ("run-gone", "run-gone"),
        ] {
            report(&mut view, "in_use", json!("job-1"), json!(run), 0);
            let screen = screen_of(&view);
            assert_eq!(screen["state"], "in_use");
            assert_eq!(
                screen["card"],
                json!({"run_id": run, "job_id": "job-1", "title": title})
            );
        }
        // Lent: until a time, then until taken back; a lend never hides a locked screen or one in use.
        let until = now.0 + 3_600_000_000;
        view.put_setting(
            kordlet_domain::command::system::MACHINE_SCREENS,
            json!({"mac": {"idle_threshold_s": 120, "lend": {"until_us": until, "at_us": now.0}}}),
        );
        report(&mut view, "free", Value::Null, Value::Null, 0);
        let screen = screen_of(&view);
        assert_eq!(
            (
                &screen["state"],
                &screen["lent"],
                &screen["lent_until"],
                &screen["idle_threshold_s"]
            ),
            (&json!("lent"), &json!(true), &json!(until as f64 / 1e6), &json!(120))
        );
        report(&mut view, "owner_active", Value::Null, Value::Null, 0);
        assert_eq!(screen_of(&view)["state"], "lent");
        report(&mut view, "locked", Value::Null, Value::Null, 0);
        assert_eq!(
            (screen_of(&view)["state"].clone(), screen_of(&view)["lent"].clone()),
            (json!("locked"), json!(true))
        );
        report(&mut view, "in_use", json!("job-1"), json!("run-t"), 0);
        assert_eq!(screen_of(&view)["state"], "in_use");
        view.put_setting(
            kordlet_domain::command::system::MACHINE_SCREENS,
            json!({"mac": {"lend": {"until_us": null, "at_us": now.0}}}),
        );
        report(&mut view, "free", Value::Null, Value::Null, 0);
        let screen = screen_of(&view);
        assert_eq!(
            (
                &screen["state"],
                &screen["lent"],
                &screen["lent_until"],
                &screen["idle_threshold_s"]
            ),
            (&json!("lent"), &json!(true), &Value::Null, &json!(600))
        );
        // A lend that has ended is not lent.
        view.put_setting(
            kordlet_domain::command::system::MACHINE_SCREENS,
            json!({"mac": {"lend": {"until_us": now.0 - 1, "at_us": now.0 - 3_600_000_000_i64}}}),
        );
        let screen = screen_of(&view);
        assert_eq!((&screen["state"], &screen["lent"]), (&json!("free"), &json!(false)));
    }
}
