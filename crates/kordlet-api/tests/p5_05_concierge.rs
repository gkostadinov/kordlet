//! P5-05: the concierge's T1 answer behind `GET /api/v2/ask`. The card's `deeper` names the tier, the route and the
//! reason; a streamed ask sends the T0 card first, then the T1 session under it (on a provider key only where custody
//! is isolated), or the T2 route with the reason T1 did not answer.

mod p1_15_support;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_domain::View;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use kordlet_secrets::custody::{CustodyCheck, CustodyIsolation, SharedReason};
use kordlet_testkit::fake_endpoint::ForgeServer;
use kordlet_types::{TsUs, rfc3339};
use p1_15_support::{ADMIN, ManualClock, auth_for, open_journal, settings};
use serde_json::{Value, json};
use tower::ServiceExt;

fn ago(seconds: i64) -> String {
    rfc3339(TsUs((1_800_000_000 - seconds) * TsUs::SECOND))
}

fn put<T: V1Entity>(journal: &kordlet_journal::Journal, entity: &T) {
    let id = entity.doc_id().expect("an id");
    let doc = entity.to_doc(&id, 1);
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&doc))
        .wait()
        .expect("document stored");
}

/// A controller with `domain` as its configuration over a card in flight whose worker is at capacity and whose next
/// step queues behind it.
fn rig(domain: Value) -> (tempfile::TempDir, AppState, Router) {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    put(
        &journal,
        &Card::from_v1(
            &json!({"id": "card-1", "project": "demo", "title": "Add CSV export", "lane": "implement",
            "run_id": "run-1", "run_history": [], "created_at": ago(900), "updated_at": ago(60)}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Run::from_v1(
            &json!({"id": "run-1", "project": "demo", "idea": "Add CSV export", "status": "implementing",
            "card_id": "card-1", "created_at": ago(800), "updated_at": ago(60), "summary": ""}),
        )
        .unwrap(),
    );
    for (id, status, extra) in [
        (
            "job-1",
            "running",
            json!({"worker_id": "worker-1", "started_at": ago(300)}),
        ),
        ("job-2", "queued", json!({"depends_on": ["job-1"]})),
    ] {
        let mut doc = json!({"id": id, "run_id": "run-1", "project": "demo", "stage": "implement",
            "harness": "codex", "status": status, "created_at": ago(400)});
        for (k, v) in extra.as_object().unwrap() {
            doc[k] = v.clone();
        }
        put(&journal, &Step::from_v1(&doc).unwrap());
    }
    put(
        &journal,
        &Worker::from_v1(&json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"],
            "projects": ["demo"], "capacity": 1}))
        .unwrap(),
    );
    let mut config = kordlet_controller::Config::default();
    config.domain = kordlet_domain::config::Config::from_v1(&domain);
    let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
    let state = AppState {
        controller: handle,
        auth: auth_for(&journal, &clock, settings("localhost", "http://localhost:8788")),
        journal,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: None,
        services: Default::default(),
    };
    let router = app(state.clone(), Vec::new());
    (dir, state, router)
}

async fn get(router: &Router, path: &str, stream: bool) -> (StatusCode, String, String) {
    let mut builder = Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "localhost:8788")
        .header("authorization", format!("Bearer {ADMIN}"));
    if stream {
        builder = builder.header("accept", "text/event-stream");
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let kind = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, kind, String::from_utf8_lossy(&body).into_owned())
}

/// The events of an SSE body, in order: (event, data).
fn events(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter_map(|block| {
            let event = block.lines().find_map(|l| l.strip_prefix("event: "))?;
            let data = block.lines().find_map(|l| l.strip_prefix("data: ")).unwrap_or("null");
            Some((event.to_string(), serde_json::from_str(data).unwrap_or(Value::Null)))
        })
        .collect()
}

fn names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(e, _)| e.as_str()).collect()
}

fn check(isolation: CustodyIsolation) -> CustodyCheck {
    CustodyCheck {
        isolation,
        reason: Some(SharedReason::AgentOwnsStore),
    }
}

// With no API account and no model calls the card says T2 and why, and a streamed ask sends the card, then the T2
// route (an evidence-only answer, v1's isolation) with that reason.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_provider_or_model_calls_the_question_goes_to_t2_with_the_reason() {
    let (_dir, _state, router) = rig(json!({}));
    let (status, _, body) = get(&router, "/api/v2/ask?q=why%20is%20card-1%20slow%3F&project=demo", false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let card: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(card["tier"], "T0");
    let deeper = &card["deeper"];
    assert_eq!(
        (deeper["tier"].as_str(), deeper["available"].as_bool()),
        (Some("T2"), Some(false))
    );
    assert!(
        deeper["reason"].as_str().unwrap().contains("No API account"),
        "{deeper}"
    );
    assert_eq!(
        deeper["t2"],
        json!({"tier": "T2", "method": "POST", "path": "/api/v1/ask",
            "body": {"text": "why is card-1 slow?", "project": "demo"},
            "isolation": "evidence-only: an empty directory, no repository, no tools"})
    );

    let (status, kind, body) = get(&router, "/api/v2/ask?q=why%20is%20card-1%20slow%3F&project=demo", true).await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "text/event-stream"));
    let got = events(&body);
    assert_eq!(names(&got), ["card", "t2", "done"]);
    assert_eq!(got[0].1["tier"], "T0");
    assert!(
        got[1].1["reason"].as_str().unwrap().contains("model calls"),
        "{}",
        got[1].1
    );
}

