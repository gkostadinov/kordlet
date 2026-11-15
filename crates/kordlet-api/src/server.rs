//! Assembling and serving the HTTP application.
//!
//! [`routes`] merges every route module of this crate; [`app`] adds the routers the binary hands in (the v1 facade
//! of the compatibility crate), v1's origin check on every request (`swarmhub/server.py:91-96`), v1's security
//! headers on every reply, the v2 mutation headers on every `/api/v2/` mutation ([`check_v2_mutation`]), and v1's
//! answer for anything unrouted: the caller must still authenticate, then gets 404
//! `Unknown route` (`swarmhub/server.py:331-335`). [`serve`] runs it on the public listener and on the optional TLS
//! worker listener; both come from `kordlet_net::listen`, so this crate binds nothing itself. [`V1Json`] reads a
//! request body under v1's rules (`swarmhub/server.py:135-153`).

use std::future::Future;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequest, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use http::HeaderMap;
use kordlet_net::listen::Listener;
use serde_json::{Map, Value};

use crate::auth::identity::Identity;
use crate::errors::ApiError;
use crate::state::AppState;

/// Every route of the API: the v2 routes, MCP, authentication and the embedded assets.
pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(crate::v2::routes())
        .merge(crate::mcp::routes())
        .merge(crate::auth::routes())
        .merge(crate::assets::routes())
}

/// The answer for a path or method no route serves: authentication first, as v1 resolves the caller before routing
/// any API path, then 404 `Unknown route`.
async fn unrouted(caller: Identity, uri: http::Uri) -> ApiError {
    // v1 sends a worker credential to the worker routes only; any other `/api/v1/` path is behind the controller gate,
    // which refuses it before it looks for a route (`swarmhub/server.py:578`).
    let path = uri.path();
    if caller.role == crate::auth::identity::Role::Worker
        && path.starts_with("/api/v1/")
        && !path.starts_with("/api/v1/workers/")
    {
        return ApiError::Forbidden("Controller credential required".to_string());
    }
    ApiError::UnknownRoute
}

/// v1's origin check, before any route runs.
async fn check_origin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if let Err(e) = state.auth.check_origin(request.headers()) {
        return ApiError::from(e).into_response();
    }
    next.run(request).await
}

/// Every mutation of `/api/v2/` (any method but GET, HEAD and OPTIONS), whichever module serves it, carries the v2
/// mutation headers (`docs/v2/api.md`): from a browser the exact configured `Origin` and an `Idempotency-Key`, from a
/// bearer client valid ones if it sends them (`v2::approvals::require_mutation_headers`). Checked here, before any
/// route, so a new route cannot forget it. The routes in [`KEYLESS`] take a browser's mutation without a key (still
/// only with the exact `Origin`, and a key it sends must be valid).
async fn check_v2_mutation(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let safe = matches!(
        *request.method(),
        http::Method::GET | http::Method::HEAD | http::Method::OPTIONS
    );
    let path = request.uri().path();
    if !safe && path.starts_with("/api/v2/") {
        let checked = if keyless(path) {
            keyless_headers(&state, request.headers())
        } else {
            crate::v2::approvals::require_mutation_headers(&state, request.headers())
        };
        if let Err(e) = checked {
            return e.into_response();
        }
    }
    next.run(request).await
}

/// The v2 mutations a v1 page makes: the push subscription of v1's "Enable notifications" control
/// (`swarmhub/static/hub/notifications.js`), which sends no `Idempotency-Key` and is in v1's frozen release tree.
/// A subscription is the same for the same endpoint, so a retry repeats nothing.
pub const KEYLESS: &[&str] = &["/api/v2/push/subscribe"];

fn keyless(path: &str) -> bool {
    KEYLESS
        .iter()
        .any(|p| path == *p || path.strip_prefix(p).is_some_and(|rest| rest.starts_with('/')))
}

