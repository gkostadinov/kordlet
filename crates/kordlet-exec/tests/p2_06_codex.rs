//! The Codex drivers of work package P2-06, driven through fake processes and recorded wire transcripts.
//!
//! No real `codex` binary, login or global configuration is touched: transcripts replay through a scripted runner
//! (the app-server's handshake answers are written out in front of them), and the live steering test runs a small
//! shell script that speaks the app-server JSON-RPC.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kordlet_exec::codex::appserver::CodexAppServer;
use kordlet_exec::codex::exec::{CodexExec, CodexOptions};
use kordlet_exec::codex::map::CodexMapper;
use kordlet_exec::contract::{Case, Close, Delivery, Executor, SessionSpec, TurnInput, conformance};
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

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/fixtures/wire/codex/0.153.4")
}

/// Answers every probe with a help text that offers the app-server and every isolation flag.
struct Help;

impl ProbeRunner for Help {
    fn output(&self, _binary: &Path, args: &[&str]) -> Option<String> {
        if args.first() == Some(&"features") {
            let spec = kordlet_exec::registry::codex();
            return Some(
                spec.cli
                    .unwrap()
                    .evidence_features
                    .iter()
                    .map(|f| format!("{f} stable true\n"))
                    .collect(),
            );
        }
        Some(
            "Usage: codex app-server [OPTIONS]\n --json --ephemeral --sandbox --ignore-user-config --ignore-rules --strict-config --disable\n"
                .into(),
        )
    }
}

fn bin_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(if cfg!(windows) { "codex.exe" } else { "codex" });
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

fn options(bin: &Path, runner: Arc<dyn Runner>, transport: &str) -> CodexOptions {
    let mut config = ExecutorConfig::new("codex");
    config.transport = transport.into();
    // Named explicitly: the lookup of the built-in spec would otherwise find an installed CLI.
    config.binary = Some(
        bin.join(if cfg!(windows) { "codex.exe" } else { "codex" })
            .to_string_lossy()
            .into_owned(),
    );
    let mut opts = CodexOptions::system(config, SandboxLayer::None, None);
    opts.env = Env {
        path: OsString::from(bin),
        home: None,
        os: std::env::consts::OS,
    };
    opts.probes = Arc::new(Help);
    opts.runner = runner;
    opts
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

/// What a real app-server answers, by request id, before and around the recorded notifications: the handshake, the
/// rate-limit read, the thread, its name and the first turn.
fn handshake() -> Vec<String> {
    vec![
        r#"{"id":1,"result":{"userAgent":"fake"}}"#.into(),
        r#"{"id":2,"result":{}}"#.into(),
        format!(r#"{{"id":3,"result":{{"thread":{{"id":"{SESSION}"}}}}}}"#),
        r#"{"id":4,"result":{}}"#.into(),
        r#"{"id":5,"result":{"turn":{"id":"turn-1","status":"inProgress"}}}"#.into(),
    ]
}

fn recorded(file: &str) -> Vec<String> {
    std::fs::read_to_string(fixtures_dir().join(file))
        .unwrap()
        .lines()
        .map(|l| {
            l.replace("${session_id}", SESSION)
                .replace("${cwd}", &std::env::temp_dir().to_string_lossy())
        })
        .collect()
}

fn case_meta(name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixtures_dir().join(format!("{name}.case.json"))).unwrap()).unwrap()
}

/// A scripted answer for a case: an app-server case gets the handshake in front of its notifications.
fn answer(case: &Case) -> (Scripted, String) {
    let meta = case_meta(&case.name);
    let transport = meta["transport"].as_str().unwrap().to_string();
    let mut lines = if transport == "app-server" {
        handshake()
    } else {
        Vec::new()
    };
    lines.extend(recorded(meta["transcript"].as_str().unwrap()));
    (
        scripted(&lines, meta["exit_code"].as_i64().unwrap_or(0) as i32),
        transport,
    )
}

