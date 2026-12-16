//! From one Claude Code stream-json event to canonical events (`swarmhub/adapters.py:889-951`,
//! `swarmhub/usage.py:204-234`).
//!
//! [`ClaudeMapper`] is the pure part: transcript entries of one event. [`rate_limit`], [`child_of`] and the small
//! readers below are the other facts a driver takes from the same line. Nothing here reads a clock or does I/O; a
//! malformed event yields nothing and never panics.

use serde_json::{Map, Value};

use crate::events::{
    ChildSession, EntryKind, EntryStatus, EventMapper, RateLimit, TEXT_CHARS, TranscriptEntry, TranscriptState,
    clip_value, entry_id, json_text, result_text, usage_fields,
};
use crate::session_links::valid_session_id;

/// Maps Claude stream-json events (`system`, `assistant`, `user`, `result`, `error`) to transcript entries.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClaudeMapper;

/// COMPUTER-USE-EVIDENCE-01: only fresh tool results, associated with their remembered canonical tool names.
pub(crate) fn session_screenshots(
    event: &Value,
    state: &TranscriptState,
    now: f64,
    granted: bool,
) -> Vec<crate::events::ExecEvent> {
    if !granted
        || event.get("type").and_then(Value::as_str) != Some("user")
        || event.get("isReplay") == Some(&Value::Bool(true))
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    for block in event
        .pointer("/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(64)
    {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let Some(tool) = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .and_then(|id| state.tools.get(id))
            .and_then(|e| e.tool.as_ref())
        else {
            continue;
        };
        out.extend(crate::events::session_screenshots(
            block.get("content").unwrap_or(&Value::Null),
            now,
            &tool.name,
            granted,
        ));
    }
    out
}

fn text_of(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

impl EventMapper for ClaudeMapper {
    fn entries(&self, event: &Map<String, Value>, state: &mut TranscriptState) -> Vec<TranscriptEntry> {
        let turn = state.turn;
        match event.get("type").and_then(Value::as_str) {
            Some("system") => match event.get("subtype").and_then(Value::as_str) {
                Some("init") => {
                    let session = event
                        .get("session_id")
                        .and_then(Value::as_str)
                        .filter(|s| valid_session_id(s));
                    let mut parts = vec![format!(
                        "Claude session {}{}",
                        session.map(|s| format!("{s} ")).unwrap_or_default(),
                        if turn > 0 { "resumed" } else { "started" }
                    )];
                    for (label, key) in [
                        ("model", "model"),
                        ("permissions", "permissionMode"),
                        ("version", "claude_code_version"),
                    ] {
                        if let Some(v) = text_of(event.get(key)) {
                            parts.push(format!("{label} {v}"));
                        }
                    }
                    let mut entry = state.entry(EntryKind::System, &format!("init-{turn}"));
                    entry.text = Some(state.one_line(&parts.join(" · "), 1000));
                    entry.status = Some(EntryStatus::Ok);
                    vec![entry]
                }
                Some("compact_boundary") => {
                    let id = state.serial("compact");
                    let mut entry = state.entry(EntryKind::System, &id);
                    entry.text = Some("Conversation context compacted".into());
                    vec![entry]
                }
                _ => Vec::new(),
            },
            Some(kind @ ("assistant" | "user")) => {
                let Some(message) = event.get("message").and_then(Value::as_object) else {
                    return Vec::new();
                };
                let content = match message.get("content") {
                    Some(Value::String(s)) => vec![serde_json::json!({"type": "text", "text": s})],
                    Some(Value::Array(items)) => items.clone(),
                    _ => return Vec::new(),
                };
                let mut entries = Vec::new();
                if kind == "user" {
                    for block in content.iter().take(64).filter_map(Value::as_object) {
                        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                            continue;
                        }
                        if let Some(id) = block.get("tool_use_id").and_then(entry_id) {
                            let output = result_text(block.get("content").unwrap_or(&Value::Null));
                            let error = block.get("is_error") == Some(&Value::Bool(true));
                            let detail = event
                                .get("tool_use_result")
                                .and_then(|d| d.get("type"))
                                .and_then(Value::as_str);
                            entries.push(state.tool_finish(&id, &output, error, detail));
                        }
                    }
                    return entries;
                }
                let message_id = message
                    .get("id")
                    .and_then(entry_id)
                    .or_else(|| event.get("uuid").and_then(entry_id))
                    .unwrap_or_else(|| state.serial("message"));
                // stream-json repeats one message id with one content block per event.
                let base = state.blocks.get(&message_id).copied().unwrap_or(0);
                for (offset, block) in content.iter().take(64).enumerate() {
                    let Some(block) = block.as_object() else { continue };
                    let identifier = format!("{message_id}:{}", base as usize + offset);
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") if text_of(block.get("text")).is_some() => {
                            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                            state.last_text = tail_chars(text, TEXT_CHARS + 2048);
                            let mut entry = state.entry(EntryKind::Message, &identifier);
                            entry.text = Some(state.clip(text, TEXT_CHARS, false));
                            entries.push(entry);
                        }
                        Some("thinking") if text_of(block.get("thinking")).is_some() => {
                            let text = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                            let mut entry = state.entry(EntryKind::Reasoning, &identifier);
                            entry.text = Some(state.clip(text, TEXT_CHARS, false));
                            entries.push(entry);
                        }
                        Some("tool_use" | "server_tool_use") => {
                            let tool = block.get("id").and_then(entry_id).unwrap_or(identifier);
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            let input = block.get("input").cloned().unwrap_or(Value::Null);
                            entries.push(state.tool_start(&tool, name, &input, EntryStatus::Running));
                        }
                        _ => {}
                    }
                }
                state.blocks.remember(
                    &message_id,
                    (base as usize + content.len()).min(u32::MAX as usize) as u32,
                );
                entries
            }
            Some("result") => {
                let error = result_is_error(event);
                let mut text = event.get("result").cloned().unwrap_or(Value::Null);
                if let Some(structured) = event.get("structured_output").filter(|v| v.is_object() || v.is_array()) {
                    text = Value::String(json_text(structured));
                }
                if error
                    && let Some(Value::Array(errors)) = event.get("errors")
                    && let Some(first) = errors
                        .iter()
                        .take(8)
                        .find_map(|e| e.as_str().filter(|s| !s.trim().is_empty()))
                {
                    text = Value::String(first.to_string());
                }
                let mut entry = state.entry(EntryKind::Result, &format!("result-{turn}"));
                entry.text = Some(clip_value(&text, TEXT_CHARS, &state.secrets(), false));
                entry.usage = usage_fields(
                    event.get("usage").unwrap_or(&Value::Null),
                    event.get("total_cost_usd").and_then(Value::as_f64),
                );
                entry.status = Some(if error { EntryStatus::Error } else { EntryStatus::Ok });
                vec![entry]
            }
            Some("error") => {
                let message = match event.get("error") {
                    Some(Value::Object(o)) => o.get("message").cloned().unwrap_or(Value::Null),
                    Some(other) => other.clone(),
                    None => event.get("message").cloned().unwrap_or(Value::Null),
                };
                let id = state.serial("error");
                let mut entry = state.entry(EntryKind::Error, &id);
                entry.text = Some(clip_value(&message, TEXT_CHARS, &state.secrets(), false));
                entry.status = Some(EntryStatus::Error);
                vec![entry]
            }
            _ => Vec::new(),
        }
    }
}

