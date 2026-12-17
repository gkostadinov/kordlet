//! The oh-my-pi driver of work package P9-04, driven through scripted processes and a fake `omp` that speaks the RPC
//! frames. No real `omp`, profile or model is touched.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use kordlet_exec::contract::{Executor, SandboxMode, SessionSpec};
use kordlet_exec::events::{EntryKind, ExecEvent};
use kordlet_exec::omp::rpc::{OmpOptions, OmpRpc};
use kordlet_exec::probe::{Env, ProbeRunner};
use kordlet_exec::registry::{Approvals, ExecutorConfig, Registry};
use kordlet_proc::run::{RunResult, Runner, Scripted, ScriptedRunner};
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_testkit::sut::test_grant;
use serde_json::json;

struct Version;

impl ProbeRunner for Version {
    fn output(&self, _binary: &Path, _args: &[&str]) -> Option<String> {
        Some("omp/18.19.0".into())
    }
}

/// A directory with an executable named `omp` in it (its content is never run by a scripted runner).
fn bin_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("omp");
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn options(bin: &Path, runner: Arc<dyn Runner>, approvals: Approvals) -> OmpOptions {
    let mut config = ExecutorConfig::new("omp");
    config.binary = Some(bin.join("omp").to_string_lossy().into_owned());
    config.approvals = approvals;
    let mut opts = OmpOptions::system(config, SandboxLayer::None, None);
    opts.env = Env {
        path: OsString::from(bin),
        home: None,
        os: std::env::consts::OS,
    };
    opts.probes = Arc::new(Version);
    opts.runner = runner;
    opts
}

fn scripted(frames: &[serde_json::Value], code: i32) -> Scripted {
    let mut text: String = frames.iter().map(|f| format!("{f}\n")).collect();
    if text.is_empty() {
        text.push('\n');
    }
    Scripted {
        stdout: text.into_bytes(),
        stderr: Vec::new(),
        result: RunResult {
            exit_code: Some(code),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        },
    }
}

async fn run_to_end(exec: &mut OmpRpc, spec: SessionSpec) -> Vec<ExecEvent> {
    let mut stream = exec.events();
    exec.start(&test_grant(), spec).await.expect("the session starts");
    let mut out = Vec::new();
    while let Some(event) = stream.recv().await {
        let terminal = event.is_terminal();
        out.push(event);
        if terminal {
            break;
        }
    }
    out
}

fn implement() -> SessionSpec {
    let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "Add the feature");
    spec.sandbox = SandboxMode::Bypass;
    spec
}

fn assistant(text: &str, stop: &str) -> serde_json::Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}], "stopReason": stop,
           "usage": {"input": 100, "output": 20, "cacheRead": 5, "cacheWrite": 0, "totalTokens": 125,
                     "cost": {"input": 0.001, "output": 0.002, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.003}}})
}

fn turn(text: &str) -> Vec<serde_json::Value> {
    vec![
        json!({"type": "ready", "protocolVersion": 2, "supportedProtocolVersions": [2]}),
        json!({"id": "kordlet-negotiate", "type": "response", "command": "negotiate_protocol", "success": true,
               "data": {"protocolVersion": 2}}),
        json!({"id": "kordlet-state", "type": "response", "command": "get_state", "success": true,
               "data": {"sessionId": "omp-session-1", "sessionFile": "/x/s.jsonl"}}),
        json!({"id": "kordlet-prompt", "type": "response", "command": "prompt", "success": true}),
        json!({"type": "agent_start"}),
        json!({"type": "message_start", "message": {"role": "assistant", "content": []}}),
        json!({"type": "message_update", "message": {"role": "assistant"},
               "assistantMessageEvent": {"type": "text_delta", "delta": "Working", "contentIndex": 0}}),
        json!({"type": "tool_execution_start", "toolCallId": "t1", "toolName": "bash", "args": {"command": "ls"}}),
        json!({"type": "tool_execution_end", "toolCallId": "t1", "toolName": "bash",
               "result": {"content": [{"type": "text", "text": "a.rs"}]}}),
        json!({"type": "some_future_event", "x": 1}),
        json!({"type": "message_end", "message": assistant(text, "stop")}),
        json!({"type": "agent_end", "messages": []}),
    ]
}

