//! Model calls: Kordlet's own model work (the memory consolidator, the eval improver) run on a worker's existing
//! harness login (the owner's ChatGPT/Codex subscription) instead of a provider API key.
//!
//! The controller never runs a harness itself: that would run an agent as the controller's OS user and break custody
//! isolation. It queues a `model_call` step that only an allowlisted worker takes (`kordlet_domain::model_call`); the
//! worker runs its harness non-interactively in a fresh private directory with no repository and hands back the
//! answer. This module holds what both sides check: the payload the controller keeps in its content store and gives
//! the lease holder at claim ([`PAYLOAD_FIELD`]), its bounds, the workspace paths, and the output check.
//!
//! Two modes:
//!
//! * [`Mode::Answer`]: a prompt (and optionally a JSON schema). The harness runs read-only in an empty directory
//!   with every tool off and answers once; with a schema the answer must be the JSON the schema describes.
//! * [`Mode::Workspace`]: a prompt and a bounded bundle of text files. The worker writes the files read-only under
//!   [`INPUT_DIR`] in a fresh private directory with one writable [`OUT_DIR`], runs the harness there, and hands back
//!   [`RESULT_FILE`] only (at most [`MAX_OUTPUT_BYTES`]); a session that changed anything else is refused.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// The stage of a model call step.
pub const STAGE: &str = "model_call";
/// The step field that describes a model call (mode, harness, requester, payload digest, bounds).
pub const STEP_FIELD: &str = "model_call";
/// The claim reply's field that carries the payload's exact text to the lease holder.
pub const PAYLOAD_FIELD: &str = "model_call_payload";
/// What a worker's registration names when the owner opted it in to model calls locally.
pub const CAPABILITY: &str = "model-calls-v1";
/// The harnesses a model call may run on.
pub const HARNESSES: &[&str] = &["codex"];
/// The route of a candidate replay that runs as a session on an allowlisted model-call worker's own harness login
/// (`replay_job.route`), instead of the API loop on a custody-leased provider key.
pub const LOGIN_REPLAY_ROUTE: &str = "codex-login";
/// The longest one replicate's session of a replay on a worker's login may run, in seconds.
pub const LOGIN_REPLAY_SESSION_S: u64 = 2_700;

/// Whether a replay step's `replay_job` (its v1 document's field) runs on a worker's login ([`LOGIN_REPLAY_ROUTE`]).
pub fn login_replay(step: &Value) -> bool {
    step.pointer("/replay_job/route").and_then(Value::as_str) == Some(LOGIN_REPLAY_ROUTE)
}

/// The longest prompt, in bytes.
pub const MAX_PROMPT_BYTES: usize = 512 * 1024;
/// The largest schema, in bytes of its JSON.
pub const MAX_SCHEMA_BYTES: usize = 16 * 1024;
/// The most files a workspace bundle holds.
pub const MAX_FILES: usize = 1_000;
/// The largest file of a bundle, in bytes.
pub const MAX_FILE_BYTES: usize = 128 * 1024;
/// The largest bundle, in bytes of its files' text.
pub const MAX_BUNDLE_BYTES: usize = 4 * 1024 * 1024;
/// The longest bundle path, in characters, and the deepest.
pub const MAX_PATH_CHARS: usize = 300;
/// See [`MAX_PATH_CHARS`].
pub const MAX_DEPTH: usize = 10;
/// The largest answer or `out/result.json`, in bytes.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Where a workspace's files are written, read-only.
pub const INPUT_DIR: &str = "input";
/// The one directory a workspace session may write.
pub const OUT_DIR: &str = "out";
/// What a workspace session hands back.
pub const RESULT_FILE: &str = "out/result.json";
/// The shortest and longest a model call's session may run, in seconds.
pub const MIN_TIMEOUT_S: u64 = 30;
/// See [`MIN_TIMEOUT_S`].
pub const MAX_TIMEOUT_S: u64 = 1_800;
/// How long an answer runs unless the request says otherwise.
pub const DEFAULT_ANSWER_TIMEOUT_S: u64 = 300;
/// How long a workspace session runs unless the request says otherwise.
pub const DEFAULT_WORKSPACE_TIMEOUT_S: u64 = 900;
/// How deep the output check follows a schema.
pub const MAX_SCHEMA_DEPTH: usize = 16;

