//! The argv of one Codex session (`swarmhub/adapters.py:250-321`).
//!
//! `codex exec` takes everything it needs as flags; every managed option stays on the parent `exec` command because
//! `exec resume` rejects `--sandbox`, `-C` and `--color` after the subcommand. The app-server takes its sandbox,
//! approvals, model and effort as thread and turn parameters, so its argv is only the subcommand.
//!
//! The sandbox layer decides who confines the tools: with `provider_tool` Codex's own sandbox does (`--sandbox`),
//! with `kordlet_os` Kordlet's profile does and Codex's sandbox is switched off for this session
//! (`--dangerously-bypass-approvals-and-sandbox`, which is safe only because the profile wraps the process).
//!
//! Screen control is off in every session, exec turns and the app-server alike, unless the session was granted
//! computer use and holds the screen lease: `--disable` for each screen feature the CLI knows and `-c
//! plugins.<id>.enabled=false` for each screen plugin ([`screen_off`]). They follow the subcommand: the CLI takes
//! both there as it takes them before it, and Kordlet's own readers find the subcommand first.
//!
//! COMPUTER-USE-REQUEST-01: a session granted computer use for a request turns on only the requested level and passes
//! every other level's off flags ([`level_flags`], from `crate::registry::ComputerUseSpec::session_args`), in the same
//! place.

use std::path::Path;

use kordlet_proc::sandbox::profile::SandboxLayer;

use crate::claude::argv::{ArgvError, check_enrollment_args, effective_mode, read_only_stage, session_mode};
use crate::contract::SandboxMode;
use crate::registry::CliSpec;

/// What the exec argv is built from.
#[derive(Debug, Clone)]
pub struct ExecArgv<'a> {
    pub cli: &'a CliSpec,
    pub stage: &'a str,
    pub sandbox: SandboxMode,
    pub layer: SandboxLayer,
    pub cwd: &'a Path,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    /// A provider session to continue (steerable stages only).
    pub resume: Option<&'a str>,
    /// The enrollment's extra arguments.
    pub args: &'a [String],
    /// The machine runs in bypass mode (RUN-MODE-01, [`mode_on`]).
    pub machine_bypass: bool,
    /// The session was granted computer use and holds the screen lease (`SessionSpec::computer_use`): screen control
    /// stays on. Otherwise [`screen_off`]'s flags are added.
    pub computer_use: bool,
    /// The screen features the installed CLI knows (`crate::probe::screen_features`); `None` takes every screen
    /// feature of the spec, which fails closed.
    pub screen_features: Option<&'a [String]>,
    /// COMPUTER-USE-REQUEST-01: the flags of the requested level (`ComputerUseSpec::session_args`), passed only with
    /// `computer_use`; empty for a grant without a request (the owner's live check).
    pub level_args: &'a [String],
    /// IDEAS-01: the step may use Codex's own subagents (`SessionSpec::subagents_on`).
    pub subagents: bool,
    /// The multi-agent features of [`SUBAGENT_FEATURES`] the installed CLI lists (`crate::probe::listed_features`);
    /// empty when none is listed or the listing could not be read, which passes no multi-agent flag.
    pub subagent_features: &'a [String],
    /// AGENT-KORDLET-01: the session's relay URL (`SessionSpec::kordlet_mcp_url`): a plan, implementation or review
    /// gets Kordlet's MCP server ([`kordlet_mcp_flags`]); `None` leaves the argv as it was.
    pub kordlet_mcp: Option<&'a str>,
}

/// AGENT-KORDLET-01: the configuration that gives a session Kordlet's MCP server: one streamable HTTP server named
/// `kordlet` at the session's loopback relay, whose bearer Codex reads from the session's environment
/// (`bearer_token_env_var`, never in the argv), with room for a bounded wait (a tool call may take a minute). Nothing
/// for another stage or a URL that is not a loopback relay's.
pub fn kordlet_mcp_flags(stage: &str, url: Option<&str>) -> Vec<String> {
    let Some(url) =
        url.filter(|u| crate::contract::KORDLET_MCP_STAGES.contains(&stage) && crate::contract::loopback_url(u))
    else {
        return Vec::new();
    };
    vec![
        "-c".into(),
        format!(
            "mcp_servers.{}={{url={},bearer_token_env_var={},tool_timeout_sec=120}}",
            crate::contract::KORDLET_MCP_SERVER,
            serde_json::Value::String(url.to_string()),
            serde_json::Value::String(crate::contract::KORDLET_MCP_TOKEN_ENV.to_string()),
        ),
    ]
}

