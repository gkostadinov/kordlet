//! The live-feed renderers against v1's own functions (`swarmhub/live.py`): generated transcript entries, commands,
//! summaries, questions and whole controller states go to the Python oracle (`p1_19_oracle.py`, which imports the
//! repository's `swarmhub` unmodified) and to the Rust port, and every answer must be equal.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use kordlet_compat_v1::import::events::python_isoformat;
use kordlet_compat_v1::render::live::{self as render, LiveSource, MemorySource, ViewCache};
use kordlet_testkit::scenario::python_executable;
use kordlet_types::TsUs;
use serde_json::{Map, Value, json};

const NOW: f64 = 1_767_225_600.0 + 86_400.0 * 3.0;

fn repo_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the repository root")
        .to_path_buf()
}

/// Runs the oracle on one request.
fn oracle(request: &Value) -> Value {
    let root = repo_root();
    let mut child = Command::new(python_executable())
        .arg("-I")
        .arg(root.join("crates/kordlet-compat-v1/tests/p1_19_oracle.py"))
        .arg(&root)
        .env("TZ", "UTC")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the Python oracle");
    let mut stdin = child.stdin.take().expect("oracle stdin");
    let payload = request.to_string();
    let writer = std::thread::spawn(move || {
        stdin.write_all(payload.as_bytes()).expect("write the request");
    });
    let out = child.wait_with_output().expect("the oracle answers");
    writer.join().expect("writer thread");
    assert!(out.status.success(), "the oracle failed");
    serde_json::from_slice(&out.stdout).expect("the oracle answers JSON")
}

/// A small deterministic generator (xorshift), so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    fn range(&mut self, low: u64, high: u64) -> u64 {
        low + self.next() % (high - low + 1)
    }
}

fn iso(secs: f64) -> String {
    python_isoformat(TsUs((secs * 1e6) as i64))
}

const WORDS: [&str; 24] = [
    "the",
    "export",
    "route",
    "fixture",
    "Reading",
    "tests",
    "pass.",
    "Done!",
    "Why?",
    "update",
    "config",
    "token",
    "CSV",
    "writer",
    "now",
    "again",
    "plan",
    "step",
    "review",
    "merge",
    "src/export.py",
    "`tick`",
    "ok",
    "wiring",
];

fn sentence(rng: &mut Rng, max_words: usize) -> String {
    let n = 1 + rng.below(max_words);
    let mut out = Vec::new();
    for _ in 0..n {
        out.push(*rng.pick(&WORDS));
    }
    let mut text = out.join(if rng.chance(15) { "  \n" } else { " " });
    if rng.chance(10) {
        text = format!("  {text}\t");
    }
    text
}

fn entry(rng: &mut Rng, n: usize, now: f64) -> Value {
    let kinds = [
        "message",
        "reasoning",
        "tool",
        "todo",
        "command",
        "user",
        "system",
        "result",
        "error",
        "tool",
        "message",
    ];
    let kind = *rng.pick(&kinds);
    let mut e = Map::new();
    e.insert("id".into(), json!(format!("e{n}")));
    e.insert("kind".into(), json!(kind));
    e.insert("ts".into(), json!(now - rng.range(0, 4000) as f64 - 0.25));
    match kind {
        "tool" => {
            let names = [
                "Bash",
                "Read",
                "Edit",
                "Write",
                "MultiEdit",
                "Grep",
                "Glob",
                "WebFetch",
                "web_search",
                "WebSearch",
                "Task",
                "Agent",
                "TodoWrite",
                "Custom",
                "shell",
            ];
            let mut tool = Map::new();
            tool.insert("name".into(), json!(*rng.pick(&names)));
            if rng.chance(70) {
                tool.insert("title".into(), json!(sentence(rng, 6)));
            }
            tool.insert("input".into(), json!("{}"));
            e.insert("tool".into(), Value::Object(tool));
            if rng.chance(40) {
                let files: Vec<Value> = (0..rng.below(5))
                    .map(|i| json!({"path": format!("src/file{i}.rs"), "change": "update"}))
                    .collect();
                e.insert("files".into(), json!(files));
            }
            e.insert(
                "status".into(),
                json!(*rng.pick(&["running", "ok", "error", "pending"])),
            );
            if rng.chance(50) {
                e.insert("output".into(), json!(sentence(rng, 8)));
            }
        }
        "command" => {
            if rng.chance(60) {
                let title = if rng.chance(50) {
                    "/usr/local/bin/python3 -m pytest /work/trees/some/very/long/path/tests/test_a.py".to_string()
                } else {
                    sentence(rng, 5)
                };
                e.insert("tool".into(), json!({"name": "shell", "title": title}));
            }
            if rng.chance(50) {
                e.insert("text".into(), json!(sentence(rng, 4)));
            }
            e.insert("status".into(), json!(*rng.pick(&["running", "ok", "error"])));
            e.insert("exit_code".into(), json!(rng.below(3) as i64));
            e.insert("output".into(), json!(sentence(rng, 6)));
        }
        "todo" => {
            let items: Vec<Value> = (0..rng.below(5))
                .map(|i| json!({"text": format!("step {i}"), "done": rng.chance(50)}))
                .collect();
            e.insert("items".into(), json!(items));
        }
        _ => {
            let long = rng.chance(10);
            let mut text = sentence(rng, if long { 60 } else { 12 });
            if long {
                text = text.repeat(3);
            }
            e.insert("text".into(), json!(text));
            if kind == "user" && rng.chance(60) {
                e.insert("status".into(), json!(*rng.pick(&["applied", "pending", "rejected"])));
            }
        }
    }
    if rng.chance(15) {
        e.insert(
            "session_id".into(),
            json!(format!("01a1702a-c9e0-7652-ae39-{:012x}", rng.next() % (1 << 40))),
        );
    }
    if rng.chance(8) {
        e.insert("url".into(), json!("https://claude.ai/code/session_demo"));
    }
    Value::Object(e)
}

