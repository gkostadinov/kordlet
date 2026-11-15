//! P6-06 on the controller: the frames of an archive step reach memory only from the worker holding its lease, only
//! as summaries, entities and locators, and nothing of them is journaled; `POST /api/v2/archive/import` is the
//! owner's and goes to the domain's scheduler. Requests go through the router or the handler in process.

mod p1_15_support;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use kordlet_api::state::{ApiConfig, AppState, MemoryStore, Services};
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_types::{Clock, EntityDoc, LeaseState};
use p1_15_support::{ADMIN, BRAIN, ManualClock, auth_for, open_journal, settings};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

const ORIGIN: &str = "http://localhost:8788";
const CANARY: &str = "CANARY-p606-body-3d1e";
const TOKEN: &str = "archive-lease-token-0123456789abcdef";

fn doc<T: V1Entity>(value: Value) -> EntityDoc {
    let entity = T::from_v1(&value).expect("a valid v1 document");
    let id = entity.doc_id().expect("an id");
    entity.to_doc(&id, 1)
}

fn key() -> String {
    "ab".repeat(32)
}

async fn started() -> (tempfile::TempDir, AppState, Router) {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    let now = clock.now().0;
    let until = now + 90_000_000;
    let run = doc::<Run>(
        json!({"id": "run-a", "project": "demo", "kind": "archive_import", "status": "running",
        "cycle": 0, "created_at": "2027-01-15T08:00:00+00:00", "summary": "s"}),
    );
    let step = doc::<Step>(
        json!({"id": "job-a", "run_id": "run-a", "project": "demo", "stage": "archive",
        "status": "running", "attempt": 1, "max_attempts": 1, "worker_id": "worker-1", "lease_token": null,
        "lease_token_sha256": hex::encode(kordlet_domain::lease::token_sha256(TOKEN)),
        "lease_until": until as f64 / 1e6, "depends_on": [], "result": {}, "harness": null,
        "requirements": {"machines": ["macbook"], "lane": "background"}}),
    );
    let lease = LeaseState {
        step: "job-a".into(),
        attempt: 1,
        token_hash: kordlet_domain::lease::token_sha256(TOKEN).to_vec(),
        lease_until_us: until as u64,
        last_beat_us: now as u64,
    };
    journal
        .writer()
        .submit(move |tx| {
            tx.put_entity(&run)?;
            tx.put_entity(&step)?;
            tx.lease_put(&lease)?;
            Ok(())
        })
        .await
        .unwrap();
    let handle = kordlet_testkit::sut::start_controller_with(
        kordlet_controller::Config::default(),
        journal.clone(),
        clock.clone(),
    );
    let auth = auth_for(&journal, &clock, settings("localhost", ORIGIN));
    let state = AppState {
        controller: handle,
        journal,
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: None,
        services: Arc::new(Services {
            memory: Some(MemoryStore::open(&dir.path().join("memory.db")).unwrap()),
            ..Default::default()
        }),
    };
    let router = app(state.clone(), Vec::new());
    (dir, state, router)
}

fn frame() -> Value {
    json!({"project": "demo", "session_key": key(), "machine": "macbook", "origin_provider": "claude",
        "summariser": "local", "summary": "The owner chose a smaller CSV export.", "entities": ["reports"],
        "owner_turns": 1, "updated_at": "2027-01-10T08:00:00Z",
        "locators": [{"session_key": key(), "message_order": 4, "text_offset": 0, "label": "owner"}]})
}

fn body(token: &str, frames: Vec<Value>) -> Map<String, Value> {
    json!({"job_id": "job-a", "lease_token": token, "frames": frames})
        .as_object()
        .cloned()
        .unwrap()
}

async fn answer(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn frames_become_episodes_only_under_the_lease_and_no_body_text_reaches_the_journal_or_memory() {
    let (dir, state, _router) = started().await;
    let mut leaky = frame();
    leaky["session_key"] = json!("cd".repeat(32));
    leaky["locators"][0]["session_key"] = json!("cd".repeat(32));
    leaky["transcript"] = json!(format!("{CANARY} the private message text"));
    let mut other = frame();
    other["project"] = json!("elsewhere");
    let reply = kordlet_api::v2::archive::receive(&state, "worker-1", body(TOKEN, vec![frame(), leaky, other]))
        .await
        .expect("the lease holder is heard");
    let (status, got) = answer(reply).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got, json!({"ok": true, "stored": 1, "unchanged": 0, "refused": 2}));
    // Without the lease, or as another worker, nothing is stored.
    assert!(
        kordlet_api::v2::archive::receive(&state, "worker-1", body("wrong-token-0123456789abcdef", vec![frame()]))
            .await
            .is_err()
    );
    assert!(
        kordlet_api::v2::archive::receive(&state, "worker-2", body(TOKEN, vec![frame()]))
            .await
            .is_err()
    );
    let summary = state
        .services
        .memory
        .clone()
        .unwrap()
        .with(|m| {
            m.conn()
                .query_row("SELECT summary FROM episodes WHERE stage = 'archive'", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
        })
        .await
        .unwrap();
    assert_eq!(summary, "The owner chose a smaller CSV export.");
    // The canary: no file beside the journal (the journal, its WAL, memory.db) holds the body text.
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes.windows(CANARY.len()).any(|w| w == CANARY.as_bytes()),
                "body text in {}",
                path.display()
            );
        }
    }
}

async fn post(router: &Router, bearer: &str, body: Value) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v2/archive/import")
        .header("host", "localhost:8788")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .header("origin", ORIGIN)
        .header("idempotency-key", "archive-import-0001")
        .body(Body::from(body.to_string()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    answer(router.clone().oneshot(request).await.unwrap()).await
}

#[tokio::test]
async fn only_the_owner_schedules_an_import_and_the_scheduler_answers() {
    let (_dir, _state, router) = started().await;
    let (status, _) = post(&router, BRAIN, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // No worker reports the reader on this controller: the domain says to name the machine.
    let (status, refused) = post(&router, ADMIN, json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("--machine"), "{refused}");
    let (status, _) = post(&router, ADMIN, json!({"machine": "macbook", "transcript": "x"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
