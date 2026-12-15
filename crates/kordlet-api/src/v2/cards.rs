//! Cards in `/api/v2` (`ARCHITECTURE.md` 9.1, BUILD_PLAN P10-01):
//!
//! - `GET /api/v2/cards[?project=&lane=&limit=&cursor=]`: the board's cards, most recently changed first.
//! - `GET /api/v2/cards/<id>`: one card.
//! - `POST /api/v2/cards`: a new card. The owner only; an `Idempotency-Key` header and the exact `Origin` are required.
//!   The same key with the same body answers the card it made the first time; with another body, 409.
//! - `GET /api/v2/cards/<id>/runs`: the card's runs with their steps.
//! - `POST /api/v2/cards/<id>/steers`: the owner's guidance, addressed to the card. It goes to the step of the card's
//!   run that is running a steerable stage now; `redirect` is an interrupt whose text says to drop the current
//!   approach. With nothing running, 409 `not_running`. A key seen before answers that steer again (even after its
//!   step ended); the same key with other guidance is 409 `idempotency_mismatch`.
//! - `POST /api/v2/cards/<id>/accept`: `WorkflowTemplates`, the owner's acceptance (or refusal) of the `human` phase
//!   of the card's workflow run that waits for them; 409 when no such phase waits.
//!
//! Every answer is a typed shape of `kordlet_types::api`; every failure is the v2 error envelope.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::{HeaderMap, StatusCode};
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_types::api::cards::{
    CardAccept, CardCreate, CardMove, CardView, SteerDelivery, SteerMode, SteerRequest, SteerView,
};
use kordlet_types::api::common::{IDEMPOTENCY_HEADER, Page, valid_idempotency_key};
use kordlet_types::api::runs::{RunView, StepView};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::ask::{require_owner, text};
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::AppState;

/// The stages a steer can reach (v1's steerable stages).
const STEERABLE: [&str; 4] = ["implement", "plan", "review", "answer"];
/// The most cards one page holds.
const MAX_PAGE: usize = 200;

fn opt(doc: &Value, key: &str) -> Option<String> {
    Some(text(doc, key).to_string()).filter(|s| !s.is_empty())
}

/// The v2 shape of a stored card document.
pub fn card_view(view: &dyn View, doc: &Value) -> CardView {
    let run_id = opt(doc, "run_id");
    let run_status = run_id
        .as_deref()
        .and_then(|id| view.run(id))
        .map(|r| r.to_v1())
        .and_then(|r| opt(&r, "status"));
    CardView {
        id: text(doc, "id").to_string(),
        project: text(doc, "project").to_string(),
        title: text(doc, "title").to_string(),
        description: text(doc, "description").to_string(),
        lane: opt(doc, "lane").unwrap_or_else(|| "backlog".into()),
        dedupe: doc
            .get(kordlet_domain::dedupe::RECORD)
            .filter(|r| r.is_object())
            .cloned(),
        run_id,
        run_status,
        target_branch: opt(doc, "target_branch"),
        depends_on: doc
            .get("depends_on_cards")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        template: doc
            .as_object()
            .and_then(kordlet_domain::workflow::engine::template_id)
            .map(str::to_string),
        revision: doc.get("revision").and_then(Value::as_i64).unwrap_or(0),
        created_at: text(doc, "created_at").to_string(),
        updated_at: text(doc, "updated_at").to_string(),
    }
}

/// The v2 shape of a step document; private fields never leave.
pub fn step_view(doc: &Value) -> StepView {
    StepView {
        id: text(doc, "id").to_string(),
        stage: text(doc, "stage").to_string(),
        title: text(doc, "title").to_string(),
        status: text(doc, "status").to_string(),
        attempt: doc.get("attempt").and_then(Value::as_i64).unwrap_or(0),
        cycle: doc.get("cycle").and_then(Value::as_i64).unwrap_or(0),
        harness: opt(doc, "harness"),
        worker_id: opt(doc, "worker_id"),
        started_at: opt(doc, "started_at"),
        completed_at: opt(doc, "completed_at"),
        summary: doc
            .get("result")
            .and_then(|r| r.get("summary"))
            .and_then(Value::as_str)
            .map(|s| s.chars().take(500).collect()),
        model: doc
            .pointer("/harness_profile/model")
            .and_then(Value::as_str)
            .map(|m| m.chars().take(160).collect()),
        reasoning_effort: doc
            .pointer("/harness_profile/reasoning_effort")
            .and_then(Value::as_str)
            .map(|e| e.chars().take(32).collect()),
        auto_profile: doc.get("auto_profile").filter(|a| a.is_object()).map(|_| true),
    }
}

