//! The API loop as an executor of agent stages (P5-03): the driver conformance suite against the fake model
//! endpoint (both wire formats) and against a scripted credential broker, the canaries, the strict finish of an
//! implementation, the route's micro-request, and the runner that confines a session's commands. No real provider,
//! key or sandbox helper is touched.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_exec::apiloop::engine::{ApiLoop, ApiLoopOptions, ModelRoute, SessionCommands, failure_of};
use kordlet_exec::apiloop::transport::{ApiProvider, ApiProviders, BrokeredModel, TurnRelay, Wire};
use kordlet_exec::contract::{Close, Executor, SandboxMode, SessionSpec, conformance};
use kordlet_exec::events::{EntryKind, ExecEvent};
use kordlet_exec::registry::{ExecutorConfig, ProviderSpec};
use kordlet_proc::run::{BoundedCommand, CollectSink, RunResult, Runner, Scripted, ScriptedRunner, SystemRunner};
use kordlet_testkit::fake_endpoint::ForgeServer;
use kordlet_testkit::sut::test_grant;
use serde_json::{Value, json};

const CANARY: &str = "kordlet-canary-5f0c2a9e71d34b88";

fn provider(url: &str, preset: &str, roles: &[&str]) -> (ProviderSpec, ApiProvider) {
    let section = json!({"local": {"preset": preset, "endpoint": url, "model": "small", "cost_basis": "local",
        "roles_allowed": roles, "timeout_s": 20, "loopback_unauthenticated": true}});
    let p = ApiProviders::from_section(Some(&section)).unwrap();
    (
        p.registry.get("local").unwrap().clone(),
        p.get("local").unwrap().clone(),
    )
}

fn options(spec: ProviderSpec, route: ModelRoute, commands: Arc<dyn Runner>, confined: bool) -> ApiLoopOptions {
    let mut config = ExecutorConfig::new(&spec.id);
    config.model = Some(route.model().to_string());
    ApiLoopOptions {
        spec,
        config,
        route,
        commands,
        confined,
        max_turns: 60,
    }
}

