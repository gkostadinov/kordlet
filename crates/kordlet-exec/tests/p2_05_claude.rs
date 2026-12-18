//! The Claude Code driver of work package P2-05, driven through fake processes and recorded wire transcripts.
//!
//! No real `claude` binary, login or global configuration is touched: transcripts replay through a scripted runner,
//! and the steering test runs a small shell script that speaks the stream-json protocol.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kordlet_exec::attest::AttestProbe;
use kordlet_exec::claude::argv::{ArgvSpec, Transport, build};
use kordlet_exec::claude::map::ClaudeMapper;
use kordlet_exec::claude::stream::{ClaudeCli, ClaudeOptions, native_launcher};
use kordlet_exec::contract::{
    Case, Close, Delivery, Executor, InterruptMode, SandboxMode, SessionSpec, TurnInput, conformance,
};
use kordlet_exec::events::{EntryKind, ExecEvent, TranscriptState, transcript_entries};
use kordlet_exec::probe::{Env, ProbeRunner};
use kordlet_exec::registry::ExecutorConfig;
use kordlet_exec::steer::SteerMode;

use kordlet_proc::run::{
    BoundedCommand, CancelToken, OutputSink, RunError, RunResult, Runner, Scripted, ScriptedRunner,
};
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_testkit::sut::test_grant;
use proptest::prelude::*;
use serde_json::Value;

const SESSION: &str = "sess-fixture-0001";
const HELP: &str = "Usage: claude [options]\n  --input-format <f>\n  --replay-user-messages\n  --session-id <id>\n  -n, --name <name>\n  --output-format\n  --tools\n  --strict-mcp-config\n  --mcp-config\n  --safe-mode\n  --restricted\n  --no-chrome\n  --disable-slash-commands\n  --no-session-persistence\n  --allowedTools\n  --json-schema\n";

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/fixtures/wire/claude/2.1.312")
}

/// Answers every probe with a help text that lists every flag the driver looks for.
struct Help(String);

impl ProbeRunner for Help {
    fn output(&self, _binary: &Path, _args: &[&str]) -> Option<String> {
        Some(self.0.clone())
    }
}

/// A directory on a search path with an executable named `claude` in it (its content is never run).
fn bin_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let name = if cfg!(windows) { "claude.exe" } else { "claude" };
    let path = dir.path().join(name);
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn options(bin: &Path, runner: Arc<dyn Runner>, config: ExecutorConfig) -> ClaudeOptions {
    let mut config = config;
    // Named explicitly: the lookup of the built-in spec would otherwise find an installed CLI.
    config.binary = Some(
        bin.join(if cfg!(windows) { "claude.exe" } else { "claude" })
            .to_string_lossy()
            .into_owned(),
    );
    let mut opts = ClaudeOptions::system(config, SandboxLayer::None, None);
    opts.env = Env {
        path: OsString::from(bin),
        home: None,
        os: std::env::consts::OS,
    };
    opts.probes = Arc::new(Help(HELP.into()));
    opts.runner = runner;
    opts.remote_control = false;
    opts
}

/// One process per turn: the recorded turns mostly have no init line, which a stream-json session would not accept.
fn config() -> ExecutorConfig {
    let mut cfg = ExecutorConfig::new("claude-code");
    cfg.transport = "exec".into();
    cfg
}

fn stream_config() -> ExecutorConfig {
    ExecutorConfig::new("claude-code")
}

fn ok_result(code: i32) -> RunResult {
    RunResult {
        exit_code: Some(code),
        signal: None,
        timed_out: false,
        stdout_truncated: false,
        stderr_truncated: false,
    }
}

fn scripted(lines: &[String], code: i32) -> Scripted {
    let mut text = lines.join("\n");
    text.push('\n');
    Scripted {
        stdout: text.into_bytes(),
        stderr: Vec::new(),
        result: ok_result(code),
    }
}

fn transcript(case: &Case) -> (Vec<String>, i32) {
    transcript_named(&case.name)
}

fn transcript_named(name: &str) -> (Vec<String>, i32) {
    let raw = std::fs::read_to_string(fixtures_dir().join(format!("{name}.case.json"))).unwrap();
    let meta: Value = serde_json::from_str(&raw).unwrap();
    let file = meta["transcript"].as_str().unwrap();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let lines = std::fs::read_to_string(fixtures_dir().join(file))
        .unwrap()
        .lines()
        .map(|l| l.replace("${session_id}", SESSION).replace("${cwd}", &cwd))
        .collect();
    (lines, meta["exit_code"].as_i64().unwrap_or(0) as i32)
}