/// The v2 shape of a run with its steps, in the order they were made.
pub fn run_view(view: &dyn View, run_id: &str) -> Option<RunView> {
    let run = view.run(run_id)?.to_v1();
    let steps = view
        .steps_of_run(run_id)
        .iter()
        .map(|s| step_view(&s.to_v1()))
        .collect();
    Some(RunView {
        id: text(&run, "id").to_string(),
        project: text(&run, "project").to_string(),
        card_id: opt(&run, "card_id"),
        status: text(&run, "status").to_string(),
        summary: text(&run, "summary").chars().take(2000).collect(),
        cycle: run.get("cycle").and_then(Value::as_i64).unwrap_or(0),
        created_at: text(&run, "created_at").to_string(),
        updated_at: text(&run, "updated_at").to_string(),
        steps,
        workflow: run
            .get(kordlet_domain::workflow::engine::STATE_FIELD)
            .filter(|w| w.is_object())
            .cloned(),
    })
}

fn json_ok<T: serde::Serialize>(status: StatusCode, value: &T) -> Response {
    json_reply(status, &serde_json::to_value(value).unwrap_or(Value::Null))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListQuery {
    pub(crate) project: Option<String>,
    pub(crate) lane: Option<String>,
    pub(crate) limit: Option<usize>,
    pub(crate) cursor: Option<String>,
}

/// The cards of the board, filtered and paged, most recently changed first.
pub(crate) fn list(
    view: &dyn View,
    config: &kordlet_domain::config::Config,
    q: &ListQuery,
) -> Result<Page<CardView>, V2Error> {
    let limit = q.limit.unwrap_or(50);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(ApiError::BadRequest(format!("limit must be 1–{MAX_PAGE}")).into());
    }
    // A keyset cursor, `<updated_at>~<id>` of the last card of the previous page, so a card that changes between
    // two page reads never shifts the rest.
    let after: Option<(String, String)> = match &q.cursor {
        None => None,
        Some(c) => {
            let (at, id) = c
                .rsplit_once('~')
                .ok_or_else(|| V2Error::from(ApiError::BadRequest("Invalid cursor".into())))?;
            Some((at.to_string(), id.to_string()))
        }
    };
    let projects: Vec<String> = match &q.project {
        Some(p) => vec![p.clone()],
        None => kordlet_domain::config::effective_projects(view, config)
            .into_keys()
            .collect(),
    };
    let mut cards: Vec<CardView> = Vec::new();
    for project in &projects {
        for doc in view.query("card_project", &[kordlet_types::IndexArg::from(project.as_str())]) {
            if doc.doc.get("deleted_at").is_some_and(|d| !d.is_null() && d != "") {
                continue;
            }
            let card = card_view(view, &doc.doc);
            if q.lane.as_deref().is_some_and(|l| l != card.lane) {
                continue;
            }
            cards.push(card);
        }
    }
    cards.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(b.id.cmp(&a.id)));
    let rest: Vec<CardView> = cards
        .into_iter()
        .filter(|c| match &after {
            None => true,
            Some((at, id)) => (c.updated_at.as_str(), c.id.as_str()) < (at.as_str(), id.as_str()),
        })
        .collect();
    let more = rest.len() > limit;
    let items: Vec<CardView> = rest.into_iter().take(limit).collect();
    let next = more
        .then(|| items.last().map(|c| format!("{}~{}", c.updated_at, c.id)))
        .flatten();
    Ok(Page { items, next, seq: None })
}

async fn get_cards(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<ListQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    // The head is read before the state: the state then holds at least everything up to it, and a patch the
    // client applies twice changes nothing (revisions only rise).
    let seq = state.journal.readers().head().ok().flatten().map_or(0, |c| c.seq);
    let (live, config) = (state.controller.live(), state.controller.config());
    let mut page = tokio::task::spawn_blocking(move || list(&*live, &config.domain, &q))
        .await
        .map_err(|_| ApiError::Internal)??;
    page.seq = Some(seq);
    Ok(json_ok(StatusCode::OK, &page))
}

