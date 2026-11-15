//! The Anthropic Messages wire format of the API tool loop (P5-03): the request a [`super::engine::Loop`] turns into
//! and the model turn a response is. Only the documented `/v1/messages` route is ever called.

use serde_json::{Value, json};

use super::engine::{Message, ModelTurn, ToolCall};
use super::tools::ToolName;

/// The route this transport calls.
pub const ROUTE: &str = "/v1/messages";

fn tools(tools: &[ToolName]) -> Vec<Value> {
    let mut named: Vec<(&'static str, Value)> = tools.iter().map(|t| (t.as_str(), t.schema())).collect();
    named.push((
        "finish",
        json!({"type": "object", "properties": {
        "summary": {"type": "string"}, "commands": {"type": "array", "items": {"type": "string"}}},
        "required": ["summary"]}),
    ));
    named_tools(&named)
}

fn named_tools(tools: &[(&'static str, Value)]) -> Vec<Value> {
    tools
        .iter()
        .map(|(name, schema)| json!({"name": name, "input_schema": schema}))
        .collect()
}

/// The request body for the conversation so far.
pub fn request(model: &str, system: &str, messages: &[Message], offered: &[ToolName], max_tokens: u32) -> Value {
    body(model, system, messages, tools(offered), max_tokens)
}

/// The request body for the conversation so far, offering exactly the named tools with their input schemas (a
/// caller that needs `finish` lists it).
pub fn request_with(
    model: &str,
    system: &str,
    messages: &[Message],
    tools: &[(&'static str, Value)],
    max_tokens: u32,
) -> Value {
    body(model, system, messages, named_tools(tools), max_tokens)
}

fn body(model: &str, system: &str, messages: &[Message], tools: Vec<Value>, max_tokens: u32) -> Value {
    let wire: Vec<Value> = messages
        .iter()
        .map(|m| match m {
            Message::User(text) => json!({"role": "user", "content": text}),
            Message::Assistant(turn) => {
                let mut content = Vec::new();
                if !turn.text.is_empty() {
                    content.push(json!({"type": "text", "text": turn.text}));
                }
                for c in &turn.tool_calls {
                    content.push(json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.input}));
                }
                json!({"role": "assistant", "content": content})
            }
            Message::ToolResult {
                call_id,
                output,
                is_error,
            } => json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id,
                "content": output, "is_error": is_error}]}),
        })
        .collect();
    json!({"model": model, "max_tokens": max_tokens, "system": system, "messages": wire, "tools": tools,
        "tool_choice": {"type": "any"}})
}

/// The model turn of a response, or why it cannot be read.
pub fn parse(response: &Value) -> Result<ModelTurn, String> {
    let content = response
        .get("content")
        .and_then(Value::as_array)
        .ok_or("the response has no content")?;
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => text.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
            // A call without its id, name or input cannot be answered: the turn is malformed, never echoed back.
            Some("tool_use") => tool_calls.push(ToolCall {
                id: block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or("a tool call has no id")?
                    .to_string(),
                name: block
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or("a tool call has no name")?
                    .to_string(),
                input: block
                    .get("input")
                    .filter(|i| i.is_object())
                    .cloned()
                    .ok_or("a tool call has no input")?,
            }),
            _ => {}
        }
    }
    Ok(ModelTurn {
        text,
        tool_calls,
        truncated: response.get("stop_reason").and_then(Value::as_str) == Some("max_tokens"),
    })
}

/// Input and output tokens of a response.
pub fn usage(response: &Value) -> (u64, u64) {
    let u = response.get("usage");
    let n = |k: &str| u.and_then(|u| u.get(k)).and_then(Value::as_u64).unwrap_or(0);
    (n("input_tokens"), n("output_tokens"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_use_round_trips_and_a_cut_answer_is_marked() {
        let resp = json!({"content": [{"type": "text", "text": "Reading."},
            {"type": "tool_use", "id": "tu_1", "name": "read", "input": {"path": "a"}}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 12, "output_tokens": 7}});
        let turn = parse(&resp).unwrap();
        assert_eq!(turn.tool_calls[0].name, "read");
        assert!(!turn.truncated);
        assert_eq!(usage(&resp), (12, 7));
        let body = request(
            "m",
            "sys",
            &[Message::User("go".into()), Message::Assistant(turn.clone())],
            &[ToolName::Read],
            1024,
        );
        assert_eq!(body["messages"][1]["content"][1]["type"], "tool_use");
        assert_eq!(body["tools"].as_array().unwrap().last().unwrap()["name"], "finish");
        let cut = parse(&json!({"content": [], "stop_reason": "max_tokens"})).unwrap();
        assert!(cut.truncated);
        assert!(parse(&json!({})).is_err());
        // A tool call without its id, name or input is malformed: refused, never answered with null or "".
        for block in [
            json!({"type": "tool_use", "name": "read", "input": {}}),
            json!({"type": "tool_use", "id": "", "name": "read", "input": {}}),
            json!({"type": "tool_use", "id": "t", "input": {}}),
            json!({"type": "tool_use", "id": "t", "name": "read"}),
            json!({"type": "tool_use", "id": "t", "name": "read", "input": null}),
        ] {
            assert!(parse(&json!({"content": [block]})).is_err(), "{block}");
        }
    }
}
