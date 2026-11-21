//! The fake Claude Code CLI, and the replay engine both fake CLIs share.
//!
//! A fake CLI is a real executable. The conformance runner copies it into a scenario's `bin/` directory under the
//! provider's name (`bin/claude`) and writes beside it the turns it may replay (`claude.script.json`). Each run of
//! the copy reads its standard input, picks the first unused turn whose `when_stdin` and `when_argv` match, checks
//! the turn's assertions on the arguments and standard input it received, writes the turn's files into its working
//! directory, replays the recorded wire transcript on standard output, and exits with the recorded code. Every run
//! is appended to `claude.log.jsonl`; a violated assertion is recorded there and fails the scenario.
//!
//! `--help` prints a help text without the flags of Claude's stream-json input mode, so v1 drives the fake in its
//! one-process-per-turn mode (`-p --output-format stream-json`), unless the scenario adds help lines
//! (`[provider_help.claude]`, D-1 of `conformance/inventory/FOLLOW_UPS.md`). A run with `--input-format stream-json`
//! is a whole session ([`stream`], D-2): each user message read from standard input picks and replays a turn, and a
//! control request is answered from the scripted `on_request` entries. A turn may pad its last line (`pad_bytes`, D-3)
//! and record the variables it was started with (`report_env`, D-4).

use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::scenario::{OnRequest, ProviderHelp, ProviderScript};

/// What the runner writes beside a fake CLI copy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Script {
    pub cli: String,
    pub turns: Vec<ProviderScript>,
    /// Lines appended to the help text (D-1).
    #[serde(default)]
    pub help_lines: Vec<String>,
    /// Codex: the names `features list` prints (D-1).
    #[serde(default)]
    pub features: Vec<String>,
}

impl Script {
    /// The script beside an executable, if it can be read.
    pub fn beside(exe: &Path) -> Option<Script> {
        std::fs::read_to_string(Paths::of(exe).script)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
    }

    /// The `on_request` answers of the turns a run with these arguments may take, in script order.
    pub fn answers(&self, argv: &[String]) -> Vec<OnRequest> {
        self.turns
            .iter()
            .filter(|t| t.when_argv.iter().all(|a| argv.iter().any(|x| x.contains(a.as_str()))))
            .flat_map(|t| t.on_request.iter().cloned())
            .collect()
    }
}

/// Takes the first unused scripted answer to `method`.
pub fn take_answer(answers: &mut Vec<OnRequest>, method: &str) -> Option<OnRequest> {
    let i = answers.iter().position(|a| a.method == method)?;
    Some(answers.remove(i))
}

/// The variables of `names` that are set in this process, with their values (D-4).
pub fn reported_env(names: &[String]) -> BTreeMap<String, String> {
    names
        .iter()
        .filter_map(|n| std::env::var(n).ok().map(|v| (n.clone(), v)))
        .collect()
}

/// A recorded line with `pad` filler characters inserted after the first `"text":"` (D-3).
pub fn padded(line: &str, pad: usize) -> String {
    const KEY: &str = "\"text\":\"";
    match (pad, line.find(KEY)) {
        (0, _) | (_, None) => line.to_string(),
        (n, Some(at)) => {
            let cut = at + KEY.len();
            let mut out = String::with_capacity(line.len() + n);
            out.push_str(&line[..cut]);
            out.extend(std::iter::repeat_n('x', n));
            out.push_str(&line[cut..]);
            out
        }
    }
}

/// The lines of a turn as written: rendered, the last one padded.
pub fn turn_lines(turn: &ProviderScript, session: &str, cwd: &Path) -> Vec<String> {
    let last = turn.lines.len().saturating_sub(1);
    turn.lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let line = render(l, session, cwd);
            if i == last { padded(&line, turn.pad_bytes) } else { line }
        })
        .collect()
}

/// One logged run of a fake CLI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Invocation {
    pub argv: Vec<String>,
    pub cwd: String,
    /// The index of the replayed turn, or `None` when no turn matched.
    pub turn: Option<usize>,
    pub stdin_bytes: usize,
    /// Assertions the run violated.
    pub violations: Vec<String>,
    /// The variables of the turn's `report_env` that were set, with their values (D-4).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// The files of one installed fake CLI.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub script: PathBuf,
    pub state: PathBuf,
    pub log: PathBuf,
}

