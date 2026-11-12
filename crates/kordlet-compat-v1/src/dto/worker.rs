//! The worker wire contract and the request plumbing every v1 facade module shares.
//!
//! A facade module speaks v1's HTTP and nothing else: it resolves the caller (`kordlet_api` does that), checks the
//! role and scope as `swarmhub/server.py` does, builds a domain command from the request, submits it to the one
//! writer and renders the reply. The pieces that are the same for every route live here: reading a request body
//! under v1's limits, mapping a submission failure to v1's status, turning a [`Reply`] into a response, Python's
//! `parse_qs`, and the brain credential's scope and project checks (`server.py:164-196`).
//!
//! [`WorkerRoute`] and [`decode_artifact`] are the worker protocol's own request parsing.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use kordlet_api::errors::{ApiError, json_reply};
use kordlet_api::server::read_v1_json;
use kordlet_api::state::AppState;
use kordlet_controller::writer_loop::SubmitError;
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_types::TsUs;
use serde_json::{Map, Value, json};

/// The controller's current time.
pub fn now(state: &AppState) -> TsUs {
    state.controller.journal().clock().now()
}

/// The domain configuration the deciders read.
pub fn domain_config(state: &AppState) -> Arc<kordlet_controller::Config> {
    state.controller.config()
}

/// v1's status for a submission that did not commit. A refusal keeps its own status. An internal failure is v1's
/// 500. A command the disk refuses names the numbers, and a controller that is busy, stopping or without a clock
/// answers v1's "retry later" (429 with `Retry-After: 60`).
pub fn api_error(e: SubmitError) -> ApiError {
    match e {
        SubmitError::Rejected(r) => r.into(),
        SubmitError::Internal => ApiError::Internal,
        SubmitError::LowDisk { .. } | SubmitError::ReadOnly { .. } => ApiError::Conflict(e.to_string()),
        SubmitError::Unavailable | SubmitError::ClockFailed | SubmitError::Overloaded { .. } => {
            ApiError::RateLimited(e.to_string())
        }
    }
}

/// Submits a command as `actor` and waits for its reply.
pub async fn submit(state: &AppState, command: Command, actor: &str) -> Result<Reply, ApiError> {
    submit_with(state, Submission::new(command, Actor::new(actor))).await
}

/// Submits a prepared submission (for example one with an idempotency key).
pub async fn submit_with(state: &AppState, submission: Submission) -> Result<Reply, ApiError> {
    state.controller.submit_detailed(submission).await.map_err(api_error)
}

/// A 200 response with v1's JSON formatting.
pub fn ok(value: &Value) -> Response {
    json_reply(StatusCode::OK, value)
}

/// The response for a reply of a v1 route: the v1 body as the decider built it, `{"job": ...}` for a claim. A
/// rejection that commits its effects first (`RejectedAfterCommit`) answers its status. Replies that only the
/// typed families produce never reach a v1 route.
pub fn reply_response(reply: Reply) -> Result<Response, ApiError> {
    match reply {
        Reply::V1(value) => Ok(ok(&value)),
        Reply::Empty => Ok(ok(&json!({}))),
        Reply::Claim { job } => Ok(ok(&json!({"job": job}))),
        Reply::RejectedAfterCommit(rejection) => Err(rejection.into()),
        _ => Err(ApiError::Internal),
    }
}

/// The JSON object body of a request under v1's rules and the configured limit.
pub async fn json_body(state: &AppState, headers: &HeaderMap, body: Body) -> Result<Map<String, Value>, ApiError> {
    read_v1_json(headers, body, state.cfg.max_json).await
}

/// Python's `urllib.parse.parse_qs(query)`: pairs split at `&`, blank values dropped, `+` and percent escapes
/// decoded (invalid UTF-8 replaced), values collected per key in order.
pub fn parse_qs(query: Option<&str>) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pair in query.unwrap_or("").split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        out.entry(unquote(name)).or_default().push(unquote(value));
    }
    out
}

fn unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() && bytes[i + 1].is_ascii_hexdigit() && bytes[i + 2].is_ascii_hexdigit() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The only value of each query key; a key that repeats is the caller's error (v1 refuses it with the route's
/// own text).
pub fn single_values(query: &BTreeMap<String, Vec<String>>) -> Option<BTreeMap<&str, &str>> {
    let mut out = BTreeMap::new();
    for (name, values) in query {
        if values.len() != 1 {
            return None;
        }
        out.insert(name.as_str(), values[0].as_str());
    }
    Some(out)
}