async fn get_card(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let card = live.card(&id).ok_or(ApiError::NotFound)?.to_v1();
    Ok(json_ok(StatusCode::OK, &card_view(&*live, &card)))
}

/// The idempotency key and the origin every mutation must carry.
fn mutation_key(state: &AppState, headers: &HeaderMap) -> Result<String, V2Error> {
    state.auth.require_exact_origin(headers)?;
    let key = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !valid_idempotency_key(key) {
        return Err(V2Error::coded(
            ApiError::BadRequest("An Idempotency-Key header of 8–128 plain characters is required".into()),
            "idempotency_key_required",
        ));
    }
    Ok(key.to_string())
}

/// A strict body: unknown fields and wrong types are a 400 with the reason.
fn strict<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, V2Error> {
    serde_json::from_slice(body).map_err(|e| {
        V2Error::coded(
            ApiError::BadRequest("The body does not match the request schema".into()),
            "invalid_body",
        )
        .with_detail(json!({"reason": e.to_string().chars().take(300).collect::<String>()}))
    })
}

async fn post_card(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let key = mutation_key(&state, &headers)?;
    let create: CardCreate = strict(&body)?;
    let mut permissions = Map::new();
    permissions.insert("merge".into(), Value::Bool(true));
    permissions.insert("deploy".into(), Value::Bool(true));
    let card = create_card(&state, "owner", create, &key, permissions).await?;
    Ok(json_ok(StatusCode::CREATED, &card))
}

/// Creates a card for `actor` under the idempotency key, with the terminal permissions it may land with.
pub(crate) async fn create_card(
    state: &AppState,
    actor: &str,
    create: CardCreate,
    key: &str,
    permissions: Map<String, Value>,
) -> Result<CardView, V2Error> {
    let mut v1 = Map::new();
    v1.insert("project".into(), json!(create.project));
    v1.insert("title".into(), json!(create.title));
    v1.insert("description".into(), json!(create.description));
    // v1 starts every new card at once unless told not to; `backlog` is the v2 way of saying "wait".
    match create.lane.as_deref() {
        Some("backlog") => {
            v1.insert("lane".into(), json!("backlog"));
            v1.insert("start_immediately".into(), json!(false));
        }
        Some(lane) => {
            v1.insert("lane".into(), json!(lane));
        }
        None => {}
    }
    if let Some(branch) = &create.target_branch {
        v1.insert("target_branch".into(), json!(branch));
    }
    if let Some(template) = &create.template {
        v1.insert(kordlet_domain::workflow::engine::TEMPLATE_FIELD.into(), json!(template));
    }
    v1.insert("idempotency_key".into(), json!(format!("v2:{key}")));
    let reply = state
        .controller
        .submit(Submission::new(
            Command::Card(kordlet_domain::command::card::Cmd::Create {
                body: v1,
                actor: actor.into(),
                terminal_permissions: permissions,
            }),
            Actor::new(actor),
        ))
        .await
        .map_err(ApiError::from)?;
    let Reply::V1(card) = reply else {
        return Err(ApiError::Internal.into());
    };
    let live = state.controller.live();
    let id = text(&card, "id").to_string();
    let stored = live.card(&id).map(|c| c.to_v1()).unwrap_or(card);
    Ok(card_view(&*live, &stored))
}

/// The moves made under recent idempotency keys: key to (card, lane, answer). The domain's move has no idempotency
/// record of its own, so a retry of a move whose answer was lost would otherwise move the card again after it went on;
/// this keeps the last 1024 keys of this process, which covers a client's retries.
/// A remembered move: the key, the card, the lane and the answer it got.
type MoveRecord = (String, String, String, Value);
type MoveLog = std::sync::Mutex<std::collections::VecDeque<MoveRecord>>;

fn moves() -> &'static MoveLog {
    static MOVES: std::sync::OnceLock<MoveLog> = std::sync::OnceLock::new();
    MOVES.get_or_init(Default::default)
}

const MOVE_KEYS: usize = 1024;

