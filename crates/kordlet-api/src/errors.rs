//! v1's error mapping (`swarmhub/server.py:730-745`) and its JSON reply format.
//!
//! | v1 exception | status | body |
//! |---|---|---|
//! | `AuthRateLimited` | 429, `Retry-After: 60` | the message |
//! | `AuthError` | 400 | the message |
//! | `PermissionError` | 403 | the message |
//! | `Conflict` | 409 | the message |
//! | `KeyError` | 404 | `Not found` |
//! | `ValueError`, `TypeError`, `OverflowError` | 400 | the message, clipped to 300 characters |
//! | anything else | 500 | a generic text |
//!
//! An unknown route is 404 `Unknown route`. Every body is `{"error": text}` written the way Python's `json.dumps`
//! writes it (`", "` and `": "` separators, non-ASCII kept), so a byte comparison against v1 holds.

use axum::response::{IntoResponse, Response};
use http::{HeaderValue, StatusCode};
use serde_json::Value;

use crate::auth::identity::AuthError;

/// The generic text of an internal error. It never carries detail.
pub const INTERNAL: &str = "Internal controller error; inspect private service diagnostics";
/// The content type of every JSON reply.
pub const JSON: &str = "application/json; charset=utf-8";

/// An error reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// 400 with the text (v1's `ValueError` family, clipped to 300 characters).
    BadRequest(String),
    /// 400 with the text, unclipped (v1's `AuthError`).
    Auth(String),
    /// 403 with the text.
    Forbidden(String),
    /// 409 with the text.
    Conflict(String),
    /// 404 `Not found`.
    NotFound,
    /// 404 `Unknown route`.
    UnknownRoute,
    /// 404 with another text, such as `Unknown authentication route`.
    NotFoundText(String),
    /// 429 with the text and `Retry-After: 60`.
    RateLimited(String),
    /// 500 with the generic text.
    Internal,
}

impl ApiError {
    /// The status code.
    pub fn status(&self) -> StatusCode {
        match self {
            ApiError::BadRequest(_) | ApiError::Auth(_) => StatusCode::BAD_REQUEST,
            ApiError::Forbidden(_) => StatusCode::FORBIDDEN,
            ApiError::Conflict(_) => StatusCode::CONFLICT,
            ApiError::NotFound | ApiError::UnknownRoute | ApiError::NotFoundText(_) => StatusCode::NOT_FOUND,
            ApiError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            ApiError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The stable v2 code of this cause (`docs/v2/api.md`), carried on its response as [`ErrorCode`].
    pub fn code(&self) -> &'static str {
        match self {
            ApiError::BadRequest(_) => "bad_request",
            ApiError::Auth(_) => "auth",
            ApiError::Forbidden(_) => "forbidden",
            ApiError::Conflict(_) => "conflict",
            ApiError::NotFound | ApiError::NotFoundText(_) => "not_found",
            ApiError::UnknownRoute => "unknown_route",
            ApiError::RateLimited(_) => "rate_limited",
            ApiError::Internal => "internal",
        }
    }

    /// The `error` text of the body.
    pub fn message(&self) -> String {
        match self {
            ApiError::BadRequest(m) => m.chars().take(300).collect(),
            ApiError::Auth(m) | ApiError::Forbidden(m) | ApiError::Conflict(m) | ApiError::RateLimited(m) => m.clone(),
            ApiError::NotFoundText(m) => m.clone(),
            ApiError::NotFound => "Not found".to_string(),
            ApiError::UnknownRoute => "Unknown route".to_string(),
            ApiError::Internal => INTERNAL.to_string(),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.status().as_u16(), self.message())
    }
}

impl std::error::Error for ApiError {}

/// The v2 code of an error response written in v1's shape, so the `/api/v2` error envelope names the cause rather than
/// only its status (`server::app`). Never part of the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorCode(pub &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = json_reply(self.status(), &serde_json::json!({"error": self.message()}));
        response.extensions_mut().insert(ErrorCode(self.code()));
        if matches!(self, ApiError::RateLimited(_)) {
            response
                .headers_mut()
                .insert(http::header::RETRY_AFTER, HeaderValue::from_static("60"));
        }
        response
    }
}

