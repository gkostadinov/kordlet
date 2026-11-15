//! P6-05: notes the owner's machine read from a directory go into memory through
//! `POST /api/v2/memory/import/knowledge`, and `GET /api/v2/memory/export/knowledge` gives back the notes memory
//! generates; an exported note imported again changes nothing, and an edited line of one comes back as a
//! candidate. Owner only. Requests go through the router in process.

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
use kordlet_api::state::{ApiConfig, AppState, MemoryStore, Services};
use p1_15_support::{ADMIN, BRAIN, ManualClock, auth_for, open_journal, settings};
use serde_json::{Value, json};
use tower::ServiceExt;

const ORIGIN: &str = "http://localhost:8788";

fn started() -> (tempfile::TempDir, Router) {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    let handle = kordlet_testkit::sut::start_controller_with(
        kordlet_controller::Config::default(),
        journal.clone(),
        clock.clone(),
    );
    let auth: Auth = auth_for(&journal, &clock, settings("localhost", ORIGIN));
    let memory = MemoryStore::open(&dir.path().join("memory.db")).unwrap();
    let state = AppState {
        controller: handle,
        journal,
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: None,
        services: Arc::new(Services {
            memory: Some(memory),
            ..Default::default()
        }),
    };
    let router = app(state, Vec::new());
    (dir, router)
}

async fn call(router: &Router, method: &str, path: &str, bearer: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8788")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"));
    if body.is_some() {
        request = request
            .header("origin", ORIGIN)
            .header("idempotency-key", format!("knowledge-{}", path.len()));
    }
    let mut request = request
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn notes(lines: &str) -> Value {
    json!({"dir_name": "team-notes", "notes": [{"name": "deploys.md", "text": lines, "modified_us": 1_000_000}]})
}

#[tokio::test]
async fn notes_go_in_as_facts_come_back_as_notes_and_an_edit_is_only_a_candidate() {
    let (_dir, router) = started();
    let (status, imported) = call(
        &router,
        "POST",
        "/api/v2/memory/import/knowledge",
        ADMIN,
        Some(notes(
            "# Deploys\n- Staging deploys on merge\n- Production needs a tap\n",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(
        (imported["added"].as_u64(), imported["disputes"].as_u64()),
        (Some(2), Some(0))
    );
    // The same notes again change nothing.
    let (_, again) = call(
        &router,
        "POST",
        "/api/v2/memory/import/knowledge",
        ADMIN,
        Some(notes(
            "# Deploys\n- Staging deploys on merge\n- Production needs a tap\n",
        )),
    )
    .await;
    assert_eq!(
        (again["added"].as_u64(), again["unchanged"].as_u64()),
        (Some(0), Some(2))
    );

    let (status, exported) = call(&router, "GET", "/api/v2/memory/export/knowledge", ADMIN, None).await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let files = exported["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], "deploys.md");
    let text = files[0]["text"].as_str().unwrap().to_string();
    assert!(text.contains("Staging deploys on merge (verified "), "{text}");

    // The export imported back is unchanged; a hand-edited line of it is a candidate, never a fact.
    let edited = text.replace("Production needs a tap", "Production deploys itself");
    let body = json!({"dir_name": "export", "notes": [{"name": "deploys.md", "text": edited}]});
    let (_, back) = call(&router, "POST", "/api/v2/memory/import/knowledge", ADMIN, Some(body)).await;
    assert_eq!((back["added"].as_u64(), back["unchanged"].as_u64()), (Some(0), Some(1)));
    assert_eq!(back["candidates"], json!(["Production deploys itself"]));
}

#[tokio::test]
async fn only_the_owner_imports_and_only_plain_note_names_are_taken() {
    let (_dir, router) = started();
    let (status, _) = call(
        &router,
        "POST",
        "/api/v2/memory/import/knowledge",
        BRAIN,
        Some(notes("- a fact\n")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for bad in ["../up.md", "sub/x.md", ".hidden.md", "notes.txt"] {
        let body = json!({"dir_name": "d", "notes": [{"name": bad, "text": "- x\n"}]});
        let (status, _) = call(&router, "POST", "/api/v2/memory/import/knowledge", ADMIN, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let body = json!({"dir_name": "../d", "notes": [{"name": "x.md", "text": "- x\n"}]});
    assert_eq!(
        call(&router, "POST", "/api/v2/memory/import/knowledge", ADMIN, Some(body))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (status, _) = call(
        &router,
        "GET",
        "/api/v2/memory/export/knowledge?scope=machine:m",
        ADMIN,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an export is global or one project's");
}

#[tokio::test]
async fn history_rows_become_episodes_once_and_only_the_owner_imports_them() {
    let (_dir, router) = started();
    let row = json!({"session_key": "ab".repeat(32), "project": "demo", "provider": "claude", "machine": "macbook",
        "source_session_id": "sess-1", "project_path": "/Users/example/src/demo", "title": "Add a CSV export",
        "message_count": 12, "last_message_at": "2026-10-02T10:00:00Z", "updated_at": "2026-10-02T10:00:00Z",
        "run_id": "run-1", "card_id": "card-1"});
    let body = json!({"rows": [row.clone()]});
    let (status, _) = call(
        &router,
        "POST",
        "/api/v2/memory/import/history",
        BRAIN,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, got) = call(
        &router,
        "POST",
        "/api/v2/memory/import/history",
        ADMIN,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got, json!({"added": 1, "updated": 0, "unchanged": 0, "refused": 0}));
    let (_, again) = call(&router, "POST", "/api/v2/memory/import/history", ADMIN, Some(body)).await;
    assert_eq!(
        (again["added"].as_u64(), again["unchanged"].as_u64()),
        (Some(0), Some(1))
    );
    let (status, _) = call(
        &router,
        "POST",
        "/api/v2/memory/import/history",
        ADMIN,
        Some(json!({"rows": []})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let extra = json!({"rows": [row], "body": "CANARY"});
    let (status, _) = call(&router, "POST", "/api/v2/memory/import/history", ADMIN, Some(extra)).await;
    assert!(
        status.is_client_error(),
        "a request with fields beyond rows is refused: {status}"
    );
}