/// A clock whose continuous time moves 30 ms at every look, so every token of a scripted stream is due.
struct Ticking(std::sync::atomic::AtomicU64);

impl kordlet_types::Clock for Ticking {
    fn now(&self) -> kordlet_types::TsUs {
        kordlet_types::TsUs(1_700_000_000_000_000)
    }
    fn monotonic_us(&self) -> u64 {
        self.continuous_us()
    }
    fn continuous_us(&self) -> u64 {
        self.0.fetch_add(30_000, std::sync::atomic::Ordering::SeqCst) + 30_000
    }
}

// P5-06 review: with `TokenDeltas` the agent's tokens are published as whole redacted pieces up to a safe end, so a
// secret written across several tokens never shows in part, even with every token due on its own.
#[tokio::test]
async fn omp_token_deltas_never_publish_a_secret_split_across_tokens() {
    let bin = bin_dir();
    // Assembled, so the source holds no key-shaped literal.
    let secret = ["sk-ant", "api03", "abcdefghijklmnopqrstuvwxyz0123"].join("-");
    let mut frames = turn("Done");
    let at = frames.iter().position(|f| f["type"] == "message_update").unwrap();
    frames.remove(at);
    let tokens = [
        "The key is sk-",
        "ant-api03-abcdefgh",
        "ijklmnopqrstuvwxyz",
        "0123 and that is all ",
    ];
    for (n, token) in tokens.iter().enumerate() {
        frames.insert(
            at + n,
            json!({"type": "message_update", "message": {"role": "assistant"},
                   "assistantMessageEvent": {"type": "text_delta", "delta": token, "contentIndex": 0}}),
        );
    }
    let runner = Arc::new(ScriptedRunner::new([scripted(&frames, 0)]));
    let mut opts = options(bin.path(), runner, Approvals::Kordlet);
    opts.config.token_deltas = true;
    opts.clock = Arc::new(Ticking(std::sync::atomic::AtomicU64::new(0)));
    let mut exec = OmpRpc::new(opts);
    let events = run_to_end(&mut exec, implement()).await;
    let published: String = events
        .iter()
        .filter_map(|e| match e {
            ExecEvent::Delta(d) => Some(d.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(published, "The key is [redacted] and that is all ", "{events:?}");
    for part in tokens {
        let part = part.trim();
        if secret.contains(part) && part.len() > 3 {
            assert!(!published.contains(part), "{part}");
        }
    }
}

#[tokio::test]
async fn a_turn_maps_to_canonical_events_with_usage_and_the_session_id() {
    let bin = bin_dir();
    let runner = Arc::new(ScriptedRunner::new([scripted(&turn("Done: added it"), 0)]));
    let mut exec = OmpRpc::new(options(bin.path(), runner, Approvals::Kordlet));
    let events = run_to_end(&mut exec, implement()).await;
    assert!(matches!(events.first(), Some(ExecEvent::SessionStarted(s)) if s.provider.is_known()));
    assert!(
        !events.iter().any(|e| matches!(e, ExecEvent::Delta(_))),
        "without `TokenDeltas` no delta is published"
    );
    let tool = events.iter().rev().find_map(|e| match e {
        ExecEvent::Entry(en) if en.kind == EntryKind::Tool => Some(en.clone()),
        _ => None,
    });
    assert_eq!(tool.and_then(|t| t.output), Some("a.rs".into()));
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("no result: {events:?}");
    };
    assert_eq!(result.text, "Done: added it");
    assert_eq!(result.session_id.as_deref(), Some("omp-session-1"));
    assert_eq!(result.usage.fields["input_tokens"], 100.0);
    assert_eq!(result.usage.fields["total_cost_usd"], 0.003);
    assert!(events.iter().any(|e| matches!(e, ExecEvent::Usage(_))));
}

#[tokio::test]
async fn a_failed_model_call_is_a_failure_not_a_result() {
    let bin = bin_dir();
    let mut frames = turn("");
    let end = frames.len() - 2;
    frames[end] = json!({"type": "message_end", "message": {"role": "assistant", "content": [], "stopReason": "error",
        "errorMessage": "429 rate limit exceeded"}});
    let runner = Arc::new(ScriptedRunner::new([scripted(&frames, 0)]));
    let mut exec = OmpRpc::new(options(bin.path(), runner, Approvals::Kordlet));
    let events = run_to_end(&mut exec, implement()).await;
    assert!(matches!(events.last(), Some(ExecEvent::Failure(_))), "{events:?}");
}

fn with_dialog() -> Vec<serde_json::Value> {
    let mut frames = turn("Finished without it");
    frames.insert(
        6,
        json!({"type": "extension_ui_request", "id": "ui-1", "method": "confirm", "title": "Run git push?",
               "message": "The agent wants to push"}),
    );
    frames
}

#[tokio::test]
async fn with_kordlet_approvals_a_dialog_is_declined_and_shown_to_the_owner() {
    let bin = bin_dir();
    let runner = Arc::new(ScriptedRunner::new([scripted(&with_dialog(), 0)]));
    let mut exec = OmpRpc::new(options(bin.path(), runner, Approvals::Kordlet));
    let events = run_to_end(&mut exec, implement()).await;
    let asks: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ExecEvent::ApprovalRequest(r) => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(asks.len(), 1, "{events:?}");
    assert!(asks[0].title.contains("Run git push?"));
    assert!(matches!(events.last(), Some(ExecEvent::Result(_))));
}

#[tokio::test]
async fn with_external_approvals_kordlet_never_answers_or_records_an_approval() {
    let bin = bin_dir();
    let runner = Arc::new(ScriptedRunner::new([scripted(&with_dialog(), 0)]));
    let mut exec = OmpRpc::new(options(bin.path(), runner, Approvals::External));
    let events = run_to_end(&mut exec, implement()).await;
    assert!(
        !events.iter().any(|e| matches!(e, ExecEvent::ApprovalRequest(_))),
        "{events:?}"
    );
    let said: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            ExecEvent::Entry(en) => en.text.clone(),
            _ => None,
        })
        .collect();
    assert!(
        !said.iter().any(|t| {
            let t = t.to_lowercase();
            t.contains("approv") || t.contains("declin") || t.contains("dialog")
        }),
        "no word about an approval at all: {said:?}"
    );
}