impl From<AuthError> for ApiError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::Invalid(m) => ApiError::Auth(m),
            AuthError::RateLimited(m) => ApiError::RateLimited(m),
            AuthError::Forbidden(m) => ApiError::Forbidden(m),
            AuthError::Internal => ApiError::Internal,
        }
    }
}

impl From<kordlet_domain::Rejection> for ApiError {
    fn from(r: kordlet_domain::Rejection) -> Self {
        use kordlet_domain::Rejection;
        match r {
            Rejection::BadRequest(m) => ApiError::BadRequest(m),
            Rejection::Forbidden(m) => ApiError::Forbidden(m),
            Rejection::Conflict(m) => ApiError::Conflict(m),
            Rejection::NotFound => ApiError::NotFound,
            Rejection::RateLimited => ApiError::RateLimited("Too many requests; retry later".to_string()),
        }
    }
}

impl From<kordlet_journal::TxError> for ApiError {
    fn from(_: kordlet_journal::TxError) -> Self {
        ApiError::Internal
    }
}

impl From<kordlet_journal::JournalError> for ApiError {
    fn from(_: kordlet_journal::JournalError) -> Self {
        ApiError::Internal
    }
}

/// A JSON reply with v1's formatting and content type. Security headers are added by the server's layer.
pub fn json_reply(status: StatusCode, value: &Value) -> Response {
    let mut response = (status, py_json(value)).into_response();
    response
        .headers_mut()
        .insert(http::header::CONTENT_TYPE, HeaderValue::from_static(JSON));
    response
}

/// Serialises like Python's `json.dumps(value, ensure_ascii=False, allow_nan=False)`: `", "` between items, `": "`
/// after keys, non-ASCII characters unescaped, floats in Python's `repr` form. Keys keep the map's order.
pub fn py_json(value: &Value) -> Vec<u8> {
    let mut out = String::new();
    write_py(value, &mut out);
    out.into_bytes()
}

fn write_py(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if n.is_f64() {
                out.push_str(&py_float(n.as_f64().unwrap_or(0.0)));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                out.push_str(": ");
                write_py(v, out);
            }
            out.push('}');
        }
    }
}