/// A keyless mutation's headers: from a browser the exact `Origin`; from anyone, a valid key if one is sent.
fn keyless_headers(state: &AppState, headers: &http::HeaderMap) -> Result<(), crate::errors::V2Error> {
    if headers.contains_key(kordlet_types::api::common::IDEMPOTENCY_HEADER) {
        return crate::v2::approvals::require_mutation_headers(state, headers);
    }
    if !crate::auth::identity::bearer_client(headers) || headers.contains_key(http::header::ORIGIN) {
        state.auth.require_exact_origin(headers)?;
    }
    Ok(())
}

/// The stable code of a v2 error answered without one, from its status (as `V2Error::code` names the causes).
fn v2_code(status: http::StatusCode, message: &str) -> &'static str {
    match status.as_u16() {
        400 => "bad_request",
        401 => "unauthorized",
        403 => "forbidden",
        404 if message == "Unknown route" => "unknown_route",
        404 => "not_found",
        405 => "method_not_allowed",
        409 => "conflict",
        413 => "payload_too_large",
        415 => "unsupported_media_type",
        422 => "unprocessable",
        429 => "rate_limited",
        503 => "unavailable",
        s if s >= 500 => "internal",
        _ => "error",
    }
}

/// Every error of `/api/v2/` has the one v2 shape, `{"error": {"code", "message", "detail"}}` (`docs/v2/api.md`),
/// whatever answered it: a route still written with v1's `ApiError`, an extractor's refusal (the caller's identity, a
/// body or path that does not parse), the origin check or the unrouted answer. A v1-shaped body (`{"error": text}`)
/// or a plain-text refusal is rewritten here with its status and headers kept; an envelope passes as it is. `/api/v1`
/// is never touched.
async fn v2_errors(request: Request, next: Next) -> Response {
    let v2 = request.uri().path().starts_with("/api/v2/");
    let response = next.run(request).await;
    if !v2 || !(response.status().is_client_error() || response.status().is_server_error()) {
        return response;
    }
    let (parts, body) = response.into_parts();
    // The cause's own code when it was an `ApiError`; else one from the status.
    let known = parts.extensions.get::<crate::errors::ErrorCode>().map(|c| c.0);
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        // A body too large or unreadable to rewrite: keep its status, with a generic message.
        let message = parts.status.canonical_reason().unwrap_or("Error").to_string();
        let code = known.unwrap_or_else(|| v2_code(parts.status, &message));
        return envelope_response(parts, code, message);
    };
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    // Only exactly v1's body (one `error` text) is rewritten: any other JSON answer keeps every field it has.
    let message = match parsed.as_ref().and_then(Value::as_object) {
        Some(o) if o.len() == 1 && o.get("error").is_some_and(Value::is_string) => {
            o["error"].as_str().unwrap_or_default().to_string()
        }
        Some(_) => return Response::from_parts(parts, Body::from(bytes)),
        None if parsed.is_some() => return Response::from_parts(parts, Body::from(bytes)),
        None => String::from_utf8_lossy(&bytes).trim().chars().take(300).collect(),
    };
    let message = if message.is_empty() {
        parts.status.canonical_reason().unwrap_or("Error").to_string()
    } else {
        message
    };
    let code = known.unwrap_or_else(|| v2_code(parts.status, &message));
    envelope_response(parts, code, message)
}

/// A response with these parts (status and headers kept) and the v2 envelope as its body.
fn envelope_response(mut parts: http::response::Parts, code: &str, message: String) -> Response {
    let envelope = kordlet_types::api::common::ErrorEnvelope::new(code, message);
    let body = crate::errors::py_json(&serde_json::to_value(&envelope).unwrap_or(Value::Null));
    parts.headers.remove(http::header::CONTENT_LENGTH);
    parts.headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static(crate::errors::JSON),
    );
    Response::from_parts(parts, Body::from(body))
}

