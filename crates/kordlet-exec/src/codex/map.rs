//! From Codex events to canonical events (`swarmhub/adapters.py:953-1037` `_codex_entries`, `1231-1264` `_app_item`).
//!
//! Both Codex transports are mapped through one shape, `codex exec --json`'s: `thread.started`, `item.started`,
//! `item.updated`, `item.completed`, `turn.completed`, `turn.failed` and `error`. The app-server's items and
//! notifications are first translated into that shape ([`app_item`] here; the notifications in `appserver`), so one
//! mapper and one session state serve both. Nothing here reads a clock or does I/O; a malformed event yields nothing
//! and never panics.

use serde_json::{Map, Value, json};

use crate::events::{
    EntryKind, EntryStatus, EventMapper, FileChange, INPUT_CHARS, LIST_ITEMS, OUTPUT_CHARS, TEXT_CHARS, TITLE_CHARS,
    TodoItem, ToolInfo, TranscriptEntry, TranscriptState, clip_value, entry_id, json_text, result_text, usage_fields,
};
use crate::session_links::valid_session_id;

/// Maps `codex exec --json` events to transcript entries.
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexMapper {
    /// Item ids are unique in the whole session (the app-server); `codex exec` restarts them on every resumed turn,
    /// so there they are prefixed with the turn.
    pub unique_ids: bool,
}

/// COMPUTER-USE-EVIDENCE-01: read a completed tool's inline images before transcript mapping replaces them.
pub(crate) fn session_screenshots(
    event: &Value,
    state: &TranscriptState,
    now: f64,
    granted: bool,
) -> Vec<crate::events::ExecEvent> {
    if !granted || event.get("type").and_then(Value::as_str) != Some("item.completed") {
        return Vec::new();
    }
    let Some(item) = event.get("item") else {
        return Vec::new();
    };
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    let tool = match kind {
        "mcp_tool_call" => format!(
            "{}.{}",
            item.get("server").and_then(Value::as_str).unwrap_or("mcp"),
            item.get("tool").and_then(Value::as_str).unwrap_or("tool")
        ),
        "dynamicToolCall" | "dynamic_tool_call" => item.get("tool").and_then(Value::as_str).unwrap_or("").to_string(),
        _ => return Vec::new(),
    };
    let tool = state.one_line(&tool, TITLE_CHARS);
    let content = item
        .pointer("/result/content")
        .or_else(|| item.get("contentItems"))
        .unwrap_or(&Value::Null);
    crate::events::session_screenshots(content, now, &tool, granted)
}

fn text_of(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn tail_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

impl EventMapper for CodexMapper {
    fn entries(&self, event: &Map<String, Value>, state: &mut TranscriptState) -> Vec<TranscriptEntry> {
        let turn = state.turn;
        match event.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                let session = event
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .filter(|s| valid_session_id(s));
                let text = format!(
                    "Codex session {}{}",
                    session.map(|s| format!("{s} ")).unwrap_or_default(),
                    if turn > 0 { "resumed" } else { "started" }
                );
                let mut entry = state.entry(EntryKind::System, &format!("init-{turn}"));
                entry.text = Some(text);
                entry.status = Some(EntryStatus::Ok);
                vec![entry]
            }
            Some(kind @ ("item.started" | "item.updated" | "item.completed")) => {
                let Some(item) = event.get("item").and_then(Value::as_object) else {
                    return Vec::new();
                };
                self.item_entry(kind, item, state)
            }
            Some("turn.completed") => {
                let mut entry = state.entry(EntryKind::Result, &format!("result-{turn}"));
                let last = state.last_text.clone();
                entry.text = Some(state.clip(&last, TEXT_CHARS, false));
                entry.usage = usage_fields(event.get("usage").unwrap_or(&Value::Null), None);
                entry.status = Some(EntryStatus::Ok);
                vec![entry]
            }
            Some(kind @ ("turn.failed" | "error")) => {
                let error = event.get("error").unwrap_or(&Value::Object(event.clone())).clone();
                let message = match &error {
                    Value::Object(o) => o.get("message").cloned().unwrap_or(Value::Null),
                    other => other.clone(),
                };
                let id = if kind == "turn.failed" {
                    format!("error-{turn}")
                } else {
                    state.serial("error")
                };
                let mut entry = state.entry(EntryKind::Error, &id);
                entry.text = Some(clip_value(&message, TEXT_CHARS, &state.secrets(), false));
                entry.status = Some(EntryStatus::Error);
                vec![entry]
            }
            _ => Vec::new(),
        }
    }
}

