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
use p1_15_support::{ADMIN, BRAIN, ManualClock, auth_for, open_journal, settings};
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
            "created_at": iso(100)}),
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
    assert_eq!(first["next"], "1");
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
    let text = run.to_string();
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
    assert_eq!(card["lane"], "plan", "a new card starts at once unless it names the backlog");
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
    assert_eq!((status, envelope(&clash).0), (StatusCode::CONFLICT, "conflict"), "{clash}");
    let (_, page) = Call::get("/api/v2/cards?project=demo").send(&router).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 3);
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
