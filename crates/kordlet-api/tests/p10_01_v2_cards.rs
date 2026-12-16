//! P10-01: the cards, runs and steers of `/api/v2` over HTTP, with the one error envelope, idempotency keys and the
//! exact Origin on every mutation.

mod p1_15_support;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::auth::identity::Auth;
use kordlet_api::server::app;
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_domain::View;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_journal::Journal;
use kordlet_types::{TsUs, rfc3339};
use p1_15_support::{ADMIN, BRAIN, ManualClock, WORKER, auth_for, open_journal, settings};
use serde_json::{Value, json};
use tower::ServiceExt;

const ORIGIN: &str = "http://localhost:8788";

fn iso(seconds: i64) -> String {
    rfc3339(TsUs((1_800_000_000 - 3600 + seconds) * TsUs::SECOND))
}

fn put<T: V1Entity>(journal: &Journal, entity: &T) {
    let id = entity.doc_id().expect("an id");
    let doc = entity.to_doc(&id, 1);
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&doc))
        .wait()
        .expect("document stored");
}

/// A controller with project `demo`, a card whose run has a running implement step, and a card with no run.
fn seeded() -> (tempfile::TempDir, AppState, Router) {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    put(
        &journal,
        &Card::from_v1(
            &json!({"id": "card-1", "project": "demo", "title": "Add CSV export", "lane": "implement",
            "run_id": "run-1", "revision": 3, "run_history": [], "created_at": iso(0), "updated_at": iso(500)}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Card::from_v1(
            &json!({"id": "card-2", "project": "demo", "title": "Write the docs", "lane": "backlog",
            "revision": 1, "run_history": [], "created_at": iso(10), "updated_at": iso(20)}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Run::from_v1(
            &json!({"id": "run-1", "project": "demo", "idea": "Add CSV export", "status": "running",
            "card_id": "card-1", "cycle": 1, "created_at": iso(100), "updated_at": iso(500), "summary": ""}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement",
            "title": "Do it", "harness": "claude", "status": "running", "worker_id": "worker-1", "attempt": 1,
            "cycle": 1, "prompt": "secret prompt", "lease_token": "secret-token", "started_at": iso(200),
            "created_at": iso(100),
            "harness_profile": {"model": "sonnet", "reasoning_effort": "medium", "permission_mode": "bypass_permissions"},
            "auto_profile": {"model": {"from": "claude-opus-5-5", "to": "sonnet"}}}),
        )
        .unwrap(),
    );
    let mut config = kordlet_controller::Config::default();
    config.domain.projects.insert(
        "demo".into(),
        json!({"authorization": "Test project", "allowed_harnesses": ["claude", "codex"]}),
    );
    let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
    let auth: Auth = auth_for(&journal, &clock, settings("localhost", ORIGIN));
    let state = AppState {
        controller: handle,
        journal,
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: None,
        services: Default::default(),
    };
    let router = app(state.clone(), Vec::new());
    (dir, state, router)
}

struct Call<'a> {
    method: &'a str,
    path: &'a str,
    token: Option<&'a str>,
    origin: Option<&'a str>,
    key: Option<&'a str>,
    body: Option<Value>,
}

impl<'a> Call<'a> {
    fn get(path: &'a str) -> Call<'a> {
        Call {
            method: "GET",
            path,
            token: Some(ADMIN),
            origin: None,
            key: None,
            body: None,
        }
    }

    fn post(path: &'a str, key: &'a str, body: Value) -> Call<'a> {
        Call {
            method: "POST",
            path,
            token: Some(ADMIN),
            origin: Some(ORIGIN),
            key: Some(key),
            body: Some(body),
        }
    }

    async fn send(self, router: &Router) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(self.method)
            .uri(self.path)
            .header("host", "localhost:8788")
            .header("content-type", "application/json");
        if let Some(token) = self.token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if let Some(origin) = self.origin {
            builder = builder.header("origin", origin);
        }
        if let Some(key) = self.key {
            builder = builder.header("idempotency-key", key);
        }
        let body = self.body.map_or(Body::empty(), |b| Body::from(b.to_string()));
        let mut request = builder.body(body).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

fn envelope(body: &Value) -> (&str, &str) {
    (
        body["error"]["code"].as_str().unwrap_or("<none>"),
        body["error"]["message"].as_str().unwrap_or("<none>"),
    )
}

#[tokio::test]
async fn cards_are_listed_newest_first_with_their_run_and_filtered_by_lane() {
    let (_dir, _state, router) = seeded();
    let (status, page) = Call::get("/api/v2/cards?project=demo").send(&router).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let ids: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["card-1", "card-2"]);
    assert_eq!(page["items"][0]["run_status"], "running");
    assert_eq!(page["items"][0]["revision"], 3);
    let (_, backlog) = Call::get("/api/v2/cards?project=demo&lane=backlog").send(&router).await;
    assert_eq!(backlog["items"].as_array().unwrap().len(), 1);
    let (_, first) = Call::get("/api/v2/cards?project=demo&limit=1").send(&router).await;
    assert_eq!(first["items"][0]["id"], "card-1");
    assert!(
        first["seq"].as_i64().is_some(),
        "a page says the sequence it was read at"
    );
    let cursor = first["next"].as_str().unwrap().to_string();
    let (_, second) = Call::get(&format!(
        "/api/v2/cards?project=demo&limit=1&cursor={}",
        cursor.replace(':', "%3A").replace('+', "%2B")
    ))
    .send(&router)
    .await;
    assert_eq!(
        second["items"][0]["id"], "card-2",
        "the keyset cursor continues after card-1"
    );
    assert!(second["next"].is_null(), "the last page has no cursor");
    let (status, bad) = Call::get("/api/v2/cards?limit=0").send(&router).await;
    assert_eq!((status, envelope(&bad).0), (StatusCode::BAD_REQUEST, "bad_request"));
}

#[tokio::test]
async fn a_card_its_runs_and_a_run_are_typed_and_keep_private_fields_out() {
    let (_dir, _state, router) = seeded();
    let (status, card) = Call::get("/api/v2/cards/card-1").send(&router).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (card["title"].as_str(), card["lane"].as_str()),
        (Some("Add CSV export"), Some("implement"))
    );
    let (_, runs) = Call::get("/api/v2/cards/card-1/runs").send(&router).await;
    assert_eq!(runs["items"][0]["id"], "run-1");
    let (status, run) = Call::get("/api/v2/runs/run-1").send(&router).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(run["steps"][0]["stage"], "implement");
    // The model and effort the step ran with, and that the router chose them; the rest of the profile stays out.
    assert_eq!(
        (
            &run["steps"][0]["model"],
            &run["steps"][0]["reasoning_effort"],
            &run["steps"][0]["auto_profile"]
        ),
        (&json!("sonnet"), &json!("medium"), &json!(true))
    );
    let text = run.to_string();
    assert!(!text.contains("permission_mode"), "{text}");
    assert!(!text.contains("secret"), "no prompt or lease token: {text}");
    let (status, missing) = Call::get("/api/v2/cards/nope").send(&router).await;
    assert_eq!((status, envelope(&missing).0), (StatusCode::NOT_FOUND, "not_found"));
}

#[tokio::test]
async fn reads_are_the_owners() {
    let (_dir, _state, router) = seeded();
    let mut call = Call::get("/api/v2/cards?project=demo");
    call.token = Some(BRAIN);
    let (status, body) = call.send(&router).await;
    assert_eq!((status, envelope(&body).0), (StatusCode::FORBIDDEN, "forbidden"));
}

#[tokio::test]
async fn a_card_is_created_once_per_key_and_a_reused_key_with_another_body_conflicts() {
    let (_dir, _state, router) = seeded();
    let body = json!({"project": "demo", "title": "Ship the importer", "description": "From the old format"});
    let (status, card) = Call::post("/api/v2/cards", "create-0001", body.clone())
        .send(&router)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{card}");
    assert_eq!(
        card["lane"], "plan",
        "a new card starts at once unless it names the backlog"
    );
    let (status, again) = Call::post("/api/v2/cards", "create-0001", body).send(&router).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(again["id"], card["id"], "the same key answers the same card");
    let (status, clash) = Call::post(
        "/api/v2/cards",
        "create-0001",
        json!({"project": "demo", "title": "Something else", "description": "Another task"}),
    )
    .send(&router)
    .await;
    assert_eq!(
        (status, envelope(&clash).0),
        (StatusCode::CONFLICT, "conflict"),
        "{clash}"
    );
    let (_, page) = Call::get("/api/v2/cards?project=demo").send(&router).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 3);
    let (status, waiting) = Call::post(
        "/api/v2/cards",
        "create-backlog",
        json!({"project": "demo", "title": "Later", "description": "Not yet", "lane": "backlog"}),
    )
    .send(&router)
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(waiting["lane"], "backlog", "a backlog card waits");
    assert!(waiting["run_id"].is_null());
}

