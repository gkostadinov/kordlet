//! P10-05: the owner's phone registers its Expo push token at `POST /api/v2/push/devices`. One phone is one
//! subscription however often it registers, a token that is not Expo's is refused, and only the owner may register.
//! Requests go through the router in process: no socket, no phone, no simulator.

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
use kordlet_controller::push::subscriptions;
use p1_15_support::{ADMIN, BRAIN, ManualClock, auth_for, open_journal, settings};
use serde_json::{Value, json};
use tower::ServiceExt;

const ORIGIN: &str = "http://localhost:8788";
const PHONE: &str = "ExponentPushToken[phone-one_0123456789]";

fn started() -> (tempfile::TempDir, AppState, Router) {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    let handle = kordlet_testkit::sut::start_controller_with(
        kordlet_controller::Config::default(),
        journal.clone(),
        clock.clone(),
    );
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

async fn register(router: &Router, token: &str, bearer: &str, key: &str) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v2/push/devices")
        .header("host", "localhost:8788")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .header("origin", ORIGIN)
        .header("idempotency-key", key)
        .body(Body::from(json!({"token": token}).to_string()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn phones(state: &AppState) -> Vec<String> {
    subscriptions(&state.journal)
        .into_iter()
        .filter_map(|s| s.endpoint.strip_prefix("expo:").map(str::to_string))
        .collect()
}

#[tokio::test]
async fn a_phone_registers_once_however_often_it_asks() {
    let (_dir, state, router) = started();
    let (first, body) = register(&router, PHONE, ADMIN, "push-device-key-1").await;
    assert_eq!(first, StatusCode::CREATED, "{body}");
    assert!(body["id"].as_str().is_some_and(|id| id.starts_with("expo-")), "{body}");
    // The owner taps "Turn on notifications" again, or reinstalls: still one subscription, so one push per event.
    let (again, _) = register(&router, PHONE, ADMIN, "push-device-key-2").await;
    assert_eq!(again, StatusCode::CREATED);
    assert_eq!(phones(&state), vec![PHONE.to_string()]);
    // A second phone is a second subscription.
    let other = "ExpoPushToken[phone-two]";
    assert_eq!(
        register(&router, other, ADMIN, "push-device-key-3").await.0,
        StatusCode::CREATED
    );
    assert_eq!(phones(&state), vec![PHONE.to_string(), other.to_string()]);
}

#[tokio::test]
async fn only_an_expo_token_from_the_owner_is_taken() {
    let (_dir, state, router) = started();
    for (i, bad) in ["https://exp.host/--/api/v2/push/send", "ExponentPushToken[a b]", ""]
        .into_iter()
        .enumerate()
    {
        let (status, body) = register(&router, bad, ADMIN, &format!("push-bad-key-{i}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    let (status, _) = register(&router, PHONE, BRAIN, "push-brain-key-1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(phones(&state).is_empty());
}