macro_rules! maybe {
    ($rng:expr, $percent:expr, $value:expr) => {
        if $rng.chance($percent) { $value } else { Value::Null }
    };
}

fn put_some(map: &mut Map<String, Value>, key: &str, value: Value) {
    if !value.is_null() {
        map.insert(key.to_string(), value);
    }
}

/// One generated controller state and the queries to ask of it.
fn state(rng: &mut Rng) -> Value {
    let now = NOW + rng.range(0, 5000) as f64;
    let projects = ["demo", "acme"];
    let statuses = [
        "planning",
        "implementing",
        "testing",
        "reviewing",
        "merging",
        "deploying",
        "completed",
        "failed",
        "blocked",
        "cancelled",
        "queued",
        "needs_owner",
        "repairing",
        "running",
    ];
    let stages = [
        "plan",
        "implement",
        "test",
        "review",
        "merge",
        "deploy",
        "answer",
        "brainstorm",
    ];
    let job_statuses = [
        "queued",
        "running",
        "succeeded",
        "failed",
        "blocked",
        "cancelled",
        "lost",
        "running",
    ];
    let harnesses = [json!("codex"), json!("claude"), json!(null), json!("other")];
    let mut workers = Vec::new();
    for i in 0..1 + rng.below(3) {
        let mut w = Map::new();
        w.insert("id".into(), json!(format!("worker-{i}")));
        put_some(&mut w, "machine", maybe!(rng, 90, json!(format!("host-{i}"))));
        w.insert("last_seen".into(), json!(now - rng.range(0, 120) as f64));
        put_some(&mut w, "capacity", maybe!(rng, 70, json!(1 + rng.below(3))));
        w.insert("harnesses".into(), json!(["codex", "claude"]));
        put_some(&mut w, "interactive_lane", maybe!(rng, 40, json!(true)));
        put_some(&mut w, "version", maybe!(rng, 60, json!("abc123")));
        put_some(
            &mut w,
            "update",
            maybe!(rng, 20, json!({"status": "ok", "version": "abc123"})),
        );
        workers.push(Value::Object(w));
    }
    let mut nodes: Vec<Value> = Vec::new();
    for i in 0..workers.len() {
        if !rng.chance(60) {
            continue;
        }
        let mut n = Map::new();
        n.insert("id".into(), json!(format!("worker-{i}")));
        let enabled = rng.chance(50);
        put_some(&mut n, "enabled", maybe!(rng, 50, json!(enabled)));
        let revoked = rng.chance(60);
        put_some(&mut n, "revoked", maybe!(rng, 30, json!(revoked)));
        nodes.push(Value::Object(n));
    }
    let mut runs = Vec::new();
    let mut jobs = Vec::new();
    let mut cards = Vec::new();
    let mut messages = Vec::new();
    let mut transcript = Vec::new();
    let mut n_entry = 0;
    for r in 0..1 + rng.below(4) {
        let run_id = format!("run-{r}");
        let project = *rng.pick(&projects);
        let created = now - rng.range(60, 200_000) as f64;
        let mut run = Map::new();
        run.insert("id".into(), json!(run_id));
        run.insert("project".into(), json!(project));
        run.insert("status".into(), json!(*rng.pick(&statuses)));
        run.insert("cycle".into(), json!(rng.below(3)));
        run.insert("created_at".into(), json!(iso(created)));
        run.insert("updated_at".into(), json!(iso(now - rng.range(0, 150_000) as f64)));
        put_some(&mut run, "summary", maybe!(rng, 70, json!(sentence(rng, 30))));
        put_some(
            &mut run,
            "idea",
            maybe!(rng, 80, json!(format!("{}\nsecond line", sentence(rng, 5)))),
        );
        put_some(&mut run, "title", maybe!(rng, 30, json!(sentence(rng, 4))));
        put_some(
            &mut run,
            "kind",
            maybe!(
                rng,
                25,
                json!(*rng.pick(&["workspace", "brainstorm", "session_history"]))
            ),
        );
        put_some(
            &mut run,
            "recovery",
            maybe!(rng, 20, json!({"status": "waiting", "summary": sentence(rng, 5)})),
        );
        if rng.chance(50) {
            let card_id = format!("card-{r}");
            run.insert("card_id".into(), json!(card_id));
            if rng.chance(80) {
                let mut card = Map::new();
                card.insert("id".into(), json!(card_id));
                card.insert("project".into(), json!(project));
                put_some(&mut card, "title", maybe!(rng, 85, json!(sentence(rng, 40))));
                cards.push(Value::Object(card));
            }
        }
        runs.push(Value::Object(run));
        for m in 0..rng.below(3) {
            messages.push(json!({
                "id": format!("msg-{r}-{m}"), "run_id": run_id, "role": if m % 2 == 0 { "user" } else { "assistant" },
                "text": sentence(rng, 10), "created_at": iso(created + m as f64 * 10.0),
            }));
        }
        let count = rng.below(6);
        for j in 0..count {
            let job_id = format!("job-{r}-{j}");
            let status = *rng.pick(&job_statuses);
            let started = now - rng.range(0, 3000) as f64;
            let mut job = Map::new();
            job.insert("id".into(), json!(job_id));
            job.insert("run_id".into(), json!(run_id));
            job.insert("project".into(), json!(project));
            job.insert("stage".into(), json!(*rng.pick(&stages)));
            job.insert("status".into(), json!(status));
            put_some(&mut job, "cycle", maybe!(rng, 85, json!(rng.below(3))));
            job.insert("harness".into(), rng.pick(&harnesses).clone());
            put_some(
                &mut job,
                "worker_id",
                maybe!(rng, 80, json!(format!("worker-{}", rng.below(workers.len())))),
            );
            put_some(
                &mut job,
                "machine",
                maybe!(rng, 50, json!(format!("host-{}", rng.below(3)))),
            );
            put_some(&mut job, "title", maybe!(rng, 70, json!(sentence(rng, 3))));
            put_some(&mut job, "attempt", maybe!(rng, 60, json!(rng.below(4))));
            put_some(&mut job, "started_at", maybe!(rng, 85, json!(iso(started))));
            if status != "queued" && status != "running" || rng.chance(10) {
                put_some(
                    &mut job,
                    "completed_at",
                    maybe!(rng, 85, json!(iso(started + rng.range(1, 900) as f64))),
                );
            }
            if j > 0 && rng.chance(40) {
                job.insert("depends_on".into(), json!([format!("job-{r}-{}", rng.below(j))]));
            }
            let result = if rng.chance(60) {
                let summary = if rng.chance(50) {
                    let head = rng.next() % (1 << 40) + (1 << 30);
                    format!("Reviewed exact tested head {head:x}. {}", sentence(rng, 30))
                } else {
                    sentence(rng, 30)
                };
                let session = if rng.chance(30) { json!("sess-123") } else { Value::Null };
                json!({"summary": summary, "session_id": session})
            } else {
                Value::Null
            };
            put_some(&mut job, "result", result);
            put_some(&mut job, "evidence_only", maybe!(rng, 10, json!(true)));
            put_some(&mut job, "session_id", maybe!(rng, 15, json!("job-sess-9")));
            let steering: Vec<Value> = (0..rng.below(4))
                .map(|s| {
                    json!({"id": format!("steer-{s}"), "text": sentence(rng, 5), "mode": if s % 2 == 0 { "queue" } else { "interrupt" },
                           "status": *rng.pick(&["pending", "applied", "rejected"]), "created_at": iso(started)})
                })
                .collect();
            if !steering.is_empty() {
                job.insert("steering".into(), json!(steering));
            }
            for _ in 0..rng.below(7) {
                n_entry += 1;
                transcript.push(json!({"job_id": job_id, "run_id": run_id, "entry": entry(rng, n_entry, now)}));
            }
            jobs.push(Value::Object(job));
        }
    }
    let mut settings = Map::new();
    if rng.chance(30) {
        settings.insert("paused".into(), json!(true));
    }
    if rng.chance(30) {
        settings.insert("archived_projects".into(), json!({"acme": {"archived_at": iso(now)}}));
    }
    let mut queries = vec![json!({"op": "live"})];
    for run in &runs {
        let id = run["id"].as_str().unwrap_or_default();
        queries.push(json!({"op": "run_status", "run_id": id}));
        queries.push(json!({"op": "markdown_run", "run_id": id}));
        queries.push(json!({"op": "run_transcript", "run_id": id, "after": rng.below(3), "limit": 1 + rng.below(4)}));
    }
    for job in &jobs {
        let id = job["id"].as_str().unwrap_or_default();
        queries.push(json!({"op": "job_view", "job_id": id}));
        queries.push(json!({"op": "markdown_job", "job_id": id}));
        queries.push(json!({"op": "live_activity", "job_id": id, "limit": 1 + rng.below(8)}));
        queries.push(json!({"op": "job_transcript", "job_id": id, "after": rng.below(3), "limit": 1 + rng.below(4)}));
    }
    queries.push(json!({"op": "workspace_status"}));
    for p in projects {
        queries.push(json!({"op": "workspace_status", "project": p}));
        queries.push(json!({"op": "workspace_facts", "project": p}));
    }
    json!({
        "now": now, "config": {}, "runs": runs, "jobs": jobs, "cards": cards, "workers": workers, "nodes": nodes,
        "messages": messages, "settings": settings, "transcript": transcript, "queries": queries,
    })
}