#[tokio::test]
async fn a_mutation_needs_the_exact_origin_a_key_and_a_strict_body() {
    let (_dir, _state, router) = seeded();
    let body = json!({"project": "demo", "title": "T"});
    let mut no_origin = Call::post("/api/v2/cards", "create-0002", body.clone());
    no_origin.origin = None;
    let (status, e) = no_origin.send(&router).await;
    assert_eq!((status, envelope(&e).0), (StatusCode::FORBIDDEN, "forbidden"), "{e}");
    let mut no_key = Call::post("/api/v2/cards", "create-0002", body.clone());
    no_key.key = None;
    let (status, e) = no_key.send(&router).await;
    assert_eq!(
        (status, envelope(&e).0),
        (StatusCode::BAD_REQUEST, "idempotency_key_required")
    );
    let (status, e) = Call::post(
        "/api/v2/cards",
        "create-0002",
        json!({"project": "demo", "title": "T", "lnae": "plan"}),
    )
    .send(&router)
    .await;
    assert_eq!((status, envelope(&e).0), (StatusCode::BAD_REQUEST, "invalid_body"));
    assert!(e["error"]["detail"]["reason"].as_str().unwrap().contains("lnae"));
}

#[tokio::test]
async fn a_steer_goes_to_the_cards_running_step_and_a_card_with_nothing_running_says_so() {
    let (_dir, state, router) = seeded();
    let (status, steer) = Call::post(
        "/api/v2/cards/card-1/steers",
        "steer-00001",
        json!({"text": "Use the streaming writer", "mode": "interrupt"}),
    )
    .send(&router)
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{steer}");
    assert_eq!(steer["step_id"], "job-1");
    assert_eq!(steer["mode"], "interrupt");
    let step = state.controller.live().step("job-1").unwrap().to_v1();
    let items = step["steering"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["mode"], "interrupt");
    let (status, e) = Call::post("/api/v2/cards/card-2/steers", "steer-00002", json!({"text": "Hello"}))
        .send(&router)
        .await;
    assert_eq!((status, envelope(&e).0), (StatusCode::CONFLICT, "not_running"));
    let (status, e) = Call::post("/api/v2/cards/card-1/steers", "steer-00003", json!({"text": "   "}))
        .send(&router)
        .await;
    assert_eq!((status, envelope(&e).0), (StatusCode::BAD_REQUEST, "bad_request"));
}