/// An OpenAI-compatible chat answer with one tool call.
fn chat(text: &str, name: &str, args: Value) -> Value {
    json!({"choices": [{"finish_reason": "tool_calls", "message": {"content": text, "tool_calls": [
        {"id": "c1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10}})
}

/// An Anthropic Messages answer with one tool call.
fn messages(text: &str, name: &str, input: Value) -> Value {
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    content.push(json!({"type": "tool_use", "id": "tu1", "name": name, "input": input}));
    json!({"content": content, "stop_reason": "tool_use", "usage": {"input_tokens": 50, "output_tokens": 5}})
}

fn endpoint(dir: &Path, route: &str, answers: Vec<Value>) -> ForgeServer {
    let responses: Vec<Value> = answers
        .into_iter()
        .map(|body| match body.get("status").and_then(Value::as_u64) {
            Some(status) => json!({"status": status, "body": {"error": {"message": CANARY}}}),
            None => json!({"status": 200, "body": body}),
        })
        .collect();
    ForgeServer::start(
        dir,
        &json!({"script": [{"match": format!("POST {route}"), "responses": responses}]}),
    )
    .unwrap()
}

/// A workspace with a file whose content carries the canary.
fn workspace(root: &Path) -> std::path::PathBuf {
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/notes.txt"), format!("the answer is 42\ntoken {CANARY}\n")).unwrap();
    ws
}

fn case(dir: &Path, value: Value) {
    let name = value["name"].as_str().unwrap().to_string();
    std::fs::write(dir.join(format!("{name}.case.json")), value.to_string()).unwrap();
}

fn run_to_end(exec: &mut ApiLoop, spec: SessionSpec) -> Result<Vec<ExecEvent>, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut stream = exec.events();
        exec.start(&test_grant(), spec).await.map_err(|f| f.full_code())?;
        let mut out = Vec::new();
        while let Some(event) = tokio::time::timeout(Duration::from_secs(30), stream.recv())
            .await
            .map_err(|_| "no event within 30 s".to_string())?
        {
            let terminal = event.is_terminal();
            out.push(event);
            if terminal {
                break;
            }
        }
        exec.close(Close::Graceful).await;
        Ok(out)
    })
}

// The driver conformance suite over the fake endpoint, both wire formats: one session.started before any entry, valid
// entries, exactly one terminal event, steers fenced by id, failures from the closed table, and a canary planted in a
// file the model reads, in the model's text and in a provider's error body that reaches no event, record or usage.
#[test]
fn the_api_loop_passes_the_driver_conformance_suite_against_the_fake_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let fixtures = tmp.path().join("cases");
    std::fs::create_dir_all(&fixtures).unwrap();
    let cwd = ws.to_string_lossy().to_string();
    case(
        &fixtures,
        json!({"name": "answer-chat", "stage": "answer", "cwd": cwd, "canaries": [CANARY],
        "steers": [{"id": "s1", "text": "also say why"}],
        "expect": {"result_text": "the answer is 42", "entries": [
            {"id": "m-1", "kind": "message"}, {"id": "t-1", "kind": "tool", "status": "ok"}]}}),
    );
    case(
        &fixtures,
        json!({"name": "review-messages", "stage": "review", "cwd": cwd, "canaries": [CANARY],
        "expect": {"result_text": "looks right", "entries": [{"id": "t-1", "kind": "tool", "status": "ok"}]}}),
    );
    case(
        &fixtures,
        json!({"name": "provider-error", "stage": "answer", "cwd": cwd, "canaries": [CANARY],
        "expect": {"failure": "transient.provider_error"}}),
    );
    case(
        &fixtures,
        json!({"name": "unauthorised", "stage": "plan", "cwd": cwd, "canaries": [CANARY],
        "expect": {"failure": "auth.key_invalid"}}),
    );
    case(
        &fixtures,
        json!({"name": "truncated", "stage": "answer", "cwd": cwd, "canaries": [CANARY],
        "expect": {"failure": "model.output_invalid"}}),
    );
    case(
        &fixtures,
        json!({"name": "not-offered", "stage": "review", "cwd": cwd, "canaries": [CANARY],
        "expect": {"failure": "model.output_invalid"}}),
    );
    let servers: Mutex<Vec<ForgeServer>> = Mutex::new(Vec::new());
    let roles = ["reader", "reviewer", "architect"];
    let report = conformance(
        &test_grant(),
        |c| {
            let dir = tmp.path().join("endpoints").join(&c.name);
            let read = json!({"path": "src/notes.txt"});
            let (route, answers) = match c.name.as_str() {
                "answer-chat" => (
                    "/v1/chat/completions",
                    vec![
                        chat(&format!("Reading. {CANARY}"), "read", read),
                        chat("", "finish", json!({"summary": "the answer is 42"})),
                    ],
                ),
                "review-messages" => (
                    "/v1/messages",
                    vec![
                        messages("", "search", json!({"pattern": "answer"})),
                        messages("Done.", "finish", json!({"summary": "looks right"})),
                    ],
                ),
                "provider-error" => ("/v1/chat/completions", vec![json!({"status": 500})]),
                "unauthorised" => ("/v1/chat/completions", vec![json!({"status": 401})]),
                "truncated" => (
                    "/v1/chat/completions",
                    vec![json!({"choices": [{"finish_reason": "length", "message": {"content": CANARY}}]})],
                ),
                _ => (
                    "/v1/messages",
                    vec![messages("", "edit", json!({"path": "src/notes.txt", "new": "x"}))],
                ),
            };
            let server = endpoint(&dir, route, answers);
            let preset = if route == "/v1/messages" {
                "anthropic-api"
            } else {
                "openai-compatible"
            };
            let (spec, p) = provider(&server.url(), preset, &roles);
            servers.lock().unwrap().push(server);
            Box::new(ApiLoop::new(options(
                spec,
                ModelRoute::Direct(p),
                Arc::new(SystemRunner),
                false,
            )))
        },
        &fixtures,
    );
    assert!(report.passed(), "{report}");
    assert_eq!(report.cases, 6);
    // Nothing of the read-only session changed its workspace.
    assert_eq!(
        std::fs::read_to_string(ws.join("src/notes.txt")).unwrap(),
        format!("the answer is 42\ntoken {CANARY}\n")
    );
    // Only the documented model routes were called, with the model and the loop's tools; read-only stages offer
    // `read` and `search` (and `finish`) only.
    for server in servers.lock().unwrap().iter() {
        for request in server.requests() {
            assert!(
                request.path == "/v1/chat/completions" || request.path == "/v1/messages",
                "{}",
                request.path
            );
            assert_eq!(request.body["model"], "small");
            let tools = request.body["tools"].to_string();
            assert!(!tools.contains("\"edit\"") && !tools.contains("\"run\""), "{tools}");
        }
    }
}

/// A broker that answers from a script and records each turn's body.
#[derive(Debug, Default)]
struct FakeBroker {
    answers: Mutex<VecDeque<Value>>,
    seen: Mutex<Vec<Value>>,
}

impl TurnRelay for FakeBroker {
    fn turn(&self, body: &Value, _wait: Duration) -> Result<Value, String> {
        self.seen.lock().unwrap().push(body.clone());
        let mut answers = self.answers.lock().unwrap();
        let answer = if answers.len() > 1 {
            answers.pop_front()
        } else {
            answers.front().cloned()
        };
        answer.ok_or_else(|| "the credential broker could not be reached".into())
    }
}

fn brokered(relay: Arc<FakeBroker>) -> ModelRoute {
    ModelRoute::Brokered(BrokeredModel {
        wire: Wire::Anthropic,
        model: "small".into(),
        max_tokens: 1024,
        relay,
        timeout: Duration::from_secs(5),
    })
}

// Through the credential broker the session holds no key and no address: each turn's body goes to the relay, the
// broker's answer comes back, and a refusal of the broker (the spend cap) ends the session with the quota code.
#[test]
fn a_brokered_session_sends_turns_without_a_key_and_a_spend_cap_refusal_is_a_quota_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let (spec, _) = provider("http://127.0.0.1:1", "anthropic-api", &["reader"]);
    let relay = Arc::new(FakeBroker::default());
    relay.answers.lock().unwrap().extend([
        json!({"ok": true, "response": messages("", "read", json!({"path": "src/notes.txt"}))}),
        json!({"ok": true, "response": messages("", "finish", json!({"summary": "42"}))}),
    ]);
    let mut exec = ApiLoop::new(options(
        spec.clone(),
        brokered(relay.clone()),
        Arc::new(SystemRunner),
        false,
    ));
    let events = run_to_end(&mut exec, SessionSpec::new("answer", &ws, "What is the answer?")).unwrap();
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!(result.text, "42");
    assert_eq!(result.usage.fields["input_tokens"], 100.0);
    let seen = relay.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    for body in &seen {
        assert_eq!(body["model"], "small");
        let text = body.to_string().to_lowercase();
        assert!(!text.contains("x-api-key") && !text.contains("authorization"), "{text}");
    }
    let capped = Arc::new(FakeBroker::default());
    capped.answers.lock().unwrap().push_back(json!({"ok": false,
        "error": "the session's spend cap of $1.00 is reached ($1.00 spent or reserved, $0.10 more asked)"}));
    let mut exec = ApiLoop::new(options(spec, brokered(capped), Arc::new(SystemRunner), false));
    let events = run_to_end(&mut exec, SessionSpec::new("answer", &ws, "What is the answer?")).unwrap();
    let Some(ExecEvent::Failure(code)) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!(code.full_code(), "quota.spend_cap_reached");
}

/// A check of the workspace that shows something: it passes only while `src/notes.txt` says 43.
fn check_43() -> Vec<String> {
    vec![
        kordlet_testkit::scenario::python_executable(),
        "-c".into(),
        "import sys; sys.exit(0 if '43' in open('src/notes.txt').read() else 1)".into(),
    ]
}

/// A command that changes the workspace's files without checking anything.
fn touch_other() -> Vec<String> {
    vec![
        kordlet_testkit::scenario::python_executable(),
        "-c".into(),
        "open('src/other.txt', 'w').write('x')".into(),
    ]
}

fn key(argv: &[String]) -> String {
    kordlet_exec::apiloop::finish::command_key(argv)
}

/// Whether the transcript shows a refused finish whose reason holds `why`.
fn refused_finish(events: &[ExecEvent], why: &str) -> bool {
    events.iter().any(|e| {
        matches!(e, ExecEvent::Entry(entry)
            if entry.output.as_deref().is_some_and(|o| o.contains("finish refused") && o.contains(why)))
    })
}

fn implement_spec(ws: &Path) -> SessionSpec {
    let mut spec = SessionSpec::new("implement", ws, "Change the answer to 43 and check it.");
    spec.sandbox = SandboxMode::WorkspaceWrite;
    spec
}

// An implementation finishes only with a command it ran after its last edit: a finish that names a command it never
// ran is refused and the model is told why; after an edit and the run, it finishes, and its result names the command.
#[test]
fn an_implementation_finishes_only_with_an_observed_command() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let claim = json!({"summary": "changed it", "commands": [key(&check_43())]});
    let server = endpoint(
        &tmp.path().join("endpoint"),
        "/v1/chat/completions",
        vec![
            chat("", "finish", claim.clone()),
            chat(
                "",
                "edit",
                json!({"path": "src/notes.txt", "old": "the answer is 42", "new": "the answer is 43"}),
            ),
            chat("", "run", json!({"argv": check_43()})),
            chat("", "finish", claim),
        ],
    );
    let (spec, p) = provider(&server.url(), "openai-compatible", &["implementer"]);
    let mut exec = ApiLoop::new(options(spec, ModelRoute::Direct(p), Arc::new(SystemRunner), true));
    let events = run_to_end(&mut exec, implement_spec(&ws)).unwrap();
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("{events:?}")
    };
    assert!(result.text.starts_with("changed it"), "{}", result.text);
    assert!(
        result.text.contains(&format!("`{}`", key(&check_43()))),
        "{}",
        result.text
    );
    assert!(
        std::fs::read_to_string(ws.join("src/notes.txt"))
            .unwrap()
            .contains("the answer is 43")
    );
    let refused = events.iter().any(|e| {
        matches!(e, ExecEvent::Entry(entry) if entry.id == "t-1"
            && entry.output.as_deref().is_some_and(|o| o.contains("was not run in this session")))
    });
    assert!(refused, "the early finish was refused in the transcript: {events:?}");
    let command = events.iter().any(
        |e| matches!(e, ExecEvent::Entry(entry) if entry.kind == EntryKind::Command && entry.exit_code == Some(0)),
    );
    assert!(command, "the run is a command entry with its exit code");
    // The implementation was offered all four tools.
    let tools = server.requests()[0].body["tools"].to_string();
    for t in ["read", "search", "edit", "run", "finish"] {
        assert!(tools.contains(&format!("\"{t}\"")), "{t}: {tools}");
    }
}