async fn post_move(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let key = mutation_key(&state, &headers)?;
    let request: CardMove = strict(&body)?;
    let prior = moves()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, ..)| *k == key)
        .cloned();
    if let Some((_, card, lane, answer)) = prior {
        if card != id || lane != request.lane {
            return Err(V2Error::coded(
                ApiError::Conflict("This idempotency key was used for another move".into()),
                "idempotency_mismatch",
            ));
        }
        return Ok(json_ok(StatusCode::OK, &answer));
    }
    state.controller.live().card(&id).ok_or(ApiError::NotFound)?;
    let mut v1 = Map::new();
    v1.insert("lane".into(), json!(request.lane));
    state
        .controller
        .submit(Submission::new(
            Command::Card(kordlet_domain::command::card::Cmd::Move {
                card_id: id.clone(),
                body: v1,
            }),
            Actor::new("owner"),
        ))
        .await
        .map_err(ApiError::from)?;
    let live = state.controller.live();
    let card = live.card(&id).ok_or(ApiError::NotFound)?.to_v1();
    let answer = serde_json::to_value(card_view(&*live, &card)).unwrap_or(Value::Null);
    {
        let mut seen = moves().lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= MOVE_KEYS {
            seen.pop_front();
        }
        seen.push_back((key, id, request.lane, answer.clone()));
    }
    Ok(json_ok(StatusCode::OK, &answer))
}

/// `WorkflowTemplates`: the owner accepts (or refuses) the `human` phase of the card's workflow run that waits for
/// them. The acceptance is the phase's receipt, recorded by the controller; a phase that does not wait is 409. A key
/// seen before answers what it did then (kept with the moves' keys: one key, one mutation).
async fn post_accept(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let key = mutation_key(&state, &headers)?;
    let request: CardAccept = strict(&body)?;
    let what = format!("accept:{}:{}", request.phase, request.accepted);
    let prior = moves()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, ..)| *k == key)
        .cloned();
    if let Some((_, card, done, answer)) = prior {
        if card != id || done != what {
            return Err(V2Error::coded(
                ApiError::Conflict("This idempotency key was used for another change".into()),
                "idempotency_mismatch",
            ));
        }
        return Ok(json_ok(StatusCode::OK, &answer));
    }
    state.controller.live().card(&id).ok_or(ApiError::NotFound)?;
    state
        .controller
        .submit(Submission::new(
            Command::Card(kordlet_domain::command::card::Cmd::WorkflowAccept {
                card_id: Some(id.clone()),
                run_id: None,
                phase: request.phase,
                accepted: request.accepted,
                actor: "owner".into(),
            }),
            Actor::new("owner"),
        ))
        .await
        .map_err(ApiError::from)?;
    let live = state.controller.live();
    let card = live.card(&id).ok_or(ApiError::NotFound)?.to_v1();
    let answer = serde_json::to_value(card_view(&*live, &card)).unwrap_or(Value::Null);
    {
        let mut seen = moves().lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= MOVE_KEYS {
            seen.pop_front();
        }
        seen.push_back((key, id, what, answer.clone()));
    }
    Ok(json_ok(StatusCode::OK, &answer))
}

async fn get_card_runs(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let live = state.controller.live();
    live.card(&id).ok_or(ApiError::NotFound)?;
    let mut runs: Vec<RunView> = live
        .query("run_card", &[kordlet_types::IndexArg::from(id.as_str())])
        .iter()
        .filter_map(|doc| run_view(&*live, &doc.id))
        .collect();
    runs.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    Ok(json_ok(
        StatusCode::OK,
        &Page {
            items: runs,
            next: None,
            seq: None,
        },
    ))
}

/// The step a steer of this card goes to: the running step of a steerable stage of the card's run.
fn steer_target(view: &dyn View, card_id: &str) -> Result<String, V2Error> {
    let card = view.card(card_id).ok_or(ApiError::NotFound)?.to_v1();
    let not_running = || {
        V2Error::coded(
            ApiError::Conflict("Nothing is running on this card that can take guidance".into()),
            "not_running",
        )
    };
    let run_id = opt(&card, "run_id").ok_or_else(not_running)?;
    view.steps_of_run(&run_id)
        .iter()
        .map(|s| s.to_v1())
        .rev()
        .find(|s| text(s, "status") == "running" && STEERABLE.contains(&text(s, "stage")))
        .map(|s| text(&s, "id").to_string())
        .ok_or_else(not_running)
}

/// A steer of this card already made with this idempotency key, with the step it went to.
fn prior_steer(view: &dyn View, card_id: &str, key: &str) -> Option<(String, Value)> {
    for run in view.query("run_card", &[kordlet_types::IndexArg::from(card_id)]) {
        for step in view.steps_of_run(&run.id) {
            let step = step.to_v1();
            if let Some(found) = step
                .get("steering")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|s| s.get("key").and_then(Value::as_str) == Some(key))
            {
                return Some((text(&step, "id").to_string(), found.clone()));
            }
        }
    }
    None
}

