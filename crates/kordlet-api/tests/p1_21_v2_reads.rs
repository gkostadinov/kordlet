//! P1-21: the read surfaces of the sidecar, `GET /api/v2/ask`, `/stops` and `/time`, over HTTP on a journal that holds
//! an imported-looking v1 history (events with their v1 times, entity documents, a worker's last contact).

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
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use kordlet_domain::view::v1_event;
use kordlet_journal::Journal;
use kordlet_types::{FailureClass, FailureCode, GateResult, TsUs, rfc3339};
use p1_15_support::{ADMIN, BRAIN, ManualClock, auth_for, open_journal, settings};
use serde_json::{Value, json};
use tower::ServiceExt;

/// The first moment of the history; the manual clock starts at 1_800_000_000 s, a week later.
fn at(seconds: i64) -> TsUs {
    TsUs((1_800_000_000 - 7 * 86_400 + seconds) * TsUs::SECOND)
}

/// A stand-in for `classify_v1`: the result's `error` names the code.
fn classify(result: &Value, stage: &str) -> (Option<FailureCode>, Option<GateResult>) {
    match result.get("error").and_then(Value::as_str) {
        Some("window_exhausted") => (
            FailureCode::new(FailureClass::Quota, "window_exhausted")
                .ok()
                .map(|f| f.with_phase(stage)),
            None,
        ),
        _ => (None, None),
    }
}