// A session that only ever claims success without running anything never finishes: it ends at its turn budget with
// no result, and sends no more turns than the budget.
#[test]
fn a_claimed_success_without_an_observed_command_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let server = endpoint(
        &tmp.path().join("endpoint"),
        "/v1/chat/completions",
        vec![chat(
            "All tests pass.",
            "finish",
            json!({"summary": "done, tests pass", "commands": ["cargo test"]}),
        )],
    );
    let (spec, p) = provider(&server.url(), "openai-compatible", &["implementer"]);
    let mut opts = options(spec, ModelRoute::Direct(p), Arc::new(SystemRunner), true);
    opts.max_turns = 3;
    let mut exec = ApiLoop::new(opts);
    let events = run_to_end(&mut exec, implement_spec(&ws)).unwrap();
    assert!(!events.iter().any(|e| matches!(e, ExecEvent::Result(_))), "{events:?}");
    let Some(ExecEvent::Failure(code)) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!(code.full_code(), "policy.budget_exhausted");
    assert_eq!(server.requests().len(), 3);
    // A no-op is not evidence either: `true` is run, and the finish that names it is still refused.
    let noop = endpoint(
        &tmp.path().join("noop"),
        "/v1/chat/completions",
        vec![
            chat("", "run", json!({"argv": ["true"]})),
            chat("", "finish", json!({"summary": "done", "commands": ["true"]})),
        ],
    );
    let (spec, p) = provider(&noop.url(), "openai-compatible", &["implementer"]);
    let mut opts = options(spec, ModelRoute::Direct(p), Arc::new(SystemRunner), true);
    opts.max_turns = 4;
    let events = run_to_end(&mut ApiLoop::new(opts), implement_spec(&ws)).unwrap();
    assert!(matches!(events.last(), Some(ExecEvent::Failure(_))), "{events:?}");
}