fn source_of(state: &Value) -> MemorySource {
    let list = |key: &str| state[key].as_array().cloned().unwrap_or_default();
    let mut transcript = Vec::new();
    for (i, item) in list("transcript").iter().enumerate() {
        let mut entry = item["entry"].as_object().cloned().unwrap_or_default();
        entry.insert("seq".into(), json!(i as i64 + 1));
        entry.insert("job_id".into(), item["job_id"].clone());
        entry.insert("run_id".into(), item["run_id"].clone());
        transcript.push(Value::Object(entry));
    }
    MemorySource {
        now: state["now"].as_f64().unwrap_or(0.0),
        jobs: list("jobs"),
        runs: list("runs"),
        cards: list("cards"),
        workers: list("workers"),
        nodes: list("nodes"),
        messages: list("messages"),
        settings: state["settings"].as_object().cloned().unwrap_or_default(),
        transcript,
        ..MemorySource::default()
    }
}

fn answer(src: &MemorySource, q: &Value) -> Value {
    let archived: std::collections::BTreeSet<String> = src
        .settings
        .get("archived_projects")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let run = |q: &Value| src.run(q["run_id"].as_str().unwrap_or_default()).unwrap_or_default();
    let job = |q: &Value| src.job(q["job_id"].as_str().unwrap_or_default()).unwrap_or_default();
    let page = |entries: Vec<Value>, after: i64| {
        let next = entries.last().and_then(|e| e["seq"].as_i64()).unwrap_or(after);
        (entries, next)
    };
    let after = |q: &Value| q["after"].as_i64().unwrap_or(0);
    let limit = |q: &Value| q["limit"].as_i64().unwrap_or(500).clamp(1, 1000) as usize;
    let value = match q["op"].as_str().unwrap_or_default() {
        "live" => {
            let mut payload = render::live(src);
            if let Value::Object(map) = &mut payload {
                map.remove("server_time");
            }
            payload
        }
        "job_view" => render::job_view(src, &job(q), &mut ViewCache::default(), true),
        "run_status" => json!(render::run_status_text(src, &run(q))),
        "workspace_status" => json!(render::workspace_status_text(src, q["project"].as_str(), &archived)),
        "workspace_facts" => render::workspace_facts(src, q["project"].as_str().unwrap_or_default(), &archived),
        "live_activity" => json!(render::live_activity(
            src,
            &job(q),
            q["limit"].as_u64().unwrap_or(8) as usize
        )),
        "markdown_job" => json!(render::transcript_markdown(src, q["job_id"].as_str(), None)),
        "markdown_run" => json!(render::transcript_markdown(src, None, q["run_id"].as_str())),
        "job_transcript" => {
            let id = q["job_id"].as_str().unwrap_or_default();
            let rows: Vec<Value> = src
                .transcript
                .iter()
                .filter(|e| e["job_id"] == id && e["seq"].as_i64().unwrap_or(0) > after(q))
                .take(limit(q))
                .cloned()
                .collect();
            let (entries, next) = page(rows, after(q));
            json!({"job": render::job_view(src, &job(q), &mut ViewCache::default(), true), "entries": entries, "next_after": next})
        }
        "run_transcript" => {
            let id = q["run_id"].as_str().unwrap_or_default();
            let rows: Vec<Value> = src
                .transcript
                .iter()
                .filter(|e| e["run_id"] == id && e["seq"].as_i64().unwrap_or(0) > after(q))
                .take(limit(q))
                .cloned()
                .collect();
            let (entries, next) = page(rows, after(q));
            json!({"entries": entries, "next_after": next})
        }
        other => panic!("unknown query {other}"),
    };
    json!({"value": value})
}

