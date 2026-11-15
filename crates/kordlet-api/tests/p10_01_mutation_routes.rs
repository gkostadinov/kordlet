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

/// The methods a route call registers (`get(` only with `reads`), each not part of a longer name.
fn methods(call: &str, reads: bool) -> Vec<Method> {
    let mut out = Vec::new();
    for (name, method) in [
        ("get(", Method::GET),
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
        if found && (reads || method != Method::GET) {
            out.push(method);
        }
    }
    out
}

/// Every `(method, path)` of a mutation route under `/api/v2/` that the crate's source registers.
fn mutation_routes() -> Vec<(Method, String)> {
    v2_routes(false)
}

/// Every `(method, path)` under `/api/v2/` that the crate's source registers; reads too with `reads`.
fn v2_routes(reads: bool) -> Vec<(Method, String)> {
    fn walk(dir: &Path, reads: bool, out: &mut Vec<(Method, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, reads, out);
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
                for method in methods(call, reads) {
                    out.push((method, route.to_string()));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), reads, &mut out);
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
        // An empty Authorization header is no bearer credential: still a browser's request.
        let (status, answer) = send(
            &router,
            &method,
            &path,
            &[
                ("authorization", ""),
                ("cookie", &cookie),
                ("idempotency-key", "key-0004"),
            ],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {route}: an empty Authorization without Origin: {answer}"
        );
        let (status, answer) = send(&router, &method, &path, &[("cookie", &cookie), ("origin", ORIGIN)]).await;
        if kordlet_api::server::KEYLESS.iter().any(|k| route.starts_with(k)) {
            // v1's page subscribes without a key, from the exact origin only: the request reaches the route, which
            // answers the empty body (or the unknown subscription) itself.
            let want = if method == Method::DELETE {
                (StatusCode::NOT_FOUND, Some("not_found"))
            } else {
                (StatusCode::UNPROCESSABLE_ENTITY, Some("unprocessable"))
            };
            assert_eq!(
                (status, answer["error"]["code"].as_str()),
                want,
                "{method} {route}: keyless: {answer}"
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

/// Whether a body is the one v2 error envelope.
fn is_envelope(body: &Value) -> bool {
    let error = &body["error"];
    body.as_object().is_some_and(|o| o.len() == 1)
        && error["code"].as_str().is_some_and(|c| !c.is_empty())
        && error["message"].as_str().is_some_and(|m| !m.is_empty())
}

/// A request with a body that is not JSON.
async fn send_broken(router: &Router, method: &Method, path: &str, bearer: &str) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("host", "localhost:8788")
        .header("authorization", bearer)
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

// Every route of /api/v2, read or mutation, answers its errors in the one v2 envelope: refusing a caller with no
// credentials (the identity extractor), refusing a worker where the owner is needed, a body that does not parse, an
// unknown v2 path. /api/v1 keeps v1's shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_v2_route_answers_errors_in_the_v2_envelope() {
    let r = rig();
    let router = app(r.state(), Vec::new());
    let bearer = format!("Bearer {ADMIN}");
    let worker = format!("Bearer {}", p1_15_support::WORKER);
    let routes = v2_routes(true);
    assert!(routes.iter().any(|(m, p)| *m == Method::GET && p == "/api/v2/stream"));
    for (method, route) in routes {
        let path = concrete(&route);
        let (status, answer) = send(&router, &method, &path, &[]).await;
        assert!(status.is_client_error(), "{method} {route}: {status}");
        assert!(
            is_envelope(&answer),
            "{method} {route} without credentials: {status} {answer}"
        );
        // Past authentication, MCP answers in JSON-RPC's own error object (its protocol), not the REST envelope.
        if route == "/api/v2/mcp" {
            continue;
        }
        let (status, answer) = send(&router, &method, &path, &[("authorization", &worker)]).await;
        if status.is_client_error() || status.is_server_error() {
            assert!(is_envelope(&answer), "{method} {route} as a worker: {status} {answer}");
        }
        if method != Method::GET {
            let (status, answer) = send_broken(&router, &method, &path, &bearer).await;
            if status.is_client_error() || status.is_server_error() {
                assert!(
                    is_envelope(&answer),
                    "{method} {route} with a broken body: {status} {answer}"
                );
            }
        }
    }
    let (status, answer) = send(
        &router,
        &Method::GET,
        "/api/v2/no-such-route",
        &[("authorization", &bearer)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(answer["error"]["code"], "unknown_route", "{answer}");
    // v1 is untouched.
    let (status, answer) = send(
        &router,
        &Method::GET,
        "/api/v1/no-such-route",
        &[("authorization", &bearer)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(answer, serde_json::json!({"error": "Unknown route"}));
}