/// One parsed SSE frame.
#[derive(Debug, Clone)]
struct Frame {
    id: Option<i64>,
    event: Option<String>,
    data: Value,
}

/// Opens the stream and reads frames until `done` says stop or the time is up.
async fn read_stream(
    router: &Router,
    last_event_id: Option<i64>,
    mut done: impl FnMut(&[Frame]) -> bool,
) -> Vec<Frame> {
    let mut builder = Request::builder()
        .method("GET")
        .uri("/api/v2/stream")
        .header("host", "localhost:8788")
        .header("authorization", format!("Bearer {ADMIN}"));
    if let Some(id) = last_event_id {
        builder = builder.header("last-event-id", id.to_string());
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut text = String::new();
    let mut frames = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done(&frames) {
        let next = tokio::time::timeout_at(deadline, body.frame()).await;
        let Ok(Some(Ok(chunk))) = next else { break };
        if let Some(bytes) = chunk.data_ref() {
            text.push_str(&String::from_utf8_lossy(bytes));
        }
        while let Some(at) = text.find("\n\n") {
            let raw: String = text.drain(..at + 2).collect();
            let mut f = Frame {
                id: None,
                event: None,
                data: Value::Null,
            };
            for line in raw.lines() {
                if let Some(v) = line.strip_prefix("id: ") {
                    f.id = v.parse().ok();
                } else if let Some(v) = line.strip_prefix("event: ") {
                    f.event = Some(v.to_string());
                } else if let Some(v) = line.strip_prefix("data: ") {
                    f.data = serde_json::from_str(v).unwrap_or(Value::Null);
                }
            }
            if f.id.is_some() || f.event.is_some() {
                frames.push(f);
            }
        }
    }
    frames
}

fn head(state: &AppState) -> i64 {
    state.journal.readers().head().unwrap().map_or(0, |c| c.seq)
}

async fn create(router: &Router, key: &str, title: &str) -> Value {
    let (status, card) = Call::post(
        "/api/v2/cards",
        key,
        json!({"project": "demo", "title": title, "description": "From the stream test", "lane": "backlog"}),
    )
    .send(router)
    .await;
    assert_eq!(status, StatusCode::CREATED, "{card}");
    card
}

#[tokio::test]
async fn a_card_change_arrives_as_a_typed_patch_with_its_journal_sequence() {
    let (_dir, state, router) = seeded();
    let start = head(&state);
    let card = create(&router, "stream-0001", "Patched card").await;
    let frames = read_stream(&router, Some(start), |fs| {
        fs.iter()
            .any(|f| f.event.as_deref() == Some("card.patched") && f.data["id"] == card["id"])
    })
    .await;
    let patch = frames
        .iter()
        .find(|f| f.event.as_deref() == Some("card.patched") && f.data["id"] == card["id"])
        .expect("the new card arrives as a patch");
    assert_eq!(patch.data["title"], "Patched card");
    assert!(patch.id.unwrap() > start);
}

#[tokio::test]
async fn a_dropped_stream_resumes_with_nothing_lost_or_repeated() {
    let (_dir, state, router) = seeded();
    let start = head(&state);
    create(&router, "stream-0002", "First").await;
    let first = read_stream(&router, Some(start), |fs| fs.iter().any(|f| f.id == Some(head(&state)))).await;
    let seen = first.iter().filter_map(|f| f.id).max().unwrap();
    assert_eq!(seen, head(&state));
    create(&router, "stream-0003", "Second").await;
    create(&router, "stream-0004", "Third").await;
    let target = head(&state);
    let second = read_stream(&router, Some(seen), |fs| fs.iter().any(|f| f.id == Some(target))).await;
    let ids: Vec<i64> = second.iter().filter_map(|f| f.id).collect();
    assert!(ids.iter().all(|id| *id > seen), "nothing repeated: {ids:?}");
    let mut distinct = ids.clone();
    distinct.dedup();
    let expected: Vec<i64> = (seen + 1..=target).collect();
    assert_eq!(distinct, expected, "every sequence after the resume point, in order");
    let titles: Vec<&str> = second
        .iter()
        .filter(|f| f.event.as_deref() == Some("card.patched"))
        .filter_map(|f| f.data["title"].as_str())
        .collect();
    assert!(titles.contains(&"Second") && titles.contains(&"Third"), "{titles:?}");
    assert!(!titles.contains(&"First"));
}

#[tokio::test]
async fn a_resume_point_beyond_the_journal_is_told_to_resync() {
    let (_dir, state, router) = seeded();
    let frames = read_stream(&router, Some(head(&state) + 1000), |fs| {
        fs.iter().any(|f| f.event.as_deref() == Some("resync"))
    })
    .await;
    let resync = frames
        .iter()
        .find(|f| f.event.as_deref() == Some("resync"))
        .expect("a resync frame");
    assert_eq!(resync.data["last_seq"], head(&state));
}

#[tokio::test]
async fn a_card_moves_lanes_and_a_replayed_steer_answers_the_first_even_after_its_step_ended() {
    let (_dir, state, router) = seeded();
    let (status, moved) = Call::post("/api/v2/cards/card-2/move", "move-00001", json!({"lane": "plan"}))
        .send(&router)
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["lane"], "plan");
    let (status, again) = Call::post("/api/v2/cards/card-2/move", "move-00001", json!({"lane": "plan"}))
        .send(&router)
        .await;
    assert_eq!(
        (status, again["lane"].clone()),
        (StatusCode::OK, json!("plan")),
        "a retried move answers again"
    );
    let (status, clash) = Call::post("/api/v2/cards/card-2/move", "move-00001", json!({"lane": "backlog"}))
        .send(&router)
        .await;
    assert_eq!(
        (status, envelope(&clash).0),
        (StatusCode::CONFLICT, "idempotency_mismatch")
    );
    let body = json!({"text": "Prefer the streaming writer", "mode": "queue"});
    let (status, first) = Call::post("/api/v2/cards/card-1/steers", "steer-replay1", body.clone())
        .send(&router)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    // The step ends; the same key still answers the steer it made.
    let mut step = state.controller.live().step("job-1").unwrap().to_v1();
    step["status"] = json!("succeeded");
    let doc = Step::from_v1(&step).unwrap();
    put(&state.journal, &doc);
    let (status, again) = Call::post("/api/v2/cards/card-1/steers", "steer-replay1", body)
        .send(&router)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["id"], first["id"]);
    let steering = state.controller.live().step("job-1").unwrap().to_v1()["steering"].clone();
    assert_eq!(steering.as_array().unwrap().len(), 1, "delivered once");
    let (status, clash) = Call::post(
        "/api/v2/cards/card-1/steers",
        "steer-replay1",
        json!({"text": "Something else entirely", "mode": "queue"}),
    )
    .send(&router)
    .await;
    assert_eq!(
        (status, envelope(&clash).0),
        (StatusCode::CONFLICT, "idempotency_mismatch")
    );
}