/// v1's steering status as a v2 delivery state.
fn delivery_of(status: &str) -> SteerDelivery {
    match status {
        "applied" => SteerDelivery::Applied,
        "delivered" | "sent" => SteerDelivery::Delivered,
        "rejected" | "failed" | "expired" => SteerDelivery::Rejected,
        _ => SteerDelivery::Queued,
    }
}

async fn post_steer(
    State(state): State<AppState>,
    caller: Identity,
    Path(card_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let key = mutation_key(&state, &headers)?;
    let request: SteerRequest = strict(&body)?;
    let view = steer_card(&state, "owner", card_id, request, &key).await?;
    Ok(json_ok(StatusCode::ACCEPTED, &view))
}

/// Steers the running step of a card for `actor` under the idempotency key.
pub(crate) async fn steer_card(
    state: &AppState,
    actor: &str,
    card_id: String,
    request: SteerRequest,
    key: &str,
) -> Result<SteerView, V2Error> {
    let guidance = request.text.trim();
    if !(1..=8000).contains(&guidance.chars().count()) {
        return Err(ApiError::BadRequest("Steering text must contain 1–8000 characters".into()).into());
    }
    let (mode, text_out) = match request.mode {
        SteerMode::Queue => ("queue", guidance.to_string()),
        SteerMode::Interrupt => ("interrupt", guidance.to_string()),
        SteerMode::Redirect => (
            "interrupt",
            format!("Redirect: drop the current approach and follow this instead.\n\n{guidance}"),
        ),
    };
    let stored_key = format!("v2:{key}");
    // A key seen before answers what it did then, whatever runs now; the same key with other guidance is refused.
    let prior = {
        let live = state.controller.live();
        prior_steer(&*live, &card_id, &stored_key)
    };
    if let Some((step_id, steer)) = prior {
        if text(&steer, "text") != text_out || text(&steer, "mode") != mode {
            return Err(V2Error::coded(
                ApiError::Conflict("This idempotency key was used for other guidance".into()),
                "idempotency_mismatch",
            ));
        }
        let view = SteerView {
            id: opt(&steer, "id").unwrap_or_else(|| stored_key.clone()),
            card_id,
            step_id: Some(step_id),
            mode: request.mode,
            delivery: delivery_of(text(&steer, "status")),
            reason: opt(&steer, "reason").or_else(|| opt(&steer, "error")),
        };
        return Ok(view);
    }
    let step_id = {
        let live = state.controller.live();
        steer_target(&*live, &card_id)?
    };
    let mut v1 = Map::new();
    v1.insert("text".into(), json!(text_out));
    v1.insert("mode".into(), json!(mode));
    v1.insert("idempotency_key".into(), json!(stored_key));
    let reply = state
        .controller
        .submit(Submission::new(
            Command::Operator(kordlet_domain::command::operator::Cmd::Steer {
                job_id: step_id.clone(),
                body: v1,
            }),
            Actor::new(actor),
        ))
        .await
        .map_err(ApiError::from)?;
    let steer = match &reply {
        Reply::V1(value) => value.get("steer").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let status = text(&steer, "status");
    let view = SteerView {
        id: opt(&steer, "id").unwrap_or_else(|| format!("v2:{key}")),
        card_id,
        step_id: Some(step_id),
        mode: request.mode,
        delivery: delivery_of(status),
        reason: opt(&steer, "reason").or_else(|| opt(&steer, "error")),
    };
    Ok(view)
}

/// The OpenAPI 3.1 document of the typed `/api/v2` routes: the shapes of `kordlet_types::api` as components, the
/// paths with their bodies and answers, the error envelope on every failure.
pub fn openapi() -> Value {
    fn rewrite(v: &mut Value) {
        match v {
            Value::Object(map) => {
                if let Some(Value::String(r)) = map.get_mut("$ref")
                    && let Some(name) = r.strip_prefix("#/$defs/")
                {
                    *r = format!("#/components/schemas/{name}");
                }
                map.values_mut().for_each(rewrite);
            }
            Value::Array(items) => items.iter_mut().for_each(rewrite),
            _ => {}
        }
    }
    let mut defs = kordlet_types::api::common::schemas()["$defs"].clone();
    rewrite(&mut defs);
    let schema = |name: &str| json!({"$ref": format!("#/components/schemas/{name}")});
    let body = |name: &str| json!({"required": true, "content": {"application/json": {"schema": schema(name)}}});
    let answer = |status: &str, name: &str, what: &str| json!({status: {"description": what, "content": {"application/json": {"schema": schema(name)}}}});
    let failure = json!({"default": {"description": "The v2 error envelope",
        "content": {"application/json": {"schema": schema("ErrorEnvelope")}}}});
    let with_failure = |mut ok: Value| {
        if let (Value::Object(o), Value::Object(f)) = (&mut ok, &failure) {
            o.extend(f.clone());
        }
        ok
    };
    let id = json!([{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}]);
    let mutation = json!([
        {"name": "Idempotency-Key", "in": "header", "required": true,
         "schema": {"type": "string", "pattern": "^[A-Za-z0-9._:-]{8,128}$"}},
        {"name": "Origin", "in": "header", "required": true, "schema": {"type": "string"}}
    ]);
    let both = |a: &Value, b: &Value| {
        let mut v = a.as_array().cloned().unwrap_or_default();
        v.extend(b.as_array().cloned().unwrap_or_default());
        Value::Array(v)
    };
    json!({
        "openapi": "3.1.0",
        "info": {"title": "Kordlet API", "version": "2"},
        "paths": {
            "/api/v2/cards": {
                "get": {"operationId": "listCards", "parameters": [
                    {"name": "project", "in": "query", "schema": {"type": "string"}},
                    {"name": "lane", "in": "query", "schema": {"type": "string"}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "minimum": 1, "maximum": MAX_PAGE}},
                    {"name": "cursor", "in": "query", "schema": {"type": "string"}}],
                    "responses": with_failure(answer("200", "CardViewPage", "A page of cards"))},
                "post": {"operationId": "createCard", "parameters": mutation, "requestBody": body("CardCreate"),
                    "responses": with_failure(answer("201", "CardView", "The card (the first one made with this key)"))}
            },
            "/api/v2/cards/{id}": {"get": {"operationId": "getCard", "parameters": id,
                "responses": with_failure(answer("200", "CardView", "The card"))}},
            "/api/v2/cards/{id}/move": {"post": {"operationId": "moveCard", "parameters": both(&id, &mutation),
                "requestBody": body("CardMove"),
                "responses": with_failure(answer("200", "CardView", "The card in its new lane"))}},
            "/api/v2/cards/{id}/accept": {"post": {"operationId": "acceptCardPhase", "parameters": both(&id, &mutation),
                "requestBody": body("CardAccept"),
                "responses": with_failure(answer("200", "CardView", "The card after the owner's acceptance"))}},
            "/api/v2/cards/{id}/runs": {"get": {"operationId": "listCardRuns", "parameters": id,
                "responses": with_failure(answer("200", "RunViewPage", "The card's runs, newest first"))}},
            "/api/v2/cards/{id}/steers": {"post": {"operationId": "steerCard", "parameters": both(&id, &mutation),
                "requestBody": body("SteerRequest"),
                "responses": with_failure(answer("202", "SteerView", "Where the steer stands"))}},
            "/api/v2/runs/{id}": {"get": {"operationId": "getRun", "parameters": id,
                "responses": with_failure(answer("200", "RunView", "The run with its steps"))}},
            "/api/v2/stream": {"get": {"operationId": "stream", "parameters": [
                    {"name": "Last-Event-ID", "in": "header", "schema": {"type": "integer", "minimum": 0}}],
                "responses": {"200": {"description": "Server-sent events: card.patched, run.patched, step.progress, approval.patched, delta, resync",
                    "content": {"text/event-stream": {"schema": {"type": "string"}}}}}}}
        },
        "components": {"schemas": defs}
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

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new()
        .route("/api/v2/cards", get(get_cards).post(post_card))
        .route("/api/v2/cards/{id}", get(get_card))
        .route("/api/v2/cards/{id}/runs", get(get_card_runs))
        .route("/api/v2/cards/{id}/move", post(post_move))
        .route("/api/v2/cards/{id}/steers", post(post_steer))
        .route("/api/v2/cards/{id}/accept", post(post_accept))
}