#[tokio::test]
async fn a_refused_prompt_ends_the_session_with_its_reason_instead_of_waiting_for_the_deadline() {
    let bin = bin_dir();
    let frames = vec![
        json!({"type": "ready", "protocolVersion": 2}),
        json!({"id": "kordlet-prompt", "type": "response", "command": "prompt", "success": false,
               "error": "No model configured"}),
    ];
    let runner = Arc::new(ScriptedRunner::new([scripted(&frames, 0)]));
    let mut exec = OmpRpc::new(options(bin.path(), runner, Approvals::Kordlet));
    let mut spec = implement();
    spec.deadline = Some(std::time::Duration::from_secs(5));
    let started = std::time::Instant::now();
    let events = run_to_end(&mut exec, spec).await;
    assert!(matches!(events.last(), Some(ExecEvent::Failure(_))), "{events:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "ended at once, not at the deadline"
    );
}

#[tokio::test]
async fn refusals_are_decided_before_any_process_starts() {
    let bin = bin_dir();
    let runner = Arc::new(ScriptedRunner::new(Vec::<Scripted>::new()));
    let exec = OmpRpc::new(options(bin.path(), runner, Approvals::Kordlet));
    let mut write = implement();
    write.sandbox = SandboxMode::WorkspaceWrite;
    assert!(
        exec.refusal(&write).is_some(),
        "omp has no workspace sandbox of its own"
    );
    assert!(
        exec.refusal(&SessionSpec::new("deploy", std::env::temp_dir(), "x"))
            .is_some()
    );
    let mut bad = ExecutorConfig::new("omp");
    bad.args = vec!["--tools=bash".into()];
    assert!(exec.validate(&bad).is_err());
    let mut ok = ExecutorConfig::new("omp");
    ok.args = vec!["--profile=agent".into()];
    assert!(exec.validate(&ok).is_ok());
    assert_eq!(
        Registry::builtin().by_harness("omp").map(|s| s.id.as_str()),
        Some("omp")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_steer_reaches_the_running_turn_and_the_session_ends_when_input_closes() {
    use kordlet_exec::contract::{Delivery, TurnInput};
    use kordlet_exec::steer::SteerMode;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("omp");
    std::fs::write(
        &script,
        r#"#!/bin/sh
[ "$1" = "--version" ] && { echo "omp/18.19.0"; exit 0; }
while IFS= read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      echo '{"type":"agent_start"}'
      echo '{"type":"message_start","message":{"role":"assistant","content":[]}}';;
    *'"type":"steer"'*)
      echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done after steer"}],"stopReason":"stop","usage":{"input":1,"output":1}}}'
      echo '{"type":"agent_end","messages":[]}';;
    *'"type":"get_state"'*)
      echo '{"id":"kordlet-state","type":"response","command":"get_state","success":true,"data":{"sessionId":"fake-1"}}';;
  esac
done
exit 0
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = ExecutorConfig::new("omp");
    config.binary = Some(script.to_string_lossy().into_owned());
    let mut opts = OmpOptions::system(config, SandboxLayer::None, None);
    opts.env = Env {
        path: OsString::from(dir.path()),
        home: None,
        os: std::env::consts::OS,
    };
    opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
    let mut exec = OmpRpc::new(opts);
    let mut stream = exec.events();
    let handle = exec
        .start(&test_grant(), implement())
        .await
        .expect("the fake omp starts");
    assert_eq!(handle.transport, "rpc");
    assert!(handle.steerable && handle.persistent);
    let input = TurnInput {
        id: "s1".into(),
        text: "use the other approach".into(),
        mode: SteerMode::Queue,
    };
    let first = exec.send(input.clone()).await.unwrap();
    assert!(matches!(first.delivery, Delivery::Live | Delivery::Queued), "{first:?}");
    assert_eq!(exec.send(input).await.unwrap().delivery, Delivery::Duplicate);
    let mut events = Vec::new();
    while let Some(event) = stream.recv().await {
        let terminal = event.is_terminal();
        events.push(event);
        if terminal {
            break;
        }
    }
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("no result: {events:?}");
    };
    assert_eq!(result.text, "done after steer");
    assert_eq!(result.session_id.as_deref(), Some("fake-1"));
    let record = exec.close(kordlet_exec::contract::Close::Graceful).await;
    assert!(record.failure.is_none(), "{record:?}");
    assert_eq!(record.exit_code, Some(0));
}

