//! The Paseo driver, driven through scripted processes and a fake `node` that ignores the bridge and replays the
//! bridge's lines. No Paseo daemon, agent, model or real bridge run is touched.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use kordlet_exec::contract::{Close, Executor, SandboxMode, SessionSpec};
use kordlet_exec::events::{EntryKind, ExecEvent};
use kordlet_exec::paseo::driver::{PaseoBridge, PaseoOptions};
use kordlet_exec::probe::{Env, ProbeRunner};
use kordlet_exec::registry::{AgentHost, Approvals, ExecutorConfig, PASEO_PROVIDERS, Registry};
use kordlet_proc::run::{RunResult, Runner, Scripted, ScriptedRunner};
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_testkit::sut::test_grant;
use kordlet_types::FailureClass;
use serde_json::{Value, json};

struct Version;

impl ProbeRunner for Version {
    fn output(&self, _binary: &Path, _args: &[&str]) -> Option<String> {
        Some("v24.0.0".into())
    }
}

/// A directory with an executable named `node` in it (a scripted runner never runs it).
fn bin_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node");
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn config(binary: &Path, settings: Value) -> ExecutorConfig {
    let mut config = ExecutorConfig::new("paseo");
    config.binary = Some(binary.to_string_lossy().into_owned());
    config.driver_settings = settings.as_object().cloned().unwrap();
    config.job_id = Some("job-42".into());
    config
}

fn settings() -> Value {
    json!({"package_dir": std::env::temp_dir().to_string_lossy(), "archive_on_close": false})
}

fn options(bin: &Path, scratch: &Path, runner: Arc<dyn Runner>, approvals: Approvals) -> PaseoOptions {
    let mut config = config(&bin.join("node"), settings());
    config.approvals = approvals;
    let mut opts = PaseoOptions::system(config, SandboxLayer::None);
    opts.env = Env {
        path: OsString::from(bin),
        home: None,
        os: std::env::consts::OS,
    };
    opts.probes = Arc::new(Version);
    opts.runner = runner;
    opts.scratch = scratch.to_path_buf();
    opts
}

fn scripted(lines: &[Value], code: i32) -> Scripted {
    let mut text: String = lines.iter().map(|f| format!("{f}\n")).collect();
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

async fn run_to_end(exec: &mut PaseoBridge, spec: SessionSpec) -> Vec<ExecEvent> {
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
    spec.title = "Add the feature".into();
    spec
}

fn turn() -> Vec<Value> {
    vec![
        json!({"type": "started", "agent_id": "agent-1", "provider": "claude", "model": null, "mode": "bypassPermissions"}),
        json!({"type": "session", "session_id": "provider-thread"}),
        json!({"type": "turn_start"}),
        json!({"type": "reasoning_delta", "text": "thinking"}),
        json!({"type": "reasoning", "text": "thinking"}),
        json!({"type": "assistant_delta", "text": "Working"}),
        json!({"type": "assistant", "text": "Working"}),
        json!({"type": "tool", "call_id": "t1", "name": "exec", "kind": "shell", "status": "running",
               "input": {"command": "ls"}, "output": ""}),
        json!({"type": "tool", "call_id": "t1", "name": "exec", "kind": "shell", "status": "completed",
               "input": {"command": "ls"}, "output": "a.rs"}),
        json!({"type": "some_future_line", "x": 1}),
        json!({"type": "assistant", "text": "Done: added it"}),
        json!({"type": "usage", "input_tokens": 100, "cached_input_tokens": 5, "output_tokens": 20,
               "total_cost_usd": 0.003}),
        json!({"type": "turn_end", "status": "completed"}),
        json!({"type": "idle", "status": "idle", "error": null, "last_message": "Done: added it"}),
        json!({"type": "done", "status": "idle", "agent_id": "agent-1", "final_text": "Done: added it"}),
    ]
}

#[tokio::test]
async fn a_turn_maps_to_canonical_events_with_usage_and_the_agent_id() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let runner = Arc::new(ScriptedRunner::new([scripted(&turn(), 0)]));
    let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner.clone(), Approvals::Kordlet));
    let events = run_to_end(&mut exec, implement()).await;
    let Some(ExecEvent::SessionStarted(start)) = events.first() else {
        panic!("no start: {events:?}");
    };
    assert_eq!(
        start.sandbox_profile.value().map(String::as_str),
        Some("external_daemon:bypassPermissions")
    );
    assert_eq!(start.executor.value().map(String::as_str), Some("paseo-bridge"));
    assert_eq!(start.model.value().map(String::as_str), Some("claude"));
    let tool = events.iter().rev().find_map(|e| match e {
        ExecEvent::Entry(en) if en.kind == EntryKind::Tool => Some(en.clone()),
        _ => None,
    });
    let tool = tool.expect("a tool entry");
    assert_eq!(tool.output.as_deref(), Some("a.rs"));
    assert_eq!(tool.tool.map(|t| (t.name, t.title)), Some(("Bash".into(), "ls".into())));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ExecEvent::Entry(en) if en.kind == EntryKind::Reasoning))
    );
    assert!(
        !events.iter().any(|e| matches!(e, ExecEvent::Delta(_))),
        "without `TokenDeltas` no delta is published"
    );
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("no result: {events:?}");
    };
    assert_eq!(result.text, "Done: added it");
    assert_eq!(result.session_id.as_deref(), Some("agent-1"));
    assert_eq!(result.usage.fields["input_tokens"], 100.0);
    assert_eq!(result.usage.fields["cache_read_input_tokens"], 5.0);
    assert_eq!(result.usage.fields["total_cost_usd"], 0.003);
    assert!(events.iter().any(|e| matches!(e, ExecEvent::Usage(_))));
    // `<node> <bridge>`, the bridge in a private directory that is gone once the session ended.
    let argv = runner.calls().pop().expect("one run");
    assert_eq!(argv.len(), 2, "{argv:?}");
    let bridge = Path::new(&argv[1]);
    assert_eq!(bridge.file_name().and_then(|n| n.to_str()), Some("bridge.mjs"));
    assert!(bridge.starts_with(scratch.path()));
    assert!(!bridge.parent().unwrap().exists(), "the private directory is removed");
    let record = exec.close(Close::Graceful).await;
    assert_eq!(record.session_id.as_deref(), Some("agent-1"));
    assert!(record.failure.is_none(), "{record:?}");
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

