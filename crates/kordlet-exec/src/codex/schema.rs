//! The pinned method set of the Codex app-server (`conformance/fixtures/wire/codex/schema/<cli-version>.json`).
//!
//! The driver speaks a fixed set of JSON-RPC methods and reads a fixed set of notifications. The pin names every one
//! of them, the notifications it deliberately ignores, and what it answers to each server request. A method outside
//! the pin is never guessed at: the driver reports it once and does not act on it, and a fixture that contains one
//! fails [`Schema::check_lines`]. Refreshing the pin for a new CLI version is a reviewed change of the JSON file and
//! of the fixtures together.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::Value;

/// The CLI version the pin was taken from.
pub const PINNED_VERSION: &str = "0.153.4";

const PIN: &str = include_str!("../../../../conformance/fixtures/wire/codex/schema/0.153.4.json");

/// What the driver does with a message of the app-server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// The driver reads it.
    Handled,
    /// The driver knows it and does nothing with it.
    Ignored,
    /// Not in the pin.
    Unknown,
}

/// The pinned method set.
#[derive(Debug, Clone)]
pub struct Schema {
    pub cli_version: String,
    pub client_requests: BTreeSet<String>,
    pub client_notifications: BTreeSet<String>,
    pub server_notifications: BTreeSet<String>,
    pub ignored_notifications: BTreeSet<String>,
    /// Server request method to the result the driver answers it with.
    pub server_requests: BTreeMap<String, Value>,
    pub item_types: BTreeSet<String>,
    pub turn_statuses: BTreeSet<String>,
}

fn set(value: &Value, key: &str) -> BTreeSet<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

impl Schema {
    /// Reads a pin from its JSON text.
    pub fn parse(text: &str) -> Result<Schema, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let schema = Schema {
            cli_version: value
                .get("cli_version")
                .and_then(Value::as_str)
                .ok_or("the pin has no cli_version")?
                .to_string(),
            client_requests: set(&value, "client_requests"),
            client_notifications: set(&value, "client_notifications"),
            server_notifications: set(&value, "server_notifications"),
            ignored_notifications: set(&value, "ignored_notifications"),
            server_requests: value
                .get("server_requests")
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
            item_types: set(&value, "item_types"),
            turn_statuses: set(&value, "turn_statuses"),
        };
        if schema.client_requests.is_empty() || schema.server_notifications.is_empty() {
            return Err("the pin lists no methods".into());
        }
        Ok(schema)
    }

    /// Whether the driver may send `method` as a request.
    pub fn may_request(&self, method: &str) -> bool {
        self.client_requests.contains(method)
    }

    /// How a notification of the server is treated.
    pub fn notification(&self, method: &str) -> Class {
        if self.server_notifications.contains(method) {
            Class::Handled
        } else if self.ignored_notifications.contains(method) {
            Class::Ignored
        } else {
            Class::Unknown
        }
    }

    /// The result the driver answers a server request with; `None` for a method outside the pin, which is answered
    /// with a JSON-RPC "method not found" error and reported.
    pub fn decline(&self, method: &str) -> Option<&Value> {
        self.server_requests.get(method)
    }

    /// The violations of a transcript of app-server messages (one JSON object per line): a notification or a
    /// server request outside the pin, an item type outside the pin, a turn status outside the pin.
    pub fn check_lines<'a>(&self, lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut out = Vec::new();
        for (n, line) in lines.into_iter().enumerate() {
            let Ok(Value::Object(msg)) = serde_json::from_str::<Value>(line) else {
                out.push(format!("line {}: not a JSON object", n + 1));
                continue;
            };
            let params = msg.get("params");
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                if msg.contains_key("id") {
                    if self.decline(method).is_none() {
                        out.push(format!("line {}: server request `{method}` is not in the pin", n + 1));
                    }
                } else if self.notification(method) == Class::Unknown {
                    out.push(format!("line {}: notification `{method}` is not in the pin", n + 1));
                }
            }
            if let Some(kind) = params
                .and_then(|p| p.get("item"))
                .and_then(|i| i.get("type"))
                .and_then(Value::as_str)
                && !self.item_types.contains(kind)
            {
                out.push(format!("line {}: item type `{kind}` is not in the pin", n + 1));
            }
            if let Some(status) = params
                .and_then(|p| p.get("turn"))
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
                && !self.turn_statuses.contains(status)
            {
                out.push(format!("line {}: turn status `{status}` is not in the pin", n + 1));
            }
        }
        out
    }
}

/// The pin compiled into the driver.
pub fn pinned() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| Schema::parse(PIN).expect("the compiled-in schema pin is valid"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fixtures() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/fixtures/wire/codex")
    }

    #[test]
    fn every_method_of_the_app_server_fixtures_is_in_the_pin() {
        let dir = fixtures().join(PINNED_VERSION);
        let mut seen = 0;
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("appserver-") && name.ends_with(".jsonl") {
                let text = std::fs::read_to_string(entry.path()).unwrap();
                let problems = pinned().check_lines(text.lines());
                assert!(problems.is_empty(), "{name}: {problems:?}");
                seen += 1;
            }
        }
        assert!(seen >= 3, "the pin is checked against the app-server fixtures");
    }

    #[test]
    fn an_unknown_method_in_a_fixture_fails_the_check() {
        let lines = [
            r#"{"method":"turn/started","params":{"threadId":"t","turn":{"id":"1","status":"inProgress"}}}"#,
            r#"{"method":"turn/vanished","params":{}}"#,
            r#"{"id":"s1","method":"item/telepathy/requestApproval","params":{}}"#,
            r#"{"method":"item/started","params":{"item":{"type":"holograph","id":"x"}}}"#,
            r#"{"method":"turn/completed","params":{"turn":{"id":"1","status":"teleported"}}}"#,
        ];
        let problems = pinned().check_lines(lines);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].contains("turn/vanished"));
    }

    #[test]
    fn the_pin_is_the_cli_version_of_its_file_and_declines_every_approval() {
        let schema = pinned();
        assert_eq!(schema.cli_version, PINNED_VERSION);
        assert_eq!(
            schema.decline("applyPatchApproval"),
            Some(&serde_json::json!({"decision": "denied"}))
        );
        assert!(schema.decline("item/commandExecution/requestApproval").is_some());
        assert!(schema.may_request("turn/steer") && !schema.may_request("thread/delete"));
        assert_eq!(schema.notification("thread/started"), Class::Ignored);
        assert_eq!(schema.notification("who/knows"), Class::Unknown);
    }
}