/// The whole application: this crate's routes, the routers the binary passes in, the origin check, the v2 mutation
/// headers, the v2 error shape, the security headers and the unrouted answer.
pub fn app(state: AppState, extra: Vec<Router<AppState>>) -> Router {
    let mut router = crate::routes();
    for r in extra {
        router = router.merge(r);
    }
    router
        .fallback(unrouted)
        .method_not_allowed_fallback(unrouted)
        .layer(middleware::from_fn_with_state(state.clone(), check_v2_mutation))
        .layer(middleware::from_fn_with_state(state.clone(), check_origin))
        .layer(middleware::from_fn(v2_errors))
        .layer(middleware::map_response(crate::headers::secure))
        .with_state(state)
}

/// The listeners the binary obtained from `kordlet_net::listen`: the public one, and the optional TLS worker
/// listener (`kordlet_net::listen::tls`, TLS 1.2 or newer).
pub struct Listeners {
    pub public: Listener,
    pub worker: Option<Listener>,
}

/// Serves `app` on every listener until `shutdown` completes, then lets open requests finish. When one listener
/// stops by itself (an accept error), the others are stopped too, so a supervisor sees the failure. Returns the
/// first listener error.
pub async fn serve<F>(app: Router, listeners: Listeners, shutdown: F) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (stop, watch) = tokio::sync::watch::channel(false);
    let stop = std::sync::Arc::new(stop);
    let on_shutdown = stop.clone();
    tokio::spawn(async move {
        shutdown.await;
        let _ = on_shutdown.send(true);
    });
    let run = |listener: Listener, app: Router| {
        let mut rx = watch.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let served = listener
                .serve_with_shutdown(app, async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await;
            let _ = stop.send(true);
            served
        })
    };
    let mut tasks = vec![run(listeners.public, app.clone())];
    if let Some(worker) = listeners.worker {
        tasks.push(run(worker, app));
    }
    let mut result = Ok(());
    for task in tasks {
        let served = task.await.unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        result = result.and(served);
    }
    result
}

/// The media type of a `Content-Type` header as Python's `get_content_type` gives it: lower case, parameters
/// dropped, and `text/plain` when it is missing or malformed.
fn content_type(headers: &HeaderMap) -> String {
    let raw = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let media = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if media.split('/').count() == 2 && media.split('/').all(|p| !p.is_empty()) {
        media
    } else {
        "text/plain".to_string()
    }
}

/// Reads a JSON object body under v1's rules: no `Transfer-Encoding`, `Content-Type: application/json`, a
/// `Content-Length` of at most `limit`, the whole body present, an object (an empty body is `{}`).
pub async fn read_v1_json(headers: &HeaderMap, body: Body, limit: usize) -> Result<Map<String, Value>, ApiError> {
    let bad = |m: &str| ApiError::BadRequest(m.to_string());
    if headers.contains_key(http::header::TRANSFER_ENCODING) {
        return Err(bad("Transfer-Encoding is not supported"));
    }
    if content_type(headers) != "application/json" {
        return Err(bad("Content-Type must be application/json"));
    }
    let length = match headers.get(http::header::CONTENT_LENGTH) {
        None => 0,
        Some(v) => v
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or_else(|| bad("Invalid Content-Length"))?,
    };
    if length < 0 || usize::try_from(length).map_or(true, |l| l > limit) {
        return Err(bad("Request body too large"));
    }
    let expected = usize::try_from(length).unwrap_or(0);
    let raw = axum::body::to_bytes(body, expected)
        .await
        .map_err(|_| bad("Incomplete request"))?;
    if raw.len() != expected {
        return Err(bad("Incomplete request"));
    }
    if raw.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(bad("Body must be a JSON object")),
        Err(e) => Err(ApiError::BadRequest(e.to_string())),
    }
}

/// A JSON object request body read under v1's rules with the configured limit (`ApiConfig::max_json`).
#[derive(Debug, Clone, PartialEq)]
pub struct V1Json(pub Map<String, Value>);