/// How a model call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Answer,
    Workspace,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Answer => "answer",
            Mode::Workspace => "workspace",
        }
    }

    pub fn parse(text: &str) -> Option<Mode> {
        match text {
            "answer" => Some(Mode::Answer),
            "workspace" => Some(Mode::Workspace),
            _ => None,
        }
    }

    /// The session timeout of a request: its own, clamped, or the mode's default.
    pub fn timeout_s(self, requested: Option<u64>) -> u64 {
        let default = match self {
            Mode::Answer => DEFAULT_ANSWER_TIMEOUT_S,
            Mode::Workspace => DEFAULT_WORKSPACE_TIMEOUT_S,
        };
        requested.unwrap_or(default).clamp(MIN_TIMEOUT_S, MAX_TIMEOUT_S)
    }
}

/// What a model call runs on: the controller keeps it in its content store, apart from the step, and gives its exact
/// text to the worker that holds the attempt's lease.
#[derive(Debug, Clone, PartialEq)]
pub struct Payload {
    pub mode: Mode,
    pub prompt: String,
    /// The JSON schema the answer must meet (answer mode only).
    pub schema: Option<Value>,
    /// The workspace's files by relative path (workspace mode only).
    pub files: BTreeMap<String, String>,
}

/// Whether `path` may name a bundle file: relative, `/`-separated, each part letters, digits, `.`, `_`, `-` or `:`,
/// none empty, none starting with a dot, at most [`MAX_DEPTH`] parts and [`MAX_PATH_CHARS`] characters.
pub fn valid_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    !path.is_empty()
        && path.chars().count() <= MAX_PATH_CHARS
        && parts.len() <= MAX_DEPTH
        && parts.iter().all(|p| {
            !p.is_empty()
                && !p.starts_with('.')
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
        })
}