/// `Forbidden` with a text, as v1's `PermissionError`.
pub fn forbidden<T>(text: &str) -> Result<T, ApiError> {
    Err(ApiError::Forbidden(text.to_string()))
}

/// A brain credential's scopes and project list. A name that is not configured has none (v1 cannot reach this).
pub fn brain_grants(state: &AppState, name: &str) -> (Vec<String>, Vec<String>) {
    state
        .auth
        .brain(name)
        .map(|(scopes, projects)| (scopes.to_vec(), projects.to_vec()))
        .unwrap_or_default()
}

/// v1 `_brain_scope` (`server.py:164-169`): the credential holds `scope` and, when a project is named, covers it.
pub fn brain_scope(state: &AppState, name: &str, scope: &str, project: Option<&str>) -> Result<(), ApiError> {
    let (scopes, projects) = brain_grants(state, name);
    if !scopes.iter().any(|s| s == scope) {
        return forbidden(&format!("Brain credential lacks scope: {scope}"));
    }
    if let Some(project) = project.filter(|p| !p.is_empty())
        && !projects.iter().any(|p| p == project)
    {
        return forbidden("Project is outside brain credential scope");
    }
    Ok(())
}

/// What a request path under `/api/v1/workers/` asks for, parsed the way `server.py:393-413` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerRoute {
    /// `workers/register`.
    Register,
    /// `workers/<id>/<action>`.
    Action { id: String, action: String },
    /// Anything else under `workers/`.
    Other,
}

impl WorkerRoute {
    /// Parses the route segments after `/api/v1` (so `["workers", "w1", "claim"]`).
    pub fn parse(route: &[&str]) -> WorkerRoute {
        match route {
            ["workers", "register"] => WorkerRoute::Register,
            ["workers", id, action] => WorkerRoute::Action {
                id: (*id).to_string(),
                action: (*action).to_string(),
            },
            _ => WorkerRoute::Other,
        }
    }
}

/// Python's `base64.b64decode(data, validate=True)`: the standard alphabet only, canonical padding, and trailing
/// bits ignored.
fn strict_base64() -> GeneralPurpose {
    GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::RequireCanonical)
            .with_decode_allow_trailing_bits(true),
    )
}

/// The bytes of an artifact upload's `data` field, or `None` where v1's decode raises (`ValueError` or
/// `TypeError`): a missing field is the empty string, which decodes to no bytes and is refused by the size rule.
pub fn decode_artifact(body: &Map<String, Value>) -> Option<Vec<u8>> {
    match body.get("data") {
        None => Some(Vec::new()),
        Some(Value::String(text)) => strict_base64().decode(text.as_bytes()).ok(),
        Some(_) => None,
    }
}

/// Encodes bytes for a JSON artifact reply (`base64.b64encode`).
pub fn encode_artifact(raw: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(raw)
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

    #[test]
    fn query_strings_follow_python() {
        let q = parse_qs(Some("a=1&b=&c=x%20y+z&a=2&novalue&d=%E2%9C%93&bad=%zz"));
        assert_eq!(q["a"], ["1", "2"]);
        assert!(!q.contains_key("b") && !q.contains_key("novalue"));
        assert_eq!(q["c"], ["x y z"]);
        assert_eq!(q["d"], ["\u{2713}"]);
        assert_eq!(q["bad"], ["%zz"]);
        assert!(single_values(&q).is_none());
        assert_eq!(single_values(&parse_qs(Some("p=demo"))).unwrap()["p"], "demo");
    }

    #[test]
    fn artifact_data_is_decoded_like_validate_true() {
        let data = |v: Value| decode_artifact(json!({"data": v}).as_object().unwrap());
        assert_eq!(data(json!("aGk=")), Some(b"hi".to_vec()));
        assert_eq!(data(json!("aGk")), None, "padding is required");
        assert_eq!(data(json!("aG k=")), None, "whitespace is refused");
        assert_eq!(data(json!(5)), None);
        assert_eq!(decode_artifact(&Map::new()), Some(Vec::new()));
        assert_eq!(encode_artifact(b"hi"), "aGk=");
    }

    #[test]
    fn worker_routes_parse_like_v1() {
        assert_eq!(WorkerRoute::parse(&["workers", "register"]), WorkerRoute::Register);
        assert_eq!(
            WorkerRoute::parse(&["workers", "w1", "claim"]),
            WorkerRoute::Action {
                id: "w1".into(),
                action: "claim".into()
            }
        );
        assert_eq!(WorkerRoute::parse(&["workers", "w1"]), WorkerRoute::Other);
    }
}
