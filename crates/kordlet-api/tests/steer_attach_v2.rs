//! STEER-ATTACH-01: the files a steer carries in `/api/v2`: uploaded unpinned to the card, then named by the steer.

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
use p1_15_support::{ADMIN, ManualClock, auth_for, open_journal, settings};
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
        &Card::from_v1(
            &json!({"id": "card-3", "project": "demo", "title": "Old", "lane": "backlog", "revision": 1,
            "run_history": [], "created_at": iso(10), "updated_at": iso(20), "deleted_at": iso(30)}),
        )
        .unwrap(),
    );
    put(
        &journal,
        &Card::from_v1(
            &json!({"id": "card-9", "project": "other", "title": "Elsewhere", "lane": "backlog",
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
            "attachments": [{"id": "attachment-00000000000000000000000000000001", "name": "a.png",
            "type": "image/png", "kind": "image", "size": 9, "sha256": "ab", "source": "card",
            "card_id": "card-1"}], "attachments_omitted": 2}),
        )
        .unwrap(),
    );
    let mut config = kordlet_controller::Config::default();
    config.domain.projects.insert(
        "demo".into(),
        json!({"authorization": "Test project", "allowed_harnesses": ["claude", "codex"]}),
    );
    config.domain.projects.insert(
        "other".into(),
        json!({"authorization": "Other project", "allowed_harnesses": ["claude", "codex"]}),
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

#[allow(clippy::too_many_arguments)]
async fn raw(
    router: &Router,
    method: &str,
    path: &str,
    token: &str,
    key: Option<&str>,
    content_type: &str,
    bytes: Vec<u8>,
    length: Option<usize>,
) -> (StatusCode, Vec<u8>, http::HeaderMap) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8788")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", ORIGIN)
        .header("content-type", content_type)
        .header("content-length", length.unwrap_or(bytes.len()).to_string());
    if let Some(key) = key {
        builder = builder.header("idempotency-key", key);
    }
    let mut request = builder.body(Body::from(bytes)).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes().to_vec(),
        headers,
    )
}

fn png(n: u8) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n-pixels-".to_vec();
    bytes.push(n);
    bytes
}

