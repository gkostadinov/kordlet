//! The owner's approval decisions, passkey steps and learning undo are mutations (`docs/v2/security.md`): from a
//! browser they carry the exact configured `Origin` and an `Idempotency-Key`; a bearer client need not, but what it
//! sends must be valid.

mod p1_15_support;

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use p1_15_support::{ADMIN, ORIGIN, cookie, rig};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A POST with exactly these headers (and the test's host and peer).
async fn send_with(router: &Router, path: &str, headers: &[(&str, &str)], body: Value) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", "localhost:8788")
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::from(body.to_string())).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_decisions_and_undo_from_a_browser_carry_the_exact_origin_and_a_key() {
    let r = rig();
    let router = app(r.state(), Vec::new());
    let session = r.auth.open_session("test-key").await.unwrap();
    let cookie = cookie(&session);
    let bearer = format!("Bearer {ADMIN}");
    for (path, body) in [
        (
            "/api/v2/approvals/ap-x/decide",
            json!({"accepted": false, "channel": "web"}),
        ),
        ("/api/v2/approvals/ap-x/passkey/begin", json!({})),
        ("/api/v2/approvals/ap-x/passkey/complete", json!({})),
        ("/api/v2/learning/scope@1/undo", json!({})),
        ("/api/v2/learning/mode", json!({"scope": "project:demo", "mode": "off"})),
    ] {
        let (status, _) = send_with(
            &router,
            path,
            &[("cookie", &cookie), ("idempotency-key", "key-0001")],
            body.clone(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{path}: a browser's request without Origin"
        );
        let (status, answer) = send_with(&router, path, &[("cookie", &cookie), ("origin", ORIGIN)], body.clone()).await;
        assert_eq!(answer["error"]["code"], "idempotency_key_required", "{path}: {status}");
        let (status, answer) = send_with(
            &router,
            path,
            &[("cookie", &cookie), ("origin", ORIGIN), ("idempotency-key", "key-0002")],
            body.clone(),
        )
        .await;
        assert!(
            status != StatusCode::FORBIDDEN && answer["error"]["code"] != "idempotency_key_required",
            "{path}: both headers pass: {status} {answer}"
        );
        // A bearer client (the phone, the CLI) is no target of a cross-site request; a key it sends must be valid.
        let (status, answer) = send_with(&router, path, &[("authorization", &bearer)], body.clone()).await;
        assert!(
            status != StatusCode::FORBIDDEN && answer["error"]["code"] != "idempotency_key_required",
            "{path}: {status} {answer}"
        );
        let (_, answer) = send_with(
            &router,
            path,
            &[("authorization", &bearer), ("idempotency-key", "short")],
            body,
        )
        .await;
        assert_eq!(answer["error"]["code"], "idempotency_key_required", "{path}");
    }
}
