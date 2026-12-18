//! The argv of one Claude Code session (`swarmhub/adapters.py:250-357`).
//!
//! Isolation flags (what a stage may touch) and policy flags (permission mode, model, effort) come from the stage and
//! the session spec; enrollment arguments are appended last and are refused when they could weaken either. The
//! sandbox layer decides who confines tool calls: with `provider_tool` the CLI's own sandbox does, with `kordlet_os`
//! Kordlet's profile does and the CLI's tool sandbox is switched off for this session only (a per-session flag; no
//! global configuration is touched). Screen and browser control is off in every session, by the spec's per-session
//! flags (`--no-chrome`), unless the session was granted computer use and holds the screen lease.

use kordlet_proc::sandbox::profile::SandboxLayer;
use serde_json::Value;

use crate::contract::SandboxMode;
use crate::probe::session_label;
use crate::steer::STEERABLE_STAGES;

/// How a session talks to the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// One process per turn: the prompt on standard input, `--resume` for the next turn.
    Exec,
    /// One process for the whole session: stream-json user messages in, events out.
    StreamJson,
}

impl Transport {
    /// The name the session handle reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Exec => "exec",
            Transport::StreamJson => "stream-json",
        }
    }
}

/// Why an argv cannot be built. The text is for the owner; it never carries enrollment argument values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ArgvError(pub String);

fn refuse<T>(why: &str) -> Result<T, ArgvError> {
    Err(ArgvError(why.to_string()))
}

/// Stages whose tools are limited to reading and whose permission mode is never raised by the owner's setting.
pub fn read_only_stage(stage: &str) -> bool {
    matches!(stage, "plan" | "review" | "answer" | "evidence_answer" | "brainstorm")
}

/// The sandbox mode a stage really runs in: a read-only stage stays read-only whatever was requested
/// (`worker_modes.effective_permission_mode`).
pub fn effective_mode(stage: &str, requested: SandboxMode) -> SandboxMode {
    if read_only_stage(stage) {
        SandboxMode::ReadOnly
    } else {
        requested
    }
}

/// The sandbox mode a session really runs in on a machine whose owner chose its run mode (RUN-MODE-01). On a machine
/// in bypass mode (`machine_bypass`) a session the worker asked to run unconfined does, a read-only stage included:
/// the owner chose bypass for the whole machine, and the worker's own checks after a read-only stage (its checkout
/// unchanged, its head where it was) do not depend on the CLI's permission mode. A context-only answer and a model
/// call's workspace never run unconfined. Otherwise [`effective_mode`].
pub fn session_mode(stage: &str, requested: SandboxMode, machine_bypass: bool) -> SandboxMode {
    let never = stage == "evidence_answer" || stage == kordlet_types::model_call::STAGE;
    if machine_bypass && requested == SandboxMode::Bypass && !never {
        SandboxMode::Bypass
    } else {
        effective_mode(stage, requested)
    }
}

/// The mode a Claude Code session runs in: [`session_mode`], except that a brainstorm stays read-only on a machine in
/// bypass mode too. A brainstorm's isolation passes `--restricted`, and the CLI refuses `bypassPermissions` there
/// ("bypassPermissions not supported in restricted mode", 2.1.312 and 2.1.337 alike): from RUN-MODE-01 on, every
/// Claude brainstorm on a bypass machine ended before its first model call (BRAIN-BYPASS-01). A brainstorm gets only
/// Read, Grep and Glob, so the plan mode takes nothing from it.
pub fn claude_mode(stage: &str, requested: SandboxMode, machine_bypass: bool) -> SandboxMode {
    if stage == "brainstorm" {
        effective_mode(stage, requested)
    } else {
        session_mode(stage, requested, machine_bypass)
    }
}

/// v1's `--json-schema` text for a plan: `json.dumps(adapters._plan_schema(), separators=(",", ":"))`, byte for byte.
pub const V1_PLAN_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"properties":{"summary":{"type":"string","maxLength":2000},"tasks":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{"id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"title":{"type":"string","minLength":1,"maxLength":240},"prompt":{"type":"string","minLength":1,"maxLength":12000},"harness":{"enum":["codex","claude"]},"depends_on":{"type":"array","items":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"maxItems":12},"requirements":{"type":"object","additionalProperties":false,"properties":{"worker_id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"machines":{"type":"array","items":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"maxItems":12},"capabilities":{"type":"array","items":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"maxItems":12}}}},"required":["id","title","prompt","harness","depends_on"]},"minItems":1,"maxItems":12}},"required":["summary","tasks"]}"#;
/// AUTO-TITLE-01: the plan schema a Rust worker passes, v1's with an optional top-level `title` (the name the plan
/// gives its card's work) after the summary, in v1's key order and spacing.
pub const PLAN_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"properties":{"summary":{"type":"string","maxLength":2000},"title":{"type":"string","maxLength":120},"tasks":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{"id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"title":{"type":"string","minLength":1,"maxLength":240},"prompt":{"type":"string","minLength":1,"maxLength":12000},"harness":{"enum":["codex","claude"]},"depends_on":{"type":"array","items":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"maxItems":12},"requirements":{"type":"object","additionalProperties":false,"properties":{"worker_id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"machines":{"type":"array","items":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"maxItems":12},"capabilities":{"type":"array","items":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"maxItems":12}}}},"required":["id","title","prompt","harness","depends_on"]},"minItems":1,"maxItems":12}},"required":["summary","tasks"]}"#;
/// v1's `--json-schema` text for a review verdict: `json.dumps(adapters._review_schema(), separators=(",", ":"))`.
pub const V1_REVIEW_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"properties":{"approved":{"type":"boolean"},"summary":{"type":"string","maxLength":12000}},"required":["approved","summary"]}"#;
/// v1's `--json-schema` text for a brainstorm reply: `json.dumps(brainstorm.response_schema(), separators=(",", ":"))`,
/// with the plan's `contracts` after its summary (IDEAS-01).
pub const V1_BRAINSTORM_SCHEMA: &str = r#"{"type":"object","properties":{"summary":{"type":"string","minLength":1,"maxLength":8000},"questions":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"prompt":{"type":"string","minLength":1,"maxLength":2000},"type":{"enum":["text","single_choice","multi_choice"]},"required":{"type":"boolean"},"options":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"label":{"type":"string","minLength":1,"maxLength":240},"description":{"type":"string","minLength":0,"maxLength":500}},"required":["id","label","description"],"additionalProperties":false},"maxItems":12}},"required":["id","prompt","type","required","options"],"additionalProperties":false},"maxItems":12},"plan":{"anyOf":[{"type":"object","properties":{"summary":{"type":"string","minLength":0,"maxLength":2000},"contracts":{"type":"string","minLength":0,"maxLength":8000},"tasks":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"title":{"type":"string","minLength":1,"maxLength":240},"prompt":{"type":"string","minLength":1,"maxLength":12000},"depends_on":{"type":"array","items":{"type":"string","pattern":"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"},"maxItems":12},"acceptance_criteria":{"type":"array","items":{"type":"string","minLength":1,"maxLength":500},"maxItems":8}},"required":["id","title","prompt","depends_on","acceptance_criteria"],"additionalProperties":false},"minItems":1,"maxItems":12}},"required":["summary","contracts","tasks"],"additionalProperties":false},{"type":"null"}]}},"required":["summary","questions","plan"],"additionalProperties":false}"#;