impl Payload {
    /// Reads and checks a payload: exactly `mode`, `prompt`, and `schema` (answer) or `files` (workspace), within the
    /// bounds of this module.
    pub fn from_json(value: &Value) -> Result<Payload, String> {
        let obj = value.as_object().ok_or("a model call's payload is an object")?;
        let mode = obj
            .get("mode")
            .and_then(Value::as_str)
            .and_then(Mode::parse)
            .ok_or("a model call's mode is answer or workspace")?;
        let allowed: &[&str] = match mode {
            Mode::Answer => &["mode", "prompt", "schema"],
            Mode::Workspace => &["mode", "prompt", "files"],
        };
        if let Some(k) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(format!("a {} model call takes no {k}", mode.as_str()));
        }
        let prompt = obj
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty() && p.len() <= MAX_PROMPT_BYTES && !p.contains('\0'))
            .ok_or("a model call's prompt is text of at most 512 KiB")?
            .to_string();
        let schema = match obj.get("schema") {
            None | Some(Value::Null) => None,
            Some(s @ Value::Object(_)) if s.to_string().len() <= MAX_SCHEMA_BYTES => Some(s.clone()),
            Some(_) => return Err("a model call's schema is a JSON object of at most 16 KiB".into()),
        };
        let mut files = BTreeMap::new();
        if mode == Mode::Workspace {
            let listed = obj
                .get("files")
                .and_then(Value::as_object)
                .ok_or("a workspace model call carries its files")?;
            if listed.len() > MAX_FILES {
                return Err(format!("a workspace holds at most {MAX_FILES} files"));
            }
            let mut total = 0usize;
            for (path, text) in listed {
                if !valid_path(path) {
                    return Err(format!("{path:?} is not a workspace path"));
                }
                let text = text
                    .as_str()
                    .filter(|t| t.len() <= MAX_FILE_BYTES && !t.contains('\0'))
                    .ok_or_else(|| format!("{path} is not text of at most 128 KiB"))?;
                total += text.len();
                if total > MAX_BUNDLE_BYTES {
                    return Err("a workspace holds at most 4 MiB of files".into());
                }
                files.insert(path.clone(), text.to_string());
            }
            // A path may not be both a file and the directory of another.
            for path in files.keys() {
                let dir = format!("{path}/");
                if files
                    .range(dir.clone()..)
                    .next()
                    .is_some_and(|(p, _)| p.starts_with(&dir))
                {
                    return Err(format!("{path} is both a file and a directory"));
                }
            }
        }
        Ok(Payload {
            mode,
            prompt,
            schema,
            files,
        })
    }

    /// The payload's JSON.
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("mode".into(), Value::from(self.mode.as_str()));
        obj.insert("prompt".into(), Value::from(self.prompt.clone()));
        match self.mode {
            Mode::Answer => {
                if let Some(schema) = &self.schema {
                    obj.insert("schema".into(), schema.clone());
                }
            }
            Mode::Workspace => {
                let files: Map<String, Value> = self
                    .files
                    .iter()
                    .map(|(p, t)| (p.clone(), Value::from(t.clone())))
                    .collect();
                obj.insert("files".into(), Value::Object(files));
            }
        }
        Value::Object(obj)
    }

    /// The exact text the content store keeps and the worker checks against the step's digest.
    pub fn to_text(&self) -> String {
        crate::canonical::canonical_string(&self.to_json())
    }

    /// The bytes of the files in all.
    pub fn bundle_bytes(&self) -> usize {
        self.files.values().map(String::len).sum()
    }
}

/// The JSON an answer holds: the whole text, or the one fenced block or outermost object in it.
pub fn json_in(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    if let Some(start) = trimmed.find("```") {
        let rest = &trimmed[start + 3..];
        let rest = rest.strip_prefix("json").unwrap_or(rest);
        if let Some(end) = rest.find("```")
            && let Ok(v) = serde_json::from_str::<Value>(rest[..end].trim())
        {
            return Some(v);
        }
    }
    let (open, close) = (trimmed.find('{')?, trimmed.rfind('}')?);
    (open < close)
        .then(|| serde_json::from_str::<Value>(&trimmed[open..=close]).ok())
        .flatten()
}

fn type_ok(value: &Value, ty: &str) -> bool {
    match ty {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn check_at(value: &Value, schema: &Value, at: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Ok(());
    }
    match schema.get("type") {
        Some(Value::String(ty)) if !type_ok(value, ty) => return Err(format!("{at} is not a {ty}")),
        Some(Value::Array(types)) if !types.iter().filter_map(Value::as_str).any(|t| type_ok(value, t)) => {
            return Err(format!("{at} has none of the allowed types"));
        }
        _ => {}
    }
    if let Some(Value::Array(options)) = schema.get("enum")
        && !options.contains(value)
    {
        return Err(format!("{at} is not one of the allowed values"));
    }
    if let Some(obj) = value.as_object() {
        for key in schema.get("required").and_then(Value::as_array).into_iter().flatten() {
            if let Some(key) = key.as_str()
                && !obj.contains_key(key)
            {
                return Err(format!("{at} lacks {key}"));
            }
        }
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (key, sub) in props {
                if let Some(v) = obj.get(key) {
                    check_at(v, sub, &format!("{at}.{key}"), depth + 1)?;
                }
            }
        }
    }
    if let (Some(items), Some(sub)) = (value.as_array(), schema.get("items")) {
        for (n, v) in items.iter().enumerate() {
            check_at(v, sub, &format!("{at}[{n}]"), depth + 1)?;
        }
    }
    Ok(())
}