async fn run_to_end(exec: &mut ClaudeCli, spec: SessionSpec) -> Vec<ExecEvent> {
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

/// The failure a session ends in; it panics when the session ends any other way.
async fn first_failure(exec: &mut ClaudeCli, spec: SessionSpec) -> kordlet_types::FailureCode {
    let events = run_to_end(exec, spec).await;
    events
        .iter()
        .find_map(|e| match e {
            ExecEvent::Failure(code) => Some(code.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no failure: {events:?}"))
}

/// A clock whose continuous time moves 30 ms at every look, so every delta of a scripted stream is due.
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

/// A turn written with partial messages: a thinking block and a text block streamed in deltas, then the whole message.
fn partial_turn() -> Vec<String> {
    let event = |e: Value| serde_json::json!({"type": "stream_event", "event": e, "session_id": "s1"}).to_string();
    let delta = |i: u64, kind: &str, key: &str, text: &str| {
        event(serde_json::json!({"type": "content_block_delta", "index": i, "delta": {"type": kind, key: text}}))
    };
    vec![
        event(serde_json::json!({"type": "message_start", "message": {"id": "msg_live", "content": []}})),
        event(serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking"}})),
        delta(0, "thinking_delta", "thinking", "Let me "),
        delta(0, "thinking_delta", "thinking", "think. "),
        event(serde_json::json!({"type": "content_block_stop", "index": 0})),
        event(serde_json::json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text"}})),
        delta(1, "text_delta", "text", "Hello wor"),
        delta(1, "text_delta", "text", "ld, the key is sk-ant-abcdefgh"),
        delta(1, "text_delta", "text", "ijklmnopqrstuvwxyz and "),
        delta(1, "text_delta", "text", "done"),
        event(serde_json::json!({"type": "content_block_stop", "index": 1})),
        serde_json::json!({"type": "assistant", "message": {"id": "msg_live", "content": [
            {"type": "thinking", "thinking": "Let me think. "}]}, "session_id": "s1"})
        .to_string(),
        serde_json::json!({"type": "assistant", "message": {"id": "msg_live", "content": [
            {"type": "text", "text": "Hello world, the key is sk-ant-abcdefghijklmnopqrstuvwxyz and done"}]},
            "session_id": "s1"})
        .to_string(),
        event(serde_json::json!({"type": "message_stop"})),
        r#"{"type":"result","subtype":"success","result":"done","session_id":"s1"}"#.into(),
    ]
}

/// Runs a shell script as the CLI for one turn per call: the first call waits for the gate, like a turn that is
/// still working when the owner's steer arrives.
struct Gated {
    inner: ScriptedRunner,
    gate: Mutex<VecDeque<std::sync::mpsc::Receiver<()>>>,
}

impl Runner for Gated {
    fn run(
        &self,
        cmd: &BoundedCommand,
        sink: &mut dyn OutputSink,
        cancel: &CancelToken,
    ) -> Result<RunResult, RunError> {
        let gate = self.gate.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            let _ = gate.recv();
        }
        self.inner.run(cmd, sink, cancel)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Fuzzing: truncated, reordered and oversized frames.

fn fixture_lines() -> Vec<String> {
    let mut lines = Vec::new();
    for entry in std::fs::read_dir(fixtures_dir()).unwrap().flatten() {
        if entry.path().extension().is_some_and(|e| e == "jsonl") {
            lines.extend(
                std::fs::read_to_string(entry.path())
                    .unwrap()
                    .lines()
                    .map(|l| l.replace("${session_id}", SESSION).replace("${cwd}", "/work")),
            );
        }
    }
    lines
}

fn mangle(line: &str, cut: usize, grow: usize) -> String {
    let mut end = cut.min(line.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut text = line[..end].to_string();
    if grow > 0 {
        text.push_str(&"y".repeat(grow));
    }
    text
}

mod tests {
    mod claude {
        use super::super::*;

        /// The driver conformance helper over the recorded Claude transcripts.
        #[test]
        fn the_recorded_transcripts_pass_the_driver_conformance_suite() {
            let bin = bin_dir();
            let report = conformance(
                &test_grant(),
                |case| {
                    let (lines, code) = transcript(case);
                    let runner = Arc::new(ScriptedRunner::new([scripted(&lines, code)]));
                    Box::new(ClaudeCli::new(options(bin.path(), runner, config())))
                },
                &fixtures_dir(),
            );
            assert!(report.passed(), "{report}");
            assert!(report.cases >= 8, "{report}");
        }

        #[tokio::test]
        async fn usage_carries_the_billed_cost_only_for_a_paid_login() {
            let bin = bin_dir();
            for (file, billed) in [
                ("stream-result-with-cost.jsonl", true),
                ("stream-subscription-login-with-cost.jsonl", false),
            ] {
                let lines: Vec<String> = std::fs::read_to_string(fixtures_dir().join(file))
                    .unwrap()
                    .lines()
                    .map(|l| l.replace("${session_id}", SESSION))
                    .collect();
                let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
                let mut exec = ClaudeCli::new(options(bin.path(), runner, config()));
                let events = run_to_end(&mut exec, SessionSpec::new("implement", std::env::temp_dir(), "go")).await;
                let Some(ExecEvent::Result(result)) = events.last() else {
                    panic!("no result: {events:?}");
                };
                assert_eq!(result.usage.fields.get("total_cost_usd"), Some(&0.02), "{file}");
                assert_eq!(result.usage.fields.contains_key("billed_cost_usd"), billed, "{file}");
                assert!(matches!(events.first(), Some(ExecEvent::SessionStarted(_))));
            }
        }

        // P5-06 review: the session and its subagents write messages that interleave. Each writer's message keeps its own
        // buffers: another writer's start never clears them, a secret split across one writer's deltas is published whole
        // and redacted, and a delta out of order (a block that never started, a block started twice) drops that block's
        // buffer instead of publishing a fragment.
        #[tokio::test]
        async fn interleaved_subagent_messages_keep_their_own_buffers_and_never_publish_a_split_secret() {
            let bin = bin_dir();
            let event = |parent: Option<&str>, e: Value| {
                serde_json::json!({"type": "stream_event", "event": e, "session_id": "s1", "parent_tool_use_id": parent})
            .to_string()
            };
            let start = |parent, id: &str| {
                event(
                    parent,
                    serde_json::json!({"type": "message_start", "message": {"id": id}}),
                )
            };
            let block = |parent, i: u64| {
                event(
                    parent,
                    serde_json::json!({"type": "content_block_start", "index": i, "content_block": {"type": "text"}}),
                )
            };
            let delta = |parent, i: u64, text: &str| {
                event(
                    parent,
                    serde_json::json!({"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": text}}),
                )
            };
            let lines = vec![
                start(None, "msg_a"),
                block(None, 0),
                delta(None, 0, "A says sk-ant-api03-abcdefgh"),
                // A subagent starts its own message in the middle of A's secret.
                start(Some("toolu_1"), "msg_b"),
                block(Some("toolu_1"), 0),
                delta(Some("toolu_1"), 0, "B says hi "),
                delta(None, 0, "ijklmnopqrstuvwxyz0123 done "),
                delta(Some("toolu_1"), 0, "and bye "),
                // Out of order: a delta of a block that never started, and a block started twice mid-secret.
                delta(Some("toolu_1"), 5, "orphan sk-ant-api03-zzzz "),
                delta(None, 0, "then sk-ant-api03-qqqq"),
                block(None, 0),
                delta(None, 0, "rstuvwxyzabcdefgh tail "),
                r#"{"type":"result","subtype":"success","result":"done","session_id":"s1"}"#.into(),
            ];
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut cfg = config();
            cfg.token_deltas = true;
            let mut opts = options(bin.path(), runner, cfg);
            opts.clock = Arc::new(Ticking(std::sync::atomic::AtomicU64::new(0)));
            let mut exec = ClaudeCli::new(opts);
            let events = run_to_end(&mut exec, SessionSpec::new("implement", std::env::temp_dir(), "go")).await;
            let text = |id: &str| -> String {
                events
                    .iter()
                    .filter_map(|e| match e {
                        ExecEvent::Delta(d) if d.entry_id == id => Some(d.text.clone()),
                        _ => None,
                    })
                    .collect()
            };
            let a = text("msg_a:0");
            assert_eq!(a, "A says [redacted] done then ", "{events:?}");
            assert_eq!(text("msg_b:0"), "B says hi and bye ");
            let all: String = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::Delta(d) => Some(d.text.clone()),
                    _ => None,
                })
                .collect();
            for fragment in ["sk-ant", "ijklmnop", "zzzz", "qqqq", "rstuvwxyz", "tail", "orphan"] {
                assert!(!all.contains(fragment), "{fragment} in {all}");
            }
        }

        // P5-06: with `TokenDeltas` the CLI is asked for its partial messages and the driver turns their text and thinking
        // deltas into `Delta` events, redacted and keyed as the entry the whole block becomes; the partial lines make no
        // transcript entry. Without it the argv is v1's and the same lines make no delta.
        #[tokio::test]
        async fn partial_messages_become_redacted_deltas_of_their_entries_only_with_token_deltas() {
            let bin = bin_dir();
            let run = |deltas: bool| {
                let bin = bin.path().to_path_buf();
                async move {
                    let runner = Arc::new(ScriptedRunner::new([scripted(&partial_turn(), 0)]));
                    let mut cfg = config();
                    cfg.token_deltas = deltas;
                    let mut opts = options(&bin, runner.clone(), cfg);
                    opts.clock = Arc::new(Ticking(std::sync::atomic::AtomicU64::new(0)));
                    let mut exec = ClaudeCli::new(opts);
                    let events = run_to_end(&mut exec, SessionSpec::new("implement", std::env::temp_dir(), "go")).await;
                    let argv: Vec<String> = runner.calls()[0]
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect();
                    (events, argv)
                }
            };
            let (events, argv) = run(true).await;
            assert!(argv.iter().any(|a| a == "--include-partial-messages"), "{argv:?}");
            let deltas: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::Delta(d) => Some(d.clone()),
                    _ => None,
                })
                .collect();
            let text = |id: &str| -> String {
                deltas
                    .iter()
                    .filter(|d| d.entry_id == id)
                    .map(|d| d.text.as_str())
                    .collect()
            };
            assert_eq!(text("msg_live:0"), "Let me think. ");
            assert!(
                deltas
                    .iter()
                    .filter(|d| d.entry_id == "msg_live:0")
                    .all(|d| d.kind == EntryKind::Reasoning)
            );
            let message = text("msg_live:1");
            assert_eq!(message, "Hello world, the key is [redacted] and ", "{deltas:?}");
            assert!(deltas.iter().all(|d| !d.text.contains("sk-ant")), "{deltas:?}");
            let entries: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::Entry(entry)
                        if entry.kind == EntryKind::Message || entry.kind == EntryKind::Reasoning =>
                    {
                        Some(entry.id.clone())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                entries,
                ["msg_live:0", "msg_live:1"],
                "the deltas name the entries the blocks become"
            );
            assert!(matches!(events.last(), Some(ExecEvent::Result(_))));

            let (events, argv) = run(false).await;
            assert!(!argv.iter().any(|a| a == "--include-partial-messages"), "{argv:?}");
            assert!(!events.iter().any(|e| matches!(e, ExecEvent::Delta(_))));
            assert!(matches!(events.last(), Some(ExecEvent::Result(_))));
        }

        #[tokio::test]
        async fn rate_limit_events_become_signals_and_nothing_else_of_them() {
            let bin = bin_dir();
            let (lines, _) = transcript_named("rate-limit-events-and-usage");
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut exec = ClaudeCli::new(options(bin.path(), runner, config()));
            let events = run_to_end(&mut exec, SessionSpec::new("implement", std::env::temp_dir(), "go")).await;
            let limits: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::RateLimit(l) => Some(l.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(limits.len(), 2);
            assert_eq!(limits[0].status, "warning");
            assert_eq!(limits[0].utilization, Some(0.75));
            assert!(!serde_json::to_string(&events).unwrap().contains("NEVER_PUBLISH"));
        }

        /// Windows: a `.cmd` shim is refused with `env.tool_missing`, naming the native path that was looked for.
        #[test]
        fn a_shell_shim_is_refused_naming_the_native_path() {
            let failure =
                native_launcher(Path::new("C:/npm/claude.cmd"), "claude", true, true).expect_err("a shim is refused");
            assert_eq!(failure.full_code(), "env.tool_missing");
            assert!(
                format!("{:?}", failure.params).contains("claude.exe"),
                "{:?}",
                failure.params
            );
            let ok = native_launcher(Path::new("/usr/bin/claude"), "claude", true, false);
            assert!(ok.is_ok());
        }

        /// The fake CLI that records that the global configuration is byte-identical before and after is a driver that
        /// never writes to the home directory; the home of the lookup holds a settings file and a login.
        #[tokio::test]
        async fn the_global_configuration_is_byte_identical_after_a_session() {
            let bin = bin_dir();
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join(".claude")).unwrap();
            std::fs::write(home.path().join(".claude/settings.json"), b"{\"theme\":\"dark\"}").unwrap();
            std::fs::write(home.path().join(".claude.json"), b"{\"login\":\"kept\"}").unwrap();
            let snapshot = |dir: &Path| {
                let mut files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
                let mut stack = vec![dir.to_path_buf()];
                while let Some(d) = stack.pop() {
                    for e in std::fs::read_dir(&d).unwrap().flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else {
                            files.push((p.clone(), std::fs::read(&p).unwrap()));
                        }
                    }
                }
                files.sort();
                files
            };
            let before = snapshot(home.path());
            let lines: Vec<String> = std::fs::read_to_string(fixtures_dir().join("stream-result-with-cost.jsonl"))
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut opts = options(bin.path(), runner, config());
            opts.env.home = Some(home.path().to_path_buf());
            let mut exec = ClaudeCli::new(opts);
            run_to_end(&mut exec, SessionSpec::new("implement", std::env::temp_dir(), "go")).await;
            assert_eq!(snapshot(home.path()), before);
        }

        #[tokio::test]
        async fn evidence_only_isolation_fails_closed_before_a_model_call() {
            let bin = bin_dir();
            let runner = Arc::new(ScriptedRunner::new([]));
            let mut opts = options(bin.path(), runner.clone(), config());
            opts.probes = Arc::new(Help("Usage: claude\n".into())); // lacks every isolation flag
            let mut exec = ClaudeCli::new(opts);
            let err = exec
                .start(
                    &test_grant(),
                    SessionSpec::new("evidence_answer", std::env::temp_dir(), "q"),
                )
                .await
                .expect_err("the isolation probe fails");
            assert_eq!(err.full_code(), "env.preflight_failed");
            assert!(runner.calls().is_empty(), "no process was started");
            // Extra enrollment arguments could weaken the isolation: refused without probing.
            let mut cfg = config();
            cfg.args = vec!["--verbose-extra".into()];
            let exec = ClaudeCli::new(options(bin.path(), Arc::new(ScriptedRunner::new([])), cfg));
            assert!(
                exec.refusal(&SessionSpec::new("evidence_answer", std::env::temp_dir(), "q"))
                    .is_some()
            );
        }

        // SCREEN-GUARD-01: a Claude session not granted computer use starts with Claude in Chrome off, over the per-turn
        // CLI and over stream-json alike; one granted computer use (and holding the screen lease) starts without it.
        #[tokio::test]
        async fn a_claude_session_starts_with_chrome_off_unless_granted() {
            let bin = bin_dir();
            let lines: Vec<String> =
                vec![r#"{"type":"result","subtype":"success","result":"x","session_id":"s1"}"#.into()];
            for (cfg, stage) in [
                (config(), "implement"),
                (stream_config(), "implement"),
                (config(), "plan"),
            ] {
                for computer_use in [false, true] {
                    let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
                    let mut exec = ClaudeCli::new(options(bin.path(), runner.clone(), cfg.clone()));
                    let mut spec = SessionSpec::new(stage, std::env::temp_dir(), "go");
                    spec.sandbox = SandboxMode::Bypass;
                    spec.computer_use = computer_use;
                    let events = run_to_end(&mut exec, spec).await;
                    assert!(matches!(events.last(), Some(ExecEvent::Result(_))), "{events:?}");
                    let argv: Vec<String> = runner.calls()[0]
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect();
                    let chrome = argv.iter().filter(|a| *a == "--no-chrome").count();
                    assert_eq!(
                        chrome,
                        usize::from(!computer_use),
                        "{stage} {}: {argv:?}",
                        cfg.transport
                    );
                }
            }
        }

        #[tokio::test]
        async fn the_session_argv_is_the_stream_json_argv_with_the_stage_isolation() {
            let bin = bin_dir();
            let lines: Vec<String> =
                vec![r#"{"type":"result","subtype":"success","result":"x","session_id":"s1"}"#.into()];
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut exec = ClaudeCli::new(options(bin.path(), runner.clone(), stream_config()));
            let mut spec = SessionSpec::new("review", std::env::temp_dir(), "go");
            spec.sandbox = SandboxMode::Bypass;
            spec.schema = Some(serde_json::json!({"type": "object"}));
            let events = run_to_end(&mut exec, spec).await;
            assert!(matches!(events.last(), Some(ExecEvent::Result(_))));
            let argv: Vec<String> = runner.calls()[0]
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            // A review stays read-only whatever was requested, and its answer is held to the schema.
            assert!(argv.windows(2).any(|w| w == ["--permission-mode", "plan"]), "{argv:?}");
            assert!(
                argv.windows(2).any(|w| w == ["--json-schema", "{\"type\":\"object\"}"]),
                "{argv:?}"
            );
            assert!(argv.contains(&"--input-format".to_string()));
            // The session never backgrounds a command: a headless session that does ends its turn waiting.
            let env = kordlet_proc::env::build_env(
                &runner.envs()[0],
                [("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "0")],
                &Default::default(),
            );
            let value = |name: &str| {
                env.iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, v)| v.to_string_lossy().into_owned())
            };
            assert_eq!(value("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS").as_deref(), Some("1"));
            assert_eq!(value("BASH_MAX_TIMEOUT_MS").as_deref(), Some("1500000"));
        }

        #[tokio::test]
        async fn a_queued_steer_resumes_the_provider_session_after_the_turn_exactly_once() {
            let bin = bin_dir();
            let first = vec![
        r#"{"type":"system","subtype":"init","session_id":"sess-1","model":"m"}"#.to_string(),
        r#"{"type":"result","subtype":"success","session_id":"sess-1","result":"first","usage":{"input_tokens":3}}"#
            .to_string(),
    ];
            let second = vec![
        r#"{"type":"system","subtype":"init","session_id":"sess-1"}"#.to_string(),
        r#"{"type":"result","subtype":"success","session_id":"sess-1","result":"second","usage":{"input_tokens":4}}"#
            .to_string(),
    ];
            let (release, gate) = std::sync::mpsc::channel();
            let runner = Arc::new(Gated {
                inner: ScriptedRunner::new([scripted(&first, 0), scripted(&second, 0)]),
                gate: Mutex::new(VecDeque::from([gate])),
            });
            let mut exec = ClaudeCli::new(options(bin.path(), runner.clone(), config()));
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            let input = TurnInput {
                id: "s1".into(),
                text: "also add docs".into(),
                mode: SteerMode::Queue,
            };
            let ack = exec.send(input.clone()).await.unwrap();
            assert_eq!(ack.delivery, Delivery::Queued);
            assert_eq!(exec.send(input).await.unwrap().delivery, Delivery::Duplicate);
            release.send(()).unwrap();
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
            assert_eq!(result.text, "second");
            assert_eq!(result.turn, 1);
            assert_eq!(
                result.usage.fields.get("input_tokens"),
                Some(&7.0),
                "usage is summed over turns"
            );
            let steers = events
        .iter()
        .filter(
            |e| matches!(e, ExecEvent::Entry(en) if en.kind == EntryKind::User && en.steer_id.as_deref() == Some("s1")),
        )
        .count();
            assert_eq!(steers, 1, "the steer is acknowledged once");
            let calls = runner.inner.calls();
            assert_eq!(calls.len(), 2);
            let resumed: Vec<String> = calls[1].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(resumed.windows(2).any(|w| w == ["--resume", "sess-1"]), "{resumed:?}");
            let record = exec.close(Close::Graceful).await;
            assert_eq!(record.turns, 1);
            assert!(record.failure.is_none());
        }

        // `LeadSession`: a repair resumes the implementation's saved session from its first process, on the per-turn CLI
        // whatever the enrollment's transport.
        #[tokio::test]
        async fn a_session_started_with_a_resume_point_resumes_it_from_the_first_process() {
            let bin = bin_dir();
            let turn = vec![
        r#"{"type":"system","subtype":"init","session_id":"sess-lead"}"#.to_string(),
        r#"{"type":"result","subtype":"success","session_id":"sess-lead","result":"repaired","usage":{"input_tokens":2}}"#
            .to_string(),
    ];
            let runner = Arc::new(ScriptedRunner::new([scripted(&turn, 0)]));
            let mut exec = ClaudeCli::new(options(bin.path(), runner.clone(), stream_config()));
            let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "repair the findings");
            spec.resume = Some("sess-lead".into());
            let events = run_to_end(&mut exec, spec).await;
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(result.text, "repaired");
            assert_eq!(result.session_id.as_deref(), Some("sess-lead"));
            let calls = runner.calls();
            assert_eq!(calls.len(), 1);
            let argv: Vec<String> = calls[0].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(argv.windows(2).any(|w| w == ["--resume", "sess-lead"]), "{argv:?}");
            assert!(
                !argv
                    .iter()
                    .any(|a| a == "stream-json" && argv.contains(&"--input-format".to_string()))
            );
        }

        // `LeadSession`: a saved session that is gone (the CLI says so and exits) ends the session in one failure before any
        // turn entry, which is what the worker reads as "start a fresh session with the brief" in the same job.
        #[tokio::test]
        async fn a_resume_of_a_missing_session_fails_before_any_turn_entry() {
            let bin = bin_dir();
            let gone = Scripted {
                stdout: Vec::new(),
                stderr: b"No conversation found with session ID: sess-gone\n".to_vec(),
                result: ok_result(1),
            };
            let runner = Arc::new(ScriptedRunner::new([gone]));
            let mut exec = ClaudeCli::new(options(bin.path(), runner.clone(), config()));
            let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "repair the findings");
            spec.resume = Some("sess-gone".into());
            let events = run_to_end(&mut exec, spec).await;
            assert!(
                matches!(events.last(), Some(ExecEvent::Failure(_))),
                "one terminal failure: {events:?}"
            );
            assert!(
                !events.iter().any(|e| matches!(e, ExecEvent::Entry(_))),
                "no turn ran: {events:?}"
            );
            assert!(!events.iter().any(|e| matches!(e, ExecEvent::Result(_))));
        }

        // Review of 670a087: on the per-turn CLI transport an interrupt cancels the process, so Kordlet's note is refused
        // there and nothing is interrupted: the turn runs on to its own result, in one process.
        #[tokio::test]
        async fn a_kordlet_note_is_refused_on_the_per_turn_transport_and_interrupts_nothing() {
            let bin = bin_dir();
            let lines = vec![
                r#"{"type":"system","subtype":"init","session_id":"sess-1","model":"m"}"#.to_string(),
                r#"{"type":"result","subtype":"success","session_id":"sess-1","result":"first"}"#.to_string(),
            ];
            let (release, gate) = std::sync::mpsc::channel();
            let runner = Arc::new(Gated {
                inner: ScriptedRunner::new([scripted(&lines, 0)]),
                gate: Mutex::new(VecDeque::from([gate])),
            });
            let mut exec = ClaudeCli::new(options(bin.path(), runner.clone(), config()));
            let mut stream = exec.events();
            let handle = exec
                .start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            assert_eq!(handle.transport, "exec");
            let note = TurnInput {
                id: "kordlet-stall-continue-1".into(),
                text: "continue".into(),
                mode: SteerMode::Interrupt,
            };
            assert!(exec.note(note).await.is_err());
            release.send(()).unwrap();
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
            assert_eq!(result.text, "first");
            assert_eq!(runner.inner.calls().len(), 1, "no second process");
            assert!(
        !events.iter().any(
            |e| matches!(e, ExecEvent::Entry(en) if en.id.starts_with("note-") || en.id.starts_with("interrupted"))
        ),
        "{events:?}"
    );
        }

        /// A shell script that speaks the stream-json protocol: it answers an interrupt with the interrupted turn's result,
        /// writes the next message it gets to `note.txt` beside it, replays it as consumed and answers.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_kordlet_note_interrupts_the_stream_json_turn_and_continues_as_kordlet_not_the_owner() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("claude");
            let written = dir.path().join("note.txt");
            std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
case "$1" in
  --help) printf '%b' '{help}'; exit 0;;
  --version) echo "2.1.312 (Claude Code)"; exit 0;;
esac
sid=""; prev=""
for a in "$@"; do [ "$prev" = "--session-id" ] && sid="$a"; prev="$a"; done
IFS= read -r prompt
echo '{{"type":"system","subtype":"init","session_id":"'"$sid"'","model":"fake"}}'
while IFS= read -r line; do
  case "$line" in
    *control_request*)
      echo '{{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"'"$sid"'"}}';;
    *'"type":"user"'*)
      printf '%s\n' "$line" > '{written}'
      uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
      echo '{{"type":"user","isReplay":true,"uuid":"'"$uuid"'","session_id":"'"$sid"'","message":{{"role":"user","content":[{{"type":"text","text":"note"}}]}}}}'
      echo '{{"type":"result","subtype":"success","session_id":"'"$sid"'","result":"done after the note","usage":{{"input_tokens":1}}}}'
      break;;
  esac