/// The `--json-schema` argument for a schema. A schema equal to one of v1's is passed as v1's exact text (its key
/// order and spacing), so the CLI sees the same arguments from either worker; any other schema is compact JSON.
pub fn schema_text(schema: &Value) -> String {
    for literal in [V1_PLAN_SCHEMA, PLAN_SCHEMA, V1_REVIEW_SCHEMA, V1_BRAINSTORM_SCHEMA] {
        if serde_json::from_str::<Value>(literal).is_ok_and(|v| &v == schema) {
            return literal.to_string();
        }
    }
    schema.to_string()
}

/// Words in an enrollment argument that would override managed settings or the stage's isolation.
const FORBIDDEN: [&str; 17] = [
    "danger",
    "bypass",
    "permission",
    "sandbox",
    "--full-auto",
    "--ask-for-approval",
    "--approval",
    "--model",
    "--effort",
    "--reasoning",
    "--cd",
    "--config",
    "--output",
    "--tools",
    "--allowed",
    "--add-dir",
    "--mcp",
];

/// Words in an enrollment argument that would turn screen or browser control back on: Codex's feature switch
/// (`--enable computer_use`) and plugin overrides, Claude Code's `--chrome`. Computer use is granted per session,
/// never by an enrollment.
const SCREEN_FORBIDDEN: [&str; 5] = ["--enable", "--chrome", "computer-use", "computer_use", "plugins."];

/// Checks the enrollment's extra arguments (`build_command`'s `forbidden` list): an argv list of non-empty strings
/// without NUL, none of which overrides a managed setting or turns screen control on ([`SCREEN_FORBIDDEN`]).
/// Single-dash option clusters (`-c`, `-m`, ...) are refused.
pub fn check_enrollment_args(args: &[String]) -> Result<(), ArgvError> {
    if args.iter().any(|a| a.is_empty() || a.contains('\0')) {
        return refuse("Harness args must be an argv list");
    }
    if args
        .iter()
        .any(|a| SCREEN_FORBIDDEN.iter().any(|w| a.to_lowercase().contains(w)))
    {
        return refuse(
            "Harness args cannot turn screen or browser control on; computer use is granted per card and only while the card holds the screen",
        );
    }
    let conflict = args.iter().any(|a| {
        let low = a.to_lowercase();
        (!a.starts_with("--") && ["-c", "-C", "-o", "-s", "-a", "-m"].iter().any(|p| a.starts_with(p)))
            || FORBIDDEN.iter().any(|w| low.contains(w))
            || low.contains("--settings")
            || low.contains("--system-prompt")
    });
    if conflict {
        return refuse(
            "Harness args conflict with managed execution settings or stage isolation; use permission_mode, model and reasoning_effort fields instead of override flags",
        );
    }
    Ok(())
}

/// What the argv is built from.
#[derive(Debug, Clone)]
pub struct ArgvSpec<'a> {
    pub stage: &'a str,
    pub sandbox: SandboxMode,
    pub layer: SandboxLayer,
    pub transport: Transport,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    /// A provider session to continue (exec transport, steerable stages only).
    pub resume: Option<&'a str>,
    /// The session id to start a stream-json session with.
    pub session_id: Option<&'a str>,
    /// The JSON schema of the final answer (plan, review, brainstorm).
    pub schema: Option<&'a Value>,
    /// The enrollment's extra arguments.
    pub args: &'a [String],
    /// A title for the provider's session list; used only when the CLI can name sessions.
    pub title: Option<&'a str>,
    pub names_sessions: bool,
    /// Leave the permission mode to the CLI's own default (a writing stage only).
    pub inherit_permission: bool,
    /// `RoutedPermissionPrompts`: the CLI asks Kordlet over stdin (`--permission-prompt-tool stdio`) instead of
    /// declining; stream-json transport and writing stages only.
    pub permission_prompts: bool,
    /// `TokenDeltas`: the CLI also writes the partial messages of each turn (`--include-partial-messages`), which the
    /// driver turns into token deltas for the live view. Never for an evidence-only answer. Off, the argv is v1's.
    pub partial_messages: bool,
    /// The machine runs in bypass mode (RUN-MODE-01, [`session_mode`]): a read-only stage asked to run unconfined
    /// gets `bypassPermissions` and every tool (a brainstorm keeps its isolation); off, the argv is unchanged.
    pub machine_bypass: bool,
    /// The session was granted computer use and holds the screen lease (`SessionSpec::computer_use`): screen control
    /// stays on. Otherwise `screen_off_flags` are added.
    pub computer_use: bool,
    /// The flags that switch screen control off for this session (`CliSpec::screen_off_flags`).
    pub screen_off_flags: &'a [String],
    /// COMPUTER-USE-REQUEST-01: the flags of the requested level (`ComputerUseSpec::session_args`: Claude Code's
    /// `--chrome` for a browser request, `--no-chrome` for any other), passed only with `computer_use` and never in a
    /// context-only answer or a brainstorm, whose hardened flags keep Chrome off; empty for a grant without a request.
    pub level_args: &'a [String],
    /// The step may use Claude Code's own subagents (`SessionSpec::subagents_on`): a plan or a review gets
    /// `Task` in its read-only tools ([`read_only_tools`]); off, every stage that has `Task` loses it.
    pub subagents: bool,
    /// AGENT-KORDLET-01: the session's relay URL (`SessionSpec::kordlet_mcp_url`): a plan, implementation or review
    /// gets Kordlet's MCP server alone ([`kordlet_mcp_config`]) and may call its tools; `None` leaves the argv as it was.
    pub kordlet_mcp: Option<&'a str>,
}