/// Checks an output: at most [`MAX_OUTPUT_BYTES`] of JSON, and, with a schema, the types, `required` keys, `enum`s,
/// `properties` and `items` it names (the subset a model call's schema uses).
pub fn check_output(value: &Value, schema: Option<&Value>) -> Result<(), String> {
    if value.to_string().len() > MAX_OUTPUT_BYTES {
        return Err("the output is larger than 64 KiB".into());
    }
    match schema {
        Some(schema) => check_at(value, schema, "the output", 0),
        None => Ok(()),
    }
}

/// The result data of a model call a worker answered: `{mode, harness, cost_basis: "subscription", output}`.
pub fn result_data(mode: Mode, harness: &str, output: Value) -> Value {
    json!({"mode": mode.as_str(), "harness": harness, "cost_basis": "subscription", "output": output})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_is_read_strictly_and_within_its_bounds() {
        let ok = json!({"mode": "answer", "prompt": "Say hi", "schema": {"type": "object"}});
        let p = Payload::from_json(&ok).unwrap();
        assert_eq!((p.mode, p.schema.is_some()), (Mode::Answer, true));
        assert_eq!(
            Payload::from_json(&serde_json::from_str(&p.to_text()).unwrap()).unwrap(),
            p
        );
        let ws = json!({"mode": "workspace", "prompt": "Read", "files": {"corpus/dev/c1/case.json": "{}"}});
        assert_eq!(Payload::from_json(&ws).unwrap().files.len(), 1);
        for bad in [
            json!({"mode": "shell", "prompt": "x"}),
            json!({"mode": "answer", "prompt": " "}),
            json!({"mode": "answer", "prompt": "x", "files": {}}),
            json!({"mode": "workspace", "prompt": "x"}),
            json!({"mode": "workspace", "prompt": "x", "files": {"../etc/passwd": "x"}}),
            json!({"mode": "workspace", "prompt": "x", "files": {"/abs": "x"}}),
            json!({"mode": "workspace", "prompt": "x", "files": {".git/config": "x"}}),
            json!({"mode": "workspace", "prompt": "x", "files": {"a": "x", "a/b": "y"}}),
            json!({"mode": "workspace", "prompt": "x", "files": {"a": "x".repeat(MAX_FILE_BYTES + 1)}}),
            json!({"mode": "answer", "prompt": "x", "schema": "object"}),
        ] {
            assert!(Payload::from_json(&bad).is_err(), "{bad}");
        }
        let many: Map<String, Value> = (0..=MAX_FILES).map(|n| (format!("f{n}"), json!("x"))).collect();
        assert!(Payload::from_json(&json!({"mode": "workspace", "prompt": "x", "files": many})).is_err());
    }

    #[test]
    fn an_answer_is_checked_against_the_schema_subset_and_its_size() {
        let schema = json!({"type": "object", "required": ["facts"], "properties": {
            "facts": {"type": "array", "items": {"type": "object", "required": ["text"]}},
            "kind": {"enum": ["a", "b"]}}});
        assert!(check_output(&json!({"facts": [{"text": "x"}], "kind": "a"}), Some(&schema)).is_ok());
        assert!(check_output(&json!({"facts": [{"nope": 1}]}), Some(&schema)).is_err());
        assert!(check_output(&json!({"facts": [], "kind": "c"}), Some(&schema)).is_err());
        assert!(check_output(&json!([1]), Some(&schema)).is_err());
        assert!(check_output(&json!({"t": "x".repeat(MAX_OUTPUT_BYTES)}), None).is_err());
        assert_eq!(json_in("```json\n{\"a\": 1}\n```"), Some(json!({"a": 1})));
        assert_eq!(json_in("Here: {\"a\": 2} done"), Some(json!({"a": 2})));
        assert_eq!(json_in("no json"), None);
    }
}
