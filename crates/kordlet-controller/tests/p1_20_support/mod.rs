//! Shared helpers of the P1-20 integration tests: a manual clock, a journal in a temporary directory, a real controller
//! (the production decider and the built-in kit) around a domain configuration, and the small loopback servers the
//! services talk to.
//!
//! Rule R7 lets only `kordlet-net` bind sockets, so a server here is a child process: the Python interpreter that the
//! conformance runner needs anyway, running the standard library's HTTP server. Tests that need it skip with a note
//! when no interpreter is installed.

#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use kordlet_controller::Config;
use kordlet_controller::startup::{Extensions, Handle, StartOptions, try_start_with};
use kordlet_domain::config::Config as DomainConfig;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_proc::FsKind;
use kordlet_types::{Clock, TsUs};
use serde_json::{Value, json};

/// 2026-01-01T00:00:00Z.
pub const T0: i64 = 1_767_225_600_000_000;

/// A clock that moves only when told. Its monotonic reading starts at zero.
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn at(us: i64) -> Arc<Self> {
        Arc::new(ManualClock(AtomicI64::new(us)))
    }
    pub fn advance_s(&self, seconds: i64) {
        self.0.fetch_add(seconds * 1_000_000, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TsUs {
        TsUs(self.0.load(Ordering::SeqCst))
    }
    fn monotonic_us(&self) -> u64 {
        (self.0.load(Ordering::SeqCst) - T0).max(0) as u64
    }
    fn continuous_us(&self) -> u64 {
        self.monotonic_us()
    }
}

fn local(_: &Path) -> std::io::Result<FsKind> {
    Ok(FsKind::Local)
}

fn plenty(_: &Path) -> std::io::Result<u64> {
    Ok(u64::MAX / 2)
}

pub fn open_journal(dir: &Path, clock: Arc<ManualClock>) -> Journal {
    let mut opts = OpenOpts::new(clock);
    opts.indexes = kordlet_domain::indexes();
    opts.pragmas.fs_check = local;
    opts.reserve_bytes = 4096;
    opts.readers = 2;
    Journal::open(dir, opts).expect("the journal opens")
}

/// Starts a controller with the production decider, no clock driver and the services the configuration turns on.
pub fn start(journal: Journal, clock: Arc<ManualClock>, domain: Value) -> Handle {
    let mut cfg = Config::new(DomainConfig::from_v1(&domain));
    cfg.limits.clock_driver = false;
    cfg.limits.disk_check_interval = Duration::ZERO;
    cfg.limits.free_bytes = plenty;
    try_start_with(
        cfg,
        journal,
        kordlet_kit::Kit::load_embedded(),
        clock,
        kordlet_testkit::sut::test_grant(),
        Extensions::default(),
        StartOptions::default(),
    )
    .expect("the controller starts")
}

/// Waits for `check` to hold. The condition is the result of an asynchronous commit, not a point in time, so this
/// polls briefly and gives up loudly.
pub async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..12_000 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for: {what}");
}

pub fn python() -> String {
    kordlet_testkit::scenario::python_executable()
}

/// Whether the Python interpreter the fixtures need is installed.
pub fn have_python() -> bool {
    Command::new(python())
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A loopback HTTP server in a child process. It answers from a plan (a list of `{status, headers, body, raw,
/// pad_to, redirect}`, the last entry repeating) and logs every request to `requests.jsonl`.
pub struct PlannedServer {
    child: Child,
    port: u16,
    log: PathBuf,
}

const SERVER: &str = r#"
import json, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
plan = json.load(open(sys.argv[1], encoding="utf-8"))
log = sys.argv[2]
state = {"n": 0}
lock = threading.Lock()
class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args):
        return
    def answer(self):
        length = int(self.headers.get("Content-Length", "0") or 0)
        raw_request = self.rfile.read(length) if length else b""
        with lock:
            index = min(state["n"], len(plan) - 1)
            state["n"] += 1
            with open(log, "a", encoding="utf-8") as out:
                out.write(json.dumps({"method": self.command, "path": self.path,
                    "authorization": self.headers.get("Authorization"),
                    "accept": self.headers.get("Accept"),
                    "api_version": self.headers.get("X-GitHub-Api-Version"),
                    "via": self.headers.get("Via"),
                    "body": raw_request.decode("utf-8", "replace")}) + "\n")
        entry = plan[index]
        if "raw" in entry:
            body = entry["raw"].encode()
        else:
            body = json.dumps(entry.get("body")).encode()
        if entry.get("pad_to"):
            body = body + b" " * max(0, entry["pad_to"] - len(body))
        self.send_response(entry.get("status", 200))
        if entry.get("redirect"):
            self.send_header("Location", entry["redirect"])
        self.send_header("Content-Type", entry.get("content_type", "application/json"))
        for name, value in entry.get("headers", {}).items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_GET = answer
    do_POST = answer
server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(json.dumps({"port": server.server_address[1]}), flush=True)
server.serve_forever()
"#;

impl PlannedServer {
    pub fn start(dir: &Path, plan: &Value) -> Option<PlannedServer> {
        if !have_python() {
            eprintln!("python is not available; skipping");
            return None;
        }
        std::fs::create_dir_all(dir).ok()?;
        let script = dir.join("server.py");
        let plan_path = dir.join("plan.json");
        let log = dir.join("requests.jsonl");
        std::fs::write(&script, SERVER).ok()?;
        std::fs::write(&plan_path, serde_json::to_vec(plan).ok()?).ok()?;
        std::fs::write(&log, "").ok()?;
        let mut child = Command::new(python())
            .arg(&script)
            .arg(&plan_path)
            .arg(&log)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut line = String::new();
        BufReader::new(child.stdout.take()?).read_line(&mut line).ok()?;
        let port = serde_json::from_str::<Value>(&line).ok()?["port"].as_u64()? as u16;
        // A host network filter (LuLu, Little Snitch) may hold a freshly built test binary's first connection for
        // seconds, longer than the reads' timeouts; one bare connection first keeps that out of the test. It sends no
        // request, so the server logs nothing.
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        Some(PlannedServer { child, port, log })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

impl Drop for PlannedServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A file with the permissions of a secret (private to the user on POSIX).
pub fn secret_file(dir: &Path, name: &str, value: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, value).expect("secret written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("mode");
    }
    path
}

/// A read-only hub launcher: `tasks` and `agents` print the rows of `fixture.json`; any other argument exits 92.
pub fn write_hub_launcher(dir: &Path, rows: &Value) -> (PathBuf, PathBuf) {
    let fixture = dir.join("fixture.json");
    std::fs::write(&fixture, serde_json::to_vec(rows).unwrap()).unwrap();
    let launcher = dir.join("read_only_hub.py");
    std::fs::write(
        &launcher,
        "import json, sys\nfrom pathlib import Path\n\
         if sys.argv[1:] not in ([\"tasks\"], [\"agents\"]):\n    raise SystemExit(92)\n\
         print(json.dumps(json.loads(Path(__file__).with_name('fixture.json').read_text())[sys.argv[1]]))\n",
    )
    .unwrap();
    (launcher, fixture)
}

pub fn archive_row(n: usize) -> Value {
    json!({"session_key": format!("{n:064x}"), "machine": "host-a", "provider": "codex",
        "source_session_id": format!("session-{n}"), "project": "/home/user/project",
        "title": "Prior implementation discussion", "message_count": 8,
        "first_message_at": "2026-01-01T00:00:00Z", "last_message_at": "2026-01-02T00:00:00Z",
        "updated_at": "2026-01-02T00:01:00Z", "last_observed_turn_state": "finished"})
}
