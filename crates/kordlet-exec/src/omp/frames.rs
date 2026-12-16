//! The NDJSON frames of `omp --mode rpc` (protocol version 2): the commands Kordlet writes, the argv it starts the
//! agent with, and the pure reading of what the agent says (usage, text, tool output, chunked frames).
//!
//! Nothing here does I/O. The driver in [`super::rpc`] owns the process.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use crate::contract::SandboxMode;
use crate::events::{json_text, usage_fields};

/// The protocol version Kordlet speaks.
pub const PROTOCOL_VERSION: u64 = 2;

/// The tools a read-only stage gets (pi's read-only set, which omp keeps).
pub const READ_ONLY_TOOLS: &str = "read,grep,find,ls";

/// One command line.
fn command(id: &str, kind: &str, mut fields: Value) -> String {
    if let Value::Object(map) = &mut fields {
        map.insert("id".into(), Value::String(id.to_string()));
        map.insert("type".into(), Value::String(kind.to_string()));
    }
    fields.to_string()
}

pub fn negotiate(id: &str) -> String {
    command(id, "negotiate_protocol", json!({"protocolVersion": PROTOCOL_VERSION}))
}

pub fn prompt(id: &str, text: &str) -> String {
    command(id, "prompt", json!({"message": text}))
}

/// A message into the running turn.
pub fn steer(id: &str, text: &str) -> String {
    command(id, "steer", json!({"message": text}))
}

/// Stops the running turn and starts a new one with `text`.
pub fn abort_and_prompt(id: &str, text: &str) -> String {
    command(id, "abort_and_prompt", json!({"message": text}))
}

pub fn abort(id: &str) -> String {
    command(id, "abort", json!({}))
}

pub fn get_state(id: &str) -> String {
    command(id, "get_state", json!({}))
}

pub fn set_thinking_level(id: &str, level: &str) -> String {
    command(id, "set_thinking_level", json!({"level": level}))
}

/// The answer to a dialog Kordlet does not fill in.
pub fn ui_cancelled(request_id: &str) -> String {
    json!({"type": "extension_ui_response", "id": request_id, "cancelled": true}).to_string()
}

/// The answer to a confirmation.
pub fn ui_confirm(request_id: &str, confirmed: bool) -> String {
    json!({"type": "extension_ui_response", "id": request_id, "confirmed": confirmed}).to_string()
}

/// The answer to a call of a host tool: Kordlet registers none.
pub fn host_tool_refused(request_id: &str, tool_call_id: &str) -> String {
    json!({"type": "host_tool_result", "id": request_id, "toolCallId": tool_call_id, "isError": true,
           "result": {"content": [{"type": "text", "text": "This host provides no tools."}]}})
    .to_string()
}

/// The answer to a host URI request: Kordlet registers no schemes.
pub fn host_uri_refused(request_id: &str) -> String {
    json!({"type": "host_uri_result", "id": request_id, "isError": true, "error": "no host URI schemes"}).to_string()
}

/// What the argv is built from.
#[derive(Debug, Clone)]
pub struct ArgvSpec<'a> {
    pub stage: &'a str,
    pub sandbox: SandboxMode,
    pub cwd: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    /// A session (id prefix or file) to resume.
    pub resume: Option<&'a str>,
    /// Keep the session so it can be resumed.
    pub persistent: bool,
    /// Extensions run headless and never put a dialog on the wire: the agent's own channel decides.
    pub external_approvals: bool,
    /// The enrollment's extra argv, already checked.
    pub args: &'a [String],
    /// The session's settings overlay that switches screen control off ([`screen_off_overlay`]), loaded with
    /// `--config`; `None` for a session granted computer use.
    pub screen_off_config: Option<&'a str>,
}

/// The arguments after the binary.
pub fn argv(spec: &ArgvSpec<'_>) -> Vec<String> {
    let mut out: Vec<String> = vec!["--mode".into(), "rpc".into(), format!("--cwd={}", spec.cwd)];
    if let Some(config) = spec.screen_off_config {
        out.push(format!("--config={config}"));
    }
    if spec.external_approvals {
        out.push("--no-ui".into());
    }
    if !spec.persistent {
        out.push("--no-session".into());
    }
    if let Some(model) = spec.model {
        out.push(format!("--model={model}"));
    }
    if let Some(effort) = spec.effort {
        out.push(format!("--thinking={effort}"));
    }
    if let Some(resume) = spec.resume {
        out.push(format!("--resume={resume}"));
    }
    match spec.stage {
        // A context-only answer reads nothing but the prompt.
        "evidence_answer" => {
            out.extend(["--no-tools", "--no-extensions", "--no-skills", "--no-context-files"].map(String::from));
        }
        "brainstorm" => {
            out.push(format!("--tools={READ_ONLY_TOOLS}"));
            out.push("--no-extensions".into());
        }
        _ if spec.sandbox == SandboxMode::ReadOnly => out.push(format!("--tools={READ_ONLY_TOOLS}")),
        _ => {}
    }
    out.extend(spec.args.iter().cloned());
    out
}