impl CodexMapper {
    fn item_entry(&self, kind: &str, item: &Map<String, Value>, state: &mut TranscriptState) -> Vec<TranscriptEntry> {
        let turn = state.turn;
        let raw = item
            .get("id")
            .and_then(entry_id)
            .unwrap_or_else(|| state.serial("item"));
        let id = if turn == 0 || self.unique_ids {
            raw
        } else {
            format!("t{turn}:{raw}")
        };
        let done = kind == "item.completed";
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let status = item.get("status").and_then(Value::as_str);
        let settled = if matches!(status, Some("failed" | "declined" | "error")) {
            EntryStatus::Error
        } else if done || status == Some("completed") {
            EntryStatus::Ok
        } else {
            EntryStatus::Running
        };
        let secrets = state.secrets().iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let tool = |state: &TranscriptState, name: &str, title: &str, input: &Value| ToolInfo {
            name: name.to_string(),
            title: state.one_line(title, crate::events::TITLE_CHARS),
            input: state.clip(&json_text(input), INPUT_CHARS, false),
        };
        match item_type {
            "agent_message" | "reasoning" => {
                let Some(text) = text_of(item.get("text")) else {
                    return Vec::new();
                };
                if item_type == "agent_message" && done {
                    state.last_text = tail_chars(text, TEXT_CHARS + 2048);
                }
                let kind = if item_type == "agent_message" {
                    EntryKind::Message
                } else {
                    EntryKind::Reasoning
                };
                let mut entry = state.entry(kind, &id);
                entry.text = Some(state.clip(text, TEXT_CHARS, false));
                vec![entry]
            }
            "todo_list" => {
                let items = item
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|a| a.as_slice())
                    .unwrap_or(&[]);
                let mut entry = state.entry(EntryKind::Todo, &id);
                entry.items = items
                    .iter()
                    .take(LIST_ITEMS)
                    .filter_map(Value::as_object)
                    .map(|e| TodoItem {
                        text: state.one_line(e.get("text").and_then(Value::as_str).unwrap_or(""), 500),
                        done: e.get("completed") == Some(&Value::Bool(true)),
                    })
                    .collect();
                entry.status = Some(settled);
                vec![entry]
            }
            "error" => {
                // Item errors are non-fatal warnings (ignored config keys); fatal failures arrive as top-level
                // error and turn.failed events.
                let mut entry = state.entry(EntryKind::System, &id);
                entry.text = Some(clip_value(
                    item.get("message").unwrap_or(&Value::Null),
                    TEXT_CHARS,
                    &refs,
                    false,
                ));
                entry.status = Some(EntryStatus::Error);
                vec![entry]
            }
            "command_execution" => {
                let command = item.get("command");
                let exit_code = item.get("exit_code").and_then(Value::as_i64);
                let status = if settled == EntryStatus::Ok && exit_code.is_some_and(|c| c != 0) {
                    EntryStatus::Error
                } else {
                    settled
                };
                let title = state.command_title(command).unwrap_or_default();
                let mut entry = state.entry(EntryKind::Tool, &id);
                entry.status = Some(status);
                entry.exit_code = exit_code;
                entry.tool = Some(tool(state, "shell", &title, command.unwrap_or(&Value::Null)));
                let output = clip_value(
                    item.get("aggregated_output").unwrap_or(&Value::Null),
                    OUTPUT_CHARS,
                    &refs,
                    true,
                );
                if !output.is_empty() {
                    entry.output = Some(output);
                }
                vec![entry]
            }
            "file_change" => {
                let files: Vec<FileChange> = state.files(item.get("changes").unwrap_or(&Value::Null));
                let title = match files.first() {
                    Some(first) if files.len() > 1 => format!("{} +{} more", first.path, files.len() - 1),
                    Some(first) => first.path.clone(),
                    None => "file change".to_string(),
                };
                let input = serde_json::to_value(&files).unwrap_or(Value::Null);
                let mut entry = state.entry(EntryKind::Tool, &id);
                entry.status = Some(settled);
                entry.tool = Some(tool(state, "edit", &title, &input));
                entry.files = files;
                vec![entry]
            }
            "mcp_tool_call" => {
                let name = state.one_line(
                    &format!(
                        "{}.{}",
                        item.get("server").and_then(Value::as_str).unwrap_or("mcp"),
                        item.get("tool").and_then(Value::as_str).unwrap_or("tool")
                    ),
                    120,
                );
                let mut arguments = item.get("arguments").cloned().unwrap_or(Value::Null);
                if let Value::String(s) = &arguments {
                    let bounded: String = s.chars().take(INPUT_CHARS + 4096).collect();
                    if let Ok(parsed) = serde_json::from_str::<Value>(&bounded) {
                        arguments = parsed;
                    }
                }
                let error = item.get("error").filter(|e| !e.is_null() && *e != &Value::Bool(false));
                let output = match (error, item.get("result")) {
                    (Some(Value::Object(o)), _) => o.get("message").cloned().unwrap_or(Value::Null),
                    (Some(other), _) => other.clone(),
                    (None, Some(Value::Object(r))) => {
                        let text = result_text(r.get("content").unwrap_or(&Value::Null));
                        if text.is_empty() {
                            Value::String(json_text(r.get("structured_content").unwrap_or(&Value::Null)))
                        } else {
                            Value::String(text)
                        }
                    }
                    (None, Some(other)) => Value::String(json_text(other)),
                    (None, None) => Value::Null,
                };
                let title = state.tool_title(&name, &arguments);
                let mut entry = state.entry(EntryKind::Tool, &id);
                entry.status = Some(if error.is_some() { EntryStatus::Error } else { settled });
                entry.tool = Some(tool(state, &name, &title, &arguments));
                let text = clip_value(&output, OUTPUT_CHARS, &refs, true);
                if !text.is_empty() {
                    entry.output = Some(text);
                }
                vec![entry]
            }
            "web_search" => {
                let query = item.get("query").cloned().unwrap_or(Value::Null);
                let title = query
                    .as_str()
                    .filter(|q| !q.is_empty())
                    .unwrap_or("web search")
                    .to_string();
                let mut entry = state.entry(EntryKind::Tool, &id);
                entry.status = Some(settled);
                entry.tool = Some(tool(state, "web_search", &title, &query));
                vec![entry]
            }
            other => {
                let payload: Map<String, Value> = item
                    .iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "id" | "type" | "status"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let payload = Value::Object(payload);
                let name = state.one_line(if other.is_empty() { "item" } else { other }, 80);
                let title = state.tool_title(&name, &payload);
                let mut entry = state.entry(EntryKind::Tool, &id);
                entry.status = Some(settled);
                entry.tool = Some(tool(state, &name, &title, &payload));
                vec![entry]
            }
        }
    }
}