impl Paths {
    /// The files that belong to an executable at `exe`, named after its file stem.
    pub fn of(exe: &Path) -> Paths {
        let dir = exe.parent().unwrap_or(Path::new("."));
        let stem = exe
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "fake".to_string());
        Paths {
            script: dir.join(format!("{stem}.script.json")),
            state: dir.join(format!("{stem}.state.json")),
            log: dir.join(format!("{stem}.log.jsonl")),
        }
    }
}

/// Copies a fake CLI executable to `<dir>/<cli>` and writes its turns beside it. Returns the copy's path.
pub fn install(source: &Path, dir: &Path, cli: &str, turns: &[&ProviderScript]) -> std::io::Result<PathBuf> {
    install_with(source, dir, cli, turns, &ProviderHelp::default())
}

/// [`install`] with the scenario's help lines and features for this CLI.
pub fn install_with(
    source: &Path,
    dir: &Path,
    cli: &str,
    turns: &[&ProviderScript],
    help: &ProviderHelp,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let name = if cfg!(windows) {
        format!("{cli}.exe")
    } else {
        cli.to_string()
    };
    let target = dir.join(name);
    std::fs::copy(source, &target)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
    }
    let paths = Paths::of(&target);
    let script = Script {
        cli: cli.to_string(),
        turns: turns.iter().map(|t| (*t).clone()).collect(),
        help_lines: help.lines.clone(),
        features: help.features.clone(),
    };
    std::fs::write(&paths.script, serde_json::to_vec_pretty(&script).unwrap_or_default())?;
    std::fs::write(&paths.state, "{}")?;
    std::fs::write(&paths.log, "")?;
    Ok(target)
}

/// Replaces the turns of an installed fake CLI's script, keeping its help, its use counts and its log. The new script
/// replaces the old one in one rename, so a run that starts meanwhile reads one or the other whole.
pub fn rewrite_turns(exe: &Path, turns: Vec<ProviderScript>) -> std::io::Result<()> {
    let paths = Paths::of(exe);
    let Some(mut script) = Script::beside(exe) else {
        return Err(std::io::Error::other("the fake's script cannot be read"));
    };
    if script.turns == turns {
        return Ok(());
    }
    script.turns = turns;
    let incoming = paths.script.with_extension("json.new");
    std::fs::write(&incoming, serde_json::to_vec_pretty(&script).unwrap_or_default())?;
    std::fs::rename(&incoming, &paths.script)
}