#[tokio::test]
async fn token_deltas_are_published_for_the_live_view() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let mut lines = turn();
    let at = lines.iter().position(|l| l["type"] == "assistant_delta").unwrap();
    lines.insert(at + 1, json!({"type": "assistant_delta", "text": " on the "}));
    lines.insert(at + 2, json!({"type": "assistant_delta", "text": "change"}));
    let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
    let mut opts = options(bin.path(), scratch.path(), runner, Approvals::Kordlet);
    opts.config.token_deltas = true;
    opts.clock = Arc::new(Ticking(std::sync::atomic::AtomicU64::new(0)));
    let mut exec = PaseoBridge::new(opts);
    let events = run_to_end(&mut exec, implement()).await;
    let published: String = events
        .iter()
        .filter_map(|e| match e {
            ExecEvent::Delta(d) if d.kind == EntryKind::Message => Some(d.text.clone()),
            _ => None,
        })
        .collect();
    // Whole pieces up to a safe end: the word still being written is not published until it is whole.
    assert_eq!(published, "Working on the ", "{events:?}");
    assert!(matches!(events.last(), Some(ExecEvent::Result(_))));
}

fn with_permission() -> Vec<Value> {
    let mut lines = turn();
    lines.insert(
        8,
        json!({"type": "permission_request", "request_id": "p1", "name": "Bash", "kind": "tool",
               "title": "Run git push?", "description": "", "answered": "denied"}),
    );
    lines.insert(9, json!({"type": "permission_denied", "request_id": "p1"}));
    lines
}

#[tokio::test]
async fn with_kordlet_approvals_a_denied_permission_is_shown_to_the_owner() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let runner = Arc::new(ScriptedRunner::new([scripted(&with_permission(), 0)]));
    let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
    let events = run_to_end(&mut exec, implement()).await;
    let asks: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ExecEvent::ApprovalRequest(r) => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(asks.len(), 1, "{events:?}");
    assert!(asks[0].title.starts_with("Declined: ") && asks[0].title.contains("Run git push?"));
    assert!(matches!(events.last(), Some(ExecEvent::Result(_))));
}

#[tokio::test]
async fn with_external_approvals_kordlet_records_no_approval() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let mut lines = with_permission();
    lines[8]["answered"] = json!("left_to_owner");
    lines.remove(9);
    let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
    let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::External));
    let events = run_to_end(&mut exec, implement()).await;
    assert!(!events.iter().any(|e| matches!(e, ExecEvent::ApprovalRequest(_))));
    let said: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            ExecEvent::Entry(en) => en.text.clone(),
            _ => None,
        })
        .collect();
    assert!(!said.iter().any(|t| t.to_lowercase().contains("declin")), "{said:?}");
}

async fn failure_of(lines: &[Value], code: i32) -> kordlet_types::FailureCode {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let runner = Arc::new(ScriptedRunner::new([scripted(lines, code)]));
    let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
    let events = run_to_end(&mut exec, implement()).await;
    match events.last() {
        Some(ExecEvent::Failure(f)) => f.clone(),
        other => panic!("not a failure: {other:?}"),
    }
}