// A command that changes the workspace's files (here a script writing one; `sed -i` or `git apply` alike) makes every
// earlier result stale, as an edit does: a finish that names a check run before it is refused until the check runs
// again. Read-only inspection (`ls`, `git status`) and a masked status (`|| true`) are not evidence either.
#[test]
fn a_command_that_changes_files_makes_earlier_evidence_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let claim = json!({"summary": "changed it", "commands": [key(&check_43())]});
    let masked = vec!["sh".to_string(), "-c".into(), format!("{} || true", key(&check_43()))];
    let server = endpoint(
        &tmp.path().join("endpoint"),
        "/v1/chat/completions",
        vec![
            chat(
                "",
                "edit",
                json!({"path": "src/notes.txt", "old": "the answer is 42", "new": "the answer is 43"}),
            ),
            chat("", "run", json!({"argv": check_43()})),
            chat("", "run", json!({"argv": touch_other()})),
            chat("", "finish", claim.clone()),
            chat("", "run", json!({"argv": ["ls"]})),
            chat("", "finish", json!({"summary": "changed it", "commands": ["ls"]})),
            chat("", "run", json!({"argv": masked})),
            chat(
                "",
                "finish",
                json!({"summary": "changed it", "commands": [key(&masked)]}),
            ),
            chat("", "run", json!({"argv": check_43()})),
            chat("", "finish", claim),
        ],
    );
    let (spec, p) = provider(&server.url(), "openai-compatible", &["implementer"]);
    let mut exec = ApiLoop::new(options(spec, ModelRoute::Direct(p), Arc::new(SystemRunner), true));
    let events = run_to_end(&mut exec, implement_spec(&ws)).unwrap();
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("{events:?}")
    };
    assert!(result.text.starts_with("changed it"), "{}", result.text);
    assert!(
        refused_finish(&events, "since the workspace last changed"),
        "the check before the change was stale: {events:?}"
    );
    let noted = events.iter().any(|e| {
        matches!(e, ExecEvent::Entry(entry) if entry.output.as_deref().is_some_and(|o| o.contains("changed files in the workspace")))
    });
    assert!(noted, "the command that changed files says so: {events:?}");
    assert!(refused_finish(&events, "`ls`"), "inspection is not evidence");
    assert!(refused_finish(&events, "|| true"), "a masked status is not evidence");
    assert_eq!(
        server.requests().len(),
        10,
        "it finished only after the check ran again"
    );
}

