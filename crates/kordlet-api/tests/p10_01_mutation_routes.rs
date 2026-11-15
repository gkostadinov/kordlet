//! Every mutation route of `/api/v2` carries the v2 mutation headers (`docs/v2/api.md`). The routes are found in this
//! crate's source, not listed by hand, so a route added later is covered without anyone remembering it: from a
//! browser each refuses a request without the exact `Origin` or without an `Idempotency-Key`, and from a bearer client
//! each refuses an invalid key. The one exception is v1's push subscription (`server::KEYLESS`), which needs the
//! exact `Origin` but no key.

mod p1_15_support;

use std::net::SocketAddr;
use std::path::Path;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use p1_15_support::{ADMIN, ORIGIN, cookie, rig};
use serde_json::Value;
use tower::ServiceExt;

/// The text of one `.route(` call: from its opening parenthesis to the matching one.
fn call_at(text: &str, open: usize) -> &str {
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &text[open..open + i + 1];
                }
            }
            _ => {}
        }
    }
    &text[open..]
}

/// The methods a route call registers that are mutations: `post(`, `put(`, `patch(`, `delete(`, not part of a longer
/// name.
fn mutation_methods(call: &str) -> Vec<Method> {
    let mut out = Vec::new();
    for (name, method) in [
        ("post(", Method::POST),
        ("put(", Method::PUT),
        ("patch(", Method::PATCH),
        ("delete(", Method::DELETE),
    ] {
        let found = call.match_indices(name).any(|(i, _)| {
            call[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        });
        if found {
            out.push(method);
        }
    }
    out
}

/// Every `(method, path)` of a mutation route under `/api/v2/` that the crate's source registers.
fn mutation_routes() -> Vec<(Method, String)> {
    fn walk(dir: &Path, out: &mut Vec<(Method, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (open, _) in text.match_indices(".route(") {
                let call = call_at(&text, open + ".route".len());
                let Some(start) = call.find('"') else { continue };
                let Some(len) = call[start + 1..].find('"') else {
                    continue;
                };
                let route = &call[start + 1..start + 1 + len];
                if !route.starts_with("/api/v2/") {
                    continue;
                }
                for method in mutation_methods(call) {
                    out.push((method, route.to_string()));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    out.sort_by(|a, b| (a.1.as_str(), a.0.as_str()).cmp(&(b.1.as_str(), b.0.as_str())));
    out.dedup();
    out
}

/// A route path with every `{param}` filled.
fn concrete(route: &str) -> String {
    route
        .split('/')
        .map(|seg| {
            if seg.starts_with('{') {
                "x-1".to_string()
            } else {
                seg.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn send(router: &Router, method: &Method, path: &str, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("host", "localhost:8788")
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::from("{}")).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[test]
fn the_route_scan_finds_the_mutation_routes() {
    let routes = mutation_routes();
    for (method, path) in [
        (Method::POST, "/api/v2/stops/{id}/act"),
        (Method::POST, "/api/v2/effects/{id}/reconcile"),
        (Method::POST, "/api/v2/push/subscribe"),
        (Method::DELETE, "/api/v2/push/subscribe/{id}"),
        (Method::POST, "/api/v2/cards"),
        (Method::POST, "/api/v2/approvals/{id}/decide"),
        (Method::POST, "/api/v2/mcp"),
        (Method::DELETE, "/api/v2/mcp"),
    ] {
        assert!(
            routes.contains(&(method.clone(), path.to_string())),
            "{method} {path} not found in {routes:?}"
        );
    }
    assert!(
        !routes.iter().any(|(_, p)| p == "/api/v2/stream"),
        "a read is not a mutation"
    );
    assert!(routes.len() >= 25, "{routes:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_v2_mutation_route_refuses_a_missing_origin_or_key() {
    let r = rig();
    let router = app(r.state(), Vec::new());
    let session = r.auth.open_session("test-key").await.unwrap();
    let cookie = cookie(&session);
    let bearer = format!("Bearer {ADMIN}");
    for (method, route) in mutation_routes() {
        let path = concrete(&route);
        let (status, answer) = send(
            &router,
            &method,
            &path,
            &[("cookie", &cookie), ("idempotency-key", "key-0001")],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {route}: a browser's request without Origin: {answer}"
        );
        let (status, answer) = send(&router, &method, &path, &[("cookie", &cookie), ("origin", ORIGIN)]).await;
        if kordlet_api::server::KEYLESS.iter().any(|k| route.starts_with(k)) {
            // v1's page subscribes without a key, from the exact origin only.
            assert_ne!(
                answer["error"]["code"], "idempotency_key_required",
                "{method} {route}: keyless"
            );
            let (status, _) = send(
                &router,
                &method,
                &path,
                &[("cookie", &cookie), ("origin", "https://evil.example.com")],
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {route}: keyless, another origin"
            );
        } else {
            assert_eq!(
                (status, answer["error"]["code"].as_str()),
                (StatusCode::BAD_REQUEST, Some("idempotency_key_required")),
                "{method} {route}: a browser's request without a key: {answer}"
            );
        }
        let (status, answer) = send(
            &router,
            &method,
            &path,
            &[
                ("cookie", &cookie),
                ("origin", "https://evil.example.com"),
                ("idempotency-key", "key-0002"),
            ],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {route}: another origin: {answer}"
        );
        let (_, answer) = send(
            &router,
            &method,
            &path,
            &[("authorization", &bearer), ("idempotency-key", "short")],
        )
        .await;
        assert_eq!(
            answer["error"]["code"], "idempotency_key_required",
            "{method} {route}: a bearer client's invalid key"
        );
    }
}

// With both headers a browser's mutation reaches its route: the check refuses only what it should. (A bearer client
// needs neither here, though a route that stores its answer by key, as card creation does, asks every client for
// both.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mutation_with_both_headers_reaches_its_route() {
    let r = rig();
    let router = app(r.state(), Vec::new());
    let session = r.auth.open_session("test-key").await.unwrap();
    let cookie = cookie(&session);
    for (method, route) in mutation_routes() {
        let path = concrete(&route);
        let (status, answer) = send(
            &router,
            &method,
            &path,
            &[("cookie", &cookie), ("origin", ORIGIN), ("idempotency-key", "key-0003")],
        )
        .await;
        assert!(
            answer["error"]["code"] != "idempotency_key_required"
                && !(status == StatusCode::FORBIDDEN && answer.to_string().to_lowercase().contains("origin")),
            "{method} {route}: {status} {answer}"
        );
    }
}