fn tail_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

/// Whether a `result` event reports a failure: `is_error`, or a subtype other than `success`.
pub fn result_is_error(event: &Map<String, Value>) -> bool {
    event
        .get("is_error")
        .is_some_and(|v| v.as_bool() == Some(true) || (v.is_number() && v.as_f64() != Some(0.0)))
        || !matches!(event.get("subtype"), None | Some(Value::Null))
            && event.get("subtype").and_then(Value::as_str) != Some("success")
}

/// The windows Claude names in a rate-limit event.
const WINDOWS: [&str; 6] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
    "seven_day_overage_included",
    "overage",
];

/// The rate-limit signal of a `rate_limit_event` (`usage.normalize_claude_rate_limit`): a known status and window
/// only; utilization is a fraction in 0..1 and the reset a Unix time. Unknown fields, the raw provider payload
/// included, never leave this function.
pub fn rate_limit(event: &Map<String, Value>) -> Option<RateLimit> {
    if event.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let info = event.get("rate_limit_info")?.as_object()?;
    let status = match info.get("status").and_then(Value::as_str)? {
        "allowed" => "allowed",
        "allowed_warning" => "warning",
        "rejected" => "rejected",
        _ => return None,
    };
    let window = info
        .get("rateLimitType")
        .and_then(Value::as_str)
        .filter(|w| WINDOWS.contains(w))?;
    let utilization = match info.get("utilization") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_f64().filter(|u| (0.0..=1.0).contains(u))?),
    };
    let resets_at = match info.get("resetsAt") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_f64().filter(|r| (0.0..1e12).contains(r))?),
    };
    Some(RateLimit {
        window: Some(window.to_string()),
        status: status.to_string(),
        utilization,
        resets_at,
    })
}

