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

use std::path::{Path, PathBuf};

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
    exchanges_at(&path(name))
}

/// [`exchanges`] of the recording file `file`.
fn exchanges_at(file: &Path) -> Vec<(Value, Value)> {
    let text = std::fs::read_to_string(file)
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
    replay(name, exchanges(name), function, port);
}

/// [`differential`] over the exchanges of the recording `name`.
fn replay(name: &str, exchanges: Vec<(Value, Value)>, function: &str, port: impl Fn(&Value) -> Value) {
    let mut compared = 0;
    for (request, reply) in exchanges {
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
    find_reply(name, exchanges(name), request)
}

/// [`reply`] among the exchanges of the recording `name`.
fn find_reply(name: &str, exchanges: Vec<(Value, Value)>, request: &Value) -> Value {
    let digest = request_digest(request);
    exchanges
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

/// The `def` lines of the v1 source file `file` (`tests/<name>.py`, or a `swarmhub/` module a scenario cites), joined
/// by newlines, from `v1_definitions.jsonl`: the inventories map v1's test functions to scenarios, and they were
/// recorded with the rest of v1's answers. `None` when the file was not recorded.
pub fn v1_source(file: &str) -> Option<String> {
    let recording = path("v1_definitions");
    let text = std::fs::read_to_string(&recording)
        .unwrap_or_else(|e| panic!("the recording {} cannot be read: {e}", recording.display()));
    for line in text.lines() {
        let entry: Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("{} is not JSON lines: {e}", recording.display()));
        if entry.get("file").and_then(Value::as_str) == Some(file) {
            let defs = entry.get("defs").and_then(Value::as_array).cloned().unwrap_or_default();
            return Some(defs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"));
        }
    }
    None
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

    /// A recording file holding `lines`, one JSON value each.
    fn recording(lines: &[Value]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temporary directory");
        let file = dir.path().join("r.jsonl");
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&file, text.join("\n")).expect("write the recording");
        (dir, file)
    }

    #[test]
    fn a_reply_is_found_by_the_request_itself_or_by_its_digest() {
        let kept = json!({"config": {"a": 1}, "rows": []});
        let hashed = json!({"built": "from fixed data"});
        let (_dir, file) = recording(&[
            json!({"request": kept, "reply": {"results": [1]}}),
            json!({"request_sha256": request_digest(&hashed), "reply": {"results": [2]}}),
        ]);
        let exchanges = exchanges_at(&file);
        assert_eq!(exchanges[1].0, json!({"request_sha256": request_digest(&hashed)}));
        assert_eq!(find_reply("r", exchanges.clone(), &kept), json!({"results": [1]}));
        assert_eq!(find_reply("r", exchanges, &hashed), json!({"results": [2]}));
    }

    #[test]
    #[should_panic(expected = "the request changed since v1's answers were recorded")]
    fn a_request_the_recording_does_not_hold_has_no_reply() {
        let (_dir, file) = recording(&[json!({"request": {"a": 1}, "reply": {"value": 1}})]);
        find_reply("r", exchanges_at(&file), &json!({"a": 2}));
    }

    #[test]
    #[should_panic(expected = "needs one of request and request_sha256")]
    fn an_exchange_names_its_request_exactly_once() {
        let (_dir, file) = recording(&[json!({"request": {}, "request_sha256": "00", "reply": {"value": 1}})]);
        exchanges_at(&file);
    }

    #[test]
    fn a_replay_calls_the_port_only_for_its_function_without_the_call_key() {
        let (_dir, file) = recording(&[
            json!({"request": {"call": "m.f", "args": [1]}, "reply": {"value": 2}}),
            json!({"request": {"call": "m.g", "args": [1]}, "reply": {"value": 9}}),
            json!({"request": {"call": "m.f", "args": [5]}, "reply": {"raises": "ValueError", "message": "x"}}),
        ]);
        let seen = std::cell::RefCell::new(Vec::new());
        replay("r", exchanges_at(&file), "m.f", |input| {
            seen.borrow_mut().push(input.clone());
            match input["args"][0].as_i64() {
                Some(1) => json!({"value": 2}),
                _ => json!({"raises": "ValueError"}),
            }
        });
        assert_eq!(*seen.borrow(), [json!({"args": [1]}), json!({"args": [5]})]);
    }

    #[test]
    #[should_panic(expected = "the port decided")]
    fn a_replay_fails_when_the_port_decides_otherwise() {
        let (_dir, file) = recording(&[json!({"request": {"call": "m.f", "args": []}, "reply": {"value": 1}})]);
        replay("r", exchanges_at(&file), "m.f", |_| json!({"value": 2}));
    }

    #[test]
    #[should_panic(expected = "holds no call of m.h")]
    fn a_replay_of_a_function_the_recording_never_called_fails() {
        let (_dir, file) = recording(&[json!({"request": {"call": "m.f", "args": []}, "reply": {"value": 1}})]);
        replay("r", exchanges_at(&file), "m.h", |_| json!({"value": 1}));
    }

    // Every recording in the repository parses, and the definitions the inventories read are there.
    #[test]
    fn the_repositorys_recordings_parse_and_hold_v1s_definitions() {
        let dir = path("x").parent().expect("the recordings' directory").to_path_buf();
        let mut names = 0;
        for entry in std::fs::read_dir(&dir).expect("conformance/fixtures/recorded") {
            let file = entry.expect("an entry").path();
            if file.extension().and_then(|e| e.to_str()) != Some("jsonl") || file.ends_with("v1_definitions.jsonl") {
                continue;
            }
            assert!(!exchanges_at(&file).is_empty());
            names += 1;
        }
        assert!(names > 0, "no recording in {}", dir.display());
        let auth = v1_source("tests/test_auth.py").expect("tests/test_auth.py is recorded");
        assert!(
            auth.lines()
                .all(|l| l.trim_start().starts_with("def ") || l.trim_start().starts_with("async def "))
        );
        assert!(auth.contains("def test_"), "{auth}");
        assert_eq!(v1_source("tests/test_never_existed.py"), None);
    }
}