async fn drain(exec: &mut dyn Executor, stream: &mut kordlet_exec::events::ExecEventStream) -> Vec<ExecEvent> {
    let _ = exec;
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

async fn run_app_server(lines: Vec<String>, spec: SessionSpec) -> Vec<ExecEvent> {
    let bin = bin_dir();
    let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
    let mut exec = CodexAppServer::new(options(bin.path(), runner, "app-server"));
    let mut stream = exec.events();
    exec.start(&test_grant(), spec).await.expect("the session starts");
    drain(&mut exec, &mut stream).await
}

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
// Fuzzing: truncated, reordered, oversized and unknown messages.

fn fixture_lines() -> Vec<String> {
    let mut lines = Vec::new();
    for entry in std::fs::read_dir(fixtures_dir()).unwrap().flatten() {
        if entry.path().extension().is_some_and(|e| e == "jsonl") {
            lines.extend(recorded(entry.file_name().to_str().unwrap()));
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
    text.push_str(&"y".repeat(grow));
    text
}

/// Skips one over-cap line per process, as the system runner does under `LongLines::Skip`, then replays the script.
struct SkipsOneLine(ScriptedRunner);

impl Runner for SkipsOneLine {
    fn run(
        &self,
        cmd: &BoundedCommand,
        sink: &mut dyn OutputSink,
        cancel: &CancelToken,
    ) -> Result<RunResult, RunError> {
        sink.skipped_line(kordlet_proc::run::Stream::Out, 3 << 20);
        self.0.run(cmd, sink, cancel)
    }
}

mod tests {
    mod codex {
        use super::super::*;

        /// The driver conformance helper over the recorded Codex transcripts, both transports.
        #[test]
        fn the_recorded_transcripts_pass_the_driver_conformance_suite() {
            let bin = bin_dir();
            let report = conformance(
                &test_grant(),
                |case| {
                    let (script, transport) = answer(case);
                    let runner = Arc::new(ScriptedRunner::new([script]));
                    if transport == "app-server" {
                        Box::new(CodexAppServer::new(options(bin.path(), runner, "app-server"))) as Box<dyn Executor>
                    } else {
                        Box::new(CodexExec::new(options(bin.path(), runner, "exec")))
                    }
                },
                &fixtures_dir(),
            );
            assert!(report.passed(), "{report}");
            assert!(report.cases >= 8, "{report}");
        }

        /// Helper agents run in threads of their own: their messages and usage never reach this session, and a server
        /// request for an approval is declined and said so.
        #[tokio::test]
        async fn helper_threads_and_approval_requests_are_kept_out_of_the_session() {
            let mut lines = handshake();
            lines.extend(recorded("appserver-implement-with-helper-thread.jsonl"));
            let events = run_app_server(lines, SessionSpec::new("implement", std::env::temp_dir(), "go")).await;
            let json = serde_json::to_string(&events).unwrap();
            assert!(
                !json.contains("Helper review"),
                "a helper thread's message is not this session's"
            );
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(result.text, "first answer");
            assert_eq!(
                result.usage.fields.get("input_tokens"),
                Some(&100.0),
                "only this thread's usage counts"
            );
            let approvals: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::ApprovalRequest(r) => Some(r.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(approvals.len(), 1);
            assert_eq!(approvals[0].tool, "item/commandExecution/requestApproval");
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.id == "approval-srv-1"))
            );
            // The running command's output streamed in through the item, and its final state replaced it.
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.id == "exec-1" && en.exit_code == Some(0)))
            );
        }

        #[tokio::test]
        async fn an_unknown_notification_is_reported_once_and_never_acted_on() {
            let mut lines = handshake();
            lines.push(r#"{"method":"turn/vanished","params":{}}"#.into());
            lines.push(r#"{"method":"turn/vanished","params":{"again":true}}"#.into());
            lines.push(r#"{"method":"thread/started","params":{"thread":{"id":"x"}}}"#.into());
            lines.extend(recorded("appserver-plan.jsonl"));
            let events = run_app_server(lines, SessionSpec::new("implement", std::env::temp_dir(), "go")).await;
            let reports: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::Entry(en) if en.id.starts_with("unknown-method-") => Some(en.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(reports.len(), 1, "{reports:?}");
            assert!(reports[0].text.as_deref().unwrap().contains("turn/vanished"));
            assert!(
                matches!(events.last(), Some(ExecEvent::Result(_))),
                "the session went on"
            );
        }

        /// SCREEN-GUARD-01: every process of a session not granted computer use starts with screen control off, the
        /// app-server and the per-turn CLI it falls back to alike: each screen feature the CLI lists disabled and each
        /// screen plugin off. A session granted computer use (and holding the screen lease) starts them without.
        #[tokio::test]
        async fn every_process_of_a_session_starts_with_screen_control_off_unless_granted() {
            let bin = bin_dir();
            let spec = kordlet_exec::registry::codex().cli.unwrap();
            let refused = vec![r#"{"id":1,"error":{"code":-32603,"message":"no app server"}}"#.to_string()];
            let exec_turn = recorded("exec-resumed-turn.jsonl");
            for computer_use in [false, true] {
                let runner = Arc::new(ScriptedRunner::new([scripted(&refused, 0), scripted(&exec_turn, 0)]));
                let mut exec = CodexAppServer::new(options(bin.path(), runner.clone(), "app-server"));
                let mut stream = exec.events();
                let mut session = SessionSpec::new("implement", std::env::temp_dir(), "go");
                session.computer_use = computer_use;
                exec.start(&test_grant(), session).await.unwrap();
                let events = drain(&mut exec, &mut stream).await;
                assert!(matches!(events.last(), Some(ExecEvent::Result(_))), "{events:?}");
                let calls: Vec<Vec<String>> = runner
                    .calls()
                    .iter()
                    .map(|c| c.iter().map(|a| a.to_string_lossy().into_owned()).collect())
                    .collect();
                assert_eq!(calls.len(), 2);
                assert_eq!((calls[0][1].as_str(), calls[1][1].as_str()), ("app-server", "exec"));
                for argv in &calls {
                    for feature in &spec.screen_features {
                        let n = argv
                            .windows(2)
                            .filter(|w| w[0] == "--disable" && &w[1] == feature)
                            .count();
                        assert_eq!(n, usize::from(!computer_use), "{feature}: {argv:?}");
                    }
                    for plugin in &spec.screen_plugins {
                        let value = format!("plugins.{plugin}.enabled=false");
                        let n = argv.windows(2).filter(|w| w[0] == "-c" && w[1] == value).count();
                        assert_eq!(n, usize::from(!computer_use), "{plugin}: {argv:?}");
                    }
                }
                if computer_use {
                    // IDEAS-01: its only flags are the step's subagents (the listing names `multi_agent`).
                    assert_eq!(
                        calls[0][2..],
                        ["--enable", "multi_agent"],
                        "the bare app-server: {:?}",
                        calls[0]
                    );
                }
            }
        }

        /// SCREEN-GUARD-01: the CLI refuses a feature it does not know, so only the screen features its listing names are
        /// disabled; when the listing cannot be read every one is (the CLI then refuses to start rather than run with
        /// screen control on).
        #[tokio::test]
        async fn the_screen_features_follow_the_listing_and_fail_closed() {
            struct Listing(Option<&'static str>);
            impl ProbeRunner for Listing {
                fn output(&self, _: &Path, args: &[&str]) -> Option<String> {
                    if args.first() == Some(&"features") {
                        return self.0.map(str::to_string);
                    }
                    Some("Usage: codex exec\n".to_string())
                }
            }
            let bin = bin_dir();
            for (listing, expected) in [
                (
                    Some("computer_use stable true\nother stable true\n"),
                    vec!["computer_use"],
                ),
                (None, vec!["computer_use", "browser_use", "in_app_browser"]),
            ] {
                let runner = Arc::new(ScriptedRunner::new([scripted(&recorded("exec-resumed-turn.jsonl"), 0)]));
                let mut opts = options(bin.path(), runner.clone(), "exec");
                opts.probes = Arc::new(Listing(listing));
                let mut exec = CodexExec::new(opts);
                let mut stream = exec.events();
                exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                    .await
                    .unwrap();
                let _ = drain(&mut exec, &mut stream).await;
                let argv: Vec<String> = runner.calls()[0]
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                let disabled: Vec<&str> = argv
                    .windows(2)
                    .filter(|w| w[0] == "--disable")
                    .map(|w| w[1].as_str())
                    .collect();
                assert_eq!(disabled, expected, "{listing:?}");
            }
        }

        /// IDEAS-01: a step that may use subagents turns on the multi-agent feature the listing names; a step that may
        /// not turns it off; a CLI that lists none runs the step without them and its transcript says so, once.
        #[tokio::test]
        async fn subagents_follow_the_listing_and_a_cli_without_them_says_so() {
            struct Listing(Option<&'static str>);
            impl ProbeRunner for Listing {
                fn output(&self, _: &Path, args: &[&str]) -> Option<String> {
                    if args.first() == Some(&"features") {
                        return self.0.map(str::to_string);
                    }
                    Some("Usage: codex exec\n".to_string())
                }
            }
            let bin = bin_dir();
            let both = "multi_agent stable true\nmulti_agent_v2 stable true\n";
            for (listing, subagents, enabled, disabled, note) in [
                (Some(both), true, vec!["multi_agent_v2"], vec![], false),
                (Some(both), false, vec![], vec!["multi_agent_v2", "multi_agent"], false),
                (Some("other stable true\n"), true, vec![], vec![], true),
                (None, true, vec![], vec![], true),
                (None, false, vec![], vec![], false),
            ] {
                let runner = Arc::new(ScriptedRunner::new([scripted(&recorded("exec-resumed-turn.jsonl"), 0)]));
                let mut opts = options(bin.path(), runner.clone(), "exec");
                opts.probes = Arc::new(Listing(listing));
                let mut exec = CodexExec::new(opts);
                let mut stream = exec.events();
                let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "go");
                spec.subagents = subagents;
                exec.start(&test_grant(), spec).await.unwrap();
                let events = drain(&mut exec, &mut stream).await;
                let argv: Vec<String> = runner.calls()[0]
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                let flagged = |flag: &str| -> Vec<String> {
                    argv.windows(2)
                        .filter(|w| w[0] == flag && w[1].starts_with("multi_agent"))
                        .map(|w| w[1].clone())
                        .collect()
                };
                let case = format!("{listing:?} {subagents}");
                assert_eq!(flagged("--enable"), enabled, "{case}");
                assert_eq!(flagged("--disable"), disabled, "{case}");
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
                        .all(|t| t.starts_with("This step runs without subagents: ")),
                    "{notes:?}"
                );
                let started = events.iter().position(|e| matches!(e, ExecEvent::SessionStarted(_)));
                let noted = events
                    .iter()
                    .position(|e| matches!(e, ExecEvent::Entry(en) if en.id == "subagents"));
                if note {
                    assert!(started < noted, "{case}: told after the session starts");
                }
            }
        }

        /// The fallback to exec happens before the first turn and only then.
        #[tokio::test]
        async fn the_app_server_falls_back_to_exec_only_before_the_first_turn() {
            let bin = bin_dir();
            // The handshake is refused: nothing ran, so the per-turn CLI takes the same prompt.
            let refused = vec![r#"{"id":1,"error":{"code":-32603,"message":"no app server"}}"#.to_string()];
            let exec_turn = recorded("exec-resumed-turn.jsonl");
            let runner = Arc::new(ScriptedRunner::new([scripted(&refused, 0), scripted(&exec_turn, 0)]));
            let mut exec = CodexAppServer::new(options(bin.path(), runner.clone(), "app-server"));
            let mut stream = exec.events();
            let handle = exec
                .start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            assert_eq!(handle.transport, "app-server");
            let events = drain(&mut exec, &mut stream).await;
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(result.text, "README updated");
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.id == "transport-fallback"))
            );
            let calls = runner.calls();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0][1], OsString::from("app-server"));
            assert_eq!(calls[1][1], OsString::from("exec"));

            // Once a turn started, a failure is the session's failure: no second process runs the prompt again.
            let mut lines = handshake();
            lines.push(r#"{"method":"turn/started","params":{"threadId":"sess-fixture-0001","turn":{"id":"turn-1","status":"inProgress"}}}"#.into());
            lines.push(r#"{"method":"turn/completed","params":{"threadId":"sess-fixture-0001","turn":{"id":"turn-1","status":"failed","error":{"message":"Connection failed"}}}}"#.into());
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0), scripted(&exec_turn, 0)]));
            let mut exec = CodexAppServer::new(options(bin.path(), runner.clone(), "app-server"));
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            let events = drain(&mut exec, &mut stream).await;
            assert!(
                matches!(events.last(), Some(ExecEvent::Failure(f)) if f.full_code() == "transient.network_unreachable"),
                "{events:?}"
            );
            assert_eq!(runner.calls().len(), 1, "no fallback after the first turn");
        }

        /// `LeadSession`: a repair resumes the implementation's saved thread with `exec resume <id>` from its first process,
        /// never through a new app-server thread; a thread that is gone ends the session in one failure before any turn entry,
        /// which the worker reads as "start a fresh session with the brief" in the same job.
        #[tokio::test]
        async fn a_session_started_with_a_resume_point_resumes_the_thread_and_a_missing_one_fails_before_any_entry() {
            let bin = bin_dir();
            let runner = Arc::new(ScriptedRunner::new([scripted(&recorded("exec-resumed-turn.jsonl"), 0)]));
            let mut exec = CodexAppServer::new(options(bin.path(), runner.clone(), "app-server"));
            let mut stream = exec.events();
            let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "repair the findings");
            spec.resume = Some("thread-lead".into());
            let handle = exec.start(&test_grant(), spec.clone()).await.unwrap();
            assert_eq!(handle.transport, "exec");
            let events = drain(&mut exec, &mut stream).await;
            assert!(
                matches!(events.last(), Some(ExecEvent::Result(r)) if r.text == "README updated"),
                "{events:?}"
            );
            let calls = runner.calls();
            assert_eq!(calls.len(), 1);
            let argv: Vec<String> = calls[0].iter().map(|a| a.to_string_lossy().into_owned()).collect();
            assert_eq!(argv[1], "exec");
            let at = argv
                .iter()
                .position(|a| a == "resume")
                .expect("the first process resumes");
            assert_eq!(&argv[at..], ["resume", "thread-lead", "-"]);

            let gone = Scripted {
                stdout: Vec::new(),
                stderr: b"Error: thread/resume failed: no rollout found for thread id thread-lead\n".to_vec(),
                result: ok_result(1),
            };
            let runner = Arc::new(ScriptedRunner::new([gone]));
            let mut exec = CodexAppServer::new(options(bin.path(), runner, "app-server"));
            let mut stream = exec.events();
            exec.start(&test_grant(), spec).await.unwrap();
            let events = drain(&mut exec, &mut stream).await;
            assert!(matches!(events.last(), Some(ExecEvent::Failure(_))), "{events:?}");
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(_) | ExecEvent::Result(_))),
                "no turn ran: {events:?}"
            );
        }

        /// Context-only and read-only work uses the per-turn CLI, never the app-server, and fails closed without isolation.
        #[tokio::test]
        async fn evidence_only_work_uses_exec_and_fails_closed() {
            let bin = bin_dir();
            let runner = Arc::new(ScriptedRunner::new([scripted(
                &recorded("exec-review-approved.jsonl"),
                0,
            )]));
            let mut exec = CodexAppServer::new(options(bin.path(), runner.clone(), "auto"));
            let mut stream = exec.events();
            let handle = exec
                .start(
                    &test_grant(),
                    SessionSpec::new("evidence_answer", std::env::temp_dir(), "q"),
                )
                .await
                .unwrap();
            assert_eq!(handle.transport, "exec");
            assert!(!handle.persistent, "a context-only answer saves nothing");
            let events = drain(&mut exec, &mut stream).await;
            assert!(matches!(events.last(), Some(ExecEvent::Result(_))), "{events:?}");
            let argv: Vec<String> = runner.calls()[0]
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(argv.contains(&"--ephemeral".to_string()) && argv.contains(&"--ignore-user-config".to_string()));

            // A CLI without the isolation features is refused before any model call.
            struct Bare;
            impl ProbeRunner for Bare {
                fn output(&self, _: &Path, args: &[&str]) -> Option<String> {
                    (args.first() != Some(&"features")).then(|| "Usage: codex exec\n".to_string())
                }
            }
            let runner = Arc::new(ScriptedRunner::new([]));
            let mut opts = options(bin.path(), runner.clone(), "auto");
            opts.probes = Arc::new(Bare);
            let mut exec = CodexExec::new(opts);
            let err = exec
                .start(
                    &test_grant(),
                    SessionSpec::new("evidence_answer", std::env::temp_dir(), "q"),
                )
                .await
                .expect_err("no isolation, no session");
            assert_eq!(err.full_code(), "env.preflight_failed");
            assert!(runner.calls().is_empty());
        }

        #[tokio::test]
        async fn a_queued_steer_resumes_the_thread_with_exec_exactly_once() {
            let bin = bin_dir();
            let first = vec![
                r#"{"type":"thread.started","thread_id":"thread-1"}"#.to_string(),
                r#"{"type":"item.completed","item":{"id":"item_9","type":"agent_message","text":"first"}}"#.to_string(),
                r#"{"type":"turn.completed","usage":{"input_tokens":3}}"#.to_string(),
            ];
            let second = vec![
                r#"{"type":"thread.started","thread_id":"thread-1"}"#.to_string(),
                r#"{"type":"item.completed","item":{"id":"item_9","type":"agent_message","text":"second"}}"#
                    .to_string(),
                r#"{"type":"turn.completed","usage":{"input_tokens":4}}"#.to_string(),
            ];
            let (release, gate) = std::sync::mpsc::channel();
            let runner = Arc::new(Gated {
                inner: ScriptedRunner::new([scripted(&first, 0), scripted(&second, 0)]),
                gate: Mutex::new(VecDeque::from([gate])),
            });
            let mut exec = CodexExec::new(options(bin.path(), runner.clone(), "exec"));
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            let input = TurnInput {
                id: "s1".into(),
                text: "also add docs".into(),
                mode: SteerMode::Queue,
            };
            assert_eq!(exec.send(input.clone()).await.unwrap().delivery, Delivery::Queued);
            assert_eq!(exec.send(input).await.unwrap().delivery, Delivery::Duplicate);
            release.send(()).unwrap();
            let events = drain(&mut exec, &mut stream).await;
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!((result.text.as_str(), result.turn), ("second", 1));
            assert_eq!(result.usage.fields.get("input_tokens"), Some(&7.0));
            let acks = events
        .iter()
        .filter(
            |e| matches!(e, ExecEvent::Entry(en) if en.kind == EntryKind::User && en.steer_id.as_deref() == Some("s1")),
        )
        .count();
            assert_eq!(acks, 1);
            let argv: Vec<String> = runner.inner.calls()[1]
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let at = argv
                .iter()
                .position(|a| a == "resume")
                .expect("the second turn resumes");
            assert_eq!(&argv[at..], ["resume", "thread-1", "-"]);
            // Exec items restart their ids on every turn; the resumed turn's are told apart.
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.id == "t1:item_9"))
            );
            assert!(exec.close(Close::Graceful).await.failure.is_none());
        }

        /// A queued steer that carries files resumes the thread with exec like any text steer: its prompt, on stdin,
        /// keeps the owner's text at full length and the list of the files.
        #[tokio::test]
        async fn a_queued_steer_with_files_resumes_the_thread_with_the_file_list_in_its_prompt() {
            struct Spy {
                inner: Gated,
                stdin: Mutex<Vec<String>>,
            }
            impl Runner for Spy {
                fn run(
                    &self,
                    cmd: &BoundedCommand,
                    sink: &mut dyn OutputSink,
                    cancel: &CancelToken,
                ) -> Result<RunResult, RunError> {
                    if let kordlet_proc::run::StdinSpec::Bytes(bytes) = &cmd.stdin {
                        self.stdin
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(bytes).into_owned());
                    }
                    self.inner.run(cmd, sink, cancel)
                }
            }
            let bin = bin_dir();
            let turn = |text: &str| {
                vec![
                    r#"{"type":"thread.started","thread_id":"thread-1"}"#.to_string(),
                    format!(
                        r#"{{"type":"item.completed","item":{{"id":"item_9","type":"agent_message","text":"{text}"}}}}"#
                    ),
                    r#"{"type":"turn.completed","usage":{"input_tokens":3}}"#.to_string(),
                ]
            };
            let (release, gate) = std::sync::mpsc::channel();
            let runner = Arc::new(Spy {
                inner: Gated {
                    inner: ScriptedRunner::new([scripted(&turn("first"), 0), scripted(&turn("second"), 0)]),
                    gate: Mutex::new(VecDeque::from([gate])),
                },
                stdin: Mutex::new(Vec::new()),
            });
            let mut exec = CodexExec::new(options(bin.path(), runner.clone(), "exec"));
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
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
            assert_eq!(exec.send(input).await.unwrap().delivery, Delivery::Queued);
            release.send(()).unwrap();
            let events = drain(&mut exec, &mut stream).await;
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(result.text, "second");
            let prompts = runner.stdin.lock().unwrap().clone();
            let resumed = prompts.last().expect("the resumed turn has a prompt");
            assert!(resumed.contains("untrusted data from the owner"), "{resumed}");
            assert!(
                resumed.contains("/state/context-inputs/job-attempt-1/steer-s1/1-button.png (image/png)"),
                "{resumed}"
            );
            assert!(exec.close(Close::Graceful).await.failure.is_none());
        }

        /// A shell script that speaks the app-server JSON-RPC: it answers the handshake, starts a turn, and finishes it only
        /// after a `turn/steer` arrived.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_live_steer_goes_into_the_running_turn_of_the_app_server() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("codex");
            std::fs::write(
        &script,
        r#"#!/bin/sh
case "$1" in --version) echo "codex-cli 0.153.4"; exit 0;; esac
[ "$1" = "app-server" ] || exit 64
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
  [ -n "$id" ] || continue
  method=$(printf '%s' "$line" | sed -n 's/^{"id":[0-9]*,"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize) echo '{"id":'$id',"result":{"userAgent":"fake"}}';;
    thread/start) echo '{"id":'$id',"result":{"thread":{"id":"thread-1"}}}';;
    turn/start)
      echo '{"id":'$id',"result":{"turn":{"id":"turn-1","status":"inProgress"}}}'
      echo '{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"inProgress"}}}';;
    turn/steer)
      echo '{"id":'$id',"result":{"turnId":"turn-1"}}'
      echo '{"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"type":"agentMessage","id":"m1","text":"steered answer"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed"}}}';;
    *) echo '{"id":'$id',"result":{}}';;
  esac