// COMPUTER-USE-REQUEST-01: the owner sets what a card asks for and it is in force at once; a brain of the card's
// project asks for it and it waits for the owner's approval; a worker never sets it. The body is strict and checked
// with the owner's words, and the card shows its `computer_use` on every read.
#[tokio::test]
async fn a_cards_computer_use_is_the_owners_at_once_and_a_brains_waits_for_approval() {
    let (_dir, _state, router) = seeded();
    let (_, card) = Call::get("/api/v2/cards/card-2").send(&router).await;
    assert_eq!(card["computer_use"]["state"], "none", "{card}");
    let path = "/api/v2/cards/card-2/computer-use";
    let request = json!({"level": "desktop", "apps": ["Safari"], "sites": []});
    let (status, card) = Call::post(path, "computer-use-1", request.clone()).send(&router).await;
    assert_eq!(status, StatusCode::OK, "{card}");
    let cu = &card["computer_use"];
    assert_eq!(
        (
            &cu["state"],
            &cu["request"]["level"],
            &cu["request"]["apps"],
            &cu["request"]["set_by"]
        ),
        (
            &json!("in_force"),
            &json!("desktop"),
            &json!(["Safari"]),
            &json!("owner")
        )
    );
    let (_, read) = Call::get("/api/v2/cards/card-2").send(&router).await;
    assert_eq!(read["computer_use"]["request"]["apps"], json!(["Safari"]));

    for (body, code) in [
        (json!({"level": "full", "apps": [], "sites": []}), "bad_request"),
        (
            json!({"level": "browser", "apps": ["Safari"], "sites": []}),
            "bad_request",
        ),
        (
            json!({"level": "desktop", "apps": [], "sites": [], "grant": true}),
            "invalid_body",
        ),
        (json!({"apps": []}), "invalid_body"),
    ] {
        let (status, refused) = Call::post(path, "computer-use-2", body.clone()).send(&router).await;
        assert_eq!(
            (status, envelope(&refused).0),
            (StatusCode::BAD_REQUEST, code),
            "{body} {refused}"
        );
    }
    let (status, refused) = Call::post(
        path,
        "computer-use-3",
        json!({"level": "browser", "apps": ["Notes"],
        "sites": []}),
    )
    .send(&router)
    .await;
    assert_eq!(envelope(&refused).1, "Apps are only for a desktop request", "{status}");
    let mut keyless = Call::post(path, "computer-use-4", request.clone());
    keyless.key = None;
    let (status, refused) = keyless.send(&router).await;
    assert_eq!(
        (status, envelope(&refused).0),
        (StatusCode::BAD_REQUEST, "idempotency_key_required")
    );
    let (status, _) = Call::post("/api/v2/cards/nope/computer-use", "computer-use-5", request.clone())
        .send(&router)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A brain asks: pending, nothing granted until the owner approves.
    let mut asked = Call::post(
        path,
        "computer-use-6",
        json!({"level": "browser", "apps": [],
        "sites": ["example.com"]}),
    );
    asked.token = Some(BRAIN);
    let (status, card) = asked.send(&router).await;
    assert_eq!(status, StatusCode::OK, "{card}");
    let cu = &card["computer_use"];
    assert_eq!(
        (
            &cu["state"],
            &cu["request"]["level"],
            &cu["pending"]["level"],
            &cu["pending"]["requested_by"]
        ),
        (
            &json!("pending"),
            &json!("desktop"),
            &json!("browser"),
            &json!("brain:planner")
        )
    );
    assert!(cu["pending"]["approval_id"].is_string());

    // A worker never sets it.
    let mut worker = Call::post(path, "computer-use-7", request);
    worker.token = Some(WORKER);
    let (status, refused) = worker.send(&router).await;
    assert_eq!((status, envelope(&refused).0), (StatusCode::FORBIDDEN, "forbidden"));
}