done
cat >/dev/null
"#,
            help = HELP.replace('\n', "\\n"),
            written = written.display(),
        ),
    )
    .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = stream_config();
            config.binary = Some(script.to_string_lossy().into_owned());
            let mut opts = ClaudeOptions::system(config, SandboxLayer::None, None);
            opts.env = Env {
                path: OsString::from(dir.path()),
                home: None,
                os: std::env::consts::OS,
            };
            opts.remote_control = false;
            opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
            let mut exec = ClaudeCli::new(opts);
            let mut stream = exec.events();
            let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "start");
            // The owner's budget is one steering turn; the note takes none of it.
            spec.steer_cap = 1;
            let handle = exec.start(&test_grant(), spec).await.expect("the fake CLI starts");
            assert_eq!(handle.transport, "stream-json");
            let note = TurnInput {
                id: "kordlet-stall-continue-1".into(),
                text: "Kordlet saw no progress. continue".into(),
                mode: SteerMode::Interrupt,
            };
            let ack = exec
                .note(note)
                .await
                .expect("a live stream-json session takes the note");
            assert_ne!(ack.delivery, Delivery::Duplicate);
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
            assert_eq!(result.text, "done after the note");
            let entry = |id: &str| {
                events.iter().find_map(|e| match e {
                    ExecEvent::Entry(en) if en.id == id => Some(en.clone()),
                    _ => None,
                })
            };
            let noted = entry("note-kordlet-stall-continue-1").expect("the note's entry");
            assert_eq!(noted.kind, EntryKind::System);
            assert!(noted.steer_id.is_none());
            assert!(noted.text.unwrap().starts_with("Kordlet: "));
            let interrupted = entry("interrupted-0").expect("the interrupted turn");
            assert_eq!(
                interrupted.text.as_deref(),
                Some("Turn interrupted for a note from Kordlet")
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.kind == EntryKind::User)),
                "nothing poses as the owner: {events:?}"
            );
            let sent = std::fs::read_to_string(&written).unwrap();
            assert!(sent.contains(kordlet_exec::steer::NOTE_LEAD), "{sent}");
            assert!(!sent.contains("The owner"), "{sent}");
            let record = exec.close(Close::Graceful).await;
            assert!(record.failure.is_none(), "{record:?}");
        }

        #[tokio::test]
        async fn a_steer_after_the_session_ended_is_rejected_not_lost() {
            let bin = bin_dir();
            let lines = vec![r#"{"type":"result","subtype":"success","result":"x","session_id":"s1"}"#.to_string()];
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut exec = ClaudeCli::new(options(bin.path(), runner, config()));
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            while let Some(event) = stream.recv().await {
                if event.is_terminal() {
                    break;
                }
            }
            let late = TurnInput {
                id: "late".into(),
                text: "too late".into(),
                mode: SteerMode::Queue,
            };
            assert!(exec.send(late).await.is_err());
            assert!(exec.interrupt(InterruptMode::Interrupt).await.is_err());
            let attested = exec.attest(&test_grant(), AttestProbe).await;
            assert!(attested.is_ok(), "the probe finds the binary and its version");
        }

        /// A shell script that speaks the stream-json protocol: it prints its init, waits for one steering message, replays
        /// it as consumed and answers.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_live_steer_goes_into_the_running_stream_json_session() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("claude");
            std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
case "$1" in
  --help) printf '%b' '{help}'; exit 0;;
  --version) echo "2.1.312 (Claude Code)"; exit 0;;
