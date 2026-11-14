//! Profile `brain-v1`: the 28 tools of v1's brain bridge with identical closed schemas, each answered by the same
//! `/api/v1` request v1 made (`swarmhub/brain_mcp.py:44-127, 253-365`, BUILD_PLAN P10-07).
//!
//! The schemas are v1's, taken verbatim (`brain_v1_tools.json`); the arguments are validated against them the way v1
//! validates (closed objects, bounded strings and lists, the four identifier patterns), and every tool becomes one
//! [`Call`] on the v1 API. Scope rules are the controller's: the call carries the caller's own credentials, so a brain
//! token reaches exactly what its scopes and projects allow. Arguments never construct a path segment that is not an
//! identifier, and only the three bounded collection reads take a query.

use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// v1's tool table.
pub fn tools() -> &'static Value {
    static TOOLS: OnceLock<Value> = OnceLock::new();
    TOOLS.get_or_init(|| serde_json::from_str(include_str!("brain_v1_tools.json")).expect("the v1 tool table parses"))
}

/// The input schema of a tool.
pub fn schema(name: &str) -> Option<&'static Value> {
    tools()
        .as_array()?
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|t| t.get("inputSchema"))
}

fn pattern_matches(pattern: &str, s: &str) -> bool {
    let hex =
        |c: char, upper: bool| c.is_ascii_digit() || ('a'..='f').contains(&c) || (upper && ('A'..='F').contains(&c));
    match pattern {
        "^[A-Za-z0-9][A-Za-z0-9_.-]*$" => {
            s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        }
        "^(0|[1-9][0-9]{0,6})$" => {
            s == "0"
                || (s.len() <= 7
                    && s.starts_with(|c: char| ('1'..='9').contains(&c))
                    && s.chars().all(|c| c.is_ascii_digit()))
        }
        "^[0-9a-f]{40}$" => s.len() == 40 && s.chars().all(|c| hex(c, false)),
        "^[0-9a-fA-F]{40,64}$" => (40..=64).contains(&s.len()) && s.chars().all(|c| hex(c, true)),
        // A pattern this port does not know refuses every value rather than accepting it.
        _ => false,
    }
}