// COMPUTER-USE-REQUEST-01: only the owner sets a machine's app allow-list; the worker
// reads its own list with its own credential, settles the step it runs and records what a session declined on the
// card, and no other credential does either.
#[tokio::test]
async fn the_owner_sets_a_machines_apps_and_the_worker_settles_and_notes_its_own_step() {
    let (_dir, state, router) = seeded();
    put(
        &state.journal,
        &kordlet_domain::entities::worker::Worker::from_v1(&json!({"id": "worker-1", "machine": "host-a",
            "harnesses": ["claude", "codex"], "projects": ["demo"], "capacity": 1,
            "computer_use_settle": {"claude": {"apps": true, "sites": false}}}))
        .unwrap(),
    );
    let apps = "/api/v2/machines/worker-1/apps";
    let (status, answer) = Call::post(
        apps,
        "apps-change-1",
        json!({"action": "add", "apps": ["Safari", "safari"]}),
    )
    .send(&router)
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"ok": true, "worker_id": "worker-1", "apps": ["Safari"]}));
    for body in [
        json!({"action": "grant", "apps": ["Notes"]}),
        json!({"action": "add", "apps": "Notes"}),
        json!({"action": "add", "apps": ["Notes"], "why": "x"}),
        json!({"action": "add", "apps": ["*"]}),
    ] {
        let (status, _) = Call::post(apps, "apps-change-2", body.clone()).send(&router).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let (status, _) = Call::post(
        "/api/v2/machines/worker-9/apps",
        "apps-change-3",
        json!({"action": "add",
        "apps": ["Notes"]}),
    )
    .send(&router)
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for token in [BRAIN, WORKER] {
        let mut call = Call::post(apps, "apps-change-4", json!({"action": "set", "apps": []}));
        call.token = Some(token);
        let (status, _) = call.send(&router).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    // The worker reads its own list; the owner's credential and another path are refused.
    let mut own = Call::get("/api/v2/workers/worker-1/apps");
    own.token = Some(WORKER);
    let (status, body) = own.send(&router).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"apps": ["Safari"]})));
    let (status, _) = Call::get("/api/v2/workers/worker-1/apps").send(&router).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The step it runs (job-1, no request) is settled with level none; notes land on card-1.
    let worker_post = |path: &'static str, body: Value| Call {
        method: "POST",
        path,
        token: Some(WORKER),
        origin: None,
        key: None,
        body: Some(body),
    };
    let (status, settled) = worker_post(
        "/api/v2/workers/worker-1/computer-use/settle",
        json!({"job_id": "job-1"}),
    )
    .send(&router)
    .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(
        (&settled["status"], &settled["allow_list"]),
        (&json!("settled"), &json!(["Safari"]))
    );
    let (status, _) = worker_post(
        "/api/v2/workers/worker-1/computer-use/settle",
        json!({"job_id": "nope"}),
    )
    .send(&router)
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, noted) = worker_post(
        "/api/v2/workers/worker-1/computer-use/notes",
        json!({"job_id": "job-1", "notes": [{"kind": "app", "name": "Mail"}]}),
    )
    .send(&router)
    .await;
    assert_eq!((status, noted), (StatusCode::OK, json!({"ok": true})));
    let (_, card) = Call::get("/api/v2/cards/card-1").send(&router).await;
    assert_eq!(
        (
            &card["computer_use"]["notes"][0]["name"],
            &card["computer_use"]["notes"][0]["kind"]
        ),
        (&json!("Mail"), &json!("app"))
    );
    let mut owner = worker_post(
        "/api/v2/workers/worker-1/computer-use/notes",
        json!({"job_id": "job-1",
        "notes": [{"kind": "app", "name": "Mail"}]}),
    );
    owner.token = Some(ADMIN);
    let (status, _) = owner.send(&router).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