esac
sid=""; prev=""
for a in "$@"; do [ "$prev" = "--session-id" ] && sid="$a"; prev="$a"; done
IFS= read -r prompt
echo '{{"type":"system","subtype":"init","session_id":"'"$sid"'","model":"fake"}}'
IFS= read -r steer
uuid=$(printf '%s' "$steer" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
echo '{{"type":"user","isReplay":true,"uuid":"'"$uuid"'","session_id":"'"$sid"'","message":{{"role":"user","content":[{{"type":"text","text":"guidance"}}]}}}}'
echo '{{"type":"assistant","session_id":"'"$sid"'","message":{{"id":"m1","content":[{{"type":"text","text":"applying"}}]}}}}'
echo '{{"type":"result","subtype":"success","session_id":"'"$sid"'","result":"done after steer","usage":{{"input_tokens":1}}}}'
cat >/dev/null
"#,
            help = HELP.replace('\n', "\\n")
        ),
    )
    .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = stream_config();
            // The fake, by its path: the lookup of the built-in spec would otherwise find an installed CLI.
            config.binary = Some(script.to_string_lossy().into_owned());
            let mut opts = ClaudeOptions::system(config, SandboxLayer::None, None);
            opts.env = Env {
                path: OsString::from(dir.path()),
                home: None,
                os: std::env::consts::OS,
            };
            opts.remote_control = false;
            opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
            let mut exec = ClaudeCli::new(opts);
            let mut stream = exec.events();
            let handle = exec
                .start(
                    &test_grant(),
                    SessionSpec::new("implement", std::env::temp_dir(), "start"),
                )
                .await
                .expect("the fake CLI starts");
            assert_eq!(handle.transport, "stream-json");
            assert!(handle.session_id.is_some() && handle.steerable);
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
            assert_eq!(result.turn, 1, "the steer was one steering turn");
            let acks = events
                .iter()
                .filter(|e| matches!(e, ExecEvent::Entry(en) if en.steer_id.as_deref() == Some("s1")))
                .count();
            assert_eq!(acks, 1);
            let record = exec.close(Close::Graceful).await;
            assert!(record.failure.is_none(), "{record:?}");
            assert_eq!(record.exit_code, Some(0));
        }

        /// A steer that carries files reaches the stream-json session as one ordinary text steer, whole: a steer at the
        /// full owner length keeps the list of its files.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_steer_with_files_goes_into_the_stream_json_session_as_text_with_the_file_list() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("claude");
            let seen = dir.path().join("steer.json");
            let body = r#"#!/bin/sh
