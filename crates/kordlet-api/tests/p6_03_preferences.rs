//! P6-03: the owner's one-tap confirm of a preference consolidation found in the owner's own words
//! (`GET /api/v2/memory/preferences`, `POST /api/v2/memory/preferences/<id>/confirm`). Only the owner confirms.

mod p1_15_support;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use kordlet_api::state::{MemoryStore, Services};
use kordlet_memory::acl::Scope;
use p1_15_support::{ADMIN, BRAIN, rig};
use serde_json::Value;
use tower::ServiceExt;

async fn send(router: &Router, method: &str, path: &str, token: &str) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8788")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owner_confirms_a_preference_and_it_becomes_an_owner_stated_fact() {
    let r = rig();
    let store = MemoryStore::open(&r.dir.path().join("memory.db")).unwrap();
    let ids = store
        .with(|m| {
            kordlet_memory::continuity::record(
                m,
                &Scope::Project("demo".into()),
                "message:msg-1",
                b"Fine. Never force-push to main.",
                1,
            )
        })
        .await
        .unwrap()
        .unwrap();
    let mut state = r.state();
    state.services = Arc::new(Services {
        memory: Some(store.clone()),
        ..Default::default()
    });
    let router = app(state, Vec::new());
    let (status, listed) = send(&router, "GET", "/api/v2/memory/preferences", ADMIN).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["items"][0]["quote"], "Never force-push to main");
    assert_eq!(listed["items"][0]["status"], "unconfirmed");
    let confirm = format!("/api/v2/memory/preferences/{}/confirm", ids[0]);
    let (status, _) = send(&router, "POST", &confirm, BRAIN).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a session cannot confirm the owner's preference"
    );
    let (status, done) = send(&router, "POST", &confirm, ADMIN).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let fact = done["fact_id"].as_str().unwrap().to_string();
    let (_, shown) = send(&router, "GET", &format!("/api/v2/memory/facts/{fact}"), ADMIN).await;
    assert_eq!(
        (shown["trust"].as_str(), shown["statement"].as_str()),
        (Some("owner_stated"), Some("Never force-push to main"))
    );
    let (_, after) = send(&router, "GET", "/api/v2/memory/preferences", ADMIN).await;
    assert!(after["items"].as_array().unwrap().is_empty());
    let (status, _) = send(
        &router,
        "POST",
        "/api/v2/memory/preferences/PR-000000000000/confirm",
        ADMIN,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