/// AGENT-KORDLET-01: the `--mcp-config` of a session that gets Kordlet's tools: one HTTP server named `kordlet` at the
/// session's loopback relay, whose bearer Claude Code reads from the session's environment (`${KORDLET_MCP_TOKEN}`),
/// so the credential is never in the argv.
pub fn kordlet_mcp_config(url: &str) -> String {
    serde_json::json!({"mcpServers": {crate::contract::KORDLET_MCP_SERVER: {"type": "http", "url": url,
        "headers": {"Authorization": format!("Bearer ${{{}}}", crate::contract::KORDLET_MCP_TOKEN_ENV)}}}})
    .to_string()
}

/// AGENT-KORDLET-01: the permission rule that lets a session call every tool of Kordlet's server.
pub const KORDLET_MCP_TOOLS: &str = "mcp__kordlet";

/// Claude Code's subagent tool (`Task`; 2.1.x also takes `Agent` for it in `--tools`).
pub const SUBAGENT_TOOL: &str = "Task";

/// The read-only stages that may run read-only subagents: a plan and a review. A follow-up answer, a brainstorm and a
/// context-only answer stay without them.
pub fn read_only_subagents(stage: &str) -> bool {
    matches!(stage, "plan" | "review")
}

/// The tools of a read-only stage outside bypass mode: Read, Grep and Glob, and `Task` for a plan or a review that
/// may use subagents, which then run read-only too: the session's permission mode and tool list bind them.
pub fn read_only_tools(stage: &str, subagents: bool) -> String {
    if subagents && read_only_subagents(stage) {
        format!("Read,Grep,Glob,{SUBAGENT_TOOL}")
    } else {
        "Read,Grep,Glob".to_string()
    }
}

/// The settings a stage passes the CLI inline (`--settings <json>`), when it passes any: under Kordlet's OS layer the
/// CLI's own tool sandbox is turned off, so the two profiles do not stack. A session on a kit gets them merged into
/// the kit's settings file instead ([`merge_settings`]), at install, so the CLI reads one settings file.
pub fn stage_settings(stage: &str, sandbox: SandboxMode, layer: SandboxLayer) -> Option<Value> {
    (layer == SandboxLayer::KordletOs && effective_mode(stage, sandbox) != SandboxMode::Bypass)
        .then(|| serde_json::json!({"sandbox": {"enabled": false}}))
}