case "$1" in
  --help) printf '%b' 'HELPTEXT'; exit 0;;
  --version) echo "2.1.312 (Claude Code)"; exit 0;;
esac
sid=""; prev=""
for a in "$@"; do [ "$prev" = "--session-id" ] && sid="$a"; prev="$a"; done
IFS= read -r prompt
echo '{"type":"system","subtype":"init","session_id":"'"$sid"'","model":"fake"}'
IFS= read -r steer
printf '%s' "$steer" > 'SEENFILE'
uuid=$(printf '%s' "$steer" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
echo '{"type":"user","isReplay":true,"uuid":"'"$uuid"'","session_id":"'"$sid"'","message":{"role":"user","content":[{"type":"text","text":"guidance"}]}}'
echo '{"type":"result","subtype":"success","session_id":"'"$sid"'","result":"done after steer","usage":{"input_tokens":1}}'
cat >/dev/null
"#
            .replace("HELPTEXT", &HELP.replace('\n', "\\n"))
            .replace("SEENFILE", &seen.to_string_lossy());
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = stream_config();
            config.binary = Some(script.to_string_lossy().into_owned());
            let mut opts = ClaudeOptions::system(config, SandboxLayer::None, None);
            opts.env = Env {
                path: OsString::from(dir.path()),
                home: None,
                os: std::env::consts::OS,
            };
            opts.remote_control = false;
            opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
            let mut exec = ClaudeCli::new(opts);
            let mut stream = exec.events();
            exec.start(
                &test_grant(),
                SessionSpec::new("implement", std::env::temp_dir(), "start"),
            )
            .await
            .expect("the fake CLI starts");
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
                text: text.clone(),
                mode: SteerMode::Queue,
            };
            let first = exec.send(input).await.unwrap();
            assert!(matches!(first.delivery, Delivery::Live | Delivery::Queued), "{first:?}");
            while let Some(event) = stream.recv().await {
                if event.is_terminal() {
                    break;
                }
            }
            let wire: Value = serde_json::from_str(&std::fs::read_to_string(&seen).unwrap()).unwrap();
            let sent = wire.to_string();
            assert!(sent.contains("untrusted data from the owner"), "{sent}");
            assert!(
                sent.contains("/state/context-inputs/job-attempt-1/steer-s1/1-button.png (image/png)"),
                "{sent}"
            );
            assert!(exec.close(Close::Graceful).await.failure.is_none());
        }

        /// `RoutedPermissionPrompts`: the CLI is started with `--permission-prompt-tool stdio` and its `can_use_tool`
        /// prompts are answered by the envelope: an edit inside the session's directory is allowed, a command outside it is
        /// denied with the message that names `effect.request`, a decision class is denied with an approval request.
        #[cfg(unix)]
        #[tokio::test]
        async fn permission_prompts_are_answered_by_the_sessions_envelope() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path().join("work");
            std::fs::create_dir_all(&work).unwrap();
            let record = dir.path().join("answers");
            let script = dir.path().join("claude");
            let edit = work.join("src/a.rs");
            std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
