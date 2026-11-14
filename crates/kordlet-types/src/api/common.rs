//! What every `/api/v2` route shares: the one error envelope, idempotency keys and pages (`ARCHITECTURE.md` 9.1).
//!
//! Every mutation carries an `Idempotency-Key` header ([`valid_idempotency_key`]) and the exact `Origin` of the
//! deployment; every failure is one [`ErrorEnvelope`]. The shapes here derive [`schemars::JsonSchema`], so
//! `kordlet schema-dump` writes them and `cargo xtask gen` turns them into the TypeScript of the client core.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The header that makes a mutation safe to repeat.
pub const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// `[A-Za-z0-9._:-]{8,128}`: long enough to be unique per client, short enough to index.
pub fn valid_idempotency_key(key: &str) -> bool {
    (8..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The one error shape of `/api/v2`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

/// What went wrong: a stable code for programs, a sentence for people, and structured detail when there is some.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    /// A stable code (`bad_request`, `not_found`, `conflict`, `forbidden`, `idempotency_mismatch`, ...).
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl ErrorEnvelope {
    pub fn new(code: &str, message: impl Into<String>) -> ErrorEnvelope {
        ErrorEnvelope {
            error: ErrorBody {
                code: code.to_string(),
                message: message.into(),
                detail: None,
            },
        }
    }

    pub fn with_detail(mut self, detail: Value) -> ErrorEnvelope {
        self.error.detail = Some(detail);
        self
    }
}

/// One page of a list, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// Pass as `cursor` for the next page; absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// The answer to a mutation: what it changed, and the journal position a client's stream will have seen it at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MutationAck {
    pub id: String,
    /// The journal sequence the change was written at; the stream's `Last-Event-ID` reaches it.
    pub seq: u64,
    /// `true` when the same key was seen before and nothing new was done.
    #[serde(default)]
    pub replayed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_keys_are_bounded_and_plain() {
        assert!(valid_idempotency_key("card-2026-11-14:abc"));
        assert!(!valid_idempotency_key("short"));
        assert!(!valid_idempotency_key(&"x".repeat(129)));
        assert!(!valid_idempotency_key("has space in it"));
    }

    #[test]
    fn the_error_envelope_is_one_strict_shape() {
        let e = ErrorEnvelope::new("not_found", "No such card").with_detail(serde_json::json!({"id": "c1"}));
        let text = serde_json::to_value(&e).unwrap();
        assert_eq!(
            text,
            serde_json::json!({"error": {"code": "not_found", "message": "No such card", "detail": {"id": "c1"}}})
        );
        assert!(
            serde_json::from_value::<ErrorEnvelope>(
                serde_json::json!({"error": {"code": "x", "message": "y", "extra": 1}})
            )
            .is_err()
        );
    }
}