/// Merges `from` into `into`: objects key by key, anything else replaced by `from`'s value.
pub fn merge_settings(into: &mut Value, from: &Value) {
    match (into, from) {
        (Value::Object(into), Value::Object(from)) => {
            for (key, value) in from {
                match into.get_mut(key) {
                    Some(slot) => merge_settings(slot, value),
                    None => {
                        into.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, value) => *slot = value.clone(),
    }
}

/// Whether `outer` already holds every setting of `inner` ([`merge_settings`] of `inner` into it changes nothing).
pub fn holds_settings(outer: &Value, inner: &Value) -> bool {
    let mut merged = outer.clone();
    merge_settings(&mut merged, inner);
    &merged == outer
}

/// The flags that follow the program (`claude`), in v1's order.
pub fn build(spec: &ArgvSpec<'_>) -> Result<Vec<String>, ArgvError> {
    let stage = spec.stage;
    if let Some(resume) = spec.resume
        && (!STEERABLE_STAGES.contains(&stage)
            || !crate::session_links::valid_session_id(resume)
            || spec.transport != Transport::Exec)
    {
        return refuse("Only a provider session of a steerable stage can be resumed");
    }
    if spec.transport != Transport::Exec && !STEERABLE_STAGES.contains(&stage) {
        return refuse("Native session transports are reserved for steerable stages");
    }
    check_enrollment_args(spec.args)?;
    if stage == "brainstorm" && !spec.args.is_empty() {
        return refuse("Brainstorm isolation does not accept additional harness arguments");
    }
    let mode = claude_mode(stage, spec.sandbox, spec.machine_bypass);
    let mut argv: Vec<String> = vec!["-p".into()];
    if let Some(resume) = spec.resume {
        argv.extend(["--resume".into(), resume.to_string()]);
    }
    argv.extend(["--output-format".into(), "stream-json".into(), "--verbose".into()]);
    if spec.partial_messages && stage != "evidence_answer" {
        argv.push("--include-partial-messages".into());
    }
    if spec.transport == Transport::StreamJson {
        // The prompt and steering arrive as stream-json user messages on an open stdin; replays confirm consumption
        // and the session id is known up front.
        argv.splice(1..1, ["--input-format".to_string(), "stream-json".to_string()]);
        let Some(id) = spec.session_id else {
            return refuse("A stream-json session needs its session id");
        };
        argv.extend(["--replay-user-messages".into(), "--session-id".into(), id.to_string()]);
    }
    if !(spec.inherit_permission && mode != SandboxMode::ReadOnly) {
        argv.extend([
            "--permission-mode".into(),
            match mode {
                SandboxMode::ReadOnly => "plan",
                SandboxMode::WorkspaceWrite => "acceptEdits",
                SandboxMode::Bypass => "bypassPermissions",
            }
            .into(),
        ]);
    }
    if spec.permission_prompts && spec.transport == Transport::StreamJson && !read_only_stage(stage) {
        argv.extend(["--permission-prompt-tool".into(), "stdio".into()]);
    }
    let isolated = ["--strict-mcp-config", "--mcp-config", "{\"mcpServers\":{}}"];
    // AGENT-KORDLET-01: only a plan, implementation or review takes Kordlet's tools, at a loopback relay.
    let kordlet = spec
        .kordlet_mcp
        .filter(|url| crate::contract::KORDLET_MCP_STAGES.contains(&stage) && crate::contract::loopback_url(url));
    let mut kordlet_allowed = false;
    let hardened = ["--safe-mode", "--restricted", "--no-chrome", "--disable-slash-commands"];
    if stage == "evidence_answer" {
        argv.extend(["--tools".into(), String::new()]);
        argv.extend(isolated.map(String::from));
        argv.extend(hardened.map(String::from));
        argv.push("--no-session-persistence".into());
    } else if read_only_stage(stage) {
        // On a machine in bypass mode a plan, review or answer gets every tool; a brainstorm keeps its isolation.
        if mode != SandboxMode::Bypass || stage == "brainstorm" {
            let tools = read_only_tools(stage, spec.subagents);
            let allowed = match kordlet {
                Some(_) => {
                    kordlet_allowed = true;
                    format!("{tools},{KORDLET_MCP_TOOLS}")
                }
                None => tools.clone(),
            };
            argv.extend(["--tools".into(), tools, "--allowedTools".into(), allowed]);
        } else if !spec.subagents {
            argv.extend(["--disallowedTools".into(), SUBAGENT_TOOL.into()]);
        }
        let schema = spec.schema.map(schema_text);
        if matches!(stage, "plan" | "review")
            && let Some(schema) = &schema
        {
            argv.extend(["--json-schema".into(), schema.clone()]);
        }
        if stage == "brainstorm" {
            argv.extend(isolated.map(String::from));
            argv.extend(hardened.map(String::from));
            if let Some(schema) = schema {
                argv.extend(["--json-schema".into(), schema]);
            }
        }
    } else if !spec.subagents {
        // A writing stage has every tool; a step that may not use subagents loses only `Task`.
        argv.extend(["--disallowedTools".into(), SUBAGENT_TOOL.into()]);
    }
    if let Some(url) = kordlet {
        // The session's MCP servers are exactly Kordlet's: a repository's own server list is not read, so no other
        // server can take the name.
        argv.extend([
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            kordlet_mcp_config(url),
        ]);
        if !kordlet_allowed {
            argv.extend(["--allowedTools".into(), KORDLET_MCP_TOOLS.into()]);
        }
    }
    if !spec.computer_use {
        // A context-only answer's and a brainstorm's hardened flags carry them already: none is passed twice.
        for flag in spec.screen_off_flags {
            if !argv.contains(flag) {
                argv.push(flag.clone());
            }
        }
    } else if !matches!(stage, "evidence_answer" | "brainstorm") {
        for flag in spec.level_args {
            if !argv.contains(flag) {
                argv.push(flag.clone());
            }
        }
    }
    if spec.layer == SandboxLayer::KordletOs && mode != SandboxMode::Bypass {
        // Kordlet's profile confines the tools; the CLI's own tool sandbox would stack a second profile on it.
        argv.extend(["--settings".into(), "{\"sandbox\":{\"enabled\":false}}".into()]);
    }
    if let Some(model) = spec.model.filter(|m| !m.is_empty()) {
        argv.extend(["--model".into(), model.to_string()]);
    }
    if let Some(effort) = spec.effort.filter(|e| !e.is_empty()) {
        argv.extend(["--effort".into(), effort.to_string()]);
    }
    if let Some(title) = spec.title.filter(|t| !t.trim().is_empty())
        && stage != "evidence_answer"
        && spec.resume.is_none()
        && spec.names_sessions
    {
        argv.extend(["-n".into(), session_label(title, stage)]);
    }
    argv.extend(spec.args.iter().cloned());
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The built-in spec's screen-off flags, as every session gets them.
    static SCREEN_OFF: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        crate::registry::claude_code()
            .cli
            .map(|c| c.screen_off_flags)
            .unwrap_or_default()
    });

    fn spec<'a>(stage: &'a str) -> ArgvSpec<'a> {
        ArgvSpec {
            stage,
            sandbox: SandboxMode::Bypass,
            layer: SandboxLayer::None,
            transport: Transport::Exec,
            model: None,
            effort: None,
            resume: None,
            session_id: None,
            schema: None,
            args: &[],
            title: None,
            names_sessions: false,
            inherit_permission: false,
            permission_prompts: false,
            partial_messages: false,
            machine_bypass: false,
            computer_use: false,
            screen_off_flags: &SCREEN_OFF,
            level_args: &[],
            subagents: true,
            kordlet_mcp: None,
        }
    }

    /// The pinned list of `tests/test_worker_evidence.py:107-129`: a context-only answer has no tools, no MCP, no
    /// customizations and saves nothing, and never carries a bypass.
    #[test]
    fn the_evidence_only_argv_is_the_pinned_list() {
        let argv = build(&spec("evidence_answer")).unwrap();
        let expected = [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "plan",
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            "{\"mcpServers\":{}}",
            "--safe-mode",
            "--restricted",
            "--no-chrome",
            "--disable-slash-commands",
            "--no-session-persistence",
        ];
        assert_eq!(argv, expected);
        assert!(!argv.iter().any(|a| a.contains("bypass") || a.contains("danger")));
    }

    #[test]
    fn a_stream_json_session_takes_its_id_and_replays() {
        let mut s = spec("implement");
        s.transport = Transport::StreamJson;
        s.session_id = Some("sess-fixture-0001");
        s.model = Some("m");
        s.effort = Some("high");
        let argv = build(&s).unwrap();
        assert_eq!(&argv[..3], ["-p", "--input-format", "stream-json"]);
        assert!(argv.windows(2).any(|w| w == ["--session-id", "sess-fixture-0001"]));
        assert!(argv.contains(&"--replay-user-messages".to_string()));
        assert!(argv.windows(2).any(|w| w == ["--permission-mode", "bypassPermissions"]));
        assert!(argv.windows(2).any(|w| w == ["--effort", "high"]));
    }

    /// Parity mode passes the CLI v1's arguments byte for byte: a v1 schema keeps v1's key order and spacing, which
    /// a `serde_json::Value` (sorted keys) would lose.
    #[test]
    fn a_v1_schema_is_passed_as_v1_wrote_it() {
        for (stage, literal) in [
            ("plan", V1_PLAN_SCHEMA),
            ("plan", PLAN_SCHEMA),
            ("review", V1_REVIEW_SCHEMA),
            ("brainstorm", V1_BRAINSTORM_SCHEMA),
        ] {
            let schema: Value = serde_json::from_str(literal).unwrap();
            assert_ne!(schema.to_string(), literal, "a sorted Value differs from v1's text");
            let mut s = spec(stage);
            s.schema = Some(&schema);
            let argv = build(&s).unwrap();
            let at = argv.iter().position(|a| a == "--json-schema").expect(stage);
            assert_eq!(argv[at + 1], literal, "{stage}");
        }
        assert!(V1_PLAN_SCHEMA.contains(r#""minItems":1,"maxItems":12"#));
        // AUTO-TITLE-01: the plan schema differs from v1's only by its optional top-level title.
        let mut plan: Value = serde_json::from_str(PLAN_SCHEMA).unwrap();
        let title = plan["properties"].as_object_mut().unwrap().remove("title");
        assert_eq!(title, Some(serde_json::json!({"type": "string", "maxLength": 120})));
        assert_eq!(plan, serde_json::from_str::<Value>(V1_PLAN_SCHEMA).unwrap());
        assert!(!PLAN_SCHEMA.contains(r#""required":["summary","tasks","title"]"#));
        let other = serde_json::json!({"type": "object", "required": []});
        assert_eq!(schema_text(&other), r#"{"required":[],"type":"object"}"#);
    }

    #[test]
    fn a_read_only_stage_stays_read_only_whatever_was_requested() {
        let schema = serde_json::json!({"type": "object"});
        for stage in ["plan", "review", "answer", "brainstorm"] {
            let mut s = spec(stage);
            s.schema = Some(&schema);
            let argv = build(&s).unwrap();
            assert!(argv.windows(2).any(|w| w == ["--permission-mode", "plan"]), "{stage}");
            let tools = if matches!(stage, "plan" | "review") {
                "Read,Grep,Glob,Task"
            } else {
                "Read,Grep,Glob"
            };
            assert!(argv.windows(2).any(|w| w == ["--tools", tools]), "{stage}");
            assert!(argv.windows(2).any(|w| w == ["--allowedTools", tools]), "{stage}");
        }
    }

    // IDEAS-01: a plan and a review get Claude Code's own subagents (`Task`) beside their read-only tools, which bind
    // the subagents too; a writing stage has them already. A step whose `subagents` is off loses `Task` everywhere,
    // and a brainstorm and a context-only answer never get it.
    // AGENT-KORDLET-01: with a relay a plan, implementation or review gets Kordlet's server alone and may call its
    // tools, the bearer read from the environment (no credential in the argv); without one every argv is unchanged,
    // and a context-only answer, a brainstorm or a follow-up answer never gets it.
    #[test]
    fn a_card_session_gets_kordlets_server_only_with_a_relay_and_never_in_an_answer() {
        let url = "http://127.0.0.1:41234/mcp";
        let with = |stage, sandbox| ArgvSpec {
            sandbox,
            kordlet_mcp: Some(url),
            ..spec(stage)
        };
        let config = kordlet_mcp_config(url);
        let parsed: Value = serde_json::from_str(&config).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"mcpServers": {"kordlet": {"type": "http", "url": url,
                "headers": {"Authorization": "Bearer ${KORDLET_MCP_TOKEN}"}}}})
        );
        for (stage, sandbox) in [
            ("plan", SandboxMode::ReadOnly),
            ("review", SandboxMode::ReadOnly),
            ("implement", SandboxMode::WorkspaceWrite),
            ("implement", SandboxMode::Bypass),
        ] {
            let argv = build(&with(stage, sandbox)).unwrap();
            let at = argv.iter().position(|a| a == "--mcp-config").expect(stage);
            assert_eq!(argv[at - 1], "--strict-mcp-config", "{stage}");
            assert_eq!(argv[at + 1], config, "{stage}");
            let allowed: Vec<&String> = argv
                .windows(2)
                .filter(|w| w[0] == "--allowedTools")
                .map(|w| &w[1])
                .collect();
            assert_eq!(allowed.len(), 1, "{stage}: {argv:?}");
            assert!(allowed[0].split(',').any(|t| t == KORDLET_MCP_TOOLS), "{stage}");
            let off = build(&ArgvSpec { sandbox, ..spec(stage) }).unwrap();
            assert!(
                !off.iter().any(|a| a.contains("kordlet") || a == "--mcp-config"),
                "{stage}"
            );
            let mut stripped = argv.clone();
            stripped.retain(|a| a != "--strict-mcp-config" && *a != config);
            if let Some(i) = stripped.iter().position(|a| a == "--mcp-config") {
                stripped.remove(i);
            }
            let mut plain = off.clone();
            plain.retain(|a| a != "--allowedTools" && a != KORDLET_MCP_TOOLS);
            stripped.retain(|a| a != "--allowedTools" && a != KORDLET_MCP_TOOLS);
            let tools_on: Vec<String> = stripped
                .iter()
                .map(|a| a.replace(&format!(",{KORDLET_MCP_TOOLS}"), ""))
                .collect();
            assert_eq!(tools_on, plain, "{stage}: the rest of the argv is unchanged");
        }
        // A plan's read-only tools stay its own; Kordlet's are allowed beside them.
        let plan = build(&with("plan", SandboxMode::ReadOnly)).unwrap();
        let tools = plan.windows(2).find(|w| w[0] == "--tools").map(|w| w[1].clone());
        assert_eq!(tools.as_deref(), Some("Read,Grep,Glob,Task"));
        for stage in ["evidence_answer", "brainstorm", "answer"] {
            let argv = build(&with(stage, SandboxMode::ReadOnly)).unwrap();
            assert!(
                !argv.iter().any(|a| a.contains("kordlet") || a.contains("KORDLET")),
                "{stage}: {argv:?}"
            );
        }
        // Only a loopback relay URL is taken.
        for bad in [
            "https://controller.example/api/v2/mcp",
            "http://127.0.0.1:0/mcp",
            "http://localhost:1/mcp",
        ] {
            let argv = build(&ArgvSpec {
                kordlet_mcp: Some(bad),
                ..spec("implement")
            })
            .unwrap();
            assert!(!argv.iter().any(|a| a == "--mcp-config"), "{bad}");
        }
    }

    #[test]
    fn subagents_follow_the_step_and_never_reach_an_isolated_stage() {
        let tools = |argv: &[String]| argv.windows(2).find(|w| w[0] == "--tools").map(|w| w[1].clone());
        let denied = |argv: &[String]| argv.windows(2).any(|w| w == ["--disallowedTools", "Task"]);
        let off = |stage| ArgvSpec {
            subagents: false,
            sandbox: SandboxMode::WorkspaceWrite,
            ..spec(stage)
        };
        let on = |stage| ArgvSpec {
            sandbox: SandboxMode::WorkspaceWrite,
            ..spec(stage)
        };
        for stage in ["plan", "review"] {
            assert_eq!(
                tools(&build(&on(stage)).unwrap()).as_deref(),
                Some("Read,Grep,Glob,Task"),
                "{stage}"
            );
            let argv = build(&off(stage)).unwrap();
            assert_eq!(tools(&argv).as_deref(), Some("Read,Grep,Glob"), "{stage}");
            assert!(!denied(&argv), "{stage}: the tool list leaves Task out already");
        }
        for stage in ["implement", "test", "capture"] {
            let with = build(&on(stage)).unwrap();
            assert!(
                tools(&with).is_none() && !denied(&with),
                "{stage}: every tool, Task included"
            );
            let mut without = build(&off(stage)).unwrap();
            assert!(denied(&without), "{stage}");
            without.retain(|a| a != "--disallowedTools" && a != "Task");
            assert_eq!(without, with, "{stage}: the deny is the only difference");
        }
        // On a machine in bypass mode a read-only stage has every tool: off, it loses Task.
        let bypass = |subagents| ArgvSpec {
            machine_bypass: true,
            subagents,
            ..spec("review")
        };
        assert!(tools(&build(&bypass(true)).unwrap()).is_none());
        assert!(denied(&build(&bypass(false)).unwrap()));
        assert!(!denied(&build(&bypass(true)).unwrap()));
        for stage in ["brainstorm", "evidence_answer", "answer"] {
            let argv = build(&on(stage)).unwrap();
            assert!(!tools(&argv).unwrap_or_default().contains("Task"), "{stage}");
        }
        assert_eq!(
            build(&spec("evidence_answer")).unwrap(),
            build(&off("evidence_answer")).unwrap()
        );
        // The kit surface names the same tool for its `subagent` class.
        assert_eq!(crate::claude::surface::tools_of("subagent"), [SUBAGENT_TOOL]);
    }

    // RUN-MODE-01: on a machine in bypass mode every stage the worker runs unconfined gets `bypassPermissions`: a plan,
    // review or answer every tool (its schema kept); a brainstorm keeps its isolation in the plan mode
    // (BRAIN-BYPASS-01: the CLI refuses `bypassPermissions` beside `--restricted`); a context-only answer stays pinned.
    #[test]
    fn a_bypass_machine_runs_read_only_stages_with_bypass_permissions() {
        let schema = serde_json::json!({"type": "object"});
        for stage in ["plan", "review", "answer", "brainstorm"] {
            let mut s = spec(stage);
            s.schema = Some(&schema);
            s.machine_bypass = true;
            let argv = build(&s).unwrap();
            let expected = if stage == "brainstorm" {
                "plan"
            } else {
                "bypassPermissions"
            };
            assert!(argv.windows(2).any(|w| w == ["--permission-mode", expected]), "{stage}");
            assert_eq!(argv.iter().filter(|a| *a == "--permission-mode").count(), 1, "{stage}");
            assert_eq!(
                argv.windows(2).any(|w| w == ["--tools", "Read,Grep,Glob"]),
                stage == "brainstorm",
                "{stage}"
            );
            if matches!(stage, "plan" | "review") {
                assert!(argv.iter().any(|a| a == "--json-schema"), "{stage}");
            }
            // The worker asked for a read-only session: it stays one.
            s.sandbox = SandboxMode::ReadOnly;
            assert!(
                build(&s)
                    .unwrap()
                    .windows(2)
                    .any(|w| w == ["--permission-mode", "plan"])
            );
        }
        let mut evidence = spec("evidence_answer");
        evidence.machine_bypass = true;
        assert_eq!(build(&evidence).unwrap(), build(&spec("evidence_answer")).unwrap());
    }

    // BRAIN-BYPASS-01: no argv carries `--restricted` beside `bypassPermissions`, which the CLI refuses at start, on
    // any machine and for any requested mode; a brainstorm keeps its isolation flags and runs in the plan mode.
    #[test]
    fn restricted_mode_never_meets_bypass_permissions() {
        for stage in ["plan", "implement", "review", "answer", "brainstorm", "evidence_answer"] {
            for sandbox in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite, SandboxMode::Bypass] {
                for machine_bypass in [false, true] {
                    let mut s = spec(stage);
                    s.sandbox = sandbox;
                    s.machine_bypass = machine_bypass;
                    let argv = build(&s).unwrap();
                    let restricted = argv.iter().any(|a| a == "--restricted");
                    let bypass = argv.iter().any(|a| a == "bypassPermissions");
                    assert!(
                        !(restricted && bypass),
                        "{stage} {sandbox:?} {machine_bypass}: {argv:?}"
                    );
                    if stage == "brainstorm" {
                        assert!(restricted, "{stage} {sandbox:?} {machine_bypass}");
                        assert!(argv.windows(2).any(|w| w == ["--permission-mode", "plan"]));
                    }
                }
            }
        }
        assert_eq!(
            claude_mode("brainstorm", SandboxMode::Bypass, true),
            SandboxMode::ReadOnly
        );
        assert_eq!(claude_mode("plan", SandboxMode::Bypass, true), SandboxMode::Bypass);
        assert_eq!(
            session_mode("brainstorm", SandboxMode::Bypass, true),
            SandboxMode::Bypass
        );
    }

    #[test]
    fn the_sandbox_layer_decides_who_confines_the_tools() {
        let mut s = spec("implement");
        s.sandbox = SandboxMode::WorkspaceWrite;
        s.layer = SandboxLayer::ProviderTool;
        let provider = build(&s).unwrap();
        assert!(provider.windows(2).any(|w| w == ["--permission-mode", "acceptEdits"]));
        assert!(!provider.contains(&"--settings".to_string()));
        s.layer = SandboxLayer::KordletOs;
        let os = build(&s).unwrap();
        assert!(
            os.windows(2)
                .any(|w| w[0] == "--settings" && w[1].contains("\"enabled\":false"))
        );
    }

    #[test]
    fn enrollment_arguments_cannot_override_policy_and_resume_is_steerable_only() {
        for bad in [
            "--dangerously-skip-permissions",
            "--model=x",
            "-m",
            "--mcp-config",
            "--settings=x",
        ] {
            let args = [bad.to_string()];
            let mut s = spec("implement");
            s.args = &args;
            assert!(build(&s).is_err(), "{bad}");
        }
        let mut s = spec("evidence_answer");
        s.resume = Some("abc");
        assert!(build(&s).is_err());
        let mut s = spec("implement");
        s.resume = Some("abc");
        assert!(build(&s).unwrap().windows(2).any(|w| w == ["--resume", "abc"]));
    }

    // The inline settings `build` passes are exactly `stage_settings`, and a kit's file that holds them is recognised.
    #[test]
    fn the_stage_settings_are_the_inline_ones_and_merge_into_a_kits() {
        for layer in [SandboxLayer::KordletOs, SandboxLayer::ProviderTool, SandboxLayer::None] {
            let spec = ArgvSpec {
                layer,
                sandbox: SandboxMode::WorkspaceWrite,
                ..spec("implement")
            };
            let argv = build(&spec).unwrap();
            let inline = argv
                .windows(2)
                .find(|w| w[0] == "--settings")
                .map(|w| serde_json::from_str::<Value>(&w[1]).unwrap());
            assert_eq!(
                inline,
                stage_settings("implement", SandboxMode::WorkspaceWrite, layer),
                "{layer:?}"
            );
        }
        let mut kit = serde_json::json!({"permissions": {"deny": ["Read(~/.ssh/**)"]}, "sandbox": {"x": 1}});
        let stage = stage_settings("implement", SandboxMode::WorkspaceWrite, SandboxLayer::KordletOs).unwrap();
        assert!(!holds_settings(&kit, &stage));
        merge_settings(&mut kit, &stage);
        assert_eq!(kit["sandbox"], serde_json::json!({"x": 1, "enabled": false}));
        assert!(holds_settings(&kit, &stage));
    }

    // P5-06: `TokenDeltas` adds the partial messages to a session's output, never to an evidence-only answer; off, the
    // argv is exactly v1's.
    #[test]
    fn partial_messages_are_asked_for_only_with_token_deltas() {
        let plain = build(&spec("implement")).unwrap();
        assert!(!plain.iter().any(|a| a == "--include-partial-messages"));
        let live = build(&ArgvSpec {
            partial_messages: true,
            ..spec("implement")
        })
        .unwrap();
        let mut without = live.clone();
        without.retain(|a| a != "--include-partial-messages");
        assert_eq!(without, plain, "the flag is the only difference");
        let at = live.iter().position(|a| a == "--include-partial-messages").unwrap();
        assert_eq!(live[at - 1], "--verbose");
        let evidence = build(&ArgvSpec {
            partial_messages: true,
            ..spec("evidence_answer")
        })
        .unwrap();
        assert_eq!(evidence, build(&spec("evidence_answer")).unwrap());
    }

    #[test]
    fn permission_prompts_go_to_kordlet_only_for_a_writing_stream_json_stage() {
        // A session id, assembled so the source holds no UUID-shaped literal.
        let sid = ["0c0c0c0c", "0c0c", "4c0c", "8c0c", "0c0c0c0c0c0c"].join("-");
        let spec = |stage: &'static str, transport: Transport| ArgvSpec {
            stage,
            sandbox: SandboxMode::WorkspaceWrite,
            layer: SandboxLayer::ProviderTool,
            transport,
            model: None,
            effort: None,
            resume: None,
            session_id: Some(sid.as_str()),
            schema: None,
            args: &[],
            title: None,
            names_sessions: false,
            inherit_permission: false,
            permission_prompts: true,
            partial_messages: false,
            machine_bypass: false,
            computer_use: false,
            screen_off_flags: &SCREEN_OFF,
            level_args: &[],
            subagents: true,
            kordlet_mcp: None,
        };
        let has = |argv: &[String]| argv.windows(2).any(|w| w == ["--permission-prompt-tool", "stdio"]);
        assert!(has(&build(&spec("implement", Transport::StreamJson)).unwrap()));
        assert!(
            !has(&build(&spec("implement", Transport::Exec)).unwrap()),
            "no stdin to answer on"
        );
        assert!(
            !has(&build(&spec("review", Transport::Exec)).unwrap()),
            "a read-only stage"
        );
    }

    // SCREEN-GUARD-01: every session turns Claude in Chrome off (`--no-chrome`, once) unless it was granted computer use
    // and holds the screen lease: a writing stage over either transport, a resumed turn and each read-only stage. A
    // context-only answer and a brainstorm keep it in their hardened flags whatever the grant, never twice.
    #[test]
    fn every_session_turns_chrome_off_unless_granted() {
        let sid = ["0c0c0c0c", "0c0c", "4c0c", "8c0c", "0c0c0c0c0c0c"].join("-");
        let chrome = |argv: &[String]| argv.iter().filter(|a| *a == "--no-chrome").count();
        let variants: Vec<ArgvSpec<'_>> = vec![
            spec("implement"),
            ArgvSpec {
                transport: Transport::StreamJson,
                session_id: Some(sid.as_str()),
                ..spec("implement")
            },
            ArgvSpec {
                resume: Some("abc"),
                ..spec("implement")
            },
            spec("plan"),
            spec("review"),
            spec("answer"),
            spec("test"),
            spec("capture"),
        ];
        for s in variants {
            let off = build(&s).unwrap();
            assert_eq!(chrome(&off), 1, "{} {:?}", s.stage, s.transport);
            let on = build(&ArgvSpec {
                computer_use: true,
                ..s.clone()
            })
            .unwrap();
            assert_eq!(chrome(&on), 0, "{}", s.stage);
            let mut without = off.clone();
            without.retain(|a| a != "--no-chrome");
            assert_eq!(without, on, "{}: the flag is the only difference", s.stage);
        }
        for stage in ["evidence_answer", "brainstorm"] {
            for computer_use in [false, true] {
                let argv = build(&ArgvSpec {
                    computer_use,
                    ..spec(stage)
                })
                .unwrap();
                assert_eq!(chrome(&argv), 1, "{stage} {computer_use}");
            }
        }
        assert_eq!(*SCREEN_OFF, ["--no-chrome"], "the flag is the spec's data");
    }

    // An enrollment cannot turn screen or browser control back on: not Claude's `--chrome`, not Codex's feature switch
    // or a plugin or computer-use override in any spelling. Switching it off stays allowed.
    #[test]
    fn enrollment_arguments_cannot_turn_screen_control_on() {
        for bad in [
            "--enable",
            "--enable=computer_use",
            "--chrome",
            "computer_use",
            "computer-use@openai-bundled",
            "plugins.browser@openai-bundled.enabled=true",
            "--Enable",
        ] {
            let args = [bad.to_string()];
            let refused = check_enrollment_args(&args).expect_err(bad);
            assert!(refused.0.contains("screen"), "{bad}: {}", refused.0);
            assert!(!refused.0.contains(bad), "the reason never repeats the argument");
            assert!(
                build(&ArgvSpec {
                    args: &args,
                    ..spec("implement")
                })
                .is_err(),
                "{bad}"
            );
        }
        assert!(check_enrollment_args(&["--enable".into(), "shell_tool".into()]).is_err());
        for fine in ["--no-chrome", "--max-turns", "--profile", "--verbose"] {
            assert!(check_enrollment_args(&[fine.to_string()]).is_ok(), "{fine}");
        }
    }

    // COMPUTER-USE-REQUEST-01: a browser request starts Claude with `--chrome` and nothing turning it off; a request for
    // a level Claude does not have (desktop) keeps Chrome off; no request keeps today's flags.
    #[test]
    fn a_requested_level_turns_claude_in_chrome_on_only_for_a_browser_request() {
        use kordlet_types::link::ComputerUseLevel;
        let cu = crate::registry::claude_code().computer_use;
        let browser = cu.session_args(ComputerUseLevel::Browser);
        let desktop = cu.session_args(ComputerUseLevel::Desktop);
        let count = |argv: &[String], flag: &str| argv.iter().filter(|a| *a == flag).count();
        for stage in ["implement", "plan", "review"] {
            let on = build(&ArgvSpec {
                computer_use: true,
                level_args: &browser,
                ..spec(stage)
            })
            .unwrap();
            assert_eq!(
                (count(&on, "--chrome"), count(&on, "--no-chrome")),
                (1, 0),
                "{stage}: {on:?}"
            );
            let off = build(&ArgvSpec {
                computer_use: true,
                level_args: &desktop,
                ..spec(stage)
            })
            .unwrap();
            assert_eq!(
                (count(&off, "--chrome"), count(&off, "--no-chrome")),
                (0, 1),
                "{stage}: {off:?}"
            );
            let ungranted = build(&ArgvSpec {
                level_args: &browser,
                ..spec(stage)
            })
            .unwrap();
            assert_eq!(ungranted, build(&spec(stage)).unwrap(), "{stage}");
        }
        for stage in ["evidence_answer", "brainstorm"] {
            let argv = build(&ArgvSpec {
                computer_use: true,
                level_args: &browser,
                ..spec(stage)
            })
            .unwrap();
            assert_eq!(
                (count(&argv, "--chrome"), count(&argv, "--no-chrome")),
                (0, 1),
                "{stage}"
            );
        }
    }
}