#[tokio::test]
async fn bridge_errors_map_to_the_failure_classes() {
    let unreachable = failure_of(
        &[json!({"type": "error", "code": "daemon_not_running", "message": "Daemon is not running"})],
        3,
    )
    .await;
    assert_eq!(
        (unreachable.class, unreachable.code.as_str()),
        (FailureClass::Transient, "network_unreachable")
    );
    let auth = failure_of(
        &[json!({"type": "error", "code": "auth", "message": "Incorrect password"})],
        4,
    )
    .await;
    assert_eq!(auth.class, FailureClass::Auth);
    let mut failed = turn();
    failed.truncate(9);
    failed.push(json!({"type": "turn_end", "status": "failed", "error": "the upstream agent crashed unexpectedly"}));
    failed.push(json!({"type": "idle", "status": "error", "error": "the upstream agent crashed", "last_message": ""}));
    failed.push(json!({"type": "done", "status": "idle", "agent_id": "agent-1", "final_text": ""}));
    let provider = failure_of(&failed, 0).await;
    assert_eq!(
        (provider.class, provider.code.as_str()),
        (FailureClass::Transient, "provider_error")
    );
    // A turn the agent cancelled, with nothing to replace it, is not a result.
    let mut cancelled = turn();
    let end = cancelled.len() - 3;
    cancelled[end] = json!({"type": "turn_end", "status": "canceled", "reason": "interrupted"});
    let failure = failure_of(&cancelled, 0).await;
    assert_ne!(failure.class, FailureClass::Auth);
}

#[tokio::test]
async fn a_cancelled_turn_replaced_by_a_new_one_still_ends_in_its_result() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let mut lines = turn();
    let at = lines.iter().position(|l| l["type"] == "usage").unwrap();
    lines.insert(
        at,
        json!({"type": "turn_end", "status": "canceled", "reason": "steered"}),
    );
    lines.insert(at + 1, json!({"type": "turn_start"}));
    let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
    let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
    let events = run_to_end(&mut exec, implement()).await;
    assert!(matches!(events.last(), Some(ExecEvent::Result(_))), "{events:?}");
}

#[tokio::test]
async fn refusals_are_decided_before_any_process_starts() {
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let runner = Arc::new(ScriptedRunner::new(Vec::<Scripted>::new()));
    let exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner.clone(), Approvals::Kordlet));
    let mut write = implement();
    write.sandbox = SandboxMode::WorkspaceWrite;
    let why = exec
        .refusal(&write)
        .expect("nothing Kordlet applies confines the daemon's agent");
    assert!(why.reason.contains("bypass"), "{}", why.reason);
    assert!(exec.refusal(&implement()).is_none());
    // A read-only stage runs in the default provider's planning mode, and is refused on a provider without one.
    assert!(
        exec.refusal(&SessionSpec::new("review", std::env::temp_dir(), "x"))
            .is_none()
    );
    let mut other = SessionSpec::new("review", std::env::temp_dir(), "x");
    other.model = Some(format!("{}/some-model", PASEO_PROVIDERS[1].id));
    assert!(exec.refusal(&other).is_some());
    assert!(
        exec.refusal(&SessionSpec::new("evidence_answer", std::env::temp_dir(), "x"))
            .is_some()
    );
    let mut resume = implement();
    resume.resume = Some("agent-1".into());
    assert!(exec.refusal(&resume).is_some());
    // Under a sandbox layer the agent would look confined while the daemon runs it unconfined.
    let mut confined = options(bin.path(), scratch.path(), runner.clone(), Approvals::Kordlet);
    confined.layer = SandboxLayer::KordletOs;
    assert!(PaseoBridge::new(confined).refusal(&implement()).is_some());
    assert!(runner.calls().is_empty(), "no process was started");
    // Configuration.
    let node = bin.path().join("node");
    assert!(exec.validate(&config(&node, settings())).is_ok());
    assert!(
        exec.validate(&config(&node, json!({}))).is_err(),
        "package_dir is required"
    );
    assert!(
        exec.validate(&config(&node, json!({"package_dir": "/p", "provider": "gemini"})))
            .is_err()
    );
    let mut effort = config(&node, settings());
    effort.effort = Some("turbo".into());
    assert!(exec.validate(&effort).is_err());
    assert!(exec.validate(&ExecutorConfig::new("omp")).is_err());
}

#[test]
fn the_manifest_says_the_agent_runs_outside_kordlet() {
    let spec = Registry::builtin().by_harness("paseo").cloned().expect("registered");
    let bin = bin_dir();
    let scratch = tempfile::tempdir().unwrap();
    let runner = Arc::new(ScriptedRunner::new(Vec::<Scripted>::new()));
    let exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
    assert_eq!(exec.manifest(), &spec);
    assert_eq!(spec.agent_host, AgentHost::ExternalDaemon);
    assert!(!spec.confined_by_kordlet());
    assert_eq!(spec.driver, "paseo-bridge");
}