/// Uploads a PNG to the card, unpinned as the steer composer does; the answer is the file.
async fn upload(router: &Router, card: &str, n: u8, query: &str) -> (StatusCode, Value) {
    let path = format!("/api/v2/cards/{card}/attachments?name=shot{n}.png{query}");
    let (status, body, _) = raw(
        router,
        "POST",
        &path,
        ADMIN,
        Some(&format!("upload-key-{card}-{n}")),
        "image/png",
        png(n),
        None,
    )
    .await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn steer(router: &Router, card: &str, key: &str, body: Value) -> (StatusCode, Value) {
    let (status, bytes, _) = raw(
        router,
        "POST",
        &format!("/api/v2/cards/{card}/steers"),
        ADMIN,
        Some(key),
        "application/json",
        body.to_string().into_bytes(),
        None,
    )
    .await;
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn files(router: &Router, card: &str, count: u8) -> Vec<String> {
    let mut ids = Vec::new();
    for n in 0..count {
        let (status, file) = upload(router, card, n, "&pinned=false").await;
        // The same key and bytes answer the file already stored.
        assert!(status == StatusCode::CREATED || status == StatusCode::OK, "{file}");
        ids.push(file["id"].as_str().unwrap().to_string());
    }
    ids
}

fn code_and_message(body: &Value) -> (&str, &str) {
    (
        body["error"]["code"].as_str().unwrap_or("<none>"),
        body["error"]["message"].as_str().unwrap_or("<none>"),
    )
}

#[tokio::test]
async fn an_upload_with_pinned_false_is_kept_unpinned_and_without_it_is_pinned() {
    let (_dir, _state, router) = seeded();
    let (status, loose) = upload(&router, "card-1", 1, "&pinned=false").await;
    assert_eq!(status, StatusCode::CREATED, "{loose}");
    assert_eq!(loose["pinned"], json!(false));
    let (status, pinned) = upload(&router, "card-1", 2, "").await;
    assert_eq!(status, StatusCode::CREATED, "{pinned}");
    assert_eq!(pinned["pinned"], json!(true));
    let (status, bytes, _) = raw(
        &router,
        "GET",
        "/api/v2/cards/card-1/attachments",
        ADMIN,
        None,
        "",
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    let pins: Vec<bool> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["pinned"].as_bool().unwrap())
        .collect();
    assert_eq!(pins, [false, true], "the history shows both, only one is pinned");
}

#[tokio::test]
async fn a_steer_names_one_to_four_files_of_the_card_and_its_view_shows_them() {
    let (_dir, state, router) = seeded();
    for count in 1..=4u8 {
        let card_files = files(&router, "card-1", 4).await;
        let ids: Vec<String> = card_files.into_iter().take(count as usize).collect();
        let (status, view) = steer(
            &router,
            "card-1",
            &format!("steer-files-{count}"),
            json!({"text": format!("See {count}"), "attachments": ids}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{view}");
        let shown: Vec<&str> = view["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        assert_eq!(shown, ids.iter().map(String::as_str).collect::<Vec<_>>());
        let first = &view["attachments"][0];
        assert_eq!(
            (first["type"].as_str(), first["kind"].as_str()),
            (Some("image/png"), Some("image"))
        );
        assert!(first["sha256"].as_str().is_some_and(|s| s.len() == 64) && first["size"].as_u64().is_some());
    }
    let step = state.controller.live().step("job-1").unwrap().to_v1();
    assert_eq!(step["steering"].as_array().unwrap().len(), 4);
    assert_eq!(step["steering"][3]["attachments"].as_array().unwrap().len(), 4);
    assert!(
        step["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["card_id"] == "card-1"),
        "the job's own cut is unchanged"
    );
    assert_eq!(step["attachments"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_steer_naming_a_file_the_card_does_not_hold_or_too_many_is_refused_clearly() {
    let (_dir, _state, router) = seeded();
    let mine = files(&router, "card-1", 1).await;
    let (_, theirs) = upload(&router, "card-2", 7, "&pinned=false").await;
    let (_, elsewhere) = upload(&router, "card-9", 8, "&pinned=false").await;
    let unknown = "attachment-00000000000000000000000000000abc";
    for (n, (id, what)) in [
        (unknown.to_string(), "an unknown id"),
        (theirs["id"].as_str().unwrap().to_string(), "another card's file"),
        (elsewhere["id"].as_str().unwrap().to_string(), "another project's file"),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, e) = steer(
            &router,
            "card-1",
            &format!("steer-bad-{n}"),
            json!({"text": "x", "attachments": [id]}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {e}");
        let (code, message) = code_and_message(&e);
        assert_eq!(code, "bad_request");
        assert!(
            message.contains(&id) && message.contains("is not a file of this card"),
            "{what}: {message}"
        );
    }
    let (status, e) = steer(
        &router,
        "card-1",
        "steer-dup-1",
        json!({"text": "x", "attachments": [mine[0], mine[0]]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{e}");
    assert!(code_and_message(&e).1.contains("is listed twice"), "{e}");
    let five = files(&router, "card-1", 5).await;
    let (status, e) = steer(
        &router,
        "card-1",
        "steer-five-1",
        json!({"text": "x", "attachments": five}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{e}");
    assert_eq!(code_and_message(&e).1, "A steer can carry at most 4 attachments");
}

#[tokio::test]
async fn the_same_key_with_other_files_is_a_mismatch_and_with_the_same_files_answers_the_same_steer() {
    let (_dir, state, router) = seeded();
    let ids = files(&router, "card-1", 2).await;
    let body = json!({"text": "Look", "attachments": [ids[0]]});
    let (status, first) = steer(&router, "card-1", "steer-replay-9", body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, again) = steer(&router, "card-1", "steer-replay-9", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(
        (&again["id"], &again["attachments"]),
        (&first["id"], &first["attachments"])
    );
    for other in [
        json!({"text": "Look", "attachments": [ids[1]]}),
        json!({"text": "Look"}),
    ] {
        let (status, clash) = steer(&router, "card-1", "steer-replay-9", other).await;
        assert_eq!(
            (status, code_and_message(&clash).0),
            (StatusCode::CONFLICT, "idempotency_mismatch")
        );
    }
    let step = state.controller.live().step("job-1").unwrap().to_v1();
    assert_eq!(step["steering"].as_array().unwrap().len(), 1, "delivered once");
}

#[tokio::test]
async fn a_steer_without_files_answers_exactly_as_before() {
    let (_dir, state, router) = seeded();
    let (status, view) = steer(
        &router,
        "card-1",
        "steer-plain-1",
        json!({"text": "Plain", "mode": "queue"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{view}");
    assert!(view.get("attachments").is_none(), "{view}");
    let step = state.controller.live().step("job-1").unwrap().to_v1();
    assert!(step["steering"][0].get("attachments").is_none());
    let (status, e) = steer(
        &router,
        "card-1",
        "steer-plain-2",
        json!({"text": "Plain", "attachments": "x"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{e}");
}