/// The settings overlay (`config.yml` form) that switches each of `sections` off (`<section>.enabled: false`): omp's
/// screen features, `browser` and `computer`, which its `eval` tool drives. `None` when there is nothing to switch
/// off or a section is not a plain lowercase name, so nothing but these settings reaches the file.
pub fn screen_off_overlay(sections: &[String]) -> Option<String> {
    let plain = |s: &String| (1..=32).contains(&s.len()) && s.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    if sections.is_empty() || !sections.iter().all(plain) {
        return None;
    }
    Some(sections.iter().map(|s| format!("{s}:\n  enabled: false\n")).collect())
}

/// IDEAS-01: the settings overlay lines that turn omp's own subagents off for one session: a task recursion depth of
/// 0, which omp documents as disabling subagents entirely. A step that may use them keeps omp's own setting, under
/// which the session may start subagents (omp's default).
pub const SUBAGENTS_OFF: &str = "task:\n  maxRecursionDepth: 0\n";

/// Whether a session of `stage` in `mode` (its effective sandbox mode) has omp's subagent tool, `task`: a writing
/// stage does. A read-only stage, a brainstorm and a context-only answer list their tools without it, since omp's
/// bundled subagents may change files, so they run without subagents.
pub fn has_task_tool(stage: &str, mode: SandboxMode) -> bool {
    !matches!(stage, "evidence_answer" | "brainstorm") && mode != SandboxMode::ReadOnly
}

/// Words in an enrollment argument that would change what the stage may do or how Kordlet reads the session.
const FORBIDDEN: [&str; 16] = [
    "--mode",
    "--tools",
    "--no-tools",
    "--model",
    "--thinking",
    "--cwd",
    "--config",
    "--resume",
    "--continue",
    "--restore",
    "--session",
    "--print",
    "--goal",
    "--hook",
    "--extension",
    "--export",
];

/// Checks an enrollment's extra argv: `--profile` and the `--no-*` switches pass; anything that changes the stage's
/// tools, the protocol, the session or what code runs inside the agent is refused, as are short flags.
pub fn check_enrollment_args(args: &[String]) -> Result<(), String> {
    for a in args {
        if a.is_empty() || a.contains('\0') {
            return Err("Harness args must be an argv list".into());
        }
        let low = a.to_lowercase();
        let short = a.starts_with('-') && !a.starts_with("--");
        if short || FORBIDDEN.iter().any(|f| low.starts_with(f)) {
            return Err(format!(
                "`{}` conflicts with the managed omp session; set the model and thinking level in the enrollment fields",
                a.split('=').next().unwrap_or(a)
            ));
        }
    }
    Ok(())
}

/// The usage of one assistant message as Kordlet's counters.
pub fn usage_of(message: &Value) -> BTreeMap<String, f64> {
    let Some(u) = message.get("usage") else {
        return BTreeMap::new();
    };
    let pick = |k: &str| u.get(k).cloned().unwrap_or(Value::Null);
    let counters = json!({
        "input_tokens": pick("input"),
        "output_tokens": pick("output"),
        "cache_read_input_tokens": pick("cacheRead"),
        "cache_creation_input_tokens": pick("cacheWrite"),
        "reasoning_tokens": pick("reasoningTokens"),
    });
    let cost = u.get("cost").and_then(|c| c.get("total")).and_then(Value::as_f64);
    usage_fields(&counters, cost)
}

/// The text blocks of a message, joined.
pub fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Whether a message is the assistant's.
pub fn is_assistant(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
}

/// The output of a finished tool call as text.
pub fn tool_output(result: &Value) -> String {
    match result.get("content") {
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => json_text(other),
        None => json_text(result),
    }
}

/// COMPUTER-USE-EVIDENCE-01: an end frame's inline tool images. The caller supplies the remembered canonical name
/// so a result cannot rename a shell call to a browser call.
pub(crate) fn session_screenshots(frame: &Value, now: f64, tool: &str, granted: bool) -> Vec<crate::events::ExecEvent> {
    if !granted || frame.get("type").and_then(Value::as_str) != Some("tool_execution_end") {
        return Vec::new();
    }
    crate::events::session_screenshots(
        frame.pointer("/result/content").unwrap_or(&Value::Null),
        now,
        tool,
        granted,
    )
}