#[cfg(unix)]
fn fake_node(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("bridge.log");
    let script = dir.join("node");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
[ "$1" = "--version" ] && {{ echo "v24.0.0"; exit 0; }}
log='{log}'
echo "file $(ls -l "$1" | cut -c1-10) dir $(ls -ld "$(dirname "$1")" | cut -c1-10)" >> "$log"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  case "$line" in
    *'"type":"start"'*)
      echo '{{"type":"started","agent_id":"agent-7","provider":"x","model":null,"mode":"full"}}'
      echo '{{"type":"turn_start"}}'
      echo '{{"type":"assistant","text":"Working"}}';;
    *'"type":"steer"'*)
      echo '{{"type":"steer_result","id":"s","accepted":true}}'
      echo '{{"type":"assistant","text":"done after steer"}}'
      echo '{{"type":"usage","input_tokens":3,"output_tokens":2}}'
      echo '{{"type":"turn_end","status":"completed"}}'
      echo '{{"type":"idle","status":"idle","error":null,"last_message":"done after steer"}}';;
    *'"type":"stop"'*)
      echo '{{"type":"done","status":"stopped","agent_id":"agent-7","final_text":""}}'
      exit 0;;
  esac
done
echo '{{"type":"done","status":"idle","agent_id":"agent-7","final_text":"done after steer"}}'
exit 0
"#,
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

#[cfg(unix)]
fn live_options(dir: &Path, script: &Path) -> PaseoOptions {
    let mut opts = PaseoOptions::system(config(script, settings()), SandboxLayer::None);
    opts.env = Env {
        path: OsString::from(dir),
        home: None,
        os: std::env::consts::OS,
    };
    opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
    opts.scratch = dir.to_path_buf();
    opts
}

#[cfg(unix)]
#[tokio::test]
async fn a_steer_reaches_the_running_turn_and_the_session_ends_when_input_closes() {
    use kordlet_exec::contract::{Delivery, TurnInput};
    use kordlet_exec::steer::SteerMode;
    let dir = tempfile::tempdir().unwrap();
    let (script, log) = fake_node(dir.path());
    let mut exec = PaseoBridge::new(live_options(dir.path(), &script));
    let mut stream = exec.events();
    let handle = exec
        .start(&test_grant(), implement())
        .await
        .expect("the fake bridge starts");
    assert_eq!(handle.transport, "paseo-bridge");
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
    assert_eq!(result.session_id.as_deref(), Some("agent-7"));
    let record = exec.close(Close::Graceful).await;
    assert!(record.failure.is_none(), "{record:?}");
    assert_eq!(record.exit_code, Some(0));
    let log = std::fs::read_to_string(&log).unwrap();
    let mut lines = log.lines();
    assert_eq!(lines.next(), Some("file -rw------- dir drwx------"), "{log}");
    let start: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(start["type"], "start");
    assert_eq!(start["prompt"], "Add the feature");
    assert_eq!(start["mode"], PASEO_PROVIDERS[0].unattended_mode);
    assert_eq!(start["labels"]["kordlet_job"], "job-42");
    assert_eq!(start["permissions"], "deny");
    let steer: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(
        (steer["type"].as_str(), steer["interrupt"].as_bool()),
        (Some("steer"), Some(false))
    );
    assert!(steer["text"].as_str().unwrap().contains("use the other approach"));
    assert!(
        !log.contains("\"type\":\"stop\""),
        "a finished session is not stopped: {log}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn closing_a_running_session_stops_the_agent_through_the_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let (script, log) = fake_node(dir.path());
    let mut exec = PaseoBridge::new(live_options(dir.path(), &script));
    let mut stream = exec.events();
    exec.start(&test_grant(), implement())
        .await
        .expect("the fake bridge starts");
    // Wait until the agent's turn is running.
    while let Some(event) = stream.recv().await {
        if matches!(&event, ExecEvent::Entry(e) if e.kind == EntryKind::Message) {
            break;
        }
    }
    let record = exec.close(Close::Kill).await;
    let failure = record.failure.expect("a stopped session is not a result");
    assert_eq!(failure.class, FailureClass::Policy, "{failure:?}");
    assert_eq!(record.exit_code, Some(0), "the bridge ended by itself after `stop`");
    assert!(std::fs::read_to_string(&log).unwrap().contains("\"type\":\"stop\""));
}

/// Only parses the bridge with the `node` on `PATH`, when there is one; nothing is run.
#[test]
fn the_bridge_is_valid_javascript() {
    let Some(node) = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join(if cfg!(windows) { "node.exe" } else { "node" }))
            .find(|p| p.is_file())
    }) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bridge.mjs");
    std::fs::write(&file, kordlet_exec::paseo::BRIDGE).unwrap();
    let status = std::process::Command::new(node)
        .arg("--check")
        .arg(&file)
        .status()
        .expect("node runs");
    assert!(status.success());
}