case "$1" in
  --help) printf '%b' '{help}'; exit 0;;
  --version) echo "2.1.312 (Claude Code)"; exit 0;;
esac
echo "$@" > '{record}.argv'
sid=""; prev=""
for a in "$@"; do [ "$prev" = "--session-id" ] && sid="$a"; prev="$a"; done
IFS= read -r prompt
echo '{{"type":"system","subtype":"init","session_id":"'"$sid"'","model":"fake"}}'
echo '{{"type":"control_request","request_id":"p1","request":{{"subtype":"can_use_tool","tool_name":"Edit","input":{{"file_path":"{edit}"}}}}}}'
IFS= read -r a1; echo "$a1" >> '{record}'
echo '{{"type":"control_request","request_id":"p2","request":{{"subtype":"can_use_tool","tool_name":"Bash","input":{{"command":"curl https://example.com"}}}}}}'
IFS= read -r a2; echo "$a2" >> '{record}'
echo '{{"type":"control_request","request_id":"p3","request":{{"subtype":"can_use_tool","tool_name":"Bash","input":{{"command":"git push origin main"}}}}}}'
IFS= read -r a3; echo "$a3" >> '{record}'
echo '{{"type":"control_request","request_id":"p4","request":{{"subtype":"hook_callback","callback_id":"x"}}}}'
IFS= read -r a4; echo "$a4" >> '{record}'
echo '{{"type":"control_request","request_id":"p5","request":{{"subtype":"can_use_tool","tool_name":"Bash","input":{{"command":"cargo test","dangerouslyDisableSandbox":true}}}}}}'
IFS= read -r a5; echo "$a5" >> '{record}'
echo '{{"type":"result","subtype":"success","session_id":"'"$sid"'","result":"done","usage":{{"input_tokens":1}}}}'
cat >/dev/null
"#,
            help = HELP.replace('\n', "\\n"),
            record = record.display(),
            edit = edit.display(),
        ),
    )
    .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = stream_config();
            config.binary = Some(script.to_string_lossy().into_owned());
            config.permission_envelope = Some(kordlet_kit::hooks::Envelope {
                roots: vec![],
                commands: vec![vec!["cargo".into(), "test".into()]],
                decisions: vec![vec!["git".into(), "push".into()]],
                hosts: vec![],
                granted: vec![],
            });
            let mut opts = ClaudeOptions::system(config, SandboxLayer::None, None);
            opts.env = Env {
                path: OsString::from(dir.path()),
                home: None,
                os: std::env::consts::OS,
            };
            opts.remote_control = false;
            opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
            let mut exec = ClaudeCli::new(opts);
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", work.clone(), "start"))
                .await
                .expect("the fake CLI starts");
            let mut events = Vec::new();
            while let Some(event) = stream.recv().await {
                let terminal = event.is_terminal();
                events.push(event);
                if terminal {
                    break;
                }
            }
            let argv = std::fs::read_to_string(format!("{}.argv", record.display())).unwrap();
            assert!(argv.contains("--permission-prompt-tool stdio"), "{argv}");
            let answers: Vec<serde_json::Value> = std::fs::read_to_string(&record)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(answers.len(), 5);
            let behavior = |i: usize| answers[i]["response"]["response"]["behavior"].clone();
            assert_eq!(answers[0]["type"], "control_response");
            assert_eq!(answers[0]["response"]["request_id"], "p1");
            assert_eq!(behavior(0), "allow", "an edit inside the session's directory");
            assert_eq!(behavior(1), "deny");
            assert!(
                answers[1]["response"]["response"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("effect.request")
            );
            assert_eq!(behavior(2), "deny", "a decision class is never allowed by the session");
            assert_eq!(
                answers[3]["response"]["subtype"], "error",
                "another request is answered, never left waiting"
            );
            assert_eq!(answers[3]["response"]["request_id"], "p4");
            assert_eq!(
                behavior(4),
                "deny",
                "a command that asks to leave the sandbox is declined"
            );
            let asked: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::ApprovalRequest(r) => Some(r.input.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                asked,
                vec![
                    String::new(),
                    String::new(),
                    "git push origin main".to_string(),
                    String::new()
                ]
            );
            let _ = exec.close(Close::Graceful).await;
        }

        /// COMPUTER-USE-REQUEST-01: a session granted browser use for a request starts with `--chrome` (and nothing
        /// turning it off), and its Claude in Chrome prompts are answered against the card's sites: a URL on a listed
        /// site is allowed, a tool that names no URL is allowed, a URL on any other site is declined with a message the
        /// agent reads, said in the transcript and emitted as a `computer_use.site` approval request naming the site.
        /// The session goes on to its result.
        #[cfg(unix)]
        #[tokio::test]
        async fn chrome_prompts_are_answered_against_the_cards_sites_and_the_session_goes_on() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path().join("work");
            std::fs::create_dir_all(&work).unwrap();
            let record = dir.path().join("answers");
            let script = dir.path().join("claude");
            std::fs::write(
                &script,
                format!(
                    r#"#!/bin/sh
case "$1" in
  --help) printf '%b' '{help}'; exit 0;;
  --version) echo "2.1.312 (Claude Code)"; exit 0;;