/// Decodes standard base64 (with or without padding); `None` for anything else.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let body = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(&bytes);
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    for chunk in body.chunks(4) {
        let mut acc = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            acc |= value(*c)? << (18 - 6 * i);
        }
        let n = chunk.len() - 1;
        for i in 0..n {
            out.push((acc >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

/// Reassembles `rpc_chunk` frames into the frame they carry.
#[derive(Debug, Default)]
pub struct Chunks {
    parts: HashMap<String, (usize, BTreeMap<usize, Vec<u8>>)>,
}

/// The most bytes one reassembled frame may have.
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// The most frames reassembled at once.
const MAX_OPEN: usize = 16;

impl Chunks {
    /// Takes one chunk; the whole frame when it was the last one, `Err` for a chunk that cannot be used.
    pub fn take(&mut self, frame: &Value) -> Result<Option<Value>, &'static str> {
        let id = frame
            .get("chunkId")
            .and_then(Value::as_str)
            .ok_or("a chunk without an id")?;
        let index = frame
            .get("index")
            .and_then(Value::as_u64)
            .ok_or("a chunk without an index")? as usize;
        let count = frame
            .get("count")
            .and_then(Value::as_u64)
            .ok_or("a chunk without a count")? as usize;
        let data = frame
            .get("data")
            .and_then(Value::as_str)
            .and_then(base64_decode)
            .ok_or("a chunk that is not base64")?;
        if count == 0 || index >= count || count > 4096 {
            self.parts.remove(id);
            return Err("a chunk out of range");
        }
        if !self.parts.contains_key(id) && self.parts.len() >= MAX_OPEN {
            return Err("too many chunked frames at once");
        }
        let entry = self
            .parts
            .entry(id.to_string())
            .or_insert_with(|| (count, BTreeMap::new()));
        if entry.0 != count {
            self.parts.remove(id);
            return Err("a chunk whose count changed");
        }
        entry.1.insert(index, data);
        if entry.1.values().map(Vec::len).sum::<usize>() > MAX_FRAME_BYTES {
            self.parts.remove(id);
            return Err("a chunked frame over the limit");
        }
        if entry.1.len() < count {
            return Ok(None);
        }
        let (_, parts) = self.parts.remove(id).expect("present");
        let bytes: Vec<u8> = parts.into_values().flatten().collect();
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| "a chunked frame that is not JSON")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_carry_their_id_and_type() {
        let p: Value = serde_json::from_str(&prompt("p1", "hello")).unwrap();
        assert_eq!(p, json!({"id": "p1", "type": "prompt", "message": "hello"}));
        let n: Value = serde_json::from_str(&negotiate("n")).unwrap();
        assert_eq!(n["protocolVersion"], 2);
        let c: Value = serde_json::from_str(&ui_confirm("u", false)).unwrap();
        assert_eq!(
            c,
            json!({"type": "extension_ui_response", "id": "u", "confirmed": false})
        );
    }

    #[test]
    fn the_argv_limits_read_only_and_context_only_stages() {
        let base = ArgvSpec {
            stage: "implement",
            sandbox: SandboxMode::WorkspaceWrite,
            cwd: "/w",
            model: Some("m"),
            effort: Some("high"),
            resume: None,
            persistent: true,
            external_approvals: false,
            args: &[],
            screen_off_config: None,
        };
        let a = argv(&base);
        assert_eq!(a[..3], ["--mode", "rpc", "--cwd=/w"]);
        assert!(a.contains(&"--model=m".to_string()) && a.contains(&"--thinking=high".to_string()));
        assert!(
            !a.iter()
                .any(|x| x.starts_with("--tools") || x == "--no-session" || x == "--no-ui")
        );
        let review = argv(&ArgvSpec {
            stage: "review",
            sandbox: SandboxMode::ReadOnly,
            ..base.clone()
        });
        assert!(review.contains(&format!("--tools={READ_ONLY_TOOLS}")));
        let evidence = argv(&ArgvSpec {
            stage: "evidence_answer",
            sandbox: SandboxMode::ReadOnly,
            ..base.clone()
        });
        assert!(evidence.contains(&"--no-tools".to_string()) && evidence.contains(&"--no-extensions".to_string()));
        let external = argv(&ArgvSpec {
            external_approvals: true,
            persistent: false,
            ..base
        });
        assert!(external.contains(&"--no-ui".to_string()) && external.contains(&"--no-session".to_string()));
    }

    // SCREEN-GUARD-01: the overlay turns each of omp's screen sections off, takes only plain section names, and is
    // loaded with `--config` right after the working directory; a session granted computer use loads none.
    #[test]
    fn the_screen_off_overlay_turns_each_section_off_and_takes_only_plain_names() {
        let sections = crate::registry::omp().cli.unwrap().screen_features;
        assert_eq!(sections, ["browser", "computer"]);
        assert_eq!(
            screen_off_overlay(&sections).as_deref(),
            Some("browser:\n  enabled: false\ncomputer:\n  enabled: false\n")
        );
        assert_eq!(screen_off_overlay(&[]), None);
        for bad in ["browser:\n  enabled: true", "Browser", "a.b", ""] {
            assert_eq!(screen_off_overlay(&[bad.to_string()]), None, "{bad:?}");
        }
        let spec = ArgvSpec {
            stage: "implement",
            sandbox: SandboxMode::Bypass,
            cwd: "/w",
            model: None,
            effort: None,
            resume: None,
            persistent: true,
            external_approvals: false,
            args: &[],
            screen_off_config: Some("/tmp/kordlet-omp-x/screen-off.yml"),
        };
        let a = argv(&spec);
        assert_eq!(a[3], "--config=/tmp/kordlet-omp-x/screen-off.yml");
        assert_eq!(a.iter().filter(|x| x.starts_with("--config")).count(), 1);
        let granted = argv(&ArgvSpec {
            screen_off_config: None,
            ..spec
        });
        assert!(!granted.iter().any(|x| x.starts_with("--config")));
    }

    // IDEAS-01: only a writing stage has omp's subagent tool; its overlay line turns subagents off.
    #[test]
    fn only_a_writing_stage_has_the_subagent_tool() {
        for stage in ["implement", "repair", "capture"] {
            assert!(has_task_tool(stage, SandboxMode::WorkspaceWrite), "{stage}");
            assert!(has_task_tool(stage, SandboxMode::Bypass), "{stage}");
        }
        for stage in ["plan", "review", "answer"] {
            assert!(!has_task_tool(stage, SandboxMode::ReadOnly), "{stage}");
            assert!(
                has_task_tool(stage, SandboxMode::Bypass),
                "{stage} on a bypass machine has every tool"
            );
        }
        for stage in ["brainstorm", "evidence_answer"] {
            assert!(!has_task_tool(stage, SandboxMode::Bypass), "{stage}");
        }
        assert!(!READ_ONLY_TOOLS.split(',').any(|t| t == "task"));
        assert_eq!(SUBAGENTS_OFF, "task:\n  maxRecursionDepth: 0\n");
    }

    #[test]
    fn enrollment_args_may_pick_a_profile_but_not_change_the_session() {
        assert!(check_enrollment_args(&["--profile=swifty".into(), "--no-lsp".into()]).is_ok());
        for bad in [
            "--tools=bash",
            "--mode=text",
            "--config=x.yml",
            "-e",
            "--extension=/x.ts",
            "--resume=abc",
            "",
        ] {
            assert!(check_enrollment_args(&[bad.to_string()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn usage_maps_the_counters_and_the_billed_cost() {
        let m = json!({"role": "assistant", "usage": {"input": 10, "output": 4, "cacheRead": 2, "cacheWrite": 1,
            "totalTokens": 17, "cost": {"total": 0.25}}});
        let u = usage_of(&m);
        assert_eq!(u["input_tokens"], 10.0);
        assert_eq!(u["output_tokens"], 4.0);
        assert_eq!(u["cache_read_input_tokens"], 2.0);
        assert_eq!(u["total_cost_usd"], 0.25);
        assert!(!u.contains_key("reasoning_tokens"));
        assert!(usage_of(&json!({"role": "assistant"})).is_empty());
    }

    #[test]
    fn text_and_tool_output_are_read_from_their_blocks() {
        let m = json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "x"},
            {"type": "text", "text": "Hello "}, {"type": "text", "text": "there"}]});
        assert_eq!(message_text(&m), "Hello there");
        assert!(is_assistant(&m));
        assert_eq!(
            tool_output(&json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]})),
            "a\nb"
        );
    }

    #[test]
    fn base64_and_chunks_reassemble_a_frame() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGk").unwrap(), b"hi");
        assert!(base64_decode("a$==").is_none());
        // {"type":"x"} split in two base64 chunks.
        let mut c = Chunks::default();
        let one = json!({"chunkId": "c", "index": 1, "count": 2, "data": "IngifQ=="});
        let zero = json!({"chunkId": "c", "index": 0, "count": 2, "data": "eyJ0eXBlIjo="});
        assert_eq!(c.take(&one).unwrap(), None);
        assert_eq!(c.take(&zero).unwrap(), Some(json!({"type": "x"})));
        assert!(
            c.take(&json!({"chunkId": "d", "index": 3, "count": 2, "data": ""}))
                .is_err()
        );
    }
}
