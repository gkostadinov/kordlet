//! The argv of one Claude Code session (`swarmhub/adapters.py:250-357`).
//!
//! Isolation flags (what a stage may touch) and policy flags (permission mode, model, effort) come from the stage and
//! the session spec; enrollment arguments are appended last and are refused when they could weaken either. The
//! sandbox layer decides who confines tool calls: with `provider_tool` the CLI's own sandbox does, with `kordlet_os`
//! Kordlet's profile does and the CLI's tool sandbox is switched off for this session only (a per-session flag; no
//! global configuration is touched).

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

/// Checks the enrollment's extra arguments (`build_command`'s `forbidden` list): an argv list of non-empty strings
/// without NUL, none of which overrides a managed setting. Single-dash option clusters (`-c`, `-m`, ...) are refused.
pub fn check_enrollment_args(args: &[String]) -> Result<(), ArgvError> {
    if args.iter().any(|a| a.is_empty() || a.contains('\0')) {
        return refuse("Harness args must be an argv list");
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
    let mode = effective_mode(stage, spec.sandbox);
    let mut argv: Vec<String> = vec!["-p".into()];
    if let Some(resume) = spec.resume {
        argv.extend(["--resume".into(), resume.to_string()]);
    }
    argv.extend(["--output-format".into(), "stream-json".into(), "--verbose".into()]);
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
    let hardened = ["--safe-mode", "--restricted", "--no-chrome", "--disable-slash-commands"];
    if stage == "evidence_answer" {
        argv.extend(["--tools".into(), String::new()]);
        argv.extend(isolated.map(String::from));
        argv.extend(hardened.map(String::from));
        argv.push("--no-session-persistence".into());
    } else if read_only_stage(stage) {
        argv.extend([
            "--tools".into(),
            "Read,Grep,Glob".into(),
            "--allowedTools".into(),
            "Read,Grep,Glob".into(),
        ]);
        let schema = spec.schema.map(|s| s.to_string());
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

    #[test]
    fn a_read_only_stage_stays_read_only_whatever_was_requested() {
        let schema = serde_json::json!({"type": "object"});
        for stage in ["plan", "review", "answer", "brainstorm"] {
            let mut s = spec(stage);
            s.schema = Some(&schema);
            let argv = build(&s).unwrap();
            assert!(argv.windows(2).any(|w| w == ["--permission-mode", "plan"]), "{stage}");
            assert!(argv.windows(2).any(|w| w == ["--tools", "Read,Grep,Glob"]), "{stage}");
        }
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
}