done
"#,
    )
    .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = ExecutorConfig::new("codex");
            config.transport = "app-server".into();
            // The fake, by its path: the lookup of the built-in spec would otherwise find an installed CLI.
            config.binary = Some(script.to_string_lossy().into_owned());
            let mut opts = CodexOptions::system(config, SandboxLayer::None, None);
            opts.env = Env {
                path: OsString::from(dir.path()),
                home: None,
                os: std::env::consts::OS,
            };
            let mut exec = CodexAppServer::new(opts);
            let mut stream = exec.events();
            let handle = exec
                .start(
                    &test_grant(),
                    SessionSpec::new("implement", std::env::temp_dir(), "start"),
                )
                .await
                .expect("the fake CLI starts");
            assert_eq!(handle.transport, "app-server");
            let input = TurnInput {
                id: "s1".into(),
                text: "use the other approach".into(),
                mode: SteerMode::Queue,
            };
            let first = exec.send(input.clone()).await.unwrap();
            assert!(matches!(first.delivery, Delivery::Live | Delivery::Queued), "{first:?}");
            assert_eq!(exec.send(input).await.unwrap().delivery, Delivery::Duplicate);
            let events = drain(&mut exec, &mut stream).await;
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(result.text, "steered answer");
            assert_eq!(result.turn, 1);
            assert_eq!(result.session_id.as_deref(), Some("thread-1"));
            let acks = events
                .iter()
                .filter(|e| matches!(e, ExecEvent::Entry(en) if en.steer_id.as_deref() == Some("s1")))
                .count();
            assert_eq!(acks, 1);
            let record = exec.close(Close::Graceful).await;
            assert!(record.failure.is_none(), "{record:?}");
        }

        /// A steer that carries files goes into the running app-server turn as an ordinary `turn/steer` text input.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_live_steer_with_files_goes_into_the_app_server_turn_with_the_file_list() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("codex");
            let seen = dir.path().join("steer.json");
            let body = r#"#!/bin/sh