/// Reads the runs a fake CLI logged.
pub fn invocations(exe: &Path) -> Vec<Invocation> {
    std::fs::read_to_string(Paths::of(exe).log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Whether a turn matches what the CLI received.
pub fn matches(turn: &ProviderScript, argv: &[String], stdin: &str) -> bool {
    turn.when_stdin.iter().all(|s| stdin.contains(s.as_str()))
        && turn
            .when_argv
            .iter()
            .all(|a| argv.iter().any(|x| x.contains(a.as_str())))
}

/// The assertions of a turn that the run violates.
pub fn violations(turn: &ProviderScript, argv: &[String], stdin: &str) -> Vec<String> {
    let mut out = Vec::new();
    for a in &turn.expect_argv {
        if !argv.iter().any(|x| x == a) {
            out.push(format!("argument `{a}` is missing"));
        }
    }
    for a in &turn.forbid_argv {
        if argv.iter().any(|x| x.contains(a.as_str())) {
            out.push(format!("argument containing `{a}` is present"));
        }
    }
    for s in &turn.expect_stdin {
        if !stdin.contains(s.as_str()) {
            out.push(format!("standard input lacks `{s}`"));
        }
    }
    for (i, s) in turn.forbid_stdin.iter().enumerate() {
        if stdin.contains(s.as_str()) {
            // The value itself may be a canary: name it by position only.
            out.push(format!("standard input contains forbidden text {}", i + 1));
        }
    }
    out
}

/// Whether a turn answers one of the GitHub reads a controller caches in its own memory: a read-only `gh` stage (it
/// forbids `--method`, so it can only answer a `gh api` GET) for a repository's branch list
/// (`repos/<owner>/<repo>/branches?per_page=…`) or the repository itself (`repos/<owner>/<repo>`, its default branch).
/// v1 keeps both for 30 s in `BoardManager.branches` (`swarmhub/board.py`), and so does the Rust controller
/// (`GitHubService::branches`). Every other read (a branch's head, a compare, the pull requests) is made afresh each
/// time, so its turns stay in their scripted order.
pub fn cached_observation(turn: &ProviderScript) -> bool {
    let repo_or_list = |a: &String| a.contains("/branches?per_page=") || bare_repo(a);
    turn.stage.as_deref() == Some("gh")
        && turn.forbid_argv.iter().any(|a| a == "--method")
        && turn.when_argv.iter().any(repo_or_list)
}

/// `repos/<owner>/<repo>`, the read of the repository itself.
fn bare_repo(a: &str) -> bool {
    a.starts_with("repos/") && a.matches('/').count() == 2 && !a.contains('?')
}

/// Gives the fake CLIs in `dir` one more use of every cached GitHub observation ([`cached_observation`]) already
/// used, as a copy appended after every scripted turn. A scenario scripts those reads `times = 1` for one controller,
/// whose cache answers the repeats; when authority moves to another controller process, that one starts with an empty
/// cache and reads each once more. The copy comes last, so a turn scripted for a later read still answers first: the
/// replay matches arguments by substring, and `repos/<owner>/<repo>` also matches a branch head read. Every other
/// turn is left as it was. Answers how many copies were appended.
pub fn rearm_cached_observations(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut rearmed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".script.json") else {
            continue;
        };
        let Some(mut script) = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|t| serde_json::from_str::<Script>(&t).ok())
        else {
            continue;
        };
        let state = dir.join(format!("{stem}.state.json"));
        let used: BTreeMap<String, u32> = std::fs::read_to_string(&state)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let copies: Vec<ProviderScript> = script
            .turns
            .iter()
            .enumerate()
            .filter(|(i, turn)| cached_observation(turn) && used.get(&i.to_string()).is_some_and(|n| *n > 0))
            .map(|(_, turn)| {
                // The replay matches by substring, so a copy of the bare repository read would also answer a later
                // `repos/<owner>/<repo>/...` read nothing else answers; requiring the exact argument makes such a read
                // fail as a violation instead of passing on the repository's answer.
                let mut expect_argv = turn.expect_argv.clone();
                expect_argv.extend(turn.when_argv.iter().filter(|a| bare_repo(a)).cloned());
                ProviderScript {
                    times: 1,
                    expect_argv,
                    ..turn.clone()
                }
            })
            .collect();
        if copies.is_empty() {
            continue;
        }
        rearmed += copies.len();
        script.turns.extend(copies);
        // Process workers' fakes may read the script at any time: replace it whole, never leave it half written.
        let fresh = dir.join(format!("{stem}.script.json.new"));
        if std::fs::write(&fresh, serde_json::to_vec(&script).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&fresh, entry.path());
        }
    }
    rearmed
}

/// Picks the first turn that matches and still has uses left, and records the use.
pub fn pick(script: &Script, state: &Path, argv: &[String], stdin: &str) -> Option<usize> {
    let mut used: BTreeMap<String, u32> = std::fs::read_to_string(state)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let index = script.turns.iter().enumerate().position(|(i, t)| {
        let n = used.get(&i.to_string()).copied().unwrap_or(0);
        (t.times == 0 || n < t.times) && matches(t, argv, stdin)
    })?;
    *used.entry(index.to_string()).or_default() += 1;
    let _ = std::fs::write(state, serde_json::to_vec(&used).unwrap_or_default());
    Some(index)
}

/// Replaces `${session_id}` and `${cwd}` in a recorded line.
pub fn render(line: &str, session: &str, cwd: &Path) -> String {
    line.replace("${session_id}", session)
        .replace("${cwd}", &cwd.to_string_lossy())
}