// A phase with its own check commands (the project's enrolled test commands) finishes only by naming one of them, run
// after the last change; the model is told which in its prompt. A check that shows nothing is never demanded.
#[test]
fn a_phase_with_check_commands_finishes_only_with_one_of_them() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let other = vec![
        kordlet_testkit::scenario::python_executable(),
        "-m".into(),
        "this".into(),
    ];
    let server = endpoint(
        &tmp.path().join("endpoint"),
        "/v1/chat/completions",
        vec![
            chat(
                "",
                "edit",
                json!({"path": "src/notes.txt", "old": "the answer is 42", "new": "the answer is 43"}),
            ),
            chat("", "run", json!({"argv": other})),
            chat("", "finish", json!({"summary": "done", "commands": [key(&other)]})),
            chat("", "run", json!({"argv": check_43()})),
            chat(
                "",
                "finish",
                json!({"summary": "done", "commands": [key(&other), key(&check_43())]}),
            ),
        ],
    );
    let (spec, p) = provider(&server.url(), "openai-compatible", &["implementer"]);
    let mut exec = ApiLoop::new(options(spec, ModelRoute::Direct(p), Arc::new(SystemRunner), true));
    let mut session = implement_spec(&ws);
    session.checks = vec![check_43(), vec!["true".into()]];
    let events = run_to_end(&mut exec, session).unwrap();
    assert!(matches!(events.last(), Some(ExecEvent::Result(_))), "{events:?}");
    assert!(
        refused_finish(&events, &format!("this phase checks with `{}`;", key(&check_43()))),
        "only the phase's check, never the no-op one, is demanded: {events:?}"
    );
    let prompt = server.requests()[0].body["messages"].to_string();
    assert!(prompt.contains("This phase checks its work with"), "{prompt}");
}

