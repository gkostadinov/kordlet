//! The fake Codex CLI.
//!
//! `codex exec ... -` reads the prompt on standard input and replays a recorded `exec --json` transcript, through
//! the replay engine in [`super::claude`]. `codex app-server` speaks the JSON-RPC shape v1's app-server client
//! uses: it answers `initialize`, `thread/start` (a thread id shaped like a session id) and `turn/start`, picks the
//! turn whose `when_stdin` matches the turn input text, and replays that turn's recorded notifications; other
//! requests get an empty result. It exits when its standard input closes.
//!
//! A scenario may add lines to `exec --help` and name the features `codex features list` prints
//! (`[provider_help.codex]`, D-1 of `conformance/inventory/FOLLOW_UPS.md`), and script the app server's answers per
//! method (`on_request`, D-2): `turn/steer`, `turn/interrupt`, a refused `thread/start`, a rate-limit read. A scripted
//! answer takes precedence over the default one and is used once.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::claude::{
    Invocation, Paths, Script, pick, render, replay_turn, reported_env, session_id, take_answer, turn_lines, violations,
};

const HELP: &str = "Codex CLI (fake)\n\nUsage: codex [OPTIONS] [PROMPT]\n       codex exec [OPTIONS] [PROMPT]\n\nCommands:\n  exec        Run Codex non-interactively\n";

/// The entry point of `fake-codex`.
pub fn main() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("codex"));
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        // Only the app-server help names the app-server usage line; v1 reads that to pick its transport.
        if argv.first().map(String::as_str) == Some("app-server") {
            // Offered only when the script has an app-server turn.
            let offers = std::fs::read_to_string(Paths::of(&exe).script)
                .ok()
                .and_then(|t| serde_json::from_str::<Script>(&t).ok())
                .is_some_and(|s| s.turns.iter().any(|t| t.when_argv.iter().any(|a| a == "app-server")));
            if offers {
                println!("Usage: codex app-server [OPTIONS]");
                return 0;
            }
            return 2;
        }
        print!("{HELP}");
        for line in Script::beside(&exe).map(|s| s.help_lines).unwrap_or_default() {
            println!("{line}");
        }
        return 0;
    }
    // The worker reads the version of every enrolled CLI (its computer-use report); as `fake-claude` does, the fake
    // answers without counting it as a turn.
    if argv.iter().any(|a| a == "--version") {
        println!("codex-cli 0.0.0 (fake)");
        return 0;
    }
    if argv.first().map(String::as_str) == Some("features") && argv.get(1).map(String::as_str) == Some("list") {
        for name in Script::beside(&exe).map(|s| s.features).unwrap_or_default() {
            println!("{name} stable true");
        }
        return 0;
    }
    if argv.first().map(String::as_str) == Some("app-server") {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        return app_server(&exe, &argv, &mut stdin.lock(), &mut stdout.lock());
    }
    let mut input = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
    let session = argv
        .iter()
        .position(|a| a == "resume")
        .and_then(|i| argv.get(i + 1).cloned())
        .unwrap_or_else(|| session_id(&format!("{}:{}", exe.display(), super::claude::invocations(&exe).len())));
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    replay_turn(&exe, &argv, &input, &session, &mut out)
}