fn append(journal: &Journal, seconds: i64, kind: &str, run: Option<&str>, data: Value) {
    let mut event = v1_event(kind, data.as_object().cloned().unwrap_or_default(), run).expect("a v1 kind");
    event.actor = "system".to_string();
    journal
        .writer()
        .submit(move |tx| tx.append(vec![event], at(seconds)).map(|_| ()))
        .wait()
        .expect("event appended");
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

/// A journal with a card that ran, a blocked run, a running step and a worker; then a controller on it.
fn seeded(with_classifier: bool) -> (tempfile::TempDir, AppState, Router) {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    let iso = |s: i64| rfc3339(at(s));
    put(
        &journal,
        &Card::from_v1(
            &json!({"id": "card-1", "project": "demo", "title": "Add CSV export", "lane": "implement",
            "run_id": "run-1", "run_history": [], "created_at": iso(0), "updated_at": iso(500)}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Run::from_v1(
            &json!({"id": "run-1", "project": "demo", "idea": "Add CSV export", "status": "implementing",
            "card_id": "card-1", "created_at": iso(100), "updated_at": iso(500), "summary": ""}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Run::from_v1(
            &json!({"id": "run-2", "project": "demo", "idea": "Fix the login page", "status": "blocked",
            "created_at": iso(50), "updated_at": rfc3339(TsUs(1_800_000_000 * TsUs::SECOND - 120 * TsUs::SECOND)),
            "summary": "You hit your limit"}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement", "title": "Do it",
            "harness": "claude", "status": "running", "worker_id": "worker-1", "machine": "host-a",
            "started_at": iso(200), "created_at": iso(100)}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Step::from_v1(&json!({"id": "job-9", "run_id": "run-2", "project": "demo", "stage": "implement",
            "status": "blocked", "result": {"ok": false, "error": "window_exhausted", "summary": "You hit your limit"}}))
        .unwrap(),
    );
    put(
        &journal,
        &Worker::from_v1(&json!({"id": "worker-1", "machine": "host-a", "harnesses": ["claude"],
            "projects": ["demo"], "capacity": 2}))
        .unwrap(),
    );
    journal
        .writer()
        .submit(|tx| tx.seen_put("worker-1", TsUs(1_800_000_000 * TsUs::SECOND), "{}"))
        .wait()
        .expect("last contact stored");
    append(&journal, 100, "run.created", Some("run-1"), json!({"project": "demo"}));
    append(
        &journal,
        100,
        "job.queued",
        Some("run-1"),
        json!({"job_id": "job-1", "stage": "implement"}),
    );
    append(
        &journal,
        200,
        "job.started",
        Some("run-1"),
        json!({"job_id": "job-1", "stage": "implement", "machine": "host-a"}),
    );
    let handle = kordlet_testkit::sut::start_controller(journal.clone(), clock.clone());
    let auth: Auth = auth_for(&journal, &clock, settings("localhost", "http://localhost:8788"));
    let state = AppState {
        controller: handle,
        journal,
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: with_classifier.then_some(classify as kordlet_api::state::V1Classify),
        services: Default::default(),
    };
    let router = app(state.clone(), Vec::new());
    (dir, state, router)
}

async fn call(router: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "localhost:8788");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn ask_answers_a_t0_card_from_live_state() {
    let (_dir, _state, router) = seeded(true);
    let (status, card) = call(&router, "/api/v2/ask?q=how%20is%20it%20going%3F", Some(ADMIN)).await;
    assert_eq!(status, StatusCode::OK, "{card}");
    assert_eq!(card["tier"], "T0");
    assert_eq!(card["summary"]["tasks_in_flight"], 1);
    assert_eq!(card["running"][0]["task"], "Add CSV export");
    assert_eq!(card["running"][0]["machine"], "host-a");
    assert_eq!(card["needs_you"][0]["run_id"], "run-2");
    assert_eq!(card["machines"][0]["online"], true);
    assert!(card["text"].as_str().unwrap().contains("Working right now:"));
}

#[tokio::test]
async fn ask_rejects_an_empty_or_oversized_question() {
    let (_dir, _state, router) = seeded(true);
    assert_eq!(
        call(&router, "/api/v2/ask", Some(ADMIN)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, "/api/v2/ask?q=%20", Some(ADMIN)).await.0,
        StatusCode::BAD_REQUEST
    );
    let long = "a".repeat(4001);
    assert_eq!(
        call(&router, &format!("/api/v2/ask?q={long}"), Some(ADMIN)).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn stops_names_one_typed_cause_per_blocked_run() {
    let (_dir, _state, router) = seeded(true);
    let (status, answer) = call(&router, "/api/v2/stops", Some(ADMIN)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["count"], 1);
    let stop = &answer["stops"][0];
    assert_eq!(stop["run_id"], "run-2");
    assert_eq!(stop["cause"]["class"], "quota");
    assert_eq!(stop["cause"]["code"], "window_exhausted");
    assert_eq!(stop["cause"]["phase"], "implement");
    assert_eq!(stop["classified"], true);
}

// DIGEST-DEPLOY-01: the daily digest is readable by the owner only, with its schedule and when the next one may go.
#[tokio::test]
async fn the_daily_digest_is_served_to_the_owner_only() {
    let (_dir, _state, router) = seeded(true);
    let (status, answer) = call(&router, "/api/v2/stops/digest", Some(ADMIN)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["count"], 0);
    assert_eq!(answer["stops"], serde_json::json!([]));
    assert_eq!(answer["last"], serde_json::Value::Null);
    assert_eq!(answer["schedule"]["hour"], 8);
    assert!(answer["next_at"].is_string(), "{answer}");
    let (status, _) = call(&router, "/api/v2/stops/digest", Some(BRAIN)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn stops_answers_503_without_a_classifier() {
    let (_dir, _state, router) = seeded(false);
    let (status, body) = call(&router, "/api/v2/stops", Some(ADMIN)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"]["message"].as_str().unwrap().contains("classifier"));
}

#[tokio::test]
async fn time_sums_a_cards_spans_to_its_wall_clock() {
    let (_dir, _state, router) = seeded(true);
    let (status, answer) = call(&router, "/api/v2/time?card=card-1", Some(ADMIN)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let spans = answer["spans"].as_array().unwrap();
    let sum: f64 = spans.iter().map(|s| s["seconds"].as_f64().unwrap()).sum();
    assert_eq!(sum, answer["wall_clock_s"].as_f64().unwrap());
    // 100 s from the card's creation to its run, then 100 s queued as a step, then it executes.
    assert_eq!(answer["totals"]["queued"], 200.0);
    assert!(answer["totals"]["executing.agent"].as_f64().unwrap() > 0.0);
    assert_eq!(answer["unattributed_s"], 0.0);
    assert_eq!(answer["card"]["open"], true);
    let (week_status, week) = call(&router, "/api/v2/time?week=current", Some(ADMIN)).await;
    assert_eq!(week_status, StatusCode::OK);
    assert_eq!(week["scope"], "week");
    // The card was created a week before "now", so it is open in this week and the last one.
    let (_, last) = call(&router, "/api/v2/time?week=last", Some(ADMIN)).await;
    assert!(
        week["cards"].as_i64().unwrap() + last["cards"].as_i64().unwrap() >= 1,
        "{week} {last}"
    );
}

#[tokio::test]
async fn time_refuses_what_it_cannot_answer() {
    let (_dir, _state, router) = seeded(true);
    assert_eq!(
        call(&router, "/api/v2/time", Some(ADMIN)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, "/api/v2/time?card=card-1&week=current", Some(ADMIN))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, "/api/v2/time?week=someday", Some(ADMIN)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, "/api/v2/time?card=nope", Some(ADMIN)).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn only_the_owner_reads_these_surfaces() {
    let (_dir, _state, router) = seeded(true);
    for path in ["/api/v2/ask?q=status", "/api/v2/stops", "/api/v2/time?week=current"] {
        let (status, body) = call(&router, path, Some(BRAIN)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        assert_eq!(body["error"]["message"], "Workspace owner authentication required");
        assert_eq!(body["error"]["code"], "forbidden");
        let (status, _) = call(&router, path, None).await;
        assert_ne!(status, StatusCode::OK, "{path} answered without credentials");
    }
}

#[tokio::test]
async fn the_ledger_index_follows_the_journal_as_it_grows() {
    let (_dir, state, router) = seeded(true);
    let (_, before) = call(&router, "/api/v2/time?card=card-1", Some(ADMIN)).await;
    assert_eq!(before["totals"].get("executing.command"), None);
    append(
        &state.journal,
        300,
        "job.queued",
        Some("run-1"),
        json!({"job_id": "job-2", "stage": "test"}),
    );
    append(
        &state.journal,
        310,
        "job.succeeded",
        Some("run-1"),
        json!({"job_id": "job-1", "stage": "implement"}),
    );
    append(
        &state.journal,
        320,
        "job.started",
        Some("run-1"),
        json!({"job_id": "job-2", "stage": "test", "machine": "host-a"}),
    );
    let (_, after) = call(&router, "/api/v2/time?card=card-1", Some(ADMIN)).await;
    assert!(after["totals"]["executing.command"].as_f64().unwrap() > 0.0, "{after}");
    let sum: f64 = after["spans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["seconds"].as_f64().unwrap())
        .sum();
    assert_eq!(sum, after["wall_clock_s"].as_f64().unwrap());
}
