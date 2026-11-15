//! The OpenAI-compatible chat wire format of the API tool loop (P5-03), for OpenRouter and local model servers. Only
//! the documented `/v1/chat/completions` route is ever called; a local application's agent, chat-control or approval
//! routes never are.

use serde_json::{Value, json};

use super::engine::{Message, ModelTurn, ToolCall};
use super::tools::ToolName;

/// The route this transport calls.
pub const ROUTE: &str = "/v1/chat/completions";

fn tools(tools: &[ToolName]) -> Vec<Value> {
    let mut named: Vec<(&'static str, Value)> = tools.iter().map(|t| (t.as_str(), t.schema())).collect();
    named.push((
        "finish",
        json!({"type": "object", "properties": {"summary": {"type": "string"},
        "commands": {"type": "array", "items": {"type": "string"}}}, "required": ["summary"]}),
    ));
    named_tools(&named)
}

fn named_tools(tools: &[(&'static str, Value)]) -> Vec<Value> {
    tools
        .iter()
        .map(|(name, schema)| json!({"type": "function", "function": {"name": name, "parameters": schema}}))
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

/// Input and output tokens of a response (`usage.prompt_tokens`, `usage.completion_tokens`).
pub fn usage(response: &Value) -> (u64, u64) {
    let u = response.get("usage");
    let n = |k: &str| u.and_then(|u| u.get(k)).and_then(Value::as_u64).unwrap_or(0);
    (n("prompt_tokens"), n("completion_tokens"))
}

fn body(model: &str, system: &str, messages: &[Message], tools: Vec<Value>, max_tokens: u32) -> Value {
    let mut wire = vec![json!({"role": "system", "content": system})];
    for m in messages {
        wire.push(match m {
            Message::User(text) => json!({"role": "user", "content": text}),
            Message::Assistant(turn) => json!({"role": "assistant", "content": turn.text,
                "tool_calls": turn.tool_calls.iter().map(|c| json!({"id": c.id, "type": "function",
                    "function": {"name": c.name, "arguments": c.input.to_string()}})).collect::<Vec<_>>()}),
            Message::ToolResult { call_id, output, .. } => {
                json!({"role": "tool", "tool_call_id": call_id, "content": output})
            }
        });
    }
    json!({"model": model, "max_tokens": max_tokens, "messages": wire, "tools": tools,
        "tool_choice": "required", "parallel_tool_calls": false})
}

/// The model turn of a response, or why it cannot be read. Arguments that are not JSON are refused.
pub fn parse(response: &Value) -> Result<ModelTurn, String> {
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or("the response has no choice")?;
    let message = choice.get("message").ok_or("the choice has no message")?;
    let mut tool_calls = Vec::new();
    for c in message
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let f = c.get("function").ok_or("a tool call has no function")?;
        let args = f.get("arguments").and_then(Value::as_str).unwrap_or("{}");
        let input: Value = serde_json::from_str(args).map_err(|_| "tool arguments are not JSON".to_string())?;
        tool_calls.push(ToolCall {
            id: c.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            name: f.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            input,
        });
    }
    Ok(ModelTurn {
        text: message.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
        tool_calls,
        truncated: choice.get("finish_reason").and_then(Value::as_str) == Some("length"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_calls_parse_and_arguments_must_be_json() {
        let resp = json!({"choices": [{"finish_reason": "tool_calls", "message": {"content": null,
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "run",
            "arguments": "{\"argv\": [\"make\", \"test\"]}"}}]}}]});
        let turn = parse(&resp).unwrap();
        assert_eq!(turn.tool_calls[0].input["argv"][1], "test");
        let body = request(
            "m",
            "sys",
            &[Message::User("go".into()), Message::Assistant(turn)],
            &[ToolName::Run],
            512,
        );
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["messages"][0]["role"], "system");
        let bad = json!({"choices": [{"message": {"tool_calls": [{"id": "c", "function": {"name": "run",
            "arguments": "not json"}}]}}]});
        assert!(parse(&bad).is_err());
        let cut = json!({"choices": [{"finish_reason": "length", "message": {"content": "partial"}}]});
        assert!(parse(&cut).unwrap().truncated);
    }
}