/// The child session a `Task` (subagent) tool call starts: its tool id names it until the provider gives another.
pub fn child_of(entry: &TranscriptEntry) -> Option<ChildSession> {
    let tool = entry.tool.as_ref()?;
    if entry.kind != EntryKind::Tool
        || !matches!(tool.name.as_str(), "Task" | "Agent")
        || entry.status != Some(EntryStatus::Running)
    {
        return None;
    }
    Some(ChildSession {
        session_id: entry.id.clone(),
        parent_entry: Some(entry.id.clone()),
        title: tool.title.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::transcript_entries;
    use serde_json::json;

    fn map(event: Value, state: &mut TranscriptState) -> Vec<TranscriptEntry> {
        transcript_entries(&ClaudeMapper, &event, state)
    }

    #[test]
    fn a_tool_call_and_its_result_are_one_upserted_entry() {
        let mut state = TranscriptState::new(&[], Some("/work"), 0);
        let start = map(
            json!({"type": "assistant", "message": {"id": "m1", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "/work/a.rs"}}]}}),
            &mut state,
        );
        assert_eq!(start[0].status, Some(EntryStatus::Running));
        assert_eq!(start[0].tool.as_ref().map(|t| t.title.as_str()), Some("a.rs"));
        let done = map(
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok", "is_error": false}]}}),
            &mut state,
        );
        assert_eq!(
            (done[0].id.as_str(), done[0].status),
            ("toolu_1", Some(EntryStatus::Ok))
        );
    }

    #[test]
    fn a_repeated_message_id_numbers_its_blocks() {
        let mut state = TranscriptState::new(&[], None, 0);
        let a = map(
            json!({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": "a"}]}}),
            &mut state,
        );
        let b = map(
            json!({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": "b"}]}}),
            &mut state,
        );
        assert_eq!((a[0].id.as_str(), b[0].id.as_str()), ("m:0", "m:1"));
    }

    #[test]
    fn a_failed_result_shows_the_first_error_text() {
        let mut state = TranscriptState::new(&[], None, 2);
        let out = map(
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
                   "errors": ["Not logged in. Run login."], "result": ""}),
            &mut state,
        );
        assert_eq!(out[0].id, "result-2");
        assert_eq!(out[0].text.as_deref(), Some("Not logged in. Run login."));
        assert_eq!(out[0].status, Some(EntryStatus::Error));
    }

    #[test]
    fn rate_limits_keep_only_the_documented_fields() {
        let event = json!({"type": "rate_limit_event", "raw_auth": "NEVER_PUBLISH",
            "rate_limit_info": {"status": "allowed_warning", "rateLimitType": "seven_day", "utilization": 0.75, "resetsAt": 1900000000}});
        let limit = rate_limit(event.as_object().unwrap()).unwrap();
        assert_eq!(
            (limit.status.as_str(), limit.window.as_deref(), limit.utilization),
            ("warning", Some("seven_day"), Some(0.75))
        );
        let bad =
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed", "rateLimitType": "hourly"}});
        assert!(rate_limit(bad.as_object().unwrap()).is_none());
    }
}