#[cfg(unix)]
#[tokio::test]
async fn the_enrolled_providers_mode_and_thinking_never_go_to_another_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (script, log) = fake_node(dir.path());
    let mut settings = settings();
    settings["mode"] = json!("acceptEdits");
    settings["thinking"] = json!("deep");
    let mut opts = live_options(dir.path(), &script);
    opts.config = config(&script, settings);
    let mut exec = PaseoBridge::new(opts);
    let mut stream = exec.events();
    let mut spec = implement();
    spec.model = Some(format!("{}/local-model", PASEO_PROVIDERS[2].id));
    exec.start(&test_grant(), spec).await.expect("the fake bridge starts");
    while let Some(event) = stream.recv().await {
        if matches!(&event, ExecEvent::Entry(e) if e.kind == EntryKind::Message) {
            break;
        }
    }
    exec.close(Close::Kill).await;
    let log = std::fs::read_to_string(&log).unwrap();
    let start: Value = serde_json::from_str(log.lines().nth(1).unwrap()).unwrap();
    assert_eq!(start["provider"], PASEO_PROVIDERS[2].id);
    assert_eq!(start["model"], "local-model");
    assert_eq!(start["mode"], PASEO_PROVIDERS[2].unattended_mode, "{start}");
    assert!(start.get("thinking").is_none(), "{start}");
}