/// Codex's own multi-agent features, the preferred first: `multi_agent_v2` (stable in 0.176.0) and the older
/// `multi_agent`.
pub const SUBAGENT_FEATURES: [&str; 2] = ["multi_agent_v2", "multi_agent"];

/// IDEAS-01: the flags that give a session Codex's own subagents or take them away, each only for a feature the
/// installed CLI lists (`listed`). On: `--enable` the first listed of [`SUBAGENT_FEATURES`]. Off: `--disable` each
/// listed one that `already` does not disable (an isolated stage's feature set). Subagents run in the session's
/// sandbox, so a read-only stage's subagents are read-only too.
pub fn subagent_flags(on: bool, listed: &[String], already: &[String]) -> Vec<String> {
    let mut flags = Vec::new();
    if on {
        if let Some(feature) = SUBAGENT_FEATURES.iter().find(|f| listed.iter().any(|l| l == *f)) {
            flags.extend(["--enable".to_string(), (*feature).to_string()]);
        }
        return flags;
    }
    for feature in SUBAGENT_FEATURES {
        if listed.iter().any(|l| l == feature) && !already.iter().any(|a| a == feature) {
            flags.extend(["--disable".to_string(), feature.to_string()]);
        }
    }
    flags
}

/// The sandbox mode a session of `stage` really runs in (a read-only stage stays read-only).
pub fn mode(stage: &str, requested: SandboxMode) -> SandboxMode {
    effective_mode(stage, requested)
}

/// [`mode`] on a machine whose owner chose its run mode: on a bypass machine a session asked to run unconfined does, a
/// read-only stage included (`crate::claude::argv::session_mode`).
pub fn mode_on(stage: &str, requested: SandboxMode, machine_bypass: bool) -> SandboxMode {
    session_mode(stage, requested, machine_bypass)
}

/// The flags that keep screen control off in a session not granted computer use: `--disable <feature>` for each
/// screen feature of `known` (every one of the spec's when `None`) that `already` does not disable, then `-c
/// plugins.<id>.enabled=false` for each screen plugin, the bare dotted key (Codex 0.176.0 silently ignores the quoted
/// form `plugins."<id>".enabled`). Empty for a session granted computer use.
pub fn screen_off(cli: &CliSpec, computer_use: bool, known: Option<&[String]>, already: &[String]) -> Vec<String> {
    if computer_use {
        return Vec::new();
    }
    let features = known.unwrap_or(&cli.screen_features);
    let mut flags = Vec::new();
    for feature in cli.screen_features.iter().filter(|f| features.contains(f)) {
        if !already.contains(feature) {
            flags.extend(["--disable".to_string(), feature.clone()]);
        }
    }
    for plugin in &cli.screen_plugins {
        flags.extend(["-c".to_string(), format!("plugins.{plugin}.enabled=false")]);
    }
    flags
}

/// COMPUTER-USE-REQUEST-01: the flags of a requested level in a session granted computer use: `level_args` as they
/// are, but an off pair (`--disable <feature>`) for one of the spec's screen features the installed CLI does not list
/// (`known`), which it would refuse to start on. Other known screen features and plugins are disabled; only the
/// desktop level retains its checked computer-use plugin. Empty without `computer_use` or a structured level.
pub fn level_flags(cli: &CliSpec, computer_use: bool, level_args: &[String], known: Option<&[String]>) -> Vec<String> {
    if !computer_use || level_args.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < level_args.len() {
        if level_args[i] == "--disable"
            && let (Some(feature), Some(known)) = (level_args.get(i + 1), known)
            && cli.screen_features.contains(feature)
            && !known.contains(feature)
        {
            i += 2;
            continue;
        }
        out.push(level_args[i].clone());
        i += 1;
    }
    let enabled = |feature: &str| level_args.windows(2).any(|p| p[0] == "--enable" && p[1] == feature);
    for feature in known.unwrap_or(&cli.screen_features) {
        if cli.screen_features.contains(feature)
            && !enabled(feature)
            && !out.windows(2).any(|p| p[0] == "--disable" && p[1] == *feature)
        {
            out.extend(["--disable".into(), feature.clone()]);
        }
    }
    // The pinned desktop check requires this plugin installed and enabled. Unified computer use includes desktop
    // access, so browser-only requests must keep it off along with the other unrequested screen plugins.
    for plugin in &cli.screen_plugins {
        if enabled("computer_use") && plugin == "computer-use@openai-bundled" {
            continue;
        }
        out.extend(["-c".into(), format!("plugins.{plugin}.enabled=false")]);
    }
    out
}

