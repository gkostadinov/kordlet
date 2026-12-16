//! CARD-ATTACH-01: the owner's files on a card in `/api/v2`: upload, list, details, bytes, pin, remove, and the card
//! and step views that carry them.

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
        &Card::from_v1(
            &json!({"id": "card-3", "project": "demo", "title": "Old", "lane": "backlog", "revision": 1,
            "run_history": [], "created_at": iso(10), "updated_at": iso(20), "deleted_at": iso(30)}),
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

fn envelope(body: &Value) -> (&str, &str) {
    (
        body["error"]["code"].as_str().unwrap_or("<none>"),
        body["error"]["message"].as_str().unwrap_or("<none>"),
    )
}

struct Call {
    path: String,
    token: &'static str,
}

impl Call {
    fn get(path: &str) -> Call {
        Call {
            path: path.to_string(),
            token: ADMIN,
        }
    }

    async fn send(self, router: &Router) -> (StatusCode, Value) {
        let (status, bytes, _) = raw(router, "GET", &self.path, self.token, None, "", Vec::new(), None).await;
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-pixels-";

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

async fn upload(router: &Router, card: &str, key: &str, content_type: &str, bytes: &[u8]) -> (StatusCode, Value) {
    let path = format!("/api/v2/cards/{card}/attachments?name=shot.png");
    let (status, body, _) = raw(
        router,
        "POST",
        &path,
        ADMIN,
        Some(key),
        content_type,
        bytes.to_vec(),
        None,
    )
    .await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn json_call(router: &Router, method: &str, path: &str, key: &str, body: Value) -> (StatusCode, Value) {
    let (status, bytes, _) = raw(
        router,
        method,
        path,
        ADMIN,
        Some(key),
        "application/json",
        body.to_string().into_bytes(),
        None,
    )
    .await;
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn message(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or("<none>")
}

#[tokio::test]
async fn a_png_is_attached_pinned_and_listed_with_its_details_and_bytes() {
    let (_dir, _state, router) = seeded();
    let (status, file) = upload(&router, "card-2", "attach-key-0001", "image/png", PNG).await;
    assert_eq!(status, StatusCode::CREATED, "{file}");
    assert_eq!(
        (file["name"].as_str(), file["type"].as_str(), file["kind"].as_str()),
        (Some("shot.png"), Some("image/png"), Some("image"))
    );
    assert_eq!(
        (file["pinned"].as_bool(), file["source"].as_str(), file["size"].as_u64()),
        (Some(true), Some("card"), Some(PNG.len() as u64))
    );
    let id = file["id"].as_str().unwrap().to_string();
    let (_, list) = {
        let (s, b) = (
            StatusCode::OK,
            Call::get("/api/v2/cards/card-2/attachments").send(&router).await.1,
        );
        (s, b)
    };
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["id"], file["id"]);
    let (status, details) = Call::get(&format!("/api/v2/cards/card-2/attachments/{id}"))
        .send(&router)
        .await;
    assert_eq!((status, &details["sha256"]), (StatusCode::OK, &file["sha256"]));
    let (status, bytes, headers) = raw(
        &router,
        "GET",
        &format!("/api/v2/cards/card-2/attachments/{id}/file"),
        ADMIN,
        None,
        "",
        Vec::new(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, PNG);
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let (_, other) = Call::get(&format!("/api/v2/cards/card-1/attachments/{id}"))
        .send(&router)
        .await;
    assert_eq!(envelope(&other).0, "not_found", "another card does not hold the file");
    let (_, card) = Call::get("/api/v2/cards/card-2").send(&router).await;
    assert_eq!(
        card["attachments"][0]["id"], file["id"],
        "the card view carries its files"
    );
    let (_, plain) = Call::get("/api/v2/cards/card-1").send(&router).await;
    assert!(
        plain.get("attachments").is_none(),
        "a card without files looks as before"
    );
}

#[tokio::test]
async fn a_file_that_is_wrong_is_refused_with_a_clear_message() {
    let (_dir, _state, router) = seeded();
    let (status, body) = upload(&router, "card-2", "attach-key-0002", "image/jpeg", PNG).await;
    assert_eq!(
        (status, message(&body)),
        (
            StatusCode::BAD_REQUEST,
            "The file is image/png, not the declared image/jpeg"
        )
    );
    let (status, body) = upload(&router, "card-2", "attach-key-0003", "image/png", b"").await;
    assert_eq!((status, message(&body)), (StatusCode::BAD_REQUEST, "The file is empty"));
    let (status, body) = upload(&router, "card-2", "attach-key-0004", "text/plain", b"hello").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message(&body).starts_with("Only PNG"), "{body}");
    let path = "/api/v2/cards/card-2/attachments?name=big.png";
    let big = vec![0u8; 16];
    let (status, bytes, _) = raw(
        &router,
        "POST",
        path,
        ADMIN,
        Some("attach-key-0005"),
        "image/png",
        big,
        Some(11 * 1024 * 1024),
    )
    .await;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(
        (status, message(&body)),
        (StatusCode::BAD_REQUEST, "The file is larger than 10 MB")
    );
    let (_, list) = Call::get("/api/v2/cards/card-2/attachments").send(&router).await;
    assert!(
        list["items"].as_array().unwrap().is_empty(),
        "a refused file leaves nothing behind"
    );
}

#[tokio::test]
async fn only_the_owner_attaches_and_a_card_in_trash_or_unknown_refuses() {
    let (_dir, _state, router) = seeded();
    let path = "/api/v2/cards/card-2/attachments?name=a.png";
    let (status, bytes, _) = raw(
        &router,
        "POST",
        path,
        BRAIN,
        Some("attach-key-0006"),
        "image/png",
        PNG.to_vec(),
        None,
    )
    .await;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!((status, envelope(&body).0), (StatusCode::FORBIDDEN, "forbidden"));
    let (status, body) = upload(&router, "card-3", "attach-key-0007", "image/png", PNG).await;
    assert_eq!(
        (status, message(&body)),
        (StatusCode::CONFLICT, "This card is in Trash; restore it first")
    );
    let (status, body) = upload(&router, "nope", "attach-key-0008", "image/png", PNG).await;
    assert_eq!((status, envelope(&body).0), (StatusCode::NOT_FOUND, "not_found"));
    let (status, bytes, _) = raw(&router, "POST", path, ADMIN, None, "image/png", PNG.to_vec(), None).await;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(
        (status, envelope(&body).0),
        (StatusCode::BAD_REQUEST, "idempotency_key_required")
    );
    let mut read = Call::get("/api/v2/cards/card-2/attachments");
    read.token = BRAIN;
    assert_eq!(read.send(&router).await.0, StatusCode::FORBIDDEN);
    let file = "/api/v2/cards/card-2/attachments/attachment-00000000000000000000000000000009";
    for (method, path) in [
        ("GET", file.to_string()),
        ("GET", format!("{file}/file")),
        ("POST", format!("{file}/pin")),
        ("DELETE", file.to_string()),
    ] {
        let (status, _, _) = raw(
            &router,
            method,
            &path,
            BRAIN,
            Some("owner-key-0001"),
            "application/json",
            br#"{"pinned":false}"#.to_vec(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
}

#[tokio::test]
async fn the_same_key_answers_the_first_file_and_another_file_under_it_conflicts() {
    let (_dir, _state, router) = seeded();
    let (status, first) = upload(&router, "card-2", "attach-key-0009", "image/png", PNG).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, again) = upload(&router, "card-2", "attach-key-0009", "image/png", PNG).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], first["id"]);
    let (_, list) = Call::get("/api/v2/cards/card-2/attachments").send(&router).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "a retry adds nothing");
    let other = b"\x89PNG\r\n\x1a\n-other-".to_vec();
    let (status, body) = upload(&router, "card-2", "attach-key-0009", "image/png", &other).await;
    assert_eq!(
        (status, message(&body)),
        (StatusCode::CONFLICT, "Attachment key was used for another request")
    );
}

#[tokio::test]
async fn an_accepted_upload_replays_even_after_the_card_reaches_its_file_limit() {
    let (_dir, _state, router) = seeded();
    let mut first = Value::Null;
    for n in 0..kordlet_domain::board::card::MAX_CARD_ATTACHMENTS {
        let (status, file) = upload(&router, "card-2", &format!("capacity-key-{n:04}"), "image/png", PNG).await;
        assert_eq!(status, StatusCode::CREATED, "{n}: {file}");
        if n == 0 {
            first = file;
        }
    }
    let (status, replay) = upload(&router, "card-2", "capacity-key-0000", "image/png", PNG).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["id"], first["id"]);
    let (status, refusal) = upload(&router, "card-2", "capacity-key-new", "image/png", PNG).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert!(message(&refusal).contains("file limit"), "{refusal}");
}

#[tokio::test]
async fn a_file_is_unpinned_pinned_and_removed_and_the_answers_are_the_card() {
    let (_dir, _state, router) = seeded();
    let (_, file) = upload(&router, "card-2", "attach-key-0010", "image/png", PNG).await;
    let path = format!("/api/v2/cards/card-2/attachments/{}", file["id"].as_str().unwrap());
    let (status, card) = json_call(
        &router,
        "POST",
        &format!("{path}/pin"),
        "pin-key-0001",
        json!({"pinned": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{card}");
    assert_eq!(
        (card["id"].as_str(), card["attachments"][0]["pinned"].as_bool()),
        (Some("card-2"), Some(false))
    );
    let (status, replay) = json_call(
        &router,
        "POST",
        &format!("{path}/pin"),
        "pin-key-0001",
        json!({"pinned": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(
        replay["revision"], card["revision"],
        "a pin replay journals no card change"
    );
    let (_, card) = json_call(
        &router,
        "POST",
        &format!("{path}/pin"),
        "pin-key-0002",
        json!({"pinned": true}),
    )
    .await;
    assert_eq!(card["attachments"][0]["pinned"], true);
    let (status, body) = json_call(
        &router,
        "POST",
        &format!("{path}/pin"),
        "pin-key-0003",
        json!({"pinned": true, "x": 1}),
    )
    .await;
    assert_eq!((status, envelope(&body).0), (StatusCode::BAD_REQUEST, "invalid_body"));
    let (status, card) = json_call(&router, "DELETE", &path, "del-key-0001", json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{card}");
    assert!(card.get("attachments").is_none(), "the card holds no file now: {card}");
    let (status, replay) = json_call(&router, "DELETE", &path, "del-key-0001", json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(
        replay["revision"], card["revision"],
        "a remove replay journals no card change"
    );
    let (status, gone) = Call::get(&path).send(&router).await;
    assert_eq!((status, envelope(&gone).0), (StatusCode::NOT_FOUND, "not_found"));
    let (status, body) = json_call(
        &router,
        "DELETE",
        "/api/v2/cards/card-3/attachments/attachment-00000000000000000000000000000009",
        "del-key-0002",
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn a_step_carries_the_files_it_was_given_and_how_many_were_left_out() {
    let (_dir, _state, router) = seeded();
    let (_, run) = Call::get("/api/v2/runs/run-1").send(&router).await;
    let step = &run["steps"][0];
    assert_eq!(step["attachments"][0]["name"], "a.png");
    assert_eq!(step["attachments"][0]["type"], "image/png");
    assert_eq!(step["attachments_omitted"], 2);
}