// A provider with the concierge role answers only where custody is isolated: on a shared_user host the card says T2
// and why; once custody is isolated the streamed ask sends the card, then the T1 session under it (a read-only tool
// call, then the answer with its chips, never executed), and the ask queues nothing for a worker.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_key_answers_t1_under_the_card_only_where_custody_is_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let call = |name: &str, args: Value| {
        json!({"status": 200, "body": {"choices": [{"finish_reason": "tool_calls", "message": {"content": null,
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": name,
            "arguments": args.to_string()}}]}}], "usage": {"prompt_tokens": 500, "completion_tokens": 20}}})
    };
    let server = ForgeServer::start(
        &dir.path().join("provider"),
        &json!({"script": [{"match": "POST /v1/chat/completions", "responses": [
            call("explain_wait", json!({"run_id": "run-1"})),
            call("answer", json!({"text": "job-2 waits for job-1, which has run for 5 minutes.",
                "chips": [{"label": "Open the card", "action": "open_card", "target": "card-1"},
                          {"label": "Cancel it", "action": "cancel_run", "target": "run-1"}]})),
        ]}]}),
    )
    .unwrap();
    let (_dir, state, router) = rig(json!({"model_providers": {"local": {"preset": "openai-compatible",
        "endpoint": server.url(), "model": "small", "roles_allowed": ["concierge"],
        "loopback_unauthenticated": true}},
        "projects": {"demo": {"archive_privacy": ["local"]}}}));
    state
        .controller
        .record_custody(check(CustodyIsolation::SharedUser))
        .await;
    let (_, _, body) = get(&router, "/api/v2/ask?q=what%20is%20next%3F", false).await;
    let card: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(card["deeper"]["tier"], "T2");
    assert!(
        card["deeper"]["reason"].as_str().unwrap().contains("`shared_user`"),
        "{}",
        card["deeper"]
    );
    let (_, _, body) = get(&router, "/api/v2/ask?q=what%20is%20next%3F", true).await;
    assert_eq!(names(&events(&body)), ["card", "t2", "done"]);
    assert!(server.requests().is_empty(), "no turn went to the provider");

    state.controller.record_custody(check(CustodyIsolation::Isolated)).await;
    let queued_before = state.controller.live().queued_steps().len();
    let (_, _, body) = get(&router, "/api/v2/ask?q=what%20is%20next%3F", false).await;
    let card: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (
            card["deeper"]["tier"].as_str(),
            card["deeper"]["route"]["kind"].as_str()
        ),
        (Some("T1"), Some("api"))
    );
    assert!(server.requests().is_empty(), "the JSON answer runs no model");
    let (_, _, body) = get(&router, "/api/v2/ask?q=what%20is%20next%3F", true).await;
    let got = events(&body);
    assert_eq!(
        names(&got),
        ["card", "t1.started", "t1.tool", "t1.answer", "done"],
        "{body}"
    );
    assert_eq!(
        got[1].1["route"],
        json!({"kind": "api", "provider": "local", "model": "small"})
    );
    assert_eq!(got[2].1, json!({"tool": "explain_wait", "input": {"run_id": "run-1"}}));
    let answer = &got[3].1;
    assert_eq!(answer["text"], "job-2 waits for job-1, which has run for 5 minutes.");
    assert_eq!(
        answer["chips"],
        json!([{"label": "Open the card", "action": "open_card", "target": "card-1", "executed": false}])
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let second = requests[1].body["messages"].to_string();
    assert!(second.contains("dependencies"), "the tool's result reached the model");
    assert_eq!(
        state.controller.live().queued_steps().len(),
        queued_before,
        "nothing was queued"
    );
    assert!(
        state
            .controller
            .live()
            .queued_steps()
            .iter()
            .all(|s| s.stage() != "model_call")
    );
}

// A project whose privacy list does not name the concierge's provider is withheld on the provider route too: the tool
// that reads its run answers nothing about it, so its material never reaches the provider.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_that_does_not_allow_the_provider_is_withheld_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let call = |name: &str, args: Value| {
        json!({"status": 200, "body": {"choices": [{"finish_reason": "tool_calls", "message": {"content": null,
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": name,
            "arguments": args.to_string()}}]}}], "usage": {"prompt_tokens": 500, "completion_tokens": 20}}})
    };
    let server = ForgeServer::start(
        &dir.path().join("provider"),
        &json!({"script": [{"match": "POST /v1/chat/completions", "responses": [
            call("explain_wait", json!({"run_id": "run-1"})),
            call("answer", json!({"text": "Nothing to say.", "chips": []})),
        ]}]}),
    )
    .unwrap();
    let (_dir, state, router) = rig(json!({"model_providers": {"local": {"preset": "openai-compatible",
        "endpoint": server.url(), "model": "small", "roles_allowed": ["concierge"],
        "loopback_unauthenticated": true}},
        "projects": {"demo": {"archive_privacy": ["codex"]}}}));
    state.controller.record_custody(check(CustodyIsolation::Isolated)).await;
    let (_, _, body) = get(&router, "/api/v2/ask?q=what%20is%20next%3F", true).await;
    assert!(names(&events(&body)).contains(&"t1.answer"), "{body}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let sent = format!("{} {}", requests[0].body["messages"], requests[1].body["messages"]);
    assert!(
        !sent.contains("Add CSV export"),
        "the project's card title never reached the provider: {sent}"
    );
    assert!(
        !sent.contains("dependencies"),
        "the withheld run's wait was not explained: {sent}"
    );
}