/// The flags that follow the program for the app-server transport: the subcommand, then [`screen_off`]'s flags, or a
/// granted session's [`level_flags`], then the session's [`subagent_flags`]. The app-server takes its sandbox,
/// approvals, model and effort as thread and turn parameters.
pub fn app_server(
    cli: &CliSpec,
    computer_use: bool,
    screen_features: Option<&[String]>,
    level_args: &[String],
    subagents: &[String],
) -> Vec<String> {
    let mut argv = vec!["app-server".to_string()];
    argv.extend(screen_off(cli, computer_use, screen_features, &[]));
    argv.extend(level_flags(cli, computer_use, level_args, screen_features));
    argv.extend(subagents.iter().cloned());
    argv
}

/// The flags that follow the program for one `codex exec` turn, in v1's order.
pub fn exec(spec: &ExecArgv<'_>) -> Result<Vec<String>, ArgvError> {
    let stage = spec.stage;
    check_enrollment_args(spec.args)?;
    if let Some(resume) = spec.resume
        && (!crate::steer::STEERABLE_STAGES.contains(&stage) || !crate::session_links::valid_session_id(resume))
    {
        return Err(ArgvError(
            "Only a provider session of a steerable stage can be resumed".into(),
        ));
    }
    let evidence = stage == "evidence_answer";
    // A model call's workspace session (`kordlet_types::model_call`) keeps its tools but nothing of the owner's
    // configuration, no execution rules and no saved session: a brainstorm's features off, a context-only answer's
    // flags, in a workspace-write sandbox of its private directory that writes no temporary directory.
    let model_call = stage == kordlet_types::model_call::STAGE;
    let brainstorm = stage == "brainstorm" || model_call;
    if brainstorm && !spec.args.is_empty() {
        return Err(ArgvError(
            "Brainstorm isolation does not accept additional harness arguments".into(),
        ));
    }
    let mode = mode_on(stage, spec.sandbox, spec.machine_bypass);
    let mut argv: Vec<String> = ["exec", "--json", "--color", "never", "--skip-git-repo-check"]
        .map(String::from)
        .to_vec();
    if mode == SandboxMode::Bypass || spec.layer == SandboxLayer::KordletOs {
        argv.push("--dangerously-bypass-approvals-and-sandbox".into());
    } else {
        let sandbox = if mode == SandboxMode::ReadOnly {
            "read-only"
        } else {
            "workspace-write"
        };
        argv.extend([
            "--sandbox".into(),
            sandbox.into(),
            "-c".into(),
            "approval_policy=\"never\"".into(),
        ]);
    }
    argv.extend(["-C".into(), spec.cwd.to_string_lossy().into_owned()]);
    let stage_features: &[String] = if evidence {
        &spec.cli.evidence_features
    } else if brainstorm {
        &spec.cli.brainstorm_features
    } else {
        &[]
    };
    if evidence || brainstorm {
        if evidence || model_call {
            argv.extend(
                [
                    "--ignore-user-config",
                    "--ignore-rules",
                    "--ephemeral",
                    "--strict-config",
                ]
                .map(String::from),
            );
        } else {
            argv.extend(["--ignore-user-config", "--strict-config"].map(String::from));
        }
        for feature in stage_features {
            argv.extend(["--disable".into(), feature.clone()]);
        }
        argv.extend(
            [
                "-c",
                "mcp_servers={}",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                "skills.bundled.enabled=false",
                "-c",
                "skills.include_instructions=false",
            ]
            .map(String::from),
        );
        if model_call {
            argv.extend(
                [
                    "-c",
                    "sandbox_workspace_write.exclude_slash_tmp=true",
                    "-c",
                    "sandbox_workspace_write.exclude_tmpdir_env_var=true",
                ]
                .map(String::from),
            );
        }
    }
    // Every stage, a context-only answer and a brainstorm included: their own feature sets already disable the screen
    // features, which are not disabled twice.
    argv.extend(screen_off(
        spec.cli,
        spec.computer_use,
        spec.screen_features,
        stage_features,
    ));
    // COMPUTER-USE-REQUEST-01: a granted session's requested level; never in an isolated stage, whose own feature sets
    // keep screen control off.
    if !(evidence || brainstorm) {
        argv.extend(level_flags(
            spec.cli,
            spec.computer_use,
            spec.level_args,
            spec.screen_features,
        ));
    }
    // IDEAS-01: the step's subagents; an isolated stage never has them, whatever the step says.
    argv.extend(subagent_flags(
        spec.subagents && !(evidence || brainstorm),
        spec.subagent_features,
        stage_features,
    ));
    // AGENT-KORDLET-01: an isolated stage keeps no MCP server at all, whatever it was given.
    if !(evidence || brainstorm) {
        argv.extend(kordlet_mcp_flags(stage, spec.kordlet_mcp));
    }
    if let Some(model) = spec.model.filter(|m| !m.is_empty()) {
        argv.extend(["--model".into(), model.to_string()]);
    }
    if let Some(effort) = spec.effort.filter(|e| !e.is_empty()) {
        argv.extend([
            "-c".into(),
            format!(
                "model_reasoning_effort={}",
                serde_json::Value::String(effort.to_string())
            ),
        ]);
    }
    argv.extend(spec.args.iter().cloned());
    match spec.resume {
        Some(resume) => argv.extend(["resume".into(), resume.to_string(), "-".into()]),
        None => argv.push("-".into()),
    }
    Ok(argv)
}