// A session the executor refuses sends nothing: a role the provider is not allowed, an implementation whose commands
// would run unconfined, a bypass sandbox, a resume; each refusal says what the owner does. The `edit` tool never writes
// the Git metadata.
#[test]
fn a_refused_session_sends_no_request_and_names_the_owner_action() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let server = endpoint(
        &tmp.path().join("endpoint"),
        "/v1/chat/completions",
        vec![chat("", "finish", json!({"summary": "x"}))],
    );
    let (reader_only, p) = provider(&server.url(), "openai-compatible", &["reader"]);
    let exec = ApiLoop::new(options(
        reader_only.clone(),
        ModelRoute::Direct(p.clone()),
        Arc::new(SystemRunner),
        true,
    ));
    let why = exec.refusal(&implement_spec(&ws)).unwrap().reason;
    assert!(why.contains("roles_allowed") && why.contains("implementer"), "{why}");
    let mut exec = ApiLoop::new(options(
        reader_only,
        ModelRoute::Direct(p.clone()),
        Arc::new(SystemRunner),
        true,
    ));
    assert_eq!(
        run_to_end(&mut exec, implement_spec(&ws)).unwrap_err(),
        "policy.scope_denied"
    );
    let (implementer, _) = provider(&server.url(), "openai-compatible", &["implementer", "reader"]);
    let unconfined = ApiLoop::new(options(
        implementer.clone(),
        ModelRoute::Direct(p.clone()),
        Arc::new(SystemRunner),
        false,
    ));
    let why = unconfined.refusal(&implement_spec(&ws)).unwrap().reason;
    assert!(why.contains("OS sandbox"), "{why}");
    let mut read_only_impl = implement_spec(&ws);
    read_only_impl.sandbox = SandboxMode::ReadOnly;
    assert!(unconfined.refusal(&read_only_impl).is_some());
    let mut bypass = SessionSpec::new("answer", &ws, "x");
    bypass.sandbox = SandboxMode::Bypass;
    assert!(unconfined.refusal(&bypass).is_some());
    let mut resumed = SessionSpec::new("answer", &ws, "x");
    resumed.resume = Some("s".into());
    assert!(unconfined.refusal(&resumed).is_some());
    assert!(unconfined.refusal(&SessionSpec::new("brainstorm", &ws, "x")).is_some());
    assert!(server.requests().is_empty(), "no request left");
    // The Git metadata is not the `edit` tool's to change.
    std::fs::write(ws.join(".git"), "gitdir: /elsewhere\n").unwrap();
    let git = endpoint(
        &tmp.path().join("git"),
        "/v1/chat/completions",
        vec![chat("", "edit", json!({"path": ".git", "new": "gitdir: /attacker\n"}))],
    );
    let (spec, p) = provider(&git.url(), "openai-compatible", &["implementer"]);
    let mut opts = options(spec, ModelRoute::Direct(p), Arc::new(SystemRunner), true);
    opts.max_turns = 2;
    let _ = run_to_end(&mut ApiLoop::new(opts), implement_spec(&ws)).unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join(".git")).unwrap(),
        "gitdir: /elsewhere\n"
    );
}