/// A session id shaped like a provider's (a UUID), stable for a given seed.
pub fn session_id(seed: &str) -> String {
    use sha2::{Digest, Sha256};
    let h = hex::encode(Sha256::digest(seed.as_bytes()));
    format!(
        "{}-{}-4{}-8{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

fn append_log(paths: &Paths, inv: &Invocation) {
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(&paths.log) {
        let _ = writeln!(f, "{}", serde_json::to_string(inv).unwrap_or_default());
    }
}

/// Runs one replayed turn: assertions, files, transcript, exit code. Returns the process exit code.
pub fn replay_turn(exe: &Path, argv: &[String], stdin: &str, session: &str, out: &mut dyn Write) -> i32 {
    let paths = Paths::of(exe);
    let cwd = std::env::current_dir().unwrap_or_default();
    let script: Option<Script> = std::fs::read_to_string(&paths.script)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let Some(script) = script else {
        eprintln!("fake CLI: no script beside {}", exe.display());
        return 96;
    };
    let index = pick(&script, &paths.state, argv, stdin);
    let mut inv = Invocation {
        argv: argv.to_vec(),
        cwd: cwd.to_string_lossy().into_owned(),
        turn: index,
        stdin_bytes: stdin.len(),
        violations: Vec::new(),
        env: BTreeMap::new(),
    };
    let Some(index) = index else {
        inv.violations.push("no scripted turn matches this run".to_string());
        append_log(&paths, &inv);
        eprintln!("fake CLI: no scripted turn matches this run");
        return 98;
    };
    let turn = &script.turns[index];
    inv.violations = violations(turn, argv, stdin);
    inv.env = reported_env(&turn.report_env);
    append_log(&paths, &inv);
    if !inv.violations.is_empty() {
        eprintln!("fake CLI: the run violates its scripted assertions");
        return 97;
    }
    write_turn_files(turn, &cwd);
    for line in &turn.stderr {
        eprintln!("{line}");
    }
    let lines = turn_lines(turn, session, &cwd);
    let last = lines.len().saturating_sub(1);
    for (i, line) in lines.iter().enumerate() {
        if i == last && turn.delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(turn.delay_ms));
        }
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
    turn.exit_code
}

/// Writes a turn's files into the working directory; a path that is absolute or climbs out of it is skipped.
fn write_turn_files(turn: &ProviderScript, cwd: &Path) {
    for (name, content) in &turn.write_files {
        if name.starts_with('/') || name.split(['/', '\\']).any(|p| p == "..") {
            continue;
        }
        let target = cwd.join(name);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(target, content);
    }
}

/// The text of a stream-json user message.
fn user_text(msg: &Value) -> String {
    match &msg["message"]["content"] {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A `claude -p --input-format stream-json` session (D-2): reads one JSON message per line until standard input
/// closes. A user message is echoed back with `isReplay` when the run asked for `--replay-user-messages`, then picks
/// and replays a turn like a one-shot run (a turn with a non-zero exit code ends the process there). A
/// `control_request` takes the first unused `on_request` answer to its subtype (else a plain success) and writes the
/// answer's `notify` lines. Returns the exit code of the last turn.
pub fn stream(exe: &Path, argv: &[String], session: &str, input: &mut dyn BufRead, out: &mut dyn Write) -> i32 {
    let paths = Paths::of(exe);
    let Some(script) = Script::beside(exe) else {
        return 96;
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let replay = argv.iter().any(|a| a == "--replay-user-messages");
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
        match msg["type"].as_str() {
            Some("user") => {
                if replay {
                    let echo = json!({"type": "user", "uuid": msg["uuid"], "session_id": session,
                        "isReplay": true, "message": msg["message"]});
                    let _ = writeln!(out, "{echo}");
                }
                let text = user_text(&msg);
                let index = pick(&script, &paths.state, argv, &text);
                let mut inv = Invocation {
                    argv: argv.to_vec(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    turn: index,
                    stdin_bytes: text.len(),
                    violations: Vec::new(),
                    env: BTreeMap::new(),
                };
                let Some(i) = index else {
                    inv.violations.push("no scripted turn matches this run".to_string());
                    append_log(&paths, &inv);
                    return 98;
                };
                let turn = &script.turns[i];
                inv.violations = violations(turn, argv, &text);
                inv.env = reported_env(&turn.report_env);
                append_log(&paths, &inv);
                if !inv.violations.is_empty() {
                    return 97;
                }
                write_turn_files(turn, &cwd);
                for l in &turn.stderr {
                    eprintln!("{l}");
                }
                let lines = turn_lines(turn, session, &cwd);
                let last = lines.len().saturating_sub(1);
                for (n, l) in lines.iter().enumerate() {
                    if n == last && turn.delay_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(turn.delay_ms));
                    }
                    let _ = writeln!(out, "{l}");
                    let _ = out.flush();
                }
                code = turn.exit_code;
                if code != 0 {
                    return code;
                }
            }
            Some("control_request") => {
                let id = msg["request_id"].clone();
                let subtype = msg["request"]["subtype"].as_str().unwrap_or_default();
                let answer = take_answer(&mut answers, subtype);
                let response = match &answer {
                    Some(OnRequest { error: Some(e), .. }) => {
                        let text = e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
                        json!({"subtype": "error", "request_id": id, "error": text})
                    }
                    Some(a) => json!({"subtype": "success", "request_id": id,
                        "response": a.result.clone().unwrap_or_else(|| json!({}))}),
                    None => json!({"subtype": "success", "request_id": id, "response": {}}),
                };
                let _ = writeln!(out, "{}", json!({"type": "control_response", "response": response}));
                for l in answer.iter().flat_map(|a| a.notify.iter()) {
                    let _ = writeln!(out, "{}", render(l, session, &cwd));
                }
                let _ = out.flush();
            }
            _ => {}
        }
    }
    code
}

const HELP: &str = "Usage: claude [options] [command] [prompt]\n\nOptions:\n  -p, --print                 Print response and exit\n  --output-format <format>    Output format: text, json or stream-json\n  --verbose                   Verbose output\n  --resume <id>               Resume a session\n  --permission-mode <mode>    Permission mode\n  --tools <tools>             Available tools\n  --allowedTools <tools>      Allowed tools\n  --json-schema <schema>      Structured output schema\n  -h, --help                  Display help\n";

/// The entry point of `fake-claude`.
pub fn main() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        print!("{HELP}");
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("claude"));
        for line in Script::beside(&exe).map(|s| s.help_lines).unwrap_or_default() {
            println!("{line}");
        }
        return 0;
    }
    if argv.iter().any(|a| a == "--version") {
        println!("0.0.0 (fake)");
        return 0;
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("claude"));
    let streaming = argv
        .windows(2)
        .any(|w| w[0] == "--input-format" && w[1] == "stream-json");
    if streaming {
        let named = |flag: &str| {
            argv.iter()
                .position(|a| a == flag)
                .and_then(|i| argv.get(i + 1).cloned())
        };
        let session = named("--session-id")
            .or_else(|| named("--resume"))
            .unwrap_or_else(|| session_id(&format!("{}:{}", exe.display(), invocations(&exe).len())));
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        return stream(&exe, &argv, &session, &mut stdin.lock(), &mut stdout.lock());
    }
    let mut stdin = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin);
    let session = argv
        .iter()
        .position(|a| a == "--resume")
        .and_then(|i| argv.get(i + 1).cloned())
        .unwrap_or_else(|| session_id(&format!("{}:{}", exe.display(), invocations(&exe).len())));
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    replay_turn(&exe, &argv, &stdin, &session, &mut out)
}

