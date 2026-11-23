//! P5-03: an implementation on the worker's `api-loop` harness, end to end under Kordlet's real OS sandbox (this
//! binary's `sandbox-exec` helper) against a fake model endpoint. The session's commands run under the session's
//! profile, which also denies the model provider's key file, so a command cannot read the key the worker sends the
//! provider; the implementation finishes only with a command it ran after its edit. Skipped where this host cannot
//! apply the profile.
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use kordlet_exec::contract::{Close, Executor, SandboxMode, SessionSpec};
use kordlet_exec::events::{EntryKind, ExecEvent};
use kordlet_proc::sandbox::profile::{SandboxLayer, SandboxProfile};
use kordlet_testkit::fake_endpoint::ForgeServer;
use kordlet_worker::execute::agent::{API_LOOP, api_loop_executor, api_loop_route, executor_config};
use kordlet_worker::execute::modes::SessionSandbox;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_kordlet");
const KEY: &str = "local-model-key-canary-3b9d6f0e2a71c845";

fn call(name: &str, args: Value) -> Value {
    json!({"status": 200, "body": {"choices": [{"finish_reason": "tool_calls", "message": {"content": null,
        "tool_calls": [{"id": "c1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}],
        "usage": {"prompt_tokens": 80, "completion_tokens": 8}}})
}

#[test]
fn an_implementation_runs_its_commands_under_the_session_profile_and_cannot_read_the_key() {
    let tmp = tempfile::tempdir().unwrap();
    // The real path: a key file is refused when its path passes through a symlink (`/var` on macOS).
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/notes.txt"), "the answer is 42\n").unwrap();
    std::fs::write(ws.join("expected.txt"), "the answer is 43\n").unwrap();
    let profile = SandboxProfile::workspace_write(&ws, Vec::new());
    if kordlet_proc::sandbox::exec::support(&profile).is_err() {
        eprintln!("skipped: this host cannot apply Kordlet's OS profile");
        return;
    }
    let keys = root.join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let key_file = keys.join("local-model.key");
    std::fs::write(&key_file, format!("{KEY}\n")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // The control: the same profile without the key file's deny lets a command read it, so the deny the harness adds
    // is what keeps it out.
    {
        use kordlet_proc::run::{BoundedCommand, CollectSink, Runner};
        let plain = kordlet_exec::apiloop::engine::SessionCommands {
            inner: std::sync::Arc::new(kordlet_proc::run::SystemRunner),
            workspace: ws.clone(),
            env: kordlet_proc::EnvSpec::InheritStripped,
            helper: BIN.into(),
            profile: profile.clone(),
        };
        let mut sink = CollectSink::default();
        let argv = [
            "head".to_string(),
            "-c".into(),
            "200".into(),
            key_file.to_string_lossy().into_owned(),
        ];
        let ran = plain
            .run(
                &BoundedCommand::new(argv, &ws, Duration::from_secs(30)),
                &mut sink,
                &kordlet_proc::CancelToken::new(),
            )
            .unwrap();
        assert_eq!(ran.exit_code, Some(0), "{}", String::from_utf8_lossy(&sink.stderr));
        assert!(String::from_utf8_lossy(&sink.stdout).contains(KEY));
    }
    // A check that counts as evidence (`grep` and `head` only inspect, so they would not): `cmp` compares the file
    // with what it should say, and compares the key file with itself, which exits 0 only if it can be read.
    let check = ["cmp", "-s", "src/notes.txt", "expected.txt"];
    let key = key_file.to_string_lossy();
    let server = ForgeServer::start(
        &root.join("endpoint"),
        &json!({"script": [{"match": "POST /v1/chat/completions", "responses": [
            call("run", json!({"argv": ["cmp", key, key]})),
            call("edit", json!({"path": "src/notes.txt", "old": "42", "new": "43"})),
            call("run", json!({"argv": check})),
            call("finish", json!({"summary": "changed the answer",
                "commands": ["cmp -s src/notes.txt expected.txt"]})),
        ]}]}),
    )
    .unwrap();
    let settings = json!({"endpoint": server.url(), "model": "small", "key_file": key_file.to_string_lossy(),
        "roles_allowed": ["implementer"]});
    let route = api_loop_route(&settings).unwrap();
    let config = executor_config(API_LOOP, &settings).unwrap();
    let sandbox = SessionSandbox {
        layer: SandboxLayer::KordletOs,
        profile: Some(profile),
        env: kordlet_proc::EnvSpec::InheritStripped,
        label: "kordlet_os:workspace_write".into(),
        mode: SandboxMode::WorkspaceWrite,
        app_root: None,
    };
    let mut exec = api_loop_executor(route, config, &sandbox, Path::new(BIN));
    let mut spec = SessionSpec::new("implement", &ws, "Change the answer to 43 and check it.");
    spec.sandbox = SandboxMode::WorkspaceWrite;
    assert!(exec.refusal(&spec).is_none(), "{:?}", exec.refusal(&spec));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let grant = kordlet_testkit::sut::test_grant();
    let events: Vec<ExecEvent> = rt.block_on(async {
        let mut stream = exec.events();
        exec.start(&grant, spec).await.unwrap();
        let mut out = Vec::new();
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(60), stream.recv()).await {
            let terminal = event.is_terminal();
            out.push(event);
            if terminal {
                break;
            }
        }
        exec.close(Close::Graceful).await;
        out
    });
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("{events:?}")
    };
    assert!(result.text.starts_with("changed the answer"), "{}", result.text);
    assert_eq!(
        std::fs::read_to_string(ws.join("src/notes.txt")).unwrap(),
        "the answer is 43\n"
    );
    let commands: Vec<Option<i64>> = events
        .iter()
        .filter_map(|e| match e {
            ExecEvent::Entry(entry) if entry.kind == EntryKind::Command && entry.status.is_some() => {
                Some(entry.exit_code)
            }
            _ => None,
        })
        .filter(Option::is_some)
        .collect();
    assert_eq!(commands.len(), 2, "{events:?}");
    assert_ne!(commands[0], Some(0), "the key file is denied to the session's command");
    assert_eq!(commands[1], Some(0), "the check ran under the profile and passed");
    // The key reached no event, and no command's output carried it back to the model.
    let all = serde_json::to_string(&events).unwrap();
    assert!(!all.contains(KEY), "{all}");
    for request in server.requests() {
        assert!(
            !request.body.to_string().contains(KEY),
            "a turn carried the key in its body"
        );
    }
}