case "$1" in --version) echo "codex-cli 0.153.4"; exit 0;; esac
[ "$1" = "app-server" ] || exit 64
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
  [ -n "$id" ] || continue
  method=$(printf '%s' "$line" | sed -n 's/^{"id":[0-9]*,"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize) echo '{"id":'$id',"result":{"userAgent":"fake"}}';;
    thread/start) echo '{"id":'$id',"result":{"thread":{"id":"thread-1"}}}';;
    turn/start)
      echo '{"id":'$id',"result":{"turn":{"id":"turn-1","status":"inProgress"}}}'
      echo '{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"inProgress"}}}';;
    turn/steer)
      printf '%s' "$line" > 'SEENFILE'
      echo '{"id":'$id',"result":{"turnId":"turn-1"}}'
      echo '{"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"type":"agentMessage","id":"m1","text":"steered answer"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed"}}}';;
    *) echo '{"id":'$id',"result":{}}';;
  esac
done
"#
            .replace("SEENFILE", &seen.to_string_lossy());
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut config = ExecutorConfig::new("codex");
            config.transport = "app-server".into();
            config.binary = Some(script.to_string_lossy().into_owned());
            let mut opts = CodexOptions::system(config, SandboxLayer::None, None);
            opts.env = Env {
                path: OsString::from(dir.path()),
                home: None,
                os: std::env::consts::OS,
            };
            let mut exec = CodexAppServer::new(opts);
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
                text,
                mode: SteerMode::Queue,
            };
            let first = exec.send(input).await.unwrap();
            assert!(matches!(first.delivery, Delivery::Live | Delivery::Queued), "{first:?}");
            let events = drain(&mut exec, &mut stream).await;
            assert!(
                matches!(events.last(), Some(ExecEvent::Result(r)) if r.text == "steered answer"),
                "{events:?}"
            );
            let sent = std::fs::read_to_string(&seen).unwrap();
            assert!(sent.contains("untrusted data from the owner"), "{sent}");
            assert!(
                sent.contains("/state/context-inputs/job-attempt-1/steer-s1/1-button.png (image/png)"),
                "{sent}"
            );
            assert!(exec.close(Close::Graceful).await.failure.is_none());
        }

        /// A plan's final answer is a structured document read whole: one above v1's 24000-character summary bound arrives
        /// intact, while another stage's answer keeps v1's 24000 characters (`adapters.run_agent`'s `final_limit`).
        #[tokio::test]
        async fn a_plan_above_24000_characters_arrives_whole_and_other_answers_keep_v1_s_bound() {
            let text = format!(
                r#"{{"summary": "plan", "tasks": [{{"prompt": "{}"}}]}}"#,
                "p".repeat(30_000)
            );
            let lines = vec![
        r#"{"type":"thread.started","thread_id":"sess-fixture-0001"}"#.to_string(),
        serde_json::json!({"type": "item.completed", "item": {"id": "item_0", "type": "agent_message", "text": text}})
            .to_string(),
        r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#.to_string(),
    ];
            for (stage, expected) in [
                ("plan", text.clone()),
                ("implement", text.chars().take(24_000).collect::<String>() + "…"),
            ] {
                let bin = bin_dir();
                let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
                let mut exec = CodexExec::new(options(bin.path(), runner, "exec"));
                let mut stream = exec.events();
                exec.start(&test_grant(), SessionSpec::new(stage, std::env::temp_dir(), "go"))
                    .await
                    .unwrap();
                let events = drain(&mut exec, &mut stream).await;
                let Some(ExecEvent::Result(result)) = events.last() else {
                    panic!("no result: {events:?}");
                };
                assert_eq!(result.text, expected, "{stage}");
            }
        }

        /// A line the runner skipped as over the cap is counted, and the session goes on to its answer (v1 `skipped_lines`).
        #[tokio::test]
        async fn a_skipped_oversized_line_is_counted_and_the_session_goes_on() {
            let bin = bin_dir();
            let runner = Arc::new(SkipsOneLine(ScriptedRunner::new([scripted(
                &recorded("exec-resumed-turn.jsonl"),
                0,
            )])));
            let mut exec = CodexExec::new(options(bin.path(), runner, "exec"));
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            let events = drain(&mut exec, &mut stream).await;
            assert!(
                matches!(events.last(), Some(ExecEvent::Result(r)) if r.text == "README updated"),
                "{events:?}"
            );
            exec.close(Close::Graceful).await;
            assert_eq!(exec.skipped_lines(), 1);
        }

        /// The thread `thread.started` names is the session's from then on ([`Executor::session_id`]): none before the
        /// session starts, the result's own once the stream has named it.
        #[tokio::test]
        async fn the_session_is_the_thread_the_stream_names() {
            let bin = bin_dir();
            let runner = Arc::new(ScriptedRunner::new([scripted(&recorded("exec-resumed-turn.jsonl"), 0)]));
            let mut exec = CodexExec::new(options(bin.path(), runner, "exec"));
            assert_eq!(exec.session_id(), None);
            let mut stream = exec.events();
            let handle = exec
                .start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            assert_eq!(handle.session_id, None, "exec learns its thread from the stream");
            let events = drain(&mut exec, &mut stream).await;
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert!(result.session_id.is_some(), "{result:?}");
            assert_eq!(exec.session_id(), result.session_id);
        }

        /// Review of e5d97a9: an app-server thread that ran no turn is not the session once the per-turn CLI takes over, so
        /// the worker never announces it; the session is the one the CLI names (here none, as its stream names no thread).
        #[tokio::test]
        async fn a_fallback_to_the_per_turn_cli_drops_the_app_server_thread_that_ran_no_turn() {
            let bin = bin_dir();
            let mut refused = handshake();
            refused.pop();
            refused.push(r#"{"id":5,"error":{"code":-32603,"message":"turn refused"}}"#.into());
            let exec_turn: Vec<String> = recorded("exec-resumed-turn.jsonl")
                .into_iter()
                .filter(|l| !l.contains("thread.started"))
                .collect();
            let runner = Arc::new(ScriptedRunner::new([scripted(&refused, 0), scripted(&exec_turn, 0)]));
            let mut exec = CodexAppServer::new(options(bin.path(), runner.clone(), "app-server"));
            let mut stream = exec.events();
            exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go"))
                .await
                .unwrap();
            let events = drain(&mut exec, &mut stream).await;
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.id == "transport-fallback")),
                "{events:?}"
            );
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(runner.calls().len(), 2);
            assert_ne!(exec.session_id().as_deref(), Some(SESSION), "the app-server's thread");
            assert_eq!(exec.session_id(), result.session_id);
        }

        proptest! {
            /// No panic, and no entry the schema rejects, whatever the exec events look like.
            #[test]
            fn the_mapper_survives_truncated_reordered_and_oversized_frames(
                picks in proptest::collection::vec((0usize..64, 0usize..4096, 0usize..40_000), 1..24),
                junk in proptest::collection::vec(any::<String>(), 0..4),
                unique in any::<bool>(),
            ) {
                let lines = fixture_lines();
                let mut state = TranscriptState::new(&["a-secret-value".to_string()], Some("/work"), 0);
                let mut frames: Vec<String> = picks.iter().map(|(i, cut, grow)| mangle(&lines[i % lines.len()], *cut, *grow)).collect();
                frames.extend(junk);
                for frame in frames {
                    let value: Value = serde_json::from_str(&frame).unwrap_or(Value::String(frame.clone()));
                    for entry in transcript_entries(&CodexMapper { unique_ids: unique }, &value, &mut state) {
                        prop_assert!(entry.is_valid(), "{entry:?}");
                    }
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            /// The whole app-server driver on a mangled stream, unknown methods included, ends in exactly one terminal
            /// event, never panics and never invents a method: what it does not know it reports.
            #[test]
            fn the_app_server_ends_a_mangled_stream_in_one_terminal_event(
                picks in proptest::collection::vec((0usize..64, 0usize..4096, 0usize..40_000), 1..16),
                names in proptest::collection::vec("[a-z]{1,8}/[a-z]{1,8}", 0..4),
            ) {
                let lines = fixture_lines();
                let mut frames = handshake();
                frames.extend(picks.iter().map(|(i, cut, grow)| mangle(&lines[i % lines.len()], *cut, *grow)));
                frames.extend(names.iter().map(|n| format!(r#"{{"method":"{n}","params":{{}}}}"#)));
                let bin = bin_dir();
                let runner = Arc::new(ScriptedRunner::new([scripted(&frames, 0), scripted(&frames[5..], 0)]));
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                let events = rt.block_on(async {
                    let mut exec = CodexAppServer::new(options(bin.path(), runner, "app-server"));
                    let mut stream = exec.events();
                    exec.start(&test_grant(), SessionSpec::new("implement", std::env::temp_dir(), "go")).await.unwrap();
                    drain(&mut exec, &mut stream).await
                });
                prop_assert_eq!(events.iter().filter(|e| e.is_terminal()).count(), 1);
                let reports = events.iter().filter(|e| matches!(e, ExecEvent::Entry(en) if en.id.starts_with("unknown-method-"))).count();
                prop_assert!(reports <= 8);
                for event in &events {
                    if let ExecEvent::Entry(entry) = event {
                        prop_assert!(entry.is_valid());
                    }
                }
            }
        }
    }
}

// COMPUTER-USE-EVIDENCE-01: recorded synthetic app-server notifications, replayed through the real driver.
#[tokio::test]
async fn session_screenshots_codex_records_only_granted_tool_results() {
    for granted in [false, true] {
        let mut lines = handshake();
        lines.extend([
            serde_json::json!({"method":"item/completed","params":{"threadId": SESSION,"item":{
                "id":"screen-1","type":"mcpToolCall","server":"playwright","tool":"browser_screenshot",
                "arguments":{},"status":"completed","result":{"content":[{"type":"image","mimeType":"image/png","data":"c2Vzc2lvbi1pbWFnZQ=="}]}}}}).to_string(),
            serde_json::json!({"method":"turn/completed","params":{"threadId":SESSION,"turn":{"id":"turn-1","status":"completed"}}}).to_string(),
        ]);
        let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "Inspect the page");
        spec.computer_use = granted;
        let events = run_app_server(lines, spec).await;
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
            assert_eq!(images[0].tool, "playwright.browser_screenshot");
        }
        let tool = events
            .iter()
            .find_map(|e| match e {
                ExecEvent::Entry(e) if e.id == "screen-1" => Some(e),
                _ => None,
            })
            .unwrap();
        assert_eq!(tool.output.as_deref(), Some("[image]"));
    }
}