// The route's micro-request: one bounded turn offering `finish` only; a model that answers attests the route, a key
// the provider refuses is the auth code.
#[test]
fn the_micro_request_attests_a_reachable_route_only() {
    let tmp = tempfile::tempdir().unwrap();
    let ok = endpoint(
        &tmp.path().join("ok"),
        "/v1/chat/completions",
        vec![chat("", "finish", json!({"summary": "ok"}))],
    );
    let refused = endpoint(
        &tmp.path().join("refused"),
        "/v1/chat/completions",
        vec![json!({"status": 401})],
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let attest = |url: &str| {
        let (spec, p) = provider(url, "openai-compatible", &["reader"]);
        let mut exec = ApiLoop::new(options(spec, ModelRoute::Direct(p), Arc::new(SystemRunner), false));
        rt.block_on(exec.attest(&test_grant(), kordlet_exec::attest::AttestProbe))
    };
    assert!(attest(&ok.url()).is_ok());
    let body = &ok.requests()[0].body;
    assert_eq!(body["max_tokens"], 64);
    let names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["finish"]);
    assert_eq!(attest(&refused.url()).unwrap_err().full_code(), "auth.key_invalid");
    // Nothing listens on port 1: unreachable.
    assert_eq!(
        attest("http://127.0.0.1:1").unwrap_err().full_code(),
        "transient.network_unreachable"
    );
}

/// A broker relay that answers readiness as told and carries no turn.
#[derive(Debug)]
struct Readiness(Result<(), String>, Mutex<u32>);

impl TurnRelay for Readiness {
    fn turn(&self, _body: &Value, _wait: Duration) -> Result<Value, String> {
        panic!("an attestation of a brokered route sends no turn");
    }

    fn ready(&self, _wait: Duration) -> Result<(), String> {
        *self.1.lock().unwrap() += 1;
        self.0.clone()
    }
}

// P5-04: a brokered route has no key before a step is claimed, so it is attested by its relay's readiness (the
// controller's broker for that provider and model) and sends no model turn; a refusal is the route's failure with the
// owner's action.
#[test]
fn a_brokered_route_is_attested_by_its_relays_readiness_without_a_turn() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (spec, _) = provider("http://127.0.0.1:1", "anthropic-api", &["reader"]);
    let attest = |relay: Arc<Readiness>| {
        let route = ModelRoute::Brokered(BrokeredModel {
            wire: Wire::Anthropic,
            model: "small".into(),
            max_tokens: 1024,
            relay,
            timeout: Duration::from_secs(5),
        });
        let mut exec = ApiLoop::new(options(spec.clone(), route, Arc::new(SystemRunner), false));
        rt.block_on(exec.attest(&test_grant(), kordlet_exec::attest::AttestProbe))
    };
    let ready = Arc::new(Readiness(Ok(()), Mutex::new(0)));
    assert!(attest(ready.clone()).is_ok());
    assert_eq!(*ready.1.lock().unwrap(), 1);
    let refused = Arc::new(Readiness(
        Err(
            "the credential broker refused the route: custody provider `p` carries no production turns. Owner \
             action: add [custody.providers.p.production]"
                .into(),
        ),
        Mutex::new(0),
    ));
    assert_eq!(attest(refused).unwrap_err().full_code(), "policy.scope_denied");
}

