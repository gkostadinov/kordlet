//! v1's recorded decisions, replayed against the Rust port.
//!
//! The Python controller this workspace replaced (v1) was the oracle of the port: differential tests sent generated
//! inputs to v1's own functions and to the port and required equal answers. v1 is no longer in the repository, so its
//! answers were recorded from the last run of those tests against it, and the tests now replay them. A recording
//! cannot be extended or regenerated; a test that needs a new case states the expected answer itself.
//!
//! A recording is `conformance/fixtures/recorded/<name>.jsonl`, one exchange per line:
//!
//! * `{"request": <what v1 was asked>, "reply": <what v1 answered>}`, where the request holds the input, so the port
//!   is called on the same input (the generated differential cases);
//! * `{"request_sha256": <hex of the request's JSON text>, "reply": ...}` when the test builds the same request on
//!   every run from fixed data, so only its digest is kept ([`reply`]).
//!
//! A decision is compared as JSON: `{"value": <return value>}`, or `{"raises": "<exception class>"}` when v1 raised
//! (the message is context, not part of the decision). A crate that the test kit depends on is compiled twice in
//! its own tests, so this module's signatures name only JSON values and closures.

use std::path::PathBuf;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The file of the recording `name`.
pub fn path(name: &str) -> PathBuf {
    crate::repo_root()
        .join("conformance")
        .join("fixtures")
        .join("recorded")
        .join(format!("{name}.jsonl"))
}

/// Every exchange of the recording `name`, in recorded order: `(request or {"request_sha256": ...}, reply)`.
pub fn exchanges(name: &str) -> Vec<(Value, Value)> {
    let file = path(name);
    let text = std::fs::read_to_string(&file)
        .unwrap_or_else(|e| panic!("the recording {} cannot be read: {e}", file.display()));
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line_no = i + 1;
        let exchange: Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("{}:{line_no} is not JSON: {e}", file.display()));
        let reply = exchange
            .get("reply")
            .cloned()
            .unwrap_or_else(|| panic!("{}:{line_no} has no reply", file.display()));
        let request = match (exchange.get("request"), exchange.get("request_sha256")) {
            (Some(request), None) => request.clone(),
            (None, Some(digest)) => json!({"request_sha256": digest}),
            _ => panic!("{}:{line_no} needs one of request and request_sha256", file.display()),
        };
        out.push((request, reply));
    }
    assert!(!out.is_empty(), "the recording {} is empty", file.display());
    out
}

/// The decision part of a reply: the value, or the exception class without its message.
pub fn decision(reply: &Value) -> Value {
    match reply.get("raises") {
        Some(class) => json!({"raises": class}),
        None => json!({"value": reply.get("value").cloned().unwrap_or(Value::Null)}),
    }
}

/// Replays the v1 calls of `function` in the recording `name`: for every recorded request
/// `{"call": function, "args": [...], "kwargs": {...}}` (or an adapter's fields), `port(request without "call")` must
/// equal v1's decision. `port` returns `{"value": ...}` or `{"raises": "<class>"}`.
pub fn differential(name: &str, function: &str, port: impl Fn(&Value) -> Value) {
    let mut compared = 0;
    for (request, reply) in exchanges(name) {
        if request.get("call").and_then(Value::as_str) != Some(function) {
            continue;
        }
        let mut input = request.clone();
        if let Value::Object(map) = &mut input {
            map.remove("call");
        }
        let v1 = decision(&reply);
        let rust = port(&input);
        assert_eq!(
            rust, v1,
            "{function} (recording {name}): the port decided {rust}, v1 decided {v1}, for {input}"
        );
        compared += 1;
    }
    assert!(compared > 0, "the recording {name} holds no call of {function}");
}

/// The digest a [`reply`] lookup keys a request by: SHA-256 of its compact JSON text, in hex.
pub fn request_digest(request: &Value) -> String {
    hex::encode(Sha256::digest(request.to_string().as_bytes()))
}

/// v1's reply to `request`, which the test builds the same way on every run. Panics when the recording holds no
/// exchange for exactly this request: the request changed since the recording, and without v1 there is no answer.
pub fn reply(name: &str, request: &Value) -> Value {
    let digest = request_digest(request);
    exchanges(name)
        .into_iter()
        .find(|(recorded, _)| {
            recorded.get("request_sha256").and_then(Value::as_str) == Some(digest.as_str()) || *recorded == *request
        })
        .map(|(_, reply)| reply)
        .unwrap_or_else(|| {
            panic!(
                "the recording {name} has no reply for this request (digest {digest}); the request changed since \
                 v1's answers were recorded"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_keep_the_class_and_drop_the_message() {
        assert_eq!(
            decision(&json!({"raises": "ValueError", "message": "x"})),
            json!({"raises": "ValueError"})
        );
        assert_eq!(decision(&json!({"value": 3})), json!({"value": 3}));
        assert_eq!(decision(&json!({})), json!({"value": null}));
        assert_eq!(
            request_digest(&json!({"a": [1, "b"]})),
            hex::encode(Sha256::digest(br#"{"a":[1,"b"]}"#))
        );
    }
}