/// The real bridge, run with the `node` on `PATH` (skipped without one) against fake `@getpaseo/client` and
/// `@getpaseo/server` packages that mimic the 0.15.4 surface the bridge uses. No Paseo daemon or agent is touched.
#[cfg(unix)]
mod real_bridge {
    use std::io::{BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    const DAEMON_CONTROL: &str = r#"
export const resolvePaseoHome = (env) => env.PASEO_HOME ?? "/nonexistent/paseo-home";
export async function waitForDaemonReady() { return { listen: "127.0.0.1:1" }; }
export function readLocalCredentialForTarget() { return undefined; }
"#;

    /// A fake host client: one agent whose turns each scenario scripts from the messages it is sent.
    const CLIENT: &str = r#"
import { appendFileSync } from "node:fs";
const scenario = process.env.FAKE_PASEO_SCENARIO;
const log = (entry) => appendFileSync(process.env.FAKE_PASEO_LOG, JSON.stringify(entry) + "\n");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const PLAN = "1. Read the parser.\n2. Split the tokenizer out.\n3. Add tests for both.";

export function createHostClient() {
  let handler = () => {};
  let busy = false;
  let open = null;
  let lastMessage = null;
  let waiters = [];
  let onCancel = () => {};
  let afterAnswer = () => {};
  let sent = 0;
  let provider = null;
  const usage = (value) => stream({ type: "usage_updated", usage: value });
  const wake =() => { const w = waiters; waiters = []; for (const f of w) f(); };
  const stream = (event) => handler({ type: "agent_stream", payload: { event } });
  const begin = () => { busy = true; stream({ type: "turn_started" }); };
  const say = (text) => { lastMessage = text; stream({ type: "timeline", item: { type: "assistant_message", text } }); };
  const complete = (usage) => { stream({ type: "turn_completed", usage }); busy = false; wake(); };
  const ask = (request, announce) => { open = request; if (announce) stream({ type: "permission_requested", request }); wake(); };
  return {
    async connect() { log({ call: "connect" }); },
    subscribeConnectionStatus() { return () => {}; },
    async listProjects() {
      log({ call: "listProjects" });
      if (scenario === "place_broken") throw new Error("no such request");
      const key = "remote:github.com/acme/demo";
      const at = (path) => process.env.FAKE_PASEO_ROOT + path;
      if (scenario === "place_new") {
        return { projects: [{ projectId: "p-job", projectKey: key, projectRootPath: at("/jobs/job-1") }] };
      }
      return { projects: [
        { projectId: "p-other", projectKey: "remote:github.com/acme/other", projectRootPath: at("/owner/other") },
        { projectId: "p-job", projectKey: key, projectRootPath: at("/jobs/job-1") },
        { projectId: "p-owner", projectKey: key, projectRootPath: at("/owner/demo") },
      ] };
    },
    async addProject(cwd) {
      log({ call: "addProject", cwd });
      return { project: { projectId: "p-added", projectKey: "remote:github.com/acme/demo", projectRootPath: cwd }, error: null };
    },
    async createWorkspace(input) {
      log({ call: "createWorkspace", input });
      return { workspace: { id: "wks_0123456789abcdef", projectId: input.source.projectId }, error: null };
    },
    async createAgent(request) {
      log({ call: "createAgent", request });
      provider = request.provider;
      if (scenario === "stop_during_create") await sleep(500);
      return { id: "agent-1", provider: request.provider, currentModeId: request.modeId ?? null };
    },
    subscribeAgentTimeline(_id, h) {
      handler = h;
      const release = () => {};
      release.ready = scenario === "sigterm_during_ready"
        ? new Promise((resolve) => { onCancel = resolve; log({ call: "ready_pending" }); })
        : Promise.resolve();
      return release;
    },
    async sendMessage(_id, text, options = {}) {
      sent += 1;
      log({ call: "sendMessage", text, options });
      if (scenario === "plan") {
        begin();
        say("I will propose a plan.");
        afterAnswer = () => { say("Understood."); complete({ inputTokens: 10, outputTokens: 5 }); };
        ask({ id: "perm-plan", provider: "claude", name: "ExitPlanMode", kind: "plan", input: { plan: PLAN },
              metadata: { planText: PLAN } }, true);
      } else if (scenario === "interrupt" && sent === 1) {
        begin();
        say("Working");
      } else if (scenario === "interrupt") {
        // The running turn is cancelled and the daemon is idle for a moment before the replacement turn starts.
        stream({ type: "turn_canceled", reason: "interrupted" });
        busy = false;
        wake();
        setTimeout(() => { begin(); say("Changed course"); setTimeout(() => complete({}), 100); }, 1000);
      } else if (scenario === "usage" && provider === "codex") {
        // Codex reports each model call's own usage; turn_completed repeats only the last call's.
        begin();
        usage({ inputTokens: 100, outputTokens: 10 });
        usage({ inputTokens: 100, outputTokens: 10 });
        say("done");
        complete({ inputTokens: 100, outputTokens: 10 });
      } else if (scenario === "usage") {
        // oh-my-pi reports the session's running totals, the last of a turn after turn_completed.
        begin();
        usage({ inputTokens: sent === 1 ? 100 : 400, totalCostUsd: sent === 1 ? 0.1 : 0.4 });
        say("done");
        complete(undefined);
        if (sent === 1) usage({ inputTokens: 150, totalCostUsd: 0.15 });
      } else if (scenario === "permission_loop") {
        begin();
        // One request announced with a numeric id, one only listed by the daemon (its event was missed).
        stream({ type: "permission_requested", request: { id: 7, provider: "claude", name: "Bash", kind: "tool" } });
        afterAnswer = () => setTimeout(() => { say("done"); complete({}); }, 100);
        ask({ id: "perm-x", provider: "claude", name: "Write", kind: "tool" }, false);
      } else {
        begin();
        say("done");
        complete({});
      }
      return {};
    },
    async waitForFinish() {
      log({ call: "waitForFinish" });
      for (;;) {
        if (open) return { status: "permission", final: { pendingPermissions: [open] }, error: null, lastMessage };
        if (!busy) return { status: "idle", final: {}, error: null, lastMessage };
        await new Promise((r) => waiters.push(r));
      }
    },
    async respondToPermission(_id, requestId, response) {
      log({ call: "respondToPermission", requestId, response });
      stream({ type: "permission_resolved", requestId });
      if (open && open.id === requestId) { open = null; afterAnswer(); }
    },
    async cancelAgent() {
      log({ call: "cancelAgent" });
      onCancel();
      if (busy) { stream({ type: "turn_canceled", reason: "cancelled" }); busy = false; wake(); }
    },
    async archiveAgent() { log({ call: "archiveAgent" }); },
    async close() { log({ call: "close" }); await sleep(300); },
  };
}
"#;

    fn node() -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|p| p.join("node"))
            .find(|p| p.is_file())
    }

    fn package(dir: &Path, name: &str, export: &str, file: &str, body: &str) {
        let at = dir.join("node_modules/@getpaseo").join(name);
        std::fs::create_dir_all(&at).unwrap();
        let manifest = json!({"name": format!("@getpaseo/{name}"), "version": "0.15.4", "type": "module",
            "exports": {export: format!("./{file}")}});
        std::fs::write(at.join("package.json"), manifest.to_string()).unwrap();
        std::fs::write(at.join(file), body).unwrap();
    }

    struct Bridge {
        child: Child,
        stdin: Option<ChildStdin>,
        lines: Receiver<Value>,
        seen: Vec<Value>,
        log: PathBuf,
        dir: tempfile::TempDir,
    }

    impl Bridge {
        /// Starts the bridge for `scenario` and sends its start line; `None` without a `node`.
        fn start(scenario: &str) -> Option<Bridge> {
            Bridge::start_on(scenario, "claude")
        }

        fn start_on(scenario: &str, provider: &str) -> Option<Bridge> {
            let node = node()?;
            let dir = tempfile::tempdir().unwrap();
            let pkg = dir.path().join("pkg");
            package(&pkg, "client", "./node", "node.mjs", CLIENT);
            package(&pkg, "server", "./daemon-control", "daemon-control.mjs", DAEMON_CONTROL);
            let bridge = dir.path().join("bridge.mjs");
            std::fs::write(&bridge, kordlet_exec::paseo::BRIDGE).unwrap();
            let log = dir.path().join("calls.log");
            std::fs::write(&log, "").unwrap();
            let mut child = Command::new(node)
                .arg(&bridge)
                .current_dir(dir.path())
                .env("FAKE_PASEO_SCENARIO", scenario)
                .env("FAKE_PASEO_LOG", &log)
                .env("FAKE_PASEO_ROOT", dir.path())
                .env_remove("PASEO_PASSWORD")
                .env_remove("PASEO_HOME")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("node runs");
            let stdout = child.stdout.take().unwrap();
            let (tx, lines) = channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Ok(value) = serde_json::from_str::<Value>(&line)
                        && tx.send(value).is_err()
                    {
                        return;
                    }
                }
            });
            let start = json!({"type": "start", "package_dir": pkg.to_string_lossy(), "provider": provider,
                "mode": "plan", "cwd": dir.path().to_string_lossy(), "title": "Card", "labels": {},
                "prompt": "THE PROMPT", "archive_on_close": false, "permissions": "deny", "deadline_ms": 60000});
            let mut start = start;
            if scenario.starts_with("place_") {
                // The owner's clone and the source checkout are main checkouts; the old job project is a worktree.
                let root = dir.path();
                for main in ["owner/demo", "owner/other", "sources/demo"] {
                    std::fs::create_dir_all(root.join(main).join(".git")).unwrap();
                }
                std::fs::create_dir_all(root.join("jobs/job-1")).unwrap();
                std::fs::write(root.join("jobs/job-1/.git"), "gitdir: /elsewhere\n").unwrap();
                start["project"] = json!({"key": "remote:github.com/acme/demo",
                    "root": root.join("sources/demo").to_string_lossy()});
            }
            let mut bridge = Bridge {
                stdin: child.stdin.take(),
                child,
                lines,
                seen: Vec::new(),
                log,
                dir,
            };
            bridge.send(start);
            Some(bridge)
        }

        fn send(&mut self, line: Value) {
            let stdin = self.stdin.as_mut().expect("standard input is open");
            writeln!(stdin, "{line}").unwrap();
            stdin.flush().unwrap();
        }

        fn close_input(&mut self) {
            self.stdin.take();
        }

        /// Reads lines until one of `kind`; panics after ten seconds.
        fn until(&mut self, kind: &str) -> Value {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                let left = end.saturating_duration_since(Instant::now());
                match self.lines.recv_timeout(left) {
                    Ok(line) => {
                        self.seen.push(line.clone());
                        if line["type"] == kind {
                            return line;
                        }
                    }
                    Err(_) => panic!(
                        "no `{kind}` line in {}; saw {:?}; calls {:?}",
                        self.dir.path().display(),
                        self.seen,
                        self.calls()
                    ),
                }
            }
        }

        fn calls(&self) -> Vec<Value> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()
        }

        fn count(&self, call: &str) -> usize {
            self.calls().iter().filter(|c| c["call"] == call).count()
        }

        fn wait_for_call(&self, call: &str) {
            let end = Instant::now() + Duration::from_secs(10);
            while self.count(call) == 0 {
                assert!(Instant::now() < end, "no `{call}` call: {:?}", self.calls());
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Waits for the bridge to exit and returns its exit code; panics after ten seconds.
        fn exit(&mut self) -> Option<i32> {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return status.code();
                }
                assert!(
                    Instant::now() < end,
                    "the bridge did not exit; saw {:?}; calls {:?}",
                    self.seen,
                    self.calls()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn prompted(&self) -> bool {
            self.calls()
                .iter()
                .any(|c| c["call"] == "sendMessage" && c["text"] == "THE PROMPT")
        }
    }

    impl Drop for Bridge {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    // A job's session joins the owner's project for its repository, never an old per-job project; with none, a
    // project is added once for the source checkout; a daemon without the project API runs the session as before.
    #[test]
    fn a_session_joins_its_repositorys_project_and_adds_one_only_when_none_exists() {
        let calls_of = |scenario: &str| -> Option<Vec<Value>> {
            let mut bridge = Bridge::start(scenario)?;
            bridge.until("started");
            bridge.send(json!({"type": "stop"}));
            bridge.until("done");
            bridge.exit();
            Some(bridge.calls())
        };
        let find = |calls: &[Value], name: &str| calls.iter().find(|c| c["call"] == name).cloned();
        let Some(existing) = calls_of("place_existing") else {
            return;
        };
        let workspace = find(&existing, "createWorkspace").expect("a workspace");
        assert_eq!(workspace["input"]["source"]["projectId"], "p-owner");
        assert_eq!(workspace["input"]["source"]["kind"], "directory");
        assert!(find(&existing, "addProject").is_none());
        assert_eq!(
            find(&existing, "createAgent").unwrap()["request"]["workspaceId"],
            "wks_0123456789abcdef"
        );
        let added = calls_of("place_new").unwrap();
        let cwd = find(&added, "addProject").unwrap()["cwd"].as_str().unwrap().to_string();
        assert!(cwd.ends_with("/sources/demo"), "{cwd}");
        assert_eq!(
            find(&added, "createWorkspace").unwrap()["input"]["source"]["projectId"],
            "p-added"
        );
        let broken = calls_of("place_broken").unwrap();
        assert!(find(&broken, "createWorkspace").is_none());
        assert!(
            find(&broken, "createAgent").unwrap()["request"]
                .get("workspaceId")
                .is_none()
        );
    }

    #[test]
    fn a_stop_before_the_agent_exists_never_sends_the_prompt() {
        let Some(mut bridge) = Bridge::start("stop_during_create") else {
            return;
        };
        bridge.send(json!({"type": "stop"}));
        let done = bridge.until("done");
        assert_eq!(done["status"], "cancelled", "{done}");
        assert_eq!(bridge.exit(), Some(0));
        assert!(!bridge.prompted(), "{:?}", bridge.calls());
        assert!(
            bridge.count("cancelAgent") >= 1,
            "the idle agent is cancelled all the same"
        );
    }

    #[test]
    fn a_signal_while_the_timeline_subscribes_never_sends_the_prompt() {
        let Some(mut bridge) = Bridge::start("sigterm_during_ready") else {
            return;
        };
        bridge.wait_for_call("ready_pending");
        let pid = bridge.child.id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
        let done = bridge.until("done");
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(bridge.exit(), Some(1));
        // The subscription became ready while the bridge was closing; the bridge must not have gone on to prompt.
        assert!(!bridge.prompted(), "{:?}", bridge.calls());
    }

    #[test]
    fn an_interrupting_steer_waits_for_the_turn_that_replaces_the_running_one() {
        let Some(mut bridge) = Bridge::start("interrupt") else {
            return;
        };
        bridge.until("assistant_delta");
        bridge.send(json!({"type": "steer", "id": "s1", "text": "change course", "interrupt": true}));
        let idle = bridge.until("idle");
        let starts = bridge.seen.iter().filter(|l| l["type"] == "turn_start").count();
        assert_eq!(starts, 2, "idle came before the replacement turn: {:?}", bridge.seen);
        assert_eq!(idle["last_message"], "Changed course");
        bridge.close_input();
        let done = bridge.until("done");
        assert_eq!(done["final_text"], "Changed course");
        assert_eq!(bridge.exit(), Some(0));
        let steer = bridge
            .calls()
            .into_iter()
            .find(|c| c["text"] == "change course")
            .unwrap();
        assert_eq!(steer["options"]["activeTurnBehavior"], "interrupt");
        assert!(bridge.count("cancelAgent") >= 1, "closing always cancels the agent");
    }

    #[test]
    fn a_denied_plan_is_the_answer_of_a_planning_stage() {
        let Some(mut bridge) = Bridge::start("plan") else {
            return;
        };
        let idle = bridge.until("idle");
        let plan = idle["last_message"].as_str().unwrap().to_string();
        assert!(
            plan.starts_with("1. Read the parser.") && plan.contains("3. Add tests"),
            "{idle}"
        );
        let answer = bridge
            .calls()
            .into_iter()
            .find(|c| c["call"] == "respondToPermission")
            .unwrap();
        assert_eq!(answer["requestId"], "perm-plan");
        assert_eq!(answer["response"]["behavior"], "deny");
        assert!(answer["response"]["message"].as_str().unwrap().contains("plain text"));
        assert!(
            bridge
                .seen
                .iter()
                .any(|l| l["type"] == "usage" && l["input_tokens"] == 10)
        );
        bridge.close_input();
        assert_eq!(bridge.until("done")["final_text"], plan);
        assert_eq!(bridge.exit(), Some(0));
    }

    fn input_tokens(lines: &[Value]) -> f64 {
        lines
            .iter()
            .filter(|l| l["type"] == "usage")
            .filter_map(|l| l["input_tokens"].as_f64())
            .sum()
    }

    #[test]
    fn usage_adds_up_as_each_provider_reports_it() {
        // Codex: the turn is the sum of its calls, not the last call alone.
        let Some(mut codex) = Bridge::start_on("usage", "codex") else {
            return;
        };
        codex.until("idle");
        assert_eq!(input_tokens(&codex.seen), 200.0, "{:?}", codex.seen);
        codex.close_input();
        codex.until("done");
        assert_eq!(input_tokens(&codex.seen), 200.0, "{:?}", codex.seen);
        // oh-my-pi: running totals become growth, so two turns add up to the session's total.
        let mut omp = Bridge::start_on("usage", "omp").unwrap();
        omp.until("idle");
        assert_eq!(input_tokens(&omp.seen), 150.0, "{:?}", omp.seen);
        omp.send(json!({"type": "steer", "id": "s2", "text": "go on", "interrupt": false}));
        omp.until("idle");
        omp.close_input();
        omp.until("done");
        assert_eq!(input_tokens(&omp.seen), 400.0, "{:?}", omp.seen);
        let cost: f64 = omp.seen.iter().filter_map(|l| l["total_cost_usd"].as_f64()).sum();
        assert!((cost - 0.4).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn an_open_permission_is_answered_without_spinning() {
        let Some(mut bridge) = Bridge::start("permission_loop") else {
            return;
        };
        bridge.until("idle");
        let answered: Vec<Value> = bridge
            .calls()
            .into_iter()
            .filter(|c| c["call"] == "respondToPermission")
            .map(|c| c["requestId"].clone())
            .collect();
        assert!(answered.contains(&json!("7")), "a numeric id is answered: {answered:?}");
        assert!(
            answered.contains(&json!("perm-x")),
            "a listed request is answered: {answered:?}"
        );
        assert!(
            bridge.count("waitForFinish") < 20,
            "{} waits",
            bridge.count("waitForFinish")
        );
        bridge.close_input();
        bridge.until("done");
        assert_eq!(bridge.exit(), Some(0));
    }
}