/// A recorded stream-json result line for a turn that returns `result` (and `structured`, when given).
pub fn result_line(result: &str, structured: Option<&Value>) -> String {
    let mut v = json!({"type": "result", "subtype": "success", "result": result, "session_id": "${session_id}",
                       "usage": {"input_tokens": 1, "output_tokens": 1}});
    if let Some(s) = structured {
        v["structured_output"] = s.clone();
    }
    v.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(when: &str) -> ProviderScript {
        ProviderScript {
            cli: "claude".into(),
            stage: None,
            when_stdin: vec![when.into()],
            when_argv: vec![],
            expect_argv: vec!["-p".into()],
            forbid_argv: vec!["--dangerously".into()],
            expect_stdin: vec![],
            forbid_stdin: vec!["CANARY-SECRET".into()],
            lines: vec![
                r#"{"type":"system","session_id":"${session_id}"}"#.into(),
                result_line("done", None),
            ],
            write_files: BTreeMap::from([("out.txt".to_string(), "x".to_string())]),
            stderr: vec![],
            exit_code: 0,
            times: 1,
            delay_ms: 0,
            ..Default::default()
        }
    }

    // At an authority move only the reads a controller caches in memory (the branch list and the repository's
    // default branch) get their uses back. A branch head read stays in its scripted order (its second turn is the
    // branch after it moved), and a write through `gh` or an agent turn never runs twice.
    #[test]
    fn a_move_gives_back_only_the_cached_github_reads() {
        let dir = tempfile::tempdir().expect("temp dir");
        let gh = |when: &str, read_only: bool| ProviderScript {
            cli: "codex".into(),
            stage: Some("gh".into()),
            when_argv: vec![when.into()],
            when_stdin: vec![],
            forbid_argv: if read_only {
                vec!["--method".into(), "--input".into()]
            } else {
                vec![]
            },
            ..turn("")
        };
        let (list, repo, head, write) = (
            "repos/owner/repo/branches?per_page=100&page=1",
            "repos/owner/repo",
            "repos/owner/repo/branches/release",
            "repos/owner/repo/pulls",
        );
        let script = Script {
            help_lines: vec![],
            features: vec![],
            cli: "codex".into(),
            turns: vec![
                gh(list, true),
                gh(repo, true),
                gh(head, true),
                gh(head, true),
                gh(write, false),
                turn("Implement"),
            ],
        };
        std::fs::write(
            dir.path().join("codex.script.json"),
            serde_json::to_vec(&script).unwrap(),
        )
        .unwrap();
        let state = dir.path().join("codex.state.json");
        std::fs::write(&state, r#"{"0":1,"1":1,"2":1,"4":1,"5":1}"#).unwrap();
        assert_eq!(
            pick(&script, &state, &[list.to_string()], ""),
            None,
            "used up before the move"
        );
        assert_eq!(rearm_cached_observations(dir.path()), 2);
        // The fake reads its script on every run, so the copies are what the next runs see.
        let script: Script =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("codex.script.json")).unwrap()).unwrap();
        let read = |argv: &str| pick(&script, &state, &[argv.to_string()], "");
        assert_eq!(
            read(head),
            Some(3),
            "a head read takes its next scripted state, never a copy whose arguments it contains"
        );
        assert_eq!(read(list), Some(6), "the new controller reads the list once");
        assert!(
            violations(&script.turns[7], &["-p".to_string(), repo.to_string()], "").is_empty(),
            "the repository read itself satisfies its copy"
        );
        assert!(
            !violations(&script.turns[7], &["-p".to_string(), head.to_string()], "").is_empty(),
            "an unscripted head read that reaches the repository's copy fails instead of passing on its answer"
        );
        assert_eq!(read(repo), Some(7));
        assert_eq!(read(list), None, "and only once");
        assert_eq!(read(write), None, "a write is never given back");
        assert_eq!(pick(&script, &state, &[], "Implement"), None, "nor is an agent turn");
    }

    #[test]
    fn turns_are_picked_in_order_and_used_up() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = dir.path().join("s.json");
        let script = Script {
            cli: "claude".into(),
            turns: vec![turn("Plan"), turn("Plan")],
            help_lines: vec![],
            features: vec![],
        };
        let argv = vec!["-p".to_string()];
        assert_eq!(pick(&script, &state, &argv, "Plan this"), Some(0));
        assert_eq!(pick(&script, &state, &argv, "Plan this"), Some(1));
        assert_eq!(pick(&script, &state, &argv, "Plan this"), None);
        assert_eq!(pick(&script, &state, &argv, "Review"), None);
    }

    #[test]
    fn assertions_name_violations_without_echoing_canaries() {
        let t = turn("x");
        let v = violations(&t, &["--dangerously-skip".to_string()], "has CANARY-SECRET inside");
        assert_eq!(v.len(), 3, "{v:?}");
        assert!(v.iter().all(|m| !m.contains("CANARY-SECRET")));
    }

    #[test]
    fn a_turn_replays_its_transcript_and_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = dir.path().join("claude");
        std::fs::write(&exe, b"").expect("exe");
        let mut t = turn("Implement");
        t.write_files.clear();
        install(&exe, &dir.path().join("bin"), "claude", &[&t]).expect("install");
        let copy = dir
            .path()
            .join("bin")
            .join(if cfg!(windows) { "claude.exe" } else { "claude" });
        let mut out = Vec::new();
        let code = replay_turn(&copy, &["-p".to_string()], "Implement it", "sess-1", &mut out);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\"session_id\":\"sess-1\""), "{text}");
        let log = invocations(&copy);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].turn, Some(0));
        assert_eq!(session_id("a").len(), 36);
    }

    // D-3 and D-4: a turn pads its last line inside its text field and records the variables it names that are set.
    #[test]
    fn a_turn_pads_its_last_line_and_reports_the_variables_it_names() {
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = dir.path().join("claude");
        std::fs::write(&exe, b"").expect("exe");
        let mut t = turn("Implement");
        t.write_files.clear();
        t.lines = vec![
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"big"}]}}"#.into(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"tail"}]}}"#.into(),
        ];
        t.pad_bytes = 4096;
        t.report_env = vec!["PATH".into(), "KORDLET_FAKE_UNSET_VARIABLE".into()];
        let copy = install(&exe, &dir.path().join("bin"), "claude", &[&t]).expect("install");
        let mut out = Vec::new();
        assert_eq!(
            replay_turn(&copy, &["-p".to_string()], "Implement it", "s", &mut out),
            0
        );
        let text = String::from_utf8(out).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0].len(), t.lines[0].len(), "only the last line is padded");
        assert_eq!(lines[1].len(), t.lines[1].len() + 4096);
        let last: Value = serde_json::from_str(lines[1]).expect("still JSON");
        assert!(
            last["message"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("xtail")
        );
        let log = invocations(&copy);
        assert_eq!(log[0].env.keys().collect::<Vec<_>>(), ["PATH"], "only the set ones");
        // An empty report adds nothing to the log line.
        assert!(
            !serde_json::to_string(&Invocation {
                env: BTreeMap::new(),
                ..log[0].clone()
            })
            .unwrap()
            .contains("env")
        );
    }

    // D-1 and D-2: help lines reach the script, and a stream-json session echoes user messages, replays a turn per
    // message and answers a control request from its scripted answers.
    #[test]
    fn a_stream_json_session_replays_per_message_and_answers_control_requests() {
        let dir = tempfile::tempdir().expect("temp dir");
        let exe = dir.path().join("claude");
        std::fs::write(&exe, b"").expect("exe");
        let mut first = turn("Implement");
        first.write_files.clear();
        first.expect_argv = vec!["--input-format".into()];
        first.when_argv = vec!["--input-format".into()];
        first.on_request = vec![crate::scenario::OnRequest {
            method: "interrupt".into(),
            result: None,
            error: None,
            notify: vec![r#"{"type":"result","subtype":"error_during_execution","session_id":"${session_id}"}"#.into()],
        }];
        first.lines = vec![r#"{"type":"system","subtype":"init","session_id":"${session_id}"}"#.into()];
        let mut second = turn("Guidance");
        second.write_files.clear();
        second.expect_argv = vec![];
        let help = ProviderHelp {
            lines: vec!["  --input-format <format>".into()],
            features: vec![],
        };
        let copy = install_with(&exe, &dir.path().join("bin"), "claude", &[&first, &second], &help).expect("install");
        assert_eq!(Script::beside(&copy).unwrap().help_lines, help.lines);
        let argv: Vec<String> = ["-p", "--input-format", "stream-json", "--replay-user-messages"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let user = |text: &str| {
            json!({"type": "user", "uuid": text, "message": {"role": "user",
            "content": [{"type": "text", "text": text}]}})
        };
        let input = [
            user("Implement it"),
            json!({"type": "control_request", "request_id": "r-1", "request": {"subtype": "interrupt"}}),
            json!({"type": "control_request", "request_id": "r-2", "request": {"subtype": "remote_control"}}),
            user("Guidance here"),
        ]
        .iter()
        .map(|v| format!("{v}\n"))
        .collect::<String>();
        let mut out = Vec::new();
        assert_eq!(stream(&copy, &argv, "sess-9", &mut input.as_bytes(), &mut out), 0);
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["isReplay"], true);
        assert_eq!(lines[1]["subtype"], "init");
        assert_eq!(lines[1]["session_id"], "sess-9");
        assert_eq!(lines[2]["response"]["request_id"], "r-1");
        assert_eq!(
            lines[3]["subtype"], "error_during_execution",
            "the interrupt's notify line"
        );
        assert_eq!(
            lines[4]["response"]["subtype"], "success",
            "an unscripted request succeeds plainly"
        );
        assert_eq!(lines[5]["uuid"], "Guidance here");
        assert_eq!(invocations(&copy).len(), 2, "one logged run per message");
    }
}