impl FromRequest<AppState> for V1Json {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let (parts, body) = request.into_parts();
        Ok(V1Json(read_v1_json(&parts.headers, body, state.cfg.max_json).await?))
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Pairs<'a> = &'a [(&'static str, &'a str)];

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    async fn read(pairs: &[(&'static str, &str)], body: &'static str) -> Result<Map<String, Value>, ApiError> {
        read_v1_json(&headers(pairs), Body::from(body), 64).await
    }

    #[tokio::test]
    async fn bodies_follow_v1_rules() {
        let json = ("content-type", "application/json; charset=utf-8");
        assert_eq!(
            read(&[json, ("content-length", "7")], "{\"a\":1}").await.unwrap()["a"],
            1
        );
        assert!(read(&[json], "").await.unwrap().is_empty());
        let cases: [(Pairs<'_>, &'static str, &str); 6] = [
            (
                &[("content-length", "2")],
                "{}",
                "Content-Type must be application/json",
            ),
            (
                &[json, ("transfer-encoding", "chunked")],
                "{}",
                "Transfer-Encoding is not supported",
            ),
            (&[json, ("content-length", "x")], "{}", "Invalid Content-Length"),
            (&[json, ("content-length", "65")], "{}", "Request body too large"),
            (&[json, ("content-length", "2")], "[]", "Body must be a JSON object"),
            (&[json, ("content-length", "4")], "{}", "Incomplete request"),
        ];
        for (pairs, body, text) in cases {
            assert_eq!(
                read(pairs, body).await.unwrap_err(),
                ApiError::BadRequest(text.into()),
                "{text}"
            );
        }
        assert!(matches!(
            read(&[json, ("content-length", "3")], "{x}").await.unwrap_err(),
            ApiError::BadRequest(_)
        ));
    }

    #[test]
    fn content_type_is_parsed_like_python() {
        assert_eq!(
            content_type(&headers(&[("content-type", "Application/JSON; x=1")])),
            "application/json"
        );
        assert_eq!(content_type(&headers(&[])), "text/plain");
        assert_eq!(content_type(&headers(&[("content-type", "garbage")])), "text/plain");
    }

    // The v2 error envelope takes its code from the cause where the cause is known, keeps every status (a body too
    // large to rewrite keeps its own, with a generic message) and never touches /api/v1.
    #[tokio::test]
    async fn the_v2_envelope_keeps_the_status_and_names_the_cause() {
        use axum::routing::get;
        use http_body_util::BodyExt as _;
        use tower::ServiceExt as _;
        let app = Router::new()
            .route(
                "/api/v2/auth",
                get(|| async { ApiError::Auth("passkey ceremony failed".into()) }),
            )
            .route(
                "/api/v2/unauthorized",
                get(|| async { (http::StatusCode::UNAUTHORIZED, "sign in").into_response() }),
            )
            .route(
                "/api/v2/huge",
                get(|| async { (http::StatusCode::PAYLOAD_TOO_LARGE, "x".repeat(200 * 1024)).into_response() }),
            )
            .route(
                "/api/v1/auth",
                get(|| async { ApiError::Auth("passkey ceremony failed".into()) }),
            )
            .layer(middleware::from_fn(v2_errors));
        let get = |path: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(http::Request::get(path).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };
        let (status, body) = get("/api/v2/auth").await;
        assert_eq!(status, http::StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "auth", "the cause's code, not the status's");
        assert_eq!(body["error"]["message"], "passkey ceremony failed");
        let (status, body) = get("/api/v2/unauthorized").await;
        assert_eq!(
            (status.as_u16(), body["error"]["code"].as_str()),
            (401, Some("unauthorized"))
        );
        let (status, body) = get("/api/v2/huge").await;
        assert_eq!(status, http::StatusCode::PAYLOAD_TOO_LARGE, "never turned into a 500");
        assert_eq!(body["error"]["code"], "payload_too_large");
        assert_eq!(body["error"]["message"], "Payload Too Large");
        let (_, body) = get("/api/v1/auth").await;
        assert_eq!(body, serde_json::json!({"error": "passkey ceremony failed"}));
    }
}