/// Replays a scripted turn and records, as the process starts, the argv and what its `--config=` file holds.
struct SeesOverlay {
    inner: ScriptedRunner,
    seen: std::sync::Mutex<Vec<(Vec<String>, Option<String>)>>,
}

impl Runner for SeesOverlay {
    fn run(
        &self,
        cmd: &kordlet_proc::run::BoundedCommand,
        sink: &mut dyn kordlet_proc::run::OutputSink,
        cancel: &kordlet_proc::run::CancelToken,
    ) -> Result<RunResult, kordlet_proc::run::RunError> {
        let argv: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let overlay = argv
            .iter()
            .find_map(|a| a.strip_prefix("--config="))
            .and_then(|path| std::fs::read_to_string(path).ok());
        self.seen.lock().unwrap().push((argv, overlay));
        self.inner.run(cmd, sink, cancel)
    }
}

// SCREEN-GUARD-01: an omp session not granted computer use starts with a private settings overlay that turns its
// browser and computer control off, removed when the session ends; a session granted computer use (and holding the
// screen lease) loads none.
#[tokio::test]
async fn an_omp_session_starts_with_screen_control_off_unless_granted() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    for computer_use in [false, true] {
        let runner = Arc::new(SeesOverlay {
            inner: ScriptedRunner::new([scripted(&turn("Done"), 0)]),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let mut opts = options(bin.path(), runner.clone(), Approvals::Kordlet);
        opts.scratch = scratch.path().to_path_buf();
        let mut exec = OmpRpc::new(opts);
        let mut spec = implement();
        spec.computer_use = computer_use;
        let events = run_to_end(&mut exec, spec).await;
        assert!(matches!(events.last(), Some(ExecEvent::Result(_))), "{events:?}");
        let _ = exec.close(kordlet_exec::contract::Close::Graceful).await;
        let seen = runner.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        let (argv, overlay) = &seen[0];
        let configs: Vec<&String> = argv.iter().filter(|a| a.starts_with("--config")).collect();
        if computer_use {
            assert!(configs.is_empty(), "{argv:?}");
        } else {
            assert_eq!(configs.len(), 1, "{argv:?}");
            assert_eq!(
                overlay.as_deref(),
                Some("browser:\n  enabled: false\ncomputer:\n  enabled: false\n")
            );
            let path = Path::new(configs[0].strip_prefix("--config=").unwrap());
            assert!(path.starts_with(scratch.path()));
        }
        assert_eq!(
            std::fs::read_dir(scratch.path()).unwrap().count(),
            0,
            "the overlay's directory is gone when the session ends"
        );
    }
}

// IDEAS-01: a writing step that may not use subagents turns omp's off in its overlay, granted computer use or not;
// one that may keeps omp's own setting. A read-only step has no subagent tool and its transcript says so, once.
#[tokio::test]
async fn omp_subagents_follow_the_step_and_a_read_only_step_says_it_has_none() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let screen_off = "browser:\n  enabled: false\ncomputer:\n  enabled: false\n";
    let off = kordlet_exec::omp::frames::SUBAGENTS_OFF;
    for (stage, computer_use, subagents, overlay, note) in [
        ("implement", false, true, Some(screen_off.to_string()), false),
        ("implement", false, false, Some(format!("{screen_off}{off}")), false),
        ("implement", true, false, Some(off.to_string()), false),
        ("implement", true, true, None, false),
        ("review", false, true, Some(screen_off.to_string()), true),
        ("review", false, false, Some(screen_off.to_string()), false),
    ] {
        let runner = Arc::new(SeesOverlay {
            inner: ScriptedRunner::new([scripted(&turn("Done"), 0)]),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let mut opts = options(bin.path(), runner.clone(), Approvals::Kordlet);
        opts.scratch = scratch.path().to_path_buf();
        let mut exec = OmpRpc::new(opts);
        let mut spec = SessionSpec::new(stage, std::env::temp_dir(), "Add the feature");
        spec.sandbox = if stage == "review" {
            SandboxMode::ReadOnly
        } else {
            SandboxMode::Bypass
        };
        spec.computer_use = computer_use;
        spec.subagents = subagents;
        let events = run_to_end(&mut exec, spec).await;
        let _ = exec.close(kordlet_exec::contract::Close::Graceful).await;
        let case = format!("{stage} {computer_use} {subagents}");
        let seen = runner.seen.lock().unwrap().clone();
        assert_eq!(seen[0].1, overlay, "{case}");
        let notes: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ExecEvent::Entry(en) if en.id == "subagents" => en.text.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(notes.len(), usize::from(note), "{case}: {notes:?}");
        assert!(
            notes
                .iter()
                .all(|t| t.starts_with("This step runs without subagents: "))
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_steer_with_files_reaches_the_running_turn_as_text_with_the_file_list() {
    use kordlet_exec::contract::{Delivery, TurnInput};
    use kordlet_exec::steer::SteerMode;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("omp");
    let seen = dir.path().join("steer.json");
    let body = r#"#!/bin/sh
[ "$1" = "--version" ] && { echo "omp/18.19.0"; exit 0; }
while IFS= read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      echo '{"type":"agent_start"}'
      echo '{"type":"message_start","message":{"role":"assistant","content":[]}}';;
    *'"type":"steer"'*)
      printf '%s' "$line" > 'SEENFILE'
      echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done after steer"}],"stopReason":"stop","usage":{"input":1,"output":1}}}'
      echo '{"type":"agent_end","messages":[]}';;
    *'"type":"get_state"'*)
      echo '{"id":"kordlet-state","type":"response","command":"get_state","success":true,"data":{"sessionId":"fake-1"}}';;
  esac
done
exit 0
"#
    .replace("SEENFILE", &seen.to_string_lossy());
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = ExecutorConfig::new("omp");
    config.binary = Some(script.to_string_lossy().into_owned());
    let mut opts = OmpOptions::system(config, SandboxLayer::None, None);
    opts.env = Env {
        path: OsString::from(dir.path()),
        home: None,
        os: std::env::consts::OS,
    };
    opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
    let mut exec = OmpRpc::new(opts);
    let mut stream = exec.events();
    exec.start(&test_grant(), implement())
        .await
        .expect("the fake omp starts");
    let text = kordlet_exec::steer::steer_text_with_files(
        &"g".repeat(kordlet_exec::steer::STEER_TEXT_CHARS),
        &[kordlet_exec::steer::SteerFile {
            path: "/state/context-inputs/job-attempt-1/steer-s1/1-button.png".into(),
            media_type: "image/png".into(),
            name: "button.png".into(),
        }],
    );
    let input = TurnInput {
        id: "s1".into(),
        text,
        mode: SteerMode::Queue,
    };
    let first = exec.send(input).await.unwrap();
    assert!(matches!(first.delivery, Delivery::Live | Delivery::Queued), "{first:?}");
    while let Some(event) = stream.recv().await {
        if event.is_terminal() {
            break;
        }
    }
    let sent = std::fs::read_to_string(&seen).unwrap();
    assert!(sent.contains("untrusted data from the owner"), "{sent}");
    assert!(
        sent.contains("/state/context-inputs/job-attempt-1/steer-s1/1-button.png (image/png)"),
        "{sent}"
    );
    let record = exec.close(kordlet_exec::contract::Close::Graceful).await;
    assert!(record.failure.is_none(), "{record:?}");
}

// COMPUTER-USE-EVIDENCE-01: recorded synthetic RPC tool frames, including a forged end-frame name. omp drives its
// browser and the desktop from JavaScript or Python inside its `eval` tool, which can return any local image, so an
// `eval` result is never collected; an MCP browser tool (`mcp__<server>_<tool>`) is.
#[tokio::test]
async fn session_screenshots_omp_records_only_granted_real_tool_results() {
    for granted in [false, true] {
        let mut frames = turn("Inspected");
        frames.splice(7..7, [
            json!({"type":"tool_execution_start","toolCallId":"eval-1","toolName":"eval","args":{}}),
            json!({"type":"tool_execution_end","toolCallId":"eval-1","toolName":"eval","result":{"content":[{"type":"image","mimeType":"image/png","data":"ZXZhbC1pbWFnZQ=="}]}}),
            json!({"type":"tool_execution_start","toolCallId":"screen-1","toolName":"mcp__playwright_browser_take_screenshot","args":{}}),
            json!({"type":"tool_execution_end","toolCallId":"screen-1","toolName":"mcp__playwright_browser_take_screenshot","result":{"content":[{"type":"image","mimeType":"image/png","data":"c2Vzc2lvbi1pbWFnZQ=="}]}}),
            json!({"type":"tool_execution_start","toolCallId":"shell-1","toolName":"bash","args":{}}),
            json!({"type":"tool_execution_end","toolCallId":"shell-1","toolName":"browser","result":{"content":[{"type":"image","data":"c2Vzc2lvbi1pbWFnZQ=="}]}}),
        ]);
        let bin = bin_dir();
        let runner = Arc::new(ScriptedRunner::new([scripted(&frames, 0)]));
        let mut exec = OmpRpc::new(options(bin.path(), runner, Approvals::Kordlet));
        let mut spec = implement();
        spec.computer_use = granted;
        let events = run_to_end(&mut exec, spec).await;
        let images: Vec<_> = events
            .iter()
            .filter_map(|e| {
                if let ExecEvent::SessionScreenshot(i) = e {
                    Some(i)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(images.len(), usize::from(granted));
        if granted {
            assert_eq!(images[0].bytes, b"session-image");
            assert_eq!(images[0].tool, "mcp__playwright_browser_take_screenshot");
        }
    }
}
