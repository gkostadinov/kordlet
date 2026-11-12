//! v1's passkey and session routes, `/api/v1/auth/*` (`swarmhub/server.py:98-133`).
//!
//! The order of v1's checks is kept: `GET status` needs nothing; every other route is throttled per client address
//! and action; `logout` and the two `login` steps need no identity; everything else needs the owner (bearer
//! administrator token or session cookie). A completed ceremony hands the session token to the browser only in the
//! `kordlet_session` cookie, never in the body. Anything else under the prefix is 404 `Unknown authentication
//! route`. The logic lives in `kordlet_api::auth`; this module only speaks v1's HTTP.

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{self, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use kordlet_api::auth::identity::Role;
use kordlet_api::auth::passkey::Completed;
use kordlet_api::auth::session::{clear_cookie, set_cookie};
use kordlet_api::errors::{ApiError, json_reply};
use kordlet_api::server::read_v1_json;
use kordlet_api::state::AppState;
use serde_json::Value;

/// The path prefix of these routes.
pub const PREFIX: &str = "/api/v1/auth/";

fn with_cookie(mut response: Response, cookie: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        response.headers_mut().insert(http::header::SET_COOKIE, value);
    }
    response
}

/// v1's `_auth_response`: the token goes into the cookie and the body says `authenticated: true`.
fn completed(state: &AppState, done: Completed) -> Response {
    let mut body = done.body;
    if let Value::Object(map) = &mut body {
        map.insert("authenticated".into(), Value::Bool(true));
    }
    let secure = state.auth.origin().starts_with("https://");
    let cookie = set_cookie(&done.session_token, state.auth.session_seconds(), secure);
    with_cookie(json_reply(StatusCode::OK, &body), &cookie)
}

async fn route(state: &AppState, request: Request) -> Result<Response, ApiError> {
    let auth = &state.auth;
    let (parts, body) = request.into_parts();
    let method = parts.method.clone();
    let path = parts.uri.path().to_string();
    let route: Vec<&str> = path.split('/').skip(4).collect();
    let cookie = parts
        .headers
        .get(http::header::COOKIE)
        .and_then(|c| c.to_str().ok())
        .unwrap_or("")
        .to_string();
    let ok = |value: Value| json_reply(StatusCode::OK, &value);
    if method == Method::GET && route == ["status"] {
        return Ok(ok(auth.status(&cookie).await?));
    }
    auth.throttle(&auth.client_of(&parts.extensions, &parts.headers), &route.join("/"))?;
    if method == Method::POST && route == ["logout"] {
        let result = auth.logout(&cookie).await?;
        return Ok(with_cookie(ok(result), &clear_cookie()));
    }
    let mut body = Some(body);
    if method == Method::POST && route.first() == Some(&"login") {
        let value =
            Value::Object(read_v1_json(&parts.headers, body.take().unwrap_or_default(), state.cfg.max_json).await?);
        if route == ["login", "begin"] {
            return Ok(ok(auth.begin_login().await?));
        }
        if route == ["login", "complete"] {
            return Ok(completed(state, auth.complete_login(&value).await?));
        }
    }
    let caller = auth.identify(&parts.headers).await?;
    if caller.role != Role::Admin {
        return Err(ApiError::Forbidden("Workspace owner authentication required".into()));
    }
    if method == Method::POST && route.first() == Some(&"register") {
        let value =
            Value::Object(read_v1_json(&parts.headers, body.take().unwrap_or_default(), state.cfg.max_json).await?);
        if route == ["register", "begin"] {
            return Ok(ok(auth.begin_registration(&value).await?));
        }
        if route == ["register", "complete"] {
            return Ok(completed(state, auth.complete_registration(&value).await?));
        }
    }
    if method == Method::GET && route == ["devices"] {
        return Ok(ok(auth.devices(&cookie).await?));
    }
    if method == Method::DELETE && route.len() == 2 {
        if route[0] == "passkeys" {
            return Ok(ok(auth.revoke_passkey(route[1]).await?));
        }
        if route[0] == "sessions" {
            return Ok(ok(auth.revoke_session(route[1]).await?));
        }
    }
    Err(ApiError::NotFoundText("Unknown authentication route".into()))
}

async fn handle(State(state): State<AppState>, request: Request) -> Response {
    match route(&state, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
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

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/auth/", any(handle))
        .route("/api/v1/auth/{*rest}", any(handle))
}