fn strip_release(mut v: Value) -> Value {
    if let Some(map) = v.get_mut("value").and_then(Value::as_object_mut) {
        map.remove("release");
    }
    v
}

#[test]
fn small_functions_agree_with_v1() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    // Questions: v1's own alternatives, with greetings, endings, case and noise.
    let phrases = [
        "how is it going",
        "how's everything going",
        "how are things going",
        "how's it progressing",
        "how is progress",
        "any updates",
        "any progress",
        "any news",
        "status",
        "progress update",
        "status report",
        "status check",
        "updates",
        "update",
        "where are we",
        "where are you at",
        "where are things",
        "what's happening",
        "what is going on",
        "what is the status",
        "what's the progress",
        "what's left",
        "what is next",
        "what are you doing",
        "what are the agents working on",
        "what are they doing",
        "eta",
        "when will it be done",
        "when will this be ready",
        "when will you be finished",
        "how far along are we",
        "how long will this take",
        "are you done",
        "is it finished",
        "is this stuck",
        "are they still running",
        "is it still working",
        "still working",
        "still running on it",
        "still going",
        "why is it slow",
        "explain the status",
        "implement a status page",
        "fix the update",
        "add progress bars",
        "merge it",
        "deploy now",
        "hey",
        "hi there",
        "ok",
        "okay then",
        "so",
        "how do I merge",
        "what is the plan",
    ];
    let prefixes = ["", "hi, ", "Hey! ", "so ", "ok. ", "okay ", "  ", "Hello, "];
    let suffixes = ["", "?", "!", "...", " please", " now?", "\n", "  ?? "];
    let mut progress: Vec<String> = Vec::new();
    for p in phrases {
        for prefix in prefixes {
            for suffix in suffixes {
                let text = format!("{prefix}{p}{suffix}");
                progress.push(text.clone());
                if rng.chance(30) {
                    progress.push(text.to_uppercase());
                }
            }
        }
    }
    progress.push("x".repeat(119));
    progress.push(format!("status{}", " ".repeat(130)));
    progress.push(format!("how is it going {}", "a".repeat(110)));
    progress.push("how is the 日本語 going".to_string());
    let entries: Vec<Value> = (0..400).map(|n| entry(&mut rng, n, NOW)).collect();
    let mut commands: Vec<String> = vec![
        "/usr/local/bin/python3 -m pytest".into(),
        "/a/very/long/path/to/some/tool/that/is/long --flag value".into(),
        "C:\\Program Files\\Some\\Tool\\a_really_long_executable_name.exe /c run".into(),
        "c:/tools/bin/an_extremely_long_path_to_executable.sh arg".into(),
        "echo `date` > /tmp/out".into(),
        "x".repeat(300),
        "word ".repeat(60),
        String::new(),
        "  spaced   out\tcommand\n".into(),
        "/short/path ok".into(),
    ];
    for _ in 0..100 {
        commands.push(sentence(&mut rng, 40));
    }
    let mut findings: Vec<String> = vec![
        "Reviewed tested head abcdef1. Looks fine".into(),
        "Reviewed exact tested head ABCDEF1. Looks fine".into(),
        "Reviewed exact tested head abcdef. Too short".into(),
        format!("Reviewed exact tested head {}. Long hex", "a".repeat(64)),
        format!("Reviewed exact tested head {}. Too long", "a".repeat(65)),
        "Reviewed exact tested head abcdef1234567.   spaced   out".into(),
        "reviewed exact tested head abcdef1234567. lower".into(),
        String::new(),
        "x".repeat(400),
        format!("{} ", "word".repeat(100)),
    ];
    for _ in 0..60 {
        findings.push(format!(
            "Reviewed exact tested head {:x}. {}",
            rng.next() % (1 << 44) + (1 << 30),
            sentence(&mut rng, 60)
        ));
        findings.push(sentence(&mut rng, 80));
    }
    let durations: Vec<Value> = [
        -5.0, 0.0, 0.5, 59.9, 60.0, 61.0, 3599.0, 3600.0, 3661.5, 86_400.0, 100_000.7,
    ]
    .iter()
    .map(|s| json!(s))
    .chain(std::iter::once(Value::Null))
    .collect();
    let links: Vec<Value> = {
        let jobs = [
            json!({"harness": "claude", "machine": "host-a"}),
            json!({"harness": "codex", "machine": null}),
            json!({"harness": "other"}),
            json!({"harness": "codex", "evidence_only": true}),
            json!({}),
        ];
        let sessions = [
            json!("01a1702a-c9e0-7652-ae39-fb17e73494c2"),
            json!("bad session!"),
            json!(""),
            json!(null),
            json!("a".repeat(160)),
            json!("a".repeat(161)),
        ];
        let urls = [json!(null), json!("https://claude.ai/code/x")];
        let mut all = Vec::new();
        for j in &jobs {
            for s in &sessions {
                for u in &urls {
                    all.push(json!([j, s, u]));
                }
            }
        }
        all
    };
    let reply = oracle(&json!({
        "progress": progress, "entries": entries, "commands": commands, "findings": findings, "durations": durations,
        "links": links,
    }));
    for (i, text) in progress.iter().enumerate() {
        assert_eq!(
            reply["progress"][i],
            json!(render::is_progress_question(text)),
            "is_progress_question({text:?})"
        );
    }
    for (i, e) in entries.iter().enumerate() {
        assert_eq!(reply["describe"][i], json!(render::describe(Some(e))), "describe({e})");
    }
    for (i, c) in commands.iter().enumerate() {
        assert_eq!(
            reply["short_command"][i],
            json!(render::short_command(c, 120)),
            "short_command({c:?})"
        );
    }
    for (i, f) in findings.iter().enumerate() {
        assert_eq!(
            reply["finding"][i],
            json!(render::finding(&json!(f), 240)),
            "finding({f:?})"
        );
    }
    for (i, d) in durations.iter().enumerate() {
        assert_eq!(
            reply["duration"][i],
            json!(render::duration(d.as_f64())),
            "duration({d})"
        );
    }
    for (i, args) in links.iter().enumerate() {
        let (job, session, url) = (&args[0], &args[1], args[2].as_str());
        assert_eq!(
            reply["links"][i],
            render::session_links(job, Some(session), url),
            "session_links({args})"
        );
    }
}

#[test]
fn whole_states_render_as_v1_renders_them() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let states: Vec<Value> = (0..30).map(|_| state(&mut rng)).collect();
    let reply = oracle(&json!({"states": states}));
    let mut compared = 0;
    for (s, state) in states.iter().enumerate() {
        let src = source_of(state);
        let queries = state["queries"].as_array().cloned().unwrap_or_default();
        for (i, q) in queries.iter().enumerate() {
            let python = strip_release(reply["states"][s][i].clone());
            let rust = strip_release(answer(&src, q));
            assert_eq!(rust, python, "state {s}, query {i}: {q}");
            compared += 1;
        }
    }
    assert!(compared > 500, "{compared} comparisons");
}