/// Maps a `codex app-server` ThreadItem onto the `codex exec` item shape (`_app_item`); `None` for the items that
/// are not transcript content (the user's own message, hooks, compaction and review markers).
pub fn app_item(item: &Value) -> Option<Value> {
    let map = item.as_object()?;
    let kind = map.get("type")?.as_str()?;
    let id = map.get("id").cloned().unwrap_or(Value::Null);
    let status = match map.get("status").and_then(Value::as_str) {
        Some("inProgress") => Some("in_progress".to_string()),
        Some(other) => Some(other.to_string()),
        None => None,
    };
    let status_value = status.clone().map_or(Value::Null, Value::String);
    match kind {
        "userMessage" | "hookPrompt" | "contextCompaction" | "enteredReviewMode" | "exitedReviewMode" | "sleep" => None,
        "agentMessage" => Some(json!({
            "id": id, "type": "agent_message",
            "text": map.get("text").and_then(Value::as_str).unwrap_or("")
        })),
        "reasoning" | "plan" => {
            let parts: Vec<Value> = if kind == "reasoning" {
                [map.get("summary"), map.get("content")]
                    .into_iter()
                    .flatten()
                    .find(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            } else {
                vec![map.get("text").cloned().unwrap_or(Value::Null)]
            };
            let text: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            Some(json!({"id": id, "type": "reasoning", "text": text.join("\n")}))
        }
        "commandExecution" => Some(json!({
            "id": id, "type": "command_execution", "command": map.get("command"), "status": status_value,
            "aggregated_output": map.get("aggregatedOutput").and_then(Value::as_str).unwrap_or(""),
            "exit_code": map.get("exitCode")
        })),
        "fileChange" => {
            Some(json!({"id": id, "type": "file_change", "status": status_value, "changes": map.get("changes")}))
        }
        "mcpToolCall" => {
            let result = map
                .get("result")
                .and_then(Value::as_object)
                .map(|r| json!({"content": r.get("content"), "structured_content": r.get("structuredContent")}));
            Some(json!({
                "id": id, "type": "mcp_tool_call", "server": map.get("server"), "tool": map.get("tool"),
                "arguments": map.get("arguments"), "status": status_value, "error": map.get("error"),
                "result": result
            }))
        }
        "webSearch" => {
            let action = map.get("action").and_then(Value::as_object);
            let query = map
                .get("query")
                .filter(|q| q.as_str().is_some_and(|s| !s.is_empty()))
                .or_else(|| action.and_then(|a| a.get("query")))
                .or_else(|| action.and_then(|a| a.get("url")));
            Some(json!({"id": id, "type": "web_search", "query": query}))
        }
        other => {
            let mut out: Map<String, Value> = map
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "type" | "status"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            out.insert("type".into(), Value::String(other.to_string()));
            out.insert("status".into(), status_value);
            Some(Value::Object(out))
        }
    }
}

/// The names the app-server uses for token counters, and the ones the transcript keeps.
pub const USAGE_NAMES: [(&str, &str); 5] = [
    ("inputTokens", "input_tokens"),
    ("cachedInputTokens", "cached_input_tokens"),
    ("outputTokens", "output_tokens"),
    ("reasoningOutputTokens", "reasoning_output_tokens"),
    ("totalTokens", "total_tokens"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::transcript_entries;

    fn map(unique: bool, event: Value, state: &mut TranscriptState) -> Vec<TranscriptEntry> {
        transcript_entries(&CodexMapper { unique_ids: unique }, &event, state)
    }

    #[test]
    fn exec_items_restart_their_ids_on_a_resumed_turn() {
        let item = json!({"type": "item.completed", "item": {"id": "item_0", "type": "agent_message", "text": "hi"}});
        let mut first = TranscriptState::new(&[], None, 0);
        let mut resumed = TranscriptState::new(&[], None, 2);
        assert_eq!(map(false, item.clone(), &mut first)[0].id, "item_0");
        assert_eq!(map(false, item.clone(), &mut resumed)[0].id, "t2:item_0");
        assert_eq!(map(true, item, &mut resumed)[0].id, "item_0");
    }

    #[test]
    fn a_failed_command_is_an_error_with_its_exit_code_and_the_script_as_title() {
        let mut state = TranscriptState::new(&[], None, 0);
        let out = map(
            false,
            json!({"type": "item.completed", "item": {"id": "c", "type": "command_execution",
                "command": "/bin/zsh -lc 'npm test'", "aggregated_output": "1 failing\n", "exit_code": 1, "status": "completed"}}),
            &mut state,
        );
        assert_eq!(out[0].status, Some(EntryStatus::Error));
        assert_eq!(out[0].exit_code, Some(1));
        assert_eq!(out[0].tool.as_ref().map(|t| t.title.as_str()), Some("npm test"));
    }

    #[test]
    fn a_command_titles_without_a_cd_into_the_session_directory_and_keeps_its_input() {
        let mut state = TranscriptState::new(&[], Some("/work/demo"), 0);
        let command = "/bin/zsh -lc 'cd /work/demo && cargo test -q'";
        let out = map(
            false,
            json!({"type": "item.started", "item": {"id": "c", "type": "command_execution", "command": command,
                "status": "in_progress"}}),
            &mut state,
        );
        let tool = out[0].tool.as_ref().unwrap();
        assert_eq!(tool.title, "cargo test -q");
        assert_eq!(tool.input, command, "the input keeps the whole command");
    }

    #[test]
    fn app_server_items_become_exec_items() {
        let item = app_item(
            &json!({"type": "commandExecution", "id": "e1", "command": "ls", "status": "inProgress",
            "aggregatedOutput": null, "exitCode": null}),
        )
        .unwrap();
        assert_eq!(item["type"], "command_execution");
        assert_eq!(item["status"], "in_progress");
        assert!(app_item(&json!({"type": "userMessage", "id": "u"})).is_none());
        assert_eq!(
            app_item(&json!({"type": "agentMessage", "id": "a", "text": "x"})).unwrap()["text"],
            "x"
        );
        assert!(app_item(&json!("not an item")).is_none());
    }
}