/// The sandbox policy name of an app-server `thread/start` for a session mode.
pub fn app_server_sandbox(mode: SandboxMode, layer: SandboxLayer) -> &'static str {
    if mode == SandboxMode::Bypass || layer == SandboxLayer::KordletOs {
        "danger-full-access"
    } else if mode == SandboxMode::ReadOnly {
        "read-only"
    } else {
        "workspace-write"
    }
}

/// Whether a stage's tools are limited to reading.
pub fn read_only(stage: &str) -> bool {
    read_only_stage(stage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::codex;

    fn argv(stage: &str, f: impl FnOnce(&mut ExecArgv<'_>)) -> Vec<String> {
        let spec = codex();
        let cli = spec.cli.as_ref().unwrap();
        let mut a = ExecArgv {
            cli,
            stage,
            sandbox: SandboxMode::WorkspaceWrite,
            layer: SandboxLayer::ProviderTool,
            cwd: Path::new("/work"),
            model: None,
            effort: None,
            resume: None,
            args: &[],
            machine_bypass: false,
            computer_use: false,
            screen_features: None,
            level_args: &[],
            subagents: true,
            subagent_features: &[],
            kordlet_mcp: None,
        };
        f(&mut a);
        exec(&a).unwrap()
    }

    // RUN-MODE-01: on a machine in bypass mode a plan or review the worker runs unconfined bypasses Codex's approvals and
    // sandbox; elsewhere it stays in the read-only sandbox, and a context-only answer never bypasses anything.
    // AGENT-KORDLET-01: with a relay a plan, implementation or review gets one streamable HTTP server named kordlet
    // whose bearer comes from the environment, on both transports; without one the argv is unchanged, and a
    // context-only answer, a brainstorm, a model call or a follow-up answer never gets it.
    #[test]
    fn a_card_session_gets_kordlets_server_only_with_a_relay_and_never_in_an_answer() {
        let url = "http://127.0.0.1:41234/mcp";
        let expected = vec![
            "-c".to_string(),
            "mcp_servers.kordlet={url=\"http://127.0.0.1:41234/mcp\",bearer_token_env_var=\"KORDLET_MCP_TOKEN\",tool_timeout_sec=120}"
                .to_string(),
        ];
        for stage in ["plan", "implement", "review"] {
            let on = argv(stage, |a| a.kordlet_mcp = Some(url));
            let off = argv(stage, |_| {});
            let at = on.windows(2).position(|w| w == expected.as_slice()).expect(stage);
            let mut without = on.clone();
            without.drain(at..at + 2);
            assert_eq!(without, off, "{stage}: the rest of the argv is unchanged");
            assert!(!off.iter().any(|a| a.contains("kordlet")), "{stage}");
            assert_eq!(kordlet_mcp_flags(stage, Some(url)), expected);
        }
        for stage in [
            "evidence_answer",
            "brainstorm",
            kordlet_types::model_call::STAGE,
            "answer",
        ] {
            let on = argv(stage, |a| a.kordlet_mcp = Some(url));
            assert!(
                !on.iter().any(|a| a.contains("kordlet") || a.contains("KORDLET")),
                "{stage}: {on:?}"
            );
        }
        for bad in [
            "https://controller.example/api/v2/mcp",
            "http://192.0.2.1:1/mcp",
            "http://localhost:1/mcp",
        ] {
            assert!(kordlet_mcp_flags("implement", Some(bad)).is_empty(), "{bad}");
        }
    }

    #[test]
    fn a_bypass_machine_runs_read_only_stages_without_the_codex_sandbox() {
        let danger = "--dangerously-bypass-approvals-and-sandbox".to_string();
        for stage in ["plan", "review"] {
            let bypass = argv(stage, |a| {
                a.sandbox = SandboxMode::Bypass;
                a.layer = SandboxLayer::None;
                a.machine_bypass = true;
            });
            assert!(bypass.contains(&danger), "{stage}");
            assert!(!bypass.iter().any(|a| a == "read-only"), "{stage}");
            let system = argv(stage, |a| a.sandbox = SandboxMode::Bypass);
            assert!(system.windows(2).any(|w| w == ["--sandbox", "read-only"]), "{stage}");
        }
        let evidence = argv("evidence_answer", |a| {
            a.sandbox = SandboxMode::Bypass;
            a.machine_bypass = true;
        });
        assert!(!evidence.contains(&danger));
        assert_eq!(
            app_server_sandbox(mode_on("plan", SandboxMode::Bypass, true), SandboxLayer::None),
            "danger-full-access"
        );
    }

    #[test]
    fn a_context_only_answer_disables_every_execution_integration() {
        let a = argv("evidence_answer", |a| a.sandbox = SandboxMode::Bypass);
        for flag in [
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "--strict-config",
        ] {
            assert!(a.contains(&flag.to_string()), "{flag}");
        }
        let spec = codex();
        for feature in &spec.cli.as_ref().unwrap().evidence_features {
            assert!(
                a.windows(2).any(|w| w[0] == "--disable" && &w[1] == feature),
                "{feature}"
            );
        }
        assert!(
            a.windows(2).any(|w| w == ["--sandbox", "read-only"]),
            "a read-only stage ignores the bypass"
        );
        assert!(a.contains(&"mcp_servers={}".to_string()) && a.contains(&"web_search=\"disabled\"".to_string()));
        assert_eq!(a.last().map(String::as_str), Some("-"));
    }

    // A model call's workspace session writes its own directory with its tools on, and nothing of the owner's
    // configuration: no user config, no MCP servers, no web search, the brainstorm features off.
    #[test]
    fn a_model_call_workspace_is_isolated_and_writes_only_its_directory() {
        let a = argv(kordlet_types::model_call::STAGE, |_| {});
        assert!(a.windows(2).any(|w| w == ["--sandbox", "workspace-write"]), "{a:?}");
        for flag in [
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "--strict-config",
            "mcp_servers={}",
            "web_search=\"disabled\"",
            "sandbox_workspace_write.exclude_slash_tmp=true",
            "sandbox_workspace_write.exclude_tmpdir_env_var=true",
        ] {
            assert!(a.contains(&flag.to_string()), "{flag}");
        }
        let spec = codex();
        for feature in &spec.cli.as_ref().unwrap().brainstorm_features {
            assert!(
                a.windows(2).any(|w| w[0] == "--disable" && &w[1] == feature),
                "{feature}"
            );
        }
        assert!(
            !a.windows(2).any(|w| w == ["--disable", "shell_tool"]),
            "it reads its files with its tools"
        );
        let cli = spec.cli.as_ref().unwrap();
        let extra = ["--foo".to_string()];
        let refused = exec(&ExecArgv {
            cli,
            stage: kordlet_types::model_call::STAGE,
            sandbox: SandboxMode::WorkspaceWrite,
            layer: SandboxLayer::ProviderTool,
            cwd: Path::new("/work"),
            model: None,
            effort: None,
            resume: None,
            args: &extra,
            machine_bypass: false,
            computer_use: false,
            screen_features: None,
            level_args: &[],
            subagents: true,
            subagent_features: &[],
            kordlet_mcp: None,
        });
        assert!(refused.is_err());
    }

    #[test]
    fn resume_keeps_every_managed_option_on_the_parent_command() {
        let a = argv("implement", |a| {
            a.resume = Some("thread-1");
            a.model = Some("m");
            a.effort = Some("high");
        });
        let pos = a.iter().position(|x| x == "resume").unwrap();
        assert_eq!(&a[pos..], ["resume", "thread-1", "-"]);
        assert!(a[..pos].windows(2).any(|w| w == ["--sandbox", "workspace-write"]));
        assert!(a[..pos].windows(2).any(|w| w == ["-C", "/work"]));
        assert!(
            a[..pos]
                .windows(2)
                .any(|w| w == ["-c", "model_reasoning_effort=\"high\""])
        );
    }

    #[test]
    fn the_layer_decides_who_confines_the_tools() {
        let provider = argv("implement", |_| {});
        assert!(provider.contains(&"--sandbox".to_string()));
        let os = argv("implement", |a| a.layer = SandboxLayer::KordletOs);
        assert!(os.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(!os.contains(&"--sandbox".to_string()));
        assert_eq!(
            app_server_sandbox(SandboxMode::WorkspaceWrite, SandboxLayer::ProviderTool),
            "workspace-write"
        );
        assert_eq!(
            app_server_sandbox(SandboxMode::ReadOnly, SandboxLayer::KordletOs),
            "danger-full-access"
        );
    }

    /// The pairs that keep screen control off, in the order [`screen_off`] writes them, for every screen feature.
    fn screen_pairs() -> Vec<[String; 2]> {
        let spec = codex();
        let cli = spec.cli.unwrap();
        let mut pairs: Vec<[String; 2]> = cli
            .screen_features
            .iter()
            .map(|f| ["--disable".to_string(), f.clone()])
            .collect();
        pairs.extend(
            cli.screen_plugins
                .iter()
                .map(|p| ["-c".to_string(), format!("plugins.{p}.enabled=false")]),
        );
        pairs
    }

    fn count(argv: &[String], pair: &[String; 2]) -> usize {
        argv.windows(2).filter(|w| w == pair).count()
    }

    // SCREEN-GUARD-01: every coding stage, a resumed turn included, starts with each screen feature disabled and each
    // screen plugin off, before the prompt and the resume; a session granted computer use (and holding the screen lease)
    // gets exactly the same argv without them.
    #[test]
    fn every_coding_stage_and_resume_switch_screen_control_off_unless_granted() {
        let pairs = screen_pairs();
        assert_eq!(pairs.len(), 7, "three features and four plugins");
        for stage in ["implement", "plan", "review", "answer", "test", "capture"] {
            for resume in [None, Some("thread-1")] {
                if resume.is_some() && !crate::steer::STEERABLE_STAGES.contains(&stage) {
                    continue;
                }
                let off = argv(stage, |a| a.resume = resume);
                let end = off.iter().position(|a| a == "resume" || a == "-").unwrap();
                for pair in &pairs {
                    assert_eq!(count(&off[..end], pair), 1, "{stage} {resume:?} {pair:?}");
                }
                let on = argv(stage, |a| {
                    a.resume = resume;
                    a.computer_use = true;
                });
                for pair in &pairs {
                    assert_eq!(count(&on, pair), 0, "{stage} {resume:?} {pair:?}");
                }
                let mut stripped = off.clone();
                for pair in &pairs {
                    let at = stripped.windows(2).position(|w| w == pair).unwrap();
                    stripped.drain(at..at + 2);
                }
                assert_eq!(
                    stripped, on,
                    "{stage} {resume:?}: the screen flags are the only difference"
                );
            }
        }
    }

    // A context-only answer, a brainstorm and a model call disable the screen features through their own feature sets,
    // each once, granted or not; the screen plugins are off unless the session was granted computer use.
    #[test]
    fn the_isolated_stages_disable_each_screen_feature_once() {
        let spec = codex();
        let cli = spec.cli.as_ref().unwrap();
        for stage in ["evidence_answer", "brainstorm", kordlet_types::model_call::STAGE] {
            for computer_use in [false, true] {
                let a = argv(stage, |a| a.computer_use = computer_use);
                for feature in &cli.screen_features {
                    let pair = ["--disable".to_string(), feature.clone()];
                    assert_eq!(count(&a, &pair), 1, "{stage} {computer_use} {feature}");
                }
                for plugin in &cli.screen_plugins {
                    let pair = ["-c".to_string(), format!("plugins.{plugin}.enabled=false")];
                    assert_eq!(count(&a, &pair), usize::from(!computer_use), "{stage} {plugin}");
                }
                let mut disabled: Vec<&String> = a.windows(2).filter(|w| w[0] == "--disable").map(|w| &w[1]).collect();
                let all = disabled.len();
                disabled.sort();
                disabled.dedup();
                assert_eq!(disabled.len(), all, "{stage}: no feature is disabled twice");
            }
        }
    }

    // The installed CLI refuses a feature it does not know, so only the screen features its listing names are passed;
    // without a listing (`None`) every one is, and the plugins are off either way.
    #[test]
    fn only_the_screen_features_the_cli_lists_are_disabled() {
        let listed: &'static [String] = Box::leak(Box::new(["computer_use".to_string()]));
        let a = argv("implement", |a| a.screen_features = Some(listed));
        let disabled: Vec<&String> = a.windows(2).filter(|w| w[0] == "--disable").map(|w| &w[1]).collect();
        assert_eq!(disabled, ["computer_use"]);
        let none = argv("implement", |a| a.screen_features = Some(&[]));
        assert!(!none.iter().any(|x| x == "--disable"));
        assert_eq!(none.iter().filter(|x| x.starts_with("plugins.")).count(), 4);
        let all = argv("implement", |_| {});
        assert_eq!(all.iter().filter(|x| *x == "--disable").count(), 3);
    }

    // Codex 0.176.0 applies `-c plugins.computer-use@openai-bundled.enabled=false` and silently ignores the quoted
    // TOML key `plugins."computer-use@openai-bundled".enabled`: the override is the bare dotted key.
    #[test]
    fn the_plugin_override_is_the_bare_dotted_key() {
        let spec = codex();
        let cli = spec.cli.as_ref().unwrap();
        let flags = screen_off(cli, false, None, &[]);
        assert!(
            flags
                .windows(2)
                .any(|w| w == ["-c", "plugins.computer-use@openai-bundled.enabled=false"])
        );
        assert!(!flags.iter().any(|f| f.contains('"') || f.contains('\'')), "{flags:?}");
        assert!(cli.screen_plugins.contains(&"computer-use@openai-bundled".to_string()));
        assert!(screen_off(cli, true, None, &[]).is_empty());
    }

    // The app-server process takes the same screen-off flags after its subcommand; granted, it is the bare subcommand.
    #[test]
    fn the_app_server_starts_with_screen_control_off_unless_granted() {
        let spec = codex();
        let cli = spec.cli.as_ref().unwrap();
        let off = app_server(cli, false, None, &[], &[]);
        let mut expected = vec!["app-server".to_string()];
        expected.extend(screen_pairs().into_iter().flatten());
        assert_eq!(off, expected);
        assert_eq!(app_server(cli, true, None, &[], &[]), ["app-server"]);
        let listed = ["browser_use".to_string()];
        let filtered = app_server(cli, false, Some(&listed), &[], &[]);
        assert_eq!(&filtered[..3], ["app-server", "--disable", "browser_use"]);
        assert_eq!(filtered.iter().filter(|x| *x == "--disable").count(), 1);
    }

    // COMPUTER-USE-REQUEST-01: a browser request turns the browser on and keeps the desktop off; a desktop request the
    // reverse; every unrequested screen feature and plugin stays off. A session without a request keeps today's
    // off flags.
    #[test]
    fn a_requested_level_turns_on_only_that_level() {
        use kordlet_types::link::ComputerUseLevel;
        let spec = codex();
        // The argv helper's spec lives in it, so the flags it is handed live for the test.
        let browser: &'static [String] = spec.computer_use.session_args(ComputerUseLevel::Browser).leak();
        let desktop: &'static [String] = spec.computer_use.session_args(ComputerUseLevel::Desktop).leak();
        let pair = |a: &str, b: &str| [a.to_string(), b.to_string()];
        for stage in ["implement", "plan", "review"] {
            let b = argv(stage, |a| {
                a.computer_use = true;
                a.level_args = browser;
            });
            assert_eq!(count(&b, &pair("--enable", "browser_use")), 1, "{stage}: {b:?}");
            assert_eq!(count(&b, &pair("--disable", "computer_use")), 1, "{stage}: {b:?}");
            assert_eq!(count(&b, &pair("--enable", "computer_use")), 0);
            assert_eq!(count(&b, &pair("--disable", "browser_use")), 0);
            assert_eq!(count(&b, &pair("--disable", "in_app_browser")), 1);
            for plugin in &spec.cli.as_ref().unwrap().screen_plugins {
                assert_eq!(
                    count(&b, &pair("-c", &format!("plugins.{plugin}.enabled=false"))),
                    1,
                    "{plugin}: {b:?}"
                );
            }
            let d = argv(stage, |a| {
                a.computer_use = true;
                a.level_args = desktop;
            });
            assert_eq!(count(&d, &pair("--enable", "computer_use")), 1, "{stage}: {d:?}");
            assert_eq!(count(&d, &pair("--disable", "browser_use")), 1, "{stage}: {d:?}");
            assert_eq!(count(&d, &pair("--enable", "browser_use")), 0);
            assert_eq!(count(&d, &pair("--disable", "computer_use")), 0);
            assert_eq!(count(&d, &pair("--disable", "in_app_browser")), 1);
            for plugin in &spec.cli.as_ref().unwrap().screen_plugins {
                assert_eq!(
                    count(&d, &pair("-c", &format!("plugins.{plugin}.enabled=false"))),
                    usize::from(plugin != "computer-use@openai-bundled"),
                    "{plugin}: {d:?}"
                );
            }
            assert!(d.iter().position(|x| x == "--enable") < d.iter().position(|x| x == "-"));
            // Not granted, the level's flags are ignored and every screen pair is off, exactly as before.
            let off = argv(stage, |a| a.level_args = browser);
            assert_eq!(off, argv(stage, |_| {}), "{stage}");
            for p in screen_pairs() {
                assert_eq!(count(&off, &p), 1, "{stage} {p:?}");
            }
        }
        let cli = spec.cli.as_ref().unwrap();
        let mut expected = vec!["app-server".to_string()];
        expected.extend(browser.iter().cloned());
        expected.extend(["--disable".into(), "in_app_browser".into()]);
        for plugin in &cli.screen_plugins {
            expected.extend(["-c".into(), format!("plugins.{plugin}.enabled=false")]);
        }
        assert_eq!(app_server(cli, true, None, browser, &[]), expected);
        assert_eq!(
            app_server(cli, false, None, browser, &[]),
            app_server(cli, false, None, &[], &[])
        );
        // A CLI that does not list the other level's feature is not told to disable it.
        let listed = ["browser_use".to_string()];
        let filtered = app_server(cli, true, Some(&listed), browser, &[]);
        assert_eq!(&filtered[..3], ["app-server", "--enable", "browser_use"]);
        assert!(!filtered.iter().any(|a| a == "--disable"));
        for plugin in &cli.screen_plugins {
            assert_eq!(
                count(&filtered, &pair("-c", &format!("plugins.{plugin}.enabled=false"))),
                1
            );
        }
        // An isolated stage keeps its own feature sets and takes no level flag.
        let isolated = argv("evidence_answer", |a| {
            a.computer_use = true;
            a.level_args = browser;
        });
        assert_eq!(count(&isolated, &pair("--enable", "browser_use")), 0);
    }

    // IDEAS-01: a step that may use subagents turns on Codex's own multi-agent feature (the newest one the CLI lists);
    // one that may not turns off each listed one. An isolated stage never has them; an unlisted feature is never
    // named, since the CLI refuses to start on a feature it does not know.
    #[test]
    fn subagents_turn_on_the_listed_multi_agent_feature_and_never_reach_an_isolated_stage() {
        // The helper's argv borrows for the whole test: the listings live as long.
        let both: &'static [String] = Vec::leak(SUBAGENT_FEATURES.iter().map(|f| f.to_string()).collect());
        let old: &'static [String] = Vec::leak(vec!["multi_agent".to_string()]);
        let pairs = |a: &[String], flag: &str| -> Vec<String> {
            a.windows(2)
                .filter(|w| w[0] == flag && w[1].starts_with("multi_agent"))
                .map(|w| w[1].clone())
                .collect()
        };
        for stage in ["implement", "plan", "review", "answer"] {
            let on = argv(stage, |a| a.subagent_features = both);
            assert_eq!(pairs(&on, "--enable"), ["multi_agent_v2"], "{stage}");
            assert!(pairs(&on, "--disable").is_empty(), "{stage}");
            let older = argv(stage, |a| a.subagent_features = old);
            assert_eq!(pairs(&older, "--enable"), ["multi_agent"], "{stage}");
            let off = argv(stage, |a| {
                a.subagents = false;
                a.subagent_features = both;
            });
            assert_eq!(pairs(&off, "--disable"), ["multi_agent_v2", "multi_agent"], "{stage}");
            assert!(pairs(&off, "--enable").is_empty());
            let unknown = argv(stage, |a| a.subagents = false);
            assert!(pairs(&unknown, "--disable").is_empty() && pairs(&unknown, "--enable").is_empty());
        }
        for stage in ["evidence_answer", "brainstorm", kordlet_types::model_call::STAGE] {
            let a = argv(stage, |a| a.subagent_features = both);
            assert!(pairs(&a, "--enable").is_empty(), "{stage}");
            let disabled = pairs(&a, "--disable");
            assert_eq!(
                disabled.iter().filter(|f| *f == "multi_agent").count(),
                1,
                "{stage}: not twice"
            );
            assert!(disabled.contains(&"multi_agent_v2".to_string()), "{stage}");
        }
        let cli = codex().cli.unwrap();
        let flags = subagent_flags(true, both, &[]);
        assert_eq!(
            app_server(&cli, true, None, &[], &flags),
            ["app-server", "--enable", "multi_agent_v2"]
        );
    }
}