// A confined session's commands go through the sandbox helper under the session's profile, with the session's own
// environment, in its workspace only.
#[test]
fn session_commands_run_under_the_profile_through_the_helper() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = workspace(tmp.path());
    let profile = kordlet_proc::sandbox::profile::SandboxProfile::workspace_write(&ws, Vec::new()).deny("/private/key");
    if kordlet_proc::sandbox::exec::support(&profile).is_err() {
        return;
    }
    let inner = Arc::new(ScriptedRunner::new([Scripted {
        stdout: b"ok".to_vec(),
        stderr: Vec::new(),
        result: RunResult {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        },
    }]));
    let env = kordlet_proc::EnvSpec::Allowlist(vec!["LANG".into()]);
    let commands = SessionCommands {
        inner: inner.clone(),
        workspace: ws.clone(),
        env: env.clone(),
        helper: "/opt/kordlet/bin/kordlet".into(),
        profile,
    };
    let cancel = kordlet_proc::CancelToken::new();
    let mut sink = CollectSink::default();
    let ran = commands.run(
        &BoundedCommand::new(["make", "test"], &ws, Duration::from_secs(5)),
        &mut sink,
        &cancel,
    );
    assert!(ran.is_ok());
    let argv = &inner.calls()[0];
    assert_eq!(argv[0], OsString::from("/opt/kordlet/bin/kordlet"));
    assert!(
        argv.ends_with(&[OsString::from("--"), "make".into(), "test".into()]),
        "{argv:?}"
    );
    let outside = commands.run(
        &BoundedCommand::new(["make"], tmp.path(), Duration::from_secs(5)),
        &mut sink,
        &cancel,
    );
    assert!(outside.is_err(), "outside the workspace");
    assert_eq!(inner.calls().len(), 1);
    let bypass = SessionCommands {
        profile: kordlet_proc::sandbox::profile::SandboxProfile::bypass(),
        ..commands
    };
    assert!(
        bypass
            .run(
                &BoundedCommand::new(["make"], &ws, Duration::from_secs(5)),
                &mut sink,
                &cancel
            )
            .is_err()
    );
}

// Failures map onto the closed table, and the message keeps no secret.
#[test]
fn failures_map_onto_the_closed_table_without_secrets() {
    for (why, want) in [
        ("the provider answered 401", "auth.key_invalid"),
        ("the provider answered 429", "quota.rate_limited"),
        ("the provider answered 529", "transient.provider_overloaded"),
        ("the provider answered 400", "model.request_invalid"),
        ("the provider did not answer in time", "transient.provider_error"),
        ("the provider could not be reached", "transient.network_unreachable"),
        ("the session used its 60 turns", "policy.budget_exhausted"),
        ("the request is larger than a turn may send", "model.context_overflow"),
        ("the model asked for several tool calls at once", "model.output_invalid"),
        (
            "the credential broker refused the turn: the session may not call model `x`",
            "model.not_available_on_account",
        ),
        (
            "the credential broker refused the turn: the step's turn budget of 60 relayed model turns is used. \
             Owner action: raise max_turns",
            "policy.budget_exhausted",
        ),
        (
            "the credential broker refused the turn: the card run's spend cap of $25.00 is spent: no more of this \
             step's turns are brokered. Owner action: raise it",
            "quota.spend_cap_reached",
        ),
        (
            "the credential broker refused the route: the controller's custody is not isolated (shared_user). Owner \
             action: run every agent as its own user",
            "policy.scope_denied",
        ),
    ] {
        let code = failure_of(why, &[]);
        assert!(code.is_known(), "{why}");
        assert_eq!(code.full_code(), want, "{why}");
    }
    let code = failure_of(
        &format!("the model called `{CANARY}`, which this session does not offer"),
        &[CANARY],
    );
    assert!(!format!("{code:?}").contains(CANARY));
}