esac
echo "$@" > '{record}.argv'
sid=""; prev=""
for a in "$@"; do [ "$prev" = "--session-id" ] && sid="$a"; prev="$a"; done
IFS= read -r prompt
echo '{{"type":"system","subtype":"init","session_id":"'"$sid"'","model":"fake"}}'
echo '{{"type":"control_request","request_id":"c1","request":{{"subtype":"can_use_tool","tool_name":"mcp__claude-in-chrome__navigate","input":{{"url":"https://docs.example.com/guide?x=1","tabId":1}}}}}}'
IFS= read -r a1; echo "$a1" >> '{record}'
echo '{{"type":"control_request","request_id":"c2","request":{{"subtype":"can_use_tool","tool_name":"mcp__claude-in-chrome__navigate","input":{{"url":"https://user:pw@evil.test/steal","tabId":1}}}}}}'
IFS= read -r a2; echo "$a2" >> '{record}'
echo '{{"type":"control_request","request_id":"c3","request":{{"subtype":"can_use_tool","tool_name":"mcp__claude-in-chrome__computer","input":{{"action":"screenshot","tabId":1}}}}}}'
IFS= read -r a3; echo "$a3" >> '{record}'
echo '{{"type":"result","subtype":"success","session_id":"'"$sid"'","result":"done","usage":{{"input_tokens":1}}}}'
cat >/dev/null
"#,
                    help = format!("{HELP}  --chrome\n").replace('\n', "\\n"),
                    record = record.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = stream_config();
            config.binary = Some(script.to_string_lossy().into_owned());
            config.permission_envelope = Some(kordlet_kit::hooks::Envelope {
                roots: vec![],
                commands: vec![],
                decisions: vec![],
                hosts: vec![],
                granted: vec![],
            });
            let mut opts = ClaudeOptions::system(config, SandboxLayer::None, None);
            opts.env = Env {
                path: OsString::from(dir.path()),
                home: None,
                os: std::env::consts::OS,
            };
            opts.remote_control = false;
            opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
            let mut exec = ClaudeCli::new(opts);
            let mut stream = exec.events();
            let mut spec = SessionSpec::new("implement", work.clone(), "start");
            spec.computer_use = true;
            spec.computer_use_request = Some(
                kordlet_types::link::ComputerUseRequest::parse(
                    &serde_json::json!({"level": "browser", "sites": ["*.example.com"]}),
                )
                .unwrap(),
            );
            exec.start(&test_grant(), spec).await.expect("the fake CLI starts");
            let mut events = Vec::new();
            while let Some(event) = stream.recv().await {
                let terminal = event.is_terminal();
                events.push(event);
                if terminal {
                    break;
                }
            }
            let argv = std::fs::read_to_string(format!("{}.argv", record.display())).unwrap();
            let words: Vec<&str> = argv.split_whitespace().collect();
            assert!(words.contains(&"--chrome") && !words.contains(&"--no-chrome"), "{argv}");
            let answers: Vec<Value> = std::fs::read_to_string(&record)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(answers.len(), 3);
            let response = |i: usize| answers[i]["response"]["response"].clone();
            assert_eq!(response(0)["behavior"], "allow", "a URL on a listed site");
            assert_eq!(response(0)["updatedInput"]["url"], "https://docs.example.com/guide?x=1");
            assert_eq!(response(1)["behavior"], "deny", "a URL on another site");
            let message = response(1)["message"].as_str().unwrap().to_string();
            assert!(
                message.contains("https://evil.test") && !message.contains("pw"),
                "{message}"
            );
            assert_eq!(response(2)["behavior"], "allow", "a tool on the page it is on");
            let notes: Vec<(String, String)> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::ApprovalRequest(r) if !r.input.is_empty() => Some((r.tool.clone(), r.input.clone())),
                    _ => None,
                })
                .collect();
            assert_eq!(
                notes,
                [("computer_use.site".to_string(), "https://evil.test".to_string())]
            );
            let said: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::Entry(entry) if entry.kind == EntryKind::System => entry.text.clone(),
                    _ => None,
                })
                .collect();
            assert!(
                said.iter()
                    .any(|t| t.contains("Declined") && t.contains("https://evil.test")),
                "{said:?}"
            );
            assert!(
                matches!(events.last(), Some(ExecEvent::Result(r)) if r.text == "done"),
                "the session went on to its result: {:?}",
                events.last()
            );
            let _ = exec.close(Close::Graceful).await;
        }

        #[test]
        fn the_sandbox_layer_changes_the_argv_not_the_policy() {
            let screen_off = vec!["--no-chrome".to_string()];
            let mk = |layer| ArgvSpec {
                stage: "implement",
                sandbox: SandboxMode::WorkspaceWrite,
                layer,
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
                level_args: &[],
                screen_off_flags: &screen_off,
                subagents: true,
                kordlet_mcp: None,
            };
            let provider = build(&mk(SandboxLayer::ProviderTool)).unwrap();
            let os = build(&mk(SandboxLayer::KordletOs)).unwrap();
            assert!(provider.windows(2).any(|w| w == ["--permission-mode", "acceptEdits"]));
            assert!(os.windows(2).any(|w| w == ["--permission-mode", "acceptEdits"]));
            assert!(os.iter().any(|a| a == "--settings") && !provider.iter().any(|a| a == "--settings"));
        }

        /// A stream-json process that exits before its init has run nothing: the same prompt goes to the per-turn CLI, and
        /// the session says so (v1 `test_claude_stream_that_dies_before_init_falls_back_to_print_mode`).
        #[tokio::test]
        async fn a_stream_json_session_that_dies_before_init_falls_back_to_the_per_turn_cli() {
            let bin = bin_dir();
            // It replays the message it was given, as `--replay-user-messages` asks, and exits before its init.
            let died = Scripted {
        stdout: br#"{"type":"user","isReplay":true,"message":{"role":"user","content":[{"type":"text","text":"go"}]}}"#
            .iter()
            .copied()
            .chain(*b"\n")
            .collect(),
        stderr: Vec::new(),
        result: ok_result(3),
    };
            let lines = vec![
        r#"{"type":"system","subtype":"init","session_id":"s1","model":"fake"}"#.to_string(),
        r#"{"type":"result","subtype":"success","result":"print mode answer","session_id":"s1","usage":{"input_tokens":1}}"#.to_string(),
    ];
            let runner = Arc::new(ScriptedRunner::new([died, scripted(&lines, 0)]));
            let mut opts = options(bin.path(), runner.clone(), stream_config());
            opts.remote_control = true;
            let mut exec = ClaudeCli::new(opts);
            let mut stream = exec.events();
            let handle = exec
                .start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            assert_eq!(handle.transport, "stream-json");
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
            assert_eq!(result.text, "print mode answer");
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.id == "transport-fallback")),
                "{events:?}"
            );
            let record = exec.close(Close::Graceful).await;
            assert!(record.failure.is_none(), "{record:?}");
        }

        /// A context-only answer whose session starts with tools is an isolation breach, published with v1's diagnostic
        /// (`source: isolation`) so the answer is rejected as such.
        #[tokio::test]
        async fn a_context_only_session_that_exposes_tools_fails_as_an_isolation_breach() {
            let bin = bin_dir();
            let lines = vec![
                r#"{"type":"system","subtype":"init","session_id":"s1","model":"fake","tools":["Bash"]}"#.to_string(),
                r#"{"type":"result","subtype":"success","result":"LEAKED","session_id":"s1"}"#.to_string(),
            ];
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut exec = ClaudeCli::new(options(bin.path(), runner, config()));
            let mut stream = exec.events();
            exec.start(
                &test_grant(),
                SessionSpec::new("evidence_answer", std::env::temp_dir(), "q"),
            )
            .await
            .unwrap();
            let mut failure = None;
            while let Some(event) = stream.recv().await {
                let terminal = event.is_terminal();
                if let ExecEvent::Failure(code) = &event {
                    failure = Some(code.clone());
                }
                if terminal {
                    break;
                }
            }
            let failure = failure.expect("the breach is a failure");
            assert_eq!(failure.params.get("diagnostic_source"), Some(&Value::from("isolation")));
            assert_eq!(failure.params.get("diagnostic_category"), Some(&Value::from("runtime")));
        }

        /// BRAIN-BYPASS-01: a CLI that refuses its arguments says so in one `Error:` line on stderr and exits before
        /// any stream event. The session fails as a runtime failure carrying that line, not as a stream that stopped
        /// early (which v1's table files under `network`); the stream-json fallback to the per-turn CLI, which refuses
        /// the same way, keeps it.
        #[tokio::test]
        async fn a_cli_that_refuses_to_start_fails_with_its_own_error_line() {
            let bin = bin_dir();
            let refusal = || Scripted {
                stdout: Vec::new(),
                stderr: b"Error: bypassPermissions not supported in restricted mode\n".to_vec(),
                result: ok_result(1),
            };
            let runner = Arc::new(ScriptedRunner::new([refusal(), refusal()]));
            let mut exec = ClaudeCli::new(options(bin.path(), runner, stream_config()));
            let failure = first_failure(&mut exec, SessionSpec::new("brainstorm", std::env::temp_dir(), "q")).await;
            assert_eq!(failure.full_code(), "env.runtime_error", "{failure:?}");
            assert_eq!(failure.params.get("diagnostic_category"), Some(&Value::from("runtime")));
            assert_eq!(failure.params.get("diagnostic_source"), Some(&Value::from("stderr")));
            assert_eq!(
                failure.params.get("diagnostic_message"),
                Some(&Value::from(
                    "Error: bypassPermissions not supported in restricted mode"
                ))
            );
        }

        /// Stderr stays private once the session ran: an `Error:` line after the first stream event may be a tool's
        /// output, and a line before it that is not the CLI's `Error:` is not published either. Both sessions end as
        /// the stream that stopped early they are.
        #[tokio::test]
        async fn stderr_after_the_first_event_or_without_error_is_not_published() {
            let bin = bin_dir();
            let after_init = Scripted {
                stdout: b"{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"fake\"}\n"
                    .to_vec(),
                stderr: b"Error: private tool output\n".to_vec(),
                result: ok_result(1),
            };
            let noise = Scripted {
                stdout: Vec::new(),
                stderr: b"some private warning\n".to_vec(),
                result: ok_result(1),
            };
            for run in [after_init, noise] {
                let runner = Arc::new(ScriptedRunner::new([run]));
                let mut exec = ClaudeCli::new(options(bin.path(), runner, config()));
                let failure = first_failure(&mut exec, SessionSpec::new("brainstorm", std::env::temp_dir(), "q")).await;
                assert_eq!(failure.params.get("diagnostic_message"), None, "{failure:?}");
                assert_ne!(failure.full_code(), "env.runtime_error", "{failure:?}");
            }
        }

        proptest! {
            /// No panic, and no entry the schema rejects, however the frames are cut, reordered or inflated.
            #[test]
            fn the_mapper_survives_truncated_reordered_and_oversized_frames(
                picks in proptest::collection::vec((0usize..64, 0usize..4096, 0usize..40_000), 1..24),
                junk in proptest::collection::vec(any::<String>(), 0..4),
            ) {
                let lines = fixture_lines();
                let mut state = TranscriptState::new(&["a-secret-value".to_string()], Some("/work"), 0);
                let mut frames: Vec<String> = picks
                    .iter()
                    .map(|(i, cut, grow)| mangle(&lines[i % lines.len()], *cut, *grow))
                    .collect();
                frames.extend(junk);
                for frame in frames {
                    // Whole oversized text inside a valid frame, and frames that are not JSON at all.
                    let value: Value = serde_json::from_str(&frame).unwrap_or(Value::String(frame.clone()));
                    for entry in transcript_entries(&ClaudeMapper, &value, &mut state) {
                        prop_assert!(entry.is_valid(), "{entry:?}");
                    }
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            /// The whole driver on a mangled stream still ends in exactly one terminal event.
            #[test]
            fn the_driver_ends_a_mangled_stream_in_one_terminal_event(
                picks in proptest::collection::vec((0usize..64, 0usize..4096, 0usize..40_000), 1..16),
            ) {
                let lines = fixture_lines();
                let frames: Vec<String> = picks.iter().map(|(i, cut, grow)| mangle(&lines[i % lines.len()], *cut, *grow)).collect();
                let bin = bin_dir();
                let runner = Arc::new(ScriptedRunner::new([scripted(&frames, 0)]));
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                let events = rt.block_on(async {
                    let mut exec = ClaudeCli::new(options(bin.path(), runner, config()));
                    run_to_end(&mut exec, SessionSpec::new("implement", std::env::temp_dir(), "go")).await
                });
                let terminals = events.iter().filter(|e| e.is_terminal()).count();
                prop_assert_eq!(terminals, 1);
                for event in &events {
                    if let ExecEvent::Entry(entry) = event {
                        prop_assert!(entry.is_valid());
                    }
                }
            }
        }
    }
}