/// Serves the app-server protocol until the input closes. Returns the exit code.
pub fn app_server(exe: &Path, argv: &[String], input: &mut dyn BufRead, out: &mut dyn Write) -> i32 {
    let paths = Paths::of(exe);
    let script: Option<Script> = std::fs::read_to_string(&paths.script)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let Some(script) = script else {
        return 96;
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let thread = session_id(&format!(
        "{}:thread:{}",
        exe.display(),
        super::claude::invocations(exe).len()
    ));
    let mut answers = script.answers(argv);
    let mut code = 0;
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let (Some(id), Some(method)) = (msg.get("id").cloned(), msg["method"].as_str()) else {
            continue;
        };
        if let Some(answer) = take_answer(&mut answers, method) {
            let reply = match &answer.error {
                Some(e) => json!({"id": id, "error": e}),
                None => json!({"id": id, "result": answer.result.clone().unwrap_or_else(|| json!({}))}),
            };
            let _ = writeln!(out, "{reply}");
            for l in &answer.notify {
                let _ = writeln!(out, "{}", render(l, &thread, &cwd));
            }
            let _ = out.flush();
            continue;
        }
        let result = match method {
            "initialize" => json!({"userAgent": "codex-fake/0.0.0"}),
            "thread/start" => json!({"thread": {"id": thread}}),
            "turn/start" => {
                let text: String = msg["params"]["input"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|i| i["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                let index = pick(&script, &paths.state, argv, &text);
                let mut inv = Invocation {
                    argv: argv.to_vec(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    turn: index,
                    stdin_bytes: text.len(),
                    violations: Vec::new(),
                    env: Default::default(),
                };
                match index {
                    None => inv.violations.push("no scripted turn matches this run".to_string()),
                    Some(i) => {
                        inv.violations = violations(&script.turns[i], argv, &text);
                        inv.env = reported_env(&script.turns[i].report_env);
                    }
                }
                if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(&paths.log) {
                    let _ = writeln!(f, "{}", serde_json::to_string(&inv).unwrap_or_default());
                }
                let reply = json!({"id": id, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}});
                let _ = writeln!(out, "{reply}");
                let _ = out.flush();
                if let Some(i) = index.filter(|_| inv.violations.is_empty()) {
                    let turn = &script.turns[i];
                    for (name, content) in &turn.write_files {
                        if !name.starts_with('/') && !name.split(['/', '\\']).any(|p| p == "..") {
                            let _ = std::fs::write(cwd.join(name), content);
                        }
                    }
                    for l in turn_lines(turn, &thread, &cwd) {
                        let _ = writeln!(out, "{l}");
                    }
                    code = turn.exit_code;
                } else {
                    code = 97;
                }
                let _ = out.flush();
                continue;
            }
            _ => json!({}),
        };
        let _ = writeln!(out, "{}", json!({"id": id, "result": result}));
        let _ = out.flush();
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::ProviderScript;

    #[test]
    fn app_server_answers_the_handshake_and_replays_a_turn() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("src-codex");
        std::fs::write(&source, b"").expect("exe");
        let turn = ProviderScript {
            cli: "codex".into(),
            stage: Some("implement".into()),
            when_stdin: vec!["Implement".into()],
            when_argv: vec![],
            expect_argv: vec!["app-server".into()],
            forbid_argv: vec![],
            expect_stdin: vec![],
            forbid_stdin: vec![],
            lines: vec![r#"{"method":"turn/completed","params":{"threadId":"${session_id}"}}"#.into()],
            write_files: Default::default(),
            stderr: vec![],
            exit_code: 0,
            times: 0,
            delay_ms: 0,
            ..Default::default()
        };
        let exe = super::super::claude::install(&source, &dir.path().join("bin"), "codex", &[&turn]).expect("install");
        let requests = [
            json!({"id": 1, "method": "initialize", "params": {}}),
            json!({"method": "initialized"}),
            json!({"id": 2, "method": "thread/start", "params": {}}),
            json!({"id": 3, "method": "turn/start", "params": {"input": [{"type": "text", "text": "Implement it"}]}}),
        ];
        let text: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut out = Vec::new();
        let code = app_server(&exe, &["app-server".to_string()], &mut text.as_bytes(), &mut out);
        assert_eq!(code, 0);
        let lines: Vec<Value> = String::from_utf8(out)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        assert_eq!(lines[0]["id"], 1);
        let thread = lines[1]["result"]["thread"]["id"].as_str().expect("thread").to_string();
        assert_eq!(lines[2]["result"]["turn"]["id"], "turn-1");
        assert_eq!(lines[3]["params"]["threadId"], thread.as_str());
    }

    // D-2: scripted answers take precedence once each: a refused `thread/start`, then the default; an interrupt with
    // its notification.
    #[test]
    fn app_server_takes_scripted_answers_once_in_order() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("src-codex");
        std::fs::write(&source, b"").expect("exe");
        let turn = ProviderScript {
            cli: "codex".into(),
            when_argv: vec!["app-server".into()],
            on_request: vec![
                crate::scenario::OnRequest {
                    method: "thread/start".into(),
                    error: Some(json!({"code": -32000, "message": "refused"})),
                    ..Default::default()
                },
                crate::scenario::OnRequest {
                    method: "turn/interrupt".into(),
                    result: Some(json!({})),
                    notify: vec![r#"{"method":"turn/completed","params":{"threadId":"${session_id}","turn":{"status":"interrupted"}}}"#.into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let exe = super::super::claude::install(&source, &dir.path().join("bin"), "codex", &[&turn]).expect("install");
        let requests = [
            json!({"id": 1, "method": "thread/start", "params": {}}),
            json!({"id": 2, "method": "thread/start", "params": {}}),
            json!({"id": 3, "method": "turn/interrupt", "params": {}}),
            json!({"id": 4, "method": "turn/interrupt", "params": {}}),
        ];
        let text: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut out = Vec::new();
        app_server(&exe, &["app-server".to_string()], &mut text.as_bytes(), &mut out);
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["error"]["message"], "refused");
        assert!(lines[1]["result"]["thread"]["id"].is_string(), "then the default");
        assert_eq!(lines[2]["id"], 3);
        assert_eq!(lines[3]["params"]["turn"]["status"], "interrupted");
        assert_eq!(lines[4]["result"], json!({}), "used once");
        assert_eq!(lines.len(), 5);
    }
}
