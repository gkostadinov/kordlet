//! The argv of one Codex session (`swarmhub/adapters.py:250-321`).
//!
//! `codex exec` takes everything it needs as flags; every managed option stays on the parent `exec` command because
//! `exec resume` rejects `--sandbox`, `-C` and `--color` after the subcommand. The app-server takes its sandbox,
//! approvals, model and effort as thread and turn parameters, so its argv is only the subcommand.
//!
//! The sandbox layer decides who confines the tools: with `provider_tool` Codex's own sandbox does (`--sandbox`),
//! with `kordlet_os` Kordlet's profile does and Codex's sandbox is switched off for this session
//! (`--dangerously-bypass-approvals-and-sandbox`, which is safe only because the profile wraps the process).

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

/// The flags that follow the program for the app-server transport.
pub fn app_server() -> Vec<String> {
    vec!["app-server".into()]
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
        let features = if evidence {
            &spec.cli.evidence_features
        } else {
            &spec.cli.brainstorm_features
        };
        for feature in features {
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
        };
        f(&mut a);
        exec(&a).unwrap()
    }

    // RUN-MODE-01: on a machine in bypass mode a plan or review the worker runs unconfined bypasses Codex's approvals and
    // sandbox; elsewhere it stays in the read-only sandbox, and a context-only answer never bypasses anything.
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
}
