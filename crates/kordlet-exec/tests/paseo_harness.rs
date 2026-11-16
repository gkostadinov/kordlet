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