/// Python's `repr(float)`: the shortest round-trip digits, fixed notation for exponents from -4 to 15, otherwise
/// `d.ddde+XX` with at least two exponent digits.
pub fn py_float(x: f64) -> String {
    if x.is_nan() || x.is_infinite() {
        // json.dumps(allow_nan=False) raises; v1 never writes these. Kept representable rather than panicking.
        return "null".to_string();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let sci = format!("{x:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let sign = if negative { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let point = exp + 1;
        let body = if point <= 0 {
            format!("0.{}{}", "0".repeat(usize::try_from(-point).unwrap_or(0)), digits)
        } else {
            let point = usize::try_from(point).unwrap_or(0);
            if digits.len() <= point {
                format!("{}{}.0", digits, "0".repeat(point - digits.len()))
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        };
        format!("{sign}{body}")
    } else {
        let mantissa = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits
        };
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{mantissa}e{esign}{:02}", exp.abs())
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
    use serde_json::json;

    #[test]
    fn statuses_and_texts_are_v1s() {
        let cases = [
            (ApiError::RateLimited("slow".into()), 429, "slow"),
            (ApiError::Auth("bad".into()), 400, "bad"),
            (ApiError::Forbidden("no".into()), 403, "no"),
            (ApiError::Conflict("busy".into()), 409, "busy"),
            (ApiError::NotFound, 404, "Not found"),
            (ApiError::UnknownRoute, 404, "Unknown route"),
            (ApiError::Internal, 500, INTERNAL),
        ];
        for (error, status, text) in cases {
            assert_eq!(error.status().as_u16(), status);
            assert_eq!(error.message(), text);
        }
        assert_eq!(ApiError::BadRequest("x".repeat(400)).message().len(), 300);
    }

    #[test]
    fn rate_limited_carries_retry_after() {
        let response = ApiError::RateLimited("slow".into()).into_response();
        assert_eq!(response.headers()["retry-after"], "60");
        assert_eq!(response.headers()["content-type"], JSON);
    }

    #[test]
    fn rejections_map_to_v1_statuses() {
        use kordlet_domain::Rejection;
        assert_eq!(ApiError::from(Rejection::NotFound), ApiError::NotFound);
        assert_eq!(ApiError::from(Rejection::Conflict("c".into())).status().as_u16(), 409);
        assert_eq!(ApiError::from(Rejection::RateLimited).status().as_u16(), 429);
        assert_eq!(ApiError::from(Rejection::BadRequest("b".into())).status().as_u16(), 400);
        assert_eq!(ApiError::from(Rejection::Forbidden("f".into())).status().as_u16(), 403);
    }

    #[test]
    fn py_json_matches_python_dumps() {
        let v = json!({"error": "Not found", "list": [1, true, null, "é\n"], "nested": {"a": 1.5}});
        assert_eq!(
            String::from_utf8(py_json(&v)).unwrap(),
            r#"{"error": "Not found", "list": [1, true, null, "é\n"], "nested": {"a": 1.5}}"#
        );
        assert_eq!(String::from_utf8(py_json(&json!([]))).unwrap(), "[]");
        assert_eq!(String::from_utf8(py_json(&json!({}))).unwrap(), "{}");
    }

    #[test]
    fn py_float_matches_python_repr() {
        for (x, text) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1.5e-5, "1.5e-05"),
            (0.0001, "0.0001"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.234_567_890_123_456_7e20, "1.2345678901234567e+20"),
            (-2.5, "-2.5"),
            (1_700_000_000.123_456, "1700000000.123456"),
            (0.0, "0.0"),
            (123.0, "123.0"),
        ] {
            assert_eq!(py_float(x), text, "{x}");
        }
    }
}

/// An error of `/api/v2`: the same causes as [`ApiError`], answered with the one v2 envelope
/// (`kordlet_types::api::common::ErrorEnvelope`), `{"error": {"code", "message", "detail"}}`.
#[derive(Debug, Clone, PartialEq)]
pub struct V2Error {
    pub cause: ApiError,
    pub code: Option<&'static str>,
    pub detail: Option<Value>,
}

impl V2Error {
    /// An error with its own stable code, beside the cause's status.
    pub fn coded(cause: ApiError, code: &'static str) -> V2Error {
        V2Error {
            cause,
            code: Some(code),
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: Value) -> V2Error {
        self.detail = Some(detail);
        self
    }

    /// The stable code: the one given, else the status's.
    pub fn code(&self) -> &'static str {
        self.code.unwrap_or_else(|| self.cause.code())
    }
}

impl<E: Into<ApiError>> From<E> for V2Error {
    fn from(e: E) -> V2Error {
        V2Error {
            cause: e.into(),
            code: None,
            detail: None,
        }
    }
}

impl IntoResponse for V2Error {
    fn into_response(self) -> Response {
        let mut envelope = kordlet_types::api::common::ErrorEnvelope::new(self.code(), self.cause.message());
        if let Some(detail) = self.detail {
            envelope = envelope.with_detail(detail);
        }
        let body = serde_json::to_value(&envelope).unwrap_or(Value::Null);
        let mut response = json_reply(self.cause.status(), &body);
        if matches!(self.cause, ApiError::RateLimited(_)) {
            response
                .headers_mut()
                .insert(http::header::RETRY_AFTER, HeaderValue::from_static("60"));
        }
        response
    }
}