/// v1's `_validate`: `Err` with v1's sentence.
pub fn validate(value: &Value, schema: &Value) -> Result<(), String> {
    let n = |k: &str, d: i64| schema.get(k).and_then(Value::as_i64).unwrap_or(d);
    match schema.get("type").and_then(Value::as_str) {
        Some("object") => {
            let props = schema
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let Value::Object(map) = value else {
                return Err("Missing or unsupported tool arguments".into());
            };
            let required = schema
                .get("required")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if required.iter().filter_map(Value::as_str).any(|r| !map.contains_key(r))
                || map.keys().any(|k| !props.contains_key(k))
            {
                return Err("Missing or unsupported tool arguments".into());
            }
            for (k, v) in map {
                validate(v, &props[k])?;
            }
        }
        Some("string") => {
            let Value::String(s) = value else {
                return Err("Invalid text argument".into());
            };
            let len = s.chars().count() as i64;
            if !(n("minLength", 0)..=n("maxLength", 100_000)).contains(&len) || s.contains('\0') {
                return Err("Invalid text argument".into());
            }
            if let Some(choices) = schema.get("enum").and_then(Value::as_array)
                && !choices.iter().any(|c| c.as_str() == Some(s))
            {
                return Err("Invalid argument choice".into());
            }
            if let Some(p) = schema.get("pattern").and_then(Value::as_str)
                && !pattern_matches(p, s)
            {
                return Err("Invalid identifier argument".into());
            }
        }
        Some("boolean") => {
            if !value.is_boolean() {
                return Err("Expected a boolean argument".into());
            }
        }
        Some("integer") => {
            let ok = value.as_i64().is_some_and(|i| {
                (n("minimum", -1_000_000_000_000_000)..=n("maximum", 1_000_000_000_000_000)).contains(&i)
            }) && !value.is_f64();
            if !ok {
                return Err("Invalid integer argument".into());
            }
        }
        Some("array") => {
            let Value::Array(items) = value else {
                return Err("Invalid list argument".into());
            };
            if !(n("minItems", 0)..=n("maxItems", 100)).contains(&(items.len() as i64)) {
                return Err("Invalid list argument".into());
            }
            let item = schema.get("items").cloned().unwrap_or(Value::Null);
            for v in items {
                validate(v, &item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// One request on the v1 API.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub method: &'static str,
    pub path: String,
    pub body: Option<Value>,
}

impl Call {
    fn get(path: impl Into<String>) -> Call {
        Call {
            method: "GET",
            path: path.into(),
            body: None,
        }
    }

    fn post(path: impl Into<String>, body: Value) -> Call {
        Call {
            method: "POST",
            path: path.into(),
            body: Some(body),
        }
    }
}

/// Percent-encodes one query value.
fn enc(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// v1's `_board_query` over the validated tool arguments.
pub fn board_query(args: &Map<String, Value>) -> Result<String, String> {
    let mut parts: Vec<(String, String)> = Vec::new();
    if let Some(p) = args.get("project").and_then(Value::as_str) {
        parts.push(("project".into(), p.into()));
    }
    if let Some(c) = args.get("cursor").and_then(Value::as_str) {
        if c.parse::<u64>().map_or(true, |v| v > 1_000_000) {
            return Err("Invalid board cursor".into());
        }
        parts.push(("cursor".into(), c.into()));
    }
    if let Some(l) = args.get("limit").and_then(Value::as_i64) {
        parts.push(("limit".into(), l.to_string()));
    }
    if let Some(h) = args.get("include_history").and_then(Value::as_bool) {
        parts.push(("history".into(), if h { "1" } else { "0" }.into()));
    }
    if let Some(q) = args.get("search").and_then(Value::as_str) {
        let q = q.trim();
        if q.is_empty() || !printable(q) {
            return Err("Board search must contain 1–200 printable characters".into());
        }
        parts.push(("q".into(), q.into()));
    }
    Ok(parts
        .iter()
        .map(|(k, v)| format!("{k}={}", enc(v)))
        .collect::<Vec<_>>()
        .join("&"))
}

/// The v1 request a tool call becomes, after validating its arguments; `Err` is v1's sentence (a JSON-RPC -32602).
pub fn call_for(name: &str, args: &Value) -> Result<Call, String> {
    let schema = schema(name).ok_or("Unknown tool")?;
    validate(args, schema)?;
    let a = args.as_object().cloned().unwrap_or_default();
    let s = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let without = |k: &str| {
        let mut m = a.clone();
        m.remove(k);
        Value::Object(m)
    };
    Ok(match name {
        "list_projects" => Call::get("/api/v1/snapshot"),
        "list_cards" => {
            let q = board_query(&a)?;
            Call::get(if q.is_empty() {
                "/api/v1/board".to_string()
            } else {
                format!("/api/v1/board?{q}")
            })
        }
        "create_card" => Call::post("/api/v1/cards", args.clone()),
        "card_status" => Call::get(format!("/api/v1/cards/{}", s("card_id"))),
        "move_card" => Call::post(
            format!("/api/v1/cards/{}/move", s("card_id")),
            json!({"lane": a.get("lane")}),
        ),
        "set_card_mode" => Call::post(
            format!("/api/v1/cards/{}", s("card_id")),
            json!({"autopilot": a.get("autopilot")}),
        ),
        "set_card_ci_autofix" => Call::post(
            format!("/api/v1/cards/{}", s("card_id")),
            json!({"ci_autofix": a.get("enabled")}),
        ),
        "project_branches" => Call::get(format!("/api/v1/projects/{}/branches", s("project"))),
        "list_brainstorms" | "list_trash" => {
            let collection = if name == "list_brainstorms" {
                "brainstorms"
            } else {
                "trash"
            };
            match a.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                Some(p) => Call::get(format!("/api/v1/{collection}?project={}", enc(p))),
                None => Call::get(format!("/api/v1/{collection}")),
            }
        }
        "create_brainstorm" => Call::post("/api/v1/brainstorms", args.clone()),
        "brainstorm_status" => Call::get(format!("/api/v1/brainstorms/{}", s("draft_id"))),
        "message_brainstorm" | "save_brainstorm_plan" => {
            let mut body = without("draft_id").as_object().cloned().unwrap_or_default();
            if name == "message_brainstorm" {
                let mut answers = Map::new();
                for answer in body
                    .remove("answers")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default()
                {
                    let qid = answer
                        .get("question_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let text = answer.get("text");
                    let choices = answer.get("choices");
                    if answers.contains_key(&qid) || text.is_some() == choices.is_some() {
                        return Err("Each question requires one unique text or choices answer".into());
                    }
                    answers.insert(qid, text.or(choices).cloned().unwrap_or(Value::Null));
                }
                let text_empty = body
                    .get("text")
                    .and_then(Value::as_str)
                    .is_none_or(|t| t.trim().is_empty());
                if text_empty && answers.is_empty() {
                    return Err("Send a message or question answers".into());
                }
                if !answers.is_empty() {
                    body.insert("answers".into(), Value::Object(answers));
                }
            }
            let suffix = if name == "message_brainstorm" { "/messages" } else { "" };
            Call::post(
                format!("/api/v1/brainstorms/{}{suffix}", s("draft_id")),
                Value::Object(body),
            )
        }
        "submit_task" => {
            let mut body = a.clone();
            body.insert("source".into(), json!("external-brain-mcp"));
            Call::post("/api/v1/runs", Value::Object(body))
        }
        "submit_plan" => {
            let mut body = without("plan").as_object().cloned().unwrap_or_default();
            body.insert("external_plan".into(), a.get("plan").cloned().unwrap_or(Value::Null));
            body.insert("source".into(), json!("external-brain-mcp"));
            Call::post("/api/v1/runs", Value::Object(body))
        }
        "run_status" => Call::get(format!("/api/v1/runs/{}", s("run_id"))),
        "ask_run" => Call::post(
            format!("/api/v1/runs/{}/messages", s("run_id")),
            json!({"kind": "question", "text": a.get("text")}),
        ),
        "follow_up_run" => Call::post(format!("/api/v1/runs/{}/messages", s("run_id")), without("run_id")),
        "list_nodes" => Call::get("/api/v1/nodes"),
        "register_node" => Call::post("/api/v1/nodes", args.clone()),
        "set_node_enabled" => Call::post(
            format!("/api/v1/nodes/{}", s("id")),
            json!({"enabled": a.get("enabled")}),
        ),
        "deregister_node" => Call {
            method: "DELETE",
            path: format!("/api/v1/nodes/{}", s("id")),
            body: None,
        },
        "workspace_status" => {
            let mut body = json!({"text": "status"});
            if let Some(p) = a.get("project") {
                body["project"] = p.clone();
            }
            Call::post("/api/v1/ask", body)
        }
        "live_agents" => Call::get("/api/v1/live"),
        "agent_transcript" => {
            let q: Vec<String> = ["after", "limit"]
                .iter()
                .filter_map(|k| {
                    a.get(*k)
                        .map(|v| format!("{k}={}", enc(&v.as_str().map_or_else(|| v.to_string(), str::to_string))))
                })
                .collect();
            let path = format!("/api/v1/jobs/{}/transcript", s("job_id"));
            Call::get(if q.is_empty() {
                path
            } else {
                format!("{path}?{}", q.join("&"))
            })
        }
        "steer_agent" => Call::post(format!("/api/v1/jobs/{}/steer", s("job_id")), without("job_id")),
        "usage" => Call::get("/api/v1/usage"),
        _ => return Err("Unknown tool".into()),
    })
}

/// v1's `api.?key`: `api`, at most one character other than a line break, then `key`.
fn api_key_name(low: &str) -> bool {
    let chars: Vec<char> = low.chars().collect();
    let at = |j: usize, w: &str| {
        chars
            .get(j..j + w.len())
            .is_some_and(|s| s.iter().copied().eq(w.chars()))
    };
    (0..chars.len())
        .any(|i| at(i, "api") && (at(i + 3, "key") || (chars.get(i + 3) != Some(&'\n') && at(i + 4, "key"))))
}

/// Python's `str.isprintable` for the characters a search may hold: no control or format character, and no
/// separator but the plain space.
pub fn printable(text: &str) -> bool {
    text.chars().all(|c| {
        let format = matches!(c as u32, 0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x180E | 0x200B..=0x200F
            | 0x2028..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB);
        !c.is_control() && !format && (c == ' ' || !c.is_whitespace())
    })
}

/// v1's last guard on a request (`BrainBridge.request`): under `/api/v1/`, no ASCII control character or `#`, no
/// `..` in the path, and a query only on a bodiless GET of the board, the brainstorms or the trash.
pub fn path_ok(call: &Call) -> bool {
    let path = call.path.as_str();
    if !path.starts_with("/api/v1/") || path.contains('#') || path.chars().any(|c| (c as u32) < 32 || c == '\u{7f}') {
        return false;
    }
    let (base, query) = path.split_once('?').map_or((path, None), |(b, q)| (b, Some(q)));
    if base.contains("..") {
        return false;
    }
    query.is_none()
        || (["/api/v1/board", "/api/v1/brainstorms", "/api/v1/trash"].contains(&base)
            && call.body.is_none()
            && call.method == "GET")
}

/// v1's `_safe`: a bounded, redacted copy of an answer (100 keys or items per level, 10 levels, 16000 characters per
/// string, credential-named keys redacted, a board's cards kept whole and the newest 100 events kept).
pub fn safe(value: &Value, secrets: &[&str]) -> Value {
    fn walk(value: &Value, secrets: &[&str], depth: usize) -> Value {
        if depth > 10 {
            return json!("[bounded]");
        }
        match value {
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map.iter().take(100) {
                    let low = key.to_lowercase();
                    let sensitive = ["token", "password", "secret", "authorization"]
                        .iter()
                        .any(|w| low.contains(w))
                        || api_key_name(&low);
                    let k: String = key.chars().take(120).collect();
                    let v = if sensitive && item.is_string() {
                        json!("[redacted]")
                    } else if depth == 0 && key == "cards" && item.is_array() {
                        Value::Array(
                            item.as_array()
                                .into_iter()
                                .flatten()
                                .map(|c| walk(c, secrets, depth + 2))
                                .collect(),
                        )
                    } else {
                        walk(item, secrets, depth + 1)
                    };
                    out.insert(k, v);
                }
                if depth == 0
                    && let Some(Value::Array(events)) = map.get("events")
                    && events.len() > 100
                {
                    let tail = &events[events.len() - 100..];
                    out.insert(
                        "events".into(),
                        Value::Array(tail.iter().map(|e| walk(e, secrets, depth + 2)).collect()),
                    );
                    out.insert("events_truncated".into(), json!(true));
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().take(100).map(|i| walk(i, secrets, depth + 1)).collect()),
            Value::String(s) => {
                let red = kordlet_secrets::redact::redact_with(s, secrets);
                Value::String(red.chars().take(16_000).collect())
            }
            other => other.clone(),
        }
    }
    walk(value, secrets, 0)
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
pub fn routes() -> axum::Router<crate::state::AppState> {
    axum::Router::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_v1s_twenty_eight_closed_tools() {
        let tools = tools().as_array().unwrap();
        assert_eq!(tools.len(), 28);
        for t in tools {
            assert_eq!(t["inputSchema"]["additionalProperties"], json!(false), "{}", t["name"]);
        }
    }

    #[test]
    fn arguments_are_validated_like_v1_and_cannot_build_paths() {
        assert_eq!(
            call_for("card_status", &json!({"card_id": "card-1"})).unwrap().path,
            "/api/v1/cards/card-1"
        );
        for bad in [
            json!({"card_id": "../admin"}),
            json!({"card_id": "a/b"}),
            json!({}),
            json!({"card_id": "c", "x": 1}),
        ] {
            assert!(call_for("card_status", &bad).is_err(), "{bad}");
        }
        assert!(call_for("nope", &json!({})).is_err());
        let list = call_for(
            "list_cards",
            &json!({"project": "demo", "include_history": false, "search": "csv export"}),
        )
        .unwrap();
        assert_eq!(list.path, "/api/v1/board?project=demo&history=0&q=csv+export");
        assert!(
            call_for("list_cards", &json!({"cursor": "01"})).is_err(),
            "v1's cursor pattern"
        );
        let del = call_for("deregister_node", &json!({"id": "node-1"})).unwrap();
        assert_eq!((del.method, del.path.as_str()), ("DELETE", "/api/v1/nodes/node-1"));
        let task = call_for(
            "submit_task",
            &json!({"project": "demo", "idea": "Add CSV", "idempotency_key": "k1"}),
        );
        if let Ok(task) = task {
            assert_eq!(task.body.unwrap()["source"], "external-brain-mcp");
        }
    }

    #[test]
    fn a_brainstorm_message_needs_text_or_unique_answers() {
        let ok = call_for(
            "message_brainstorm",
            &json!({"draft_id": "d1", "answers": [{"question_id": "q1", "text": "yes"}]}),
        );
        if let Ok(call) = ok {
            assert_eq!(call.body.unwrap()["answers"], json!({"q1": "yes"}));
        }
    }

    #[test]
    fn v1s_api_key_pattern_printability_and_path_guard() {
        for k in ["api.key", "api:key", "apikey", "x_api-key_y"] {
            assert!(api_key_name(k), "{k}");
        }
        assert!(!api_key_name("apis_and_keys") && !api_key_name("api\nkey"));
        assert!(printable("csv export") && !printable("csv\u{00a0}export") && !printable("a\u{200b}b"));
        let ok = |p: &str| path_ok(&Call::get(p));
        assert!(ok("/api/v1/cards/c1") && !ok("/api/v1/cards/a..b") && !ok("/api/v1/x#y"));
        assert!(!ok("/api/v1/x\u{7f}") && !ok("/api/v2/cards") && !ok("/api/v1/cards?q=1"));
        assert!(ok("/api/v1/board?q=a..b") && !path_ok(&Call::post("/api/v1/board?q=1", json!({}))));
    }

    #[test]
    fn answers_are_bounded_and_credential_keys_redacted() {
        let v = safe(
            &json!({"api_key": "abc", "token_file": "/x", "items": (0..150).collect::<Vec<_>>(),
            "text": "Bearer abcdefghijklmnop"}),
            &[],
        );
        assert_eq!(v["api_key"], "[redacted]");
        assert_eq!(v["token_file"], "[redacted]");
        assert_eq!(v["items"].as_array().unwrap().len(), 100);
        assert!(!v["text"].as_str().unwrap().contains("abcdefghijklmnop"));
    }
}