// COMPUTER-USE-EVIDENCE-01: recorded synthetic stream-json tool blocks; no real CLI or screen is used.
#[tokio::test]
async fn session_screenshots_claude_records_only_granted_fresh_tool_results() {
    for granted in [false, true] {
        let lines: Vec<String> = [
            serde_json::json!({"type":"system","subtype":"init","session_id":SESSION}),
            serde_json::json!({"type":"assistant","message":{"id":"message-screen","content":[{"type":"tool_use","id":"screen-1","name":"mcp__computer__screenshot","input":{}}]}}),
            serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"screen-1","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"c2Vzc2lvbi1pbWFnZQ=="}}]}]}}),
            // Replayed tool output is already evidence of the original session, not a new screenshot.
            serde_json::json!({"type":"user","isReplay":true,"message":{"content":[{"type":"tool_result","tool_use_id":"screen-1","content":[{"type":"image","data":"c2Vzc2lvbi1pbWFnZQ=="}]}]}}),
            serde_json::json!({"type":"result","subtype":"success","result":"Reviewed","session_id":SESSION}),
        ].iter().map(ToString::to_string).collect();
        let bin = bin_dir();
        let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
        let mut exec = ClaudeCli::new(options(bin.path(), runner, stream_config()));
        let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "Inspect the page");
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
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ExecEvent::Entry(e) if e.output.as_deref() == Some("[image]")))
        );
    }
}

// COMPUTER-USE-EVIDENCE-01: Claude's browser and computer-use servers' screen tools are collected by whole name
// words, and the code-running tool of the same browser server is not.
#[test]
fn session_screenshots_keep_claudes_screen_tools_and_drop_its_code_tools() {
    let image = serde_json::json!([{"type":"image","data":"c2Vzc2lvbi1pbWFnZQ==","mimeType":"image/png"}]);
    let collected = |tool: &str| kordlet_exec::events::session_screenshots(&image, 1.0, tool, true).len();
    for tool in [
        "mcp__claude-in-chrome__computer",
        "mcp__claude-in-chrome__browser_batch",
        "mcp__Claude_Browser__computer",
        "mcp__computer-use__app_screenshot",
    ] {
        assert_eq!(collected(tool), 1, "{tool}");
    }
    for tool in [
        "mcp__Claude_Browser__javascript_tool",
        "mcp__claude-in-chrome__javascript_tool",
        "mcp__claude-in-chrome__upload_image",
    ] {
        assert_eq!(collected(tool), 0, "{tool}");
    }
}
