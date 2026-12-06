//! Usage readers: how much of an account's windows is used (`ARCHITECTURE.md` 4.5, P5-02).
//!
//! In order of trust: what the provider reports (the Claude stream's rate-limit events; the Codex rate-limit call on
//! the already-open app-server connection; response headers the broker captures for metered accounts; a configured
//! `usage_command`), then local accounting between readings, and rejections, which are authoritative. Each
//! [`UsageReader`] turns what it got into [`Reading`]s, one per window; a value the source does not give stays
//! unknown, never zero. [`observation`] wraps a read in the account observation a worker reports on its heartbeat
//! (v1's shape, which `kordlet_domain::usage` merges and the controller's accounts service applies to the ledger).
//! Nothing of a raw provider payload, an account identity or a reader's error text leaves this module: an identity
//! becomes a pseudonym and a failure a fixed reason. In a session the Codex reader asks on the connection the session
//! already holds. An idle worker reads its accounts with [`collect`] (v1's telemetry thread), which, exactly as v1,
//! starts a short-lived, read-only `codex app-server --listen stdio://` ([`read_codex_app_server`]): through
//! `kordlet_proc` with an argument vector (never a shell), a deadline and an output bound, sending only `initialize`,
//! `initialized` and `account/rateLimits/read`, refusing every request of the server and never starting a thread or a
//! turn. A configured command runs only through a [`CommandRunner`] under the same bounds. Ported from
//! `swarmhub/usage.py:54-150, 204-344`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_types::{TsUs, rfc3339};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::events::RateLimit;

/// The most output a usage command may print (v1 `MAX_OUTPUT`).
pub const MAX_OUTPUT: usize = 256 * 1024;
/// How long a usage command may run (v1 `TIMEOUT`).
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// Claude's rate-limit windows (`usage.normalize_claude_rate_limit`).
const CLAUDE_WINDOWS: [&str; 6] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
    "seven_day_overage_included",
    "overage",
];

/// Usage of a session.
#[derive(Debug, Clone)]
pub struct UsageReport;

/// Where a reading came from, as the observation names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The Claude stream's rate-limit events.
    ClaudeStream,
    /// The rate-limit call on the open Codex app-server connection.
    CodexConnection,
    /// Rate-limit headers the broker captured on a metered call.
    BrokerHeaders,
    /// A configured `usage_command`.
    UsageCommand,
}

impl Source {
    /// v1's `source` label.
    pub fn as_str(self) -> &'static str {
        match self {
            Source::ClaudeStream => "harness_stream",
            Source::CodexConnection => "supported_reader",
            Source::BrokerHeaders => "broker_headers",
            Source::UsageCommand => "configured_reader",
        }
    }
}

/// One window's reading.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// The window as the source names it (`five_hour`, `seven_day`, `codex:primary`, `rpm`, ...).
    pub window: String,
    pub utilization_pct: Option<f64>,
    /// Unix seconds.
    pub reset_at: Option<i64>,
    /// The window's length, when the source says.
    pub window_minutes: Option<i64>,
    /// The provider refused: the window is exhausted until the reset.
    pub rejected: bool,
}

/// Why a reader has no reading: a fixed reason, never the error text of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadFailure(pub &'static str);

/// A source of window readings for one provider account.
pub trait UsageReader {
    /// `claude` or `codex` (v1's provider names), or the metered provider's id.
    fn provider(&self) -> &str;
    fn source(&self) -> Source;
    /// The readings available now. An empty answer is a failure: an observation always says why it has none.
    fn read(&mut self, now_s: i64) -> Result<Vec<Reading>, ReadFailure>;
}

fn number(v: Option<&Value>, low: f64, high: f64) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && (low..=high).contains(f)),
        _ => None,
    }
}

fn reset(v: Option<&Value>) -> Result<Option<i64>, ()> {
    match v {
        None | Some(Value::Null) => Ok(None),
        some => number(some, 0.0, 1e12).map(|r| Some(r as i64)).ok_or(()),
    }
}

fn minutes(v: Option<&Value>) -> Result<Option<i64>, ()> {
    match v {
        None | Some(Value::Null) => Ok(None),
        some => number(some, 1.0, 1e8).map(|m| Some(m as i64)).ok_or(()),
    }
}

fn label_ok(name: &str, extra: &[char]) -> bool {
    !name.is_empty()
        && name.chars().count() <= 80
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') || extra.contains(&c))
}

/// `usage.normalize_claude_rate_limit`: a Claude stream rate-limit event (`{"type": "rate_limit_event",
/// "rate_limit_info": {"status", "rateLimitType", "utilization" (a 0..1 fraction), "resetsAt" (Unix seconds)}}`). A
/// status alone reveals no percentage, except `rejected`, which is an exhausted window.
pub fn from_claude_event(event: &Value) -> Result<Reading, ReadFailure> {
    if event.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return Err(ReadFailure("invalid_rate_limit_event"));
    }
    let info = event
        .get("rate_limit_info")
        .filter(|i| i.is_object())
        .ok_or(ReadFailure("invalid_rate_limit_event"))?;
    let status = info.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "allowed" | "allowed_warning" | "rejected") {
        return Err(ReadFailure("invalid_rate_limit_event"));
    }
    let window = info
        .get("rateLimitType")
        .and_then(Value::as_str)
        .filter(|w| CLAUDE_WINDOWS.contains(w))
        .ok_or(ReadFailure("rate_limit_window_not_returned"))?;
    let unreturned = ReadFailure("rate_limit_utilization_not_returned");
    let reset_at = reset(info.get("resetsAt")).map_err(|()| unreturned)?;
    let rejected = status == "rejected";
    let utilization = match number(info.get("utilization"), 0.0, 1.0) {
        Some(u) => Some((u * 100.0 * 1e6).round() / 1e6),
        None if rejected && info.get("utilization").is_none_or(Value::is_null) => Some(100.0),
        None => return Err(unreturned),
    };
    Ok(Reading {
        window: window.to_string(),
        utilization_pct: if rejected { Some(100.0) } else { utilization },
        reset_at,
        window_minutes: claude_minutes(window),
        rejected,
    })
}

fn claude_minutes(window: &str) -> Option<i64> {
    match window {
        "five_hour" => Some(300),
        w if w.starts_with("seven_day") => Some(10_080),
        _ => None,
    }
}

/// A canonical rate-limit event of a driver (`events::RateLimit`, from the Claude stream or the Codex connection).
pub fn from_rate_limit(limit: &RateLimit) -> Option<Reading> {
    let window = limit.window.clone()?;
    let rejected = limit.status == "rejected";
    let utilization = limit
        .utilization
        .filter(|u| u.is_finite() && (0.0..=1.0).contains(u))
        .map(|u| (u * 100.0 * 1e6).round() / 1e6);
    let utilization = if rejected { 100.0 } else { utilization? };
    Some(Reading {
        window_minutes: claude_minutes(&window),
        window,
        utilization_pct: Some(utilization),
        reset_at: limit
            .resets_at
            .filter(|r| r.is_finite() && (0.0..1e12).contains(r))
            .map(|r| r as i64),
        rejected,
    })
}

fn codex_window(name: &str, value: Option<&Value>) -> Option<Reading> {
    let w = value?.as_object()?;
    let used = number(w.get("usedPercent"), 0.0, 100.0)?;
    let reset_at = reset(w.get("resetsAt")).ok()?;
    let window_minutes = minutes(w.get("windowDurationMins")).ok()?;
    Some(Reading {
        window: name.to_string(),
        utilization_pct: Some(used),
        reset_at,
        window_minutes,
        rejected: false,
    })
}

/// `usage.normalize_codex`: the answer of `account/rateLimits/read`. The multi-bucket snapshot
/// (`rateLimitsByLimitId`) wins over the single one, which is labelled `single` (v1: the provider's harness name);
/// bucket names keep a narrow vocabulary, never an account name.
pub fn from_codex_rate_limits(answer: &Value, single: &str) -> Result<Vec<Reading>, ReadFailure> {
    if !answer.is_object() {
        return Err(ReadFailure("invalid_account_response"));
    }
    let buckets: Vec<(String, Option<&Value>)> = match answer.get("rateLimitsByLimitId").and_then(Value::as_object) {
        Some(map) if !map.is_empty() => map.iter().take(16).map(|(k, v)| (k.clone(), Some(v))).collect(),
        _ => vec![(single.to_string(), answer.get("rateLimits"))],
    };
    let mut out = Vec::new();
    for (name, bucket) in buckets {
        let Some(bucket) = bucket.filter(|b| b.is_object()) else {
            continue;
        };
        let label = if label_ok(&name, &[]) {
            name
        } else {
            "bucket".to_string()
        };
        for slot in ["primary", "secondary"] {
            out.extend(codex_window(&format!("{label}:{slot}"), bucket.get(slot)));
        }
    }
    if out.is_empty() {
        Err(ReadFailure("rate_limits_not_returned"))
    } else {
        Ok(out)
    }
}

/// Response headers of a metered API (the broker captures them): Anthropic's `anthropic-ratelimit-requests-limit`,
/// `-remaining`, `-reset` (RFC 3339), or OpenAI-style `x-ratelimit-limit-requests`, `x-ratelimit-remaining-requests`.
pub fn from_headers(headers: &[(String, String)]) -> Vec<Reading> {
    let get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_string())
    };
    let num = |name: &str| get(name).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
    let mut out = Vec::new();
    for (limit, remaining, reset) in [
        (
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset",
        ),
        ("x-ratelimit-limit-requests", "x-ratelimit-remaining-requests", ""),
    ] {
        if let (Some(l), Some(r)) = (num(limit), num(remaining))
            && l > 0.0
        {
            out.push(Reading {
                window: "rpm".into(),
                utilization_pct: Some(((l - r) / l * 100.0).clamp(0.0, 100.0)),
                reset_at: get(reset)
                    .and_then(|t| kordlet_types::parse_rfc3339(&t))
                    .map(|t| t.0.div_euclid(TsUs::SECOND)),
                window_minutes: Some(1),
                rejected: false,
            });
        }
    }
    out
}

/// `usage._normalize_command`: a configured command's answer, `{"availability": "available", "limits": [{"name",
/// "used_percent", "reset_at", "window_minutes"}]}`. Only these fields are read; a window with an impossible value is
/// dropped, never read as zero.
pub fn from_command(value: &Value) -> Result<Vec<Reading>, ReadFailure> {
    let limits = value
        .get("limits")
        .and_then(Value::as_array)
        .filter(|_| value.get("availability").and_then(Value::as_str) == Some("available"))
        .ok_or(ReadFailure("configured_collector_unavailable"))?;
    let mut out = Vec::new();
    for item in limits.iter().take(32) {
        let Some(item) = item.as_object() else {
            continue;
        };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| label_ok(n, &[':']))
            .unwrap_or("window");
        let Some(used) = number(item.get("used_percent"), 0.0, 100.0) else {
            continue;
        };
        let (Ok(reset_at), Ok(window_minutes)) = (reset(item.get("reset_at")), minutes(item.get("window_minutes")))
        else {
            continue;
        };
        out.push(Reading {
            window: name.to_string(),
            utilization_pct: Some(used),
            reset_at,
            window_minutes,
            rejected: false,
        });
    }
    if out.is_empty() {
        Err(ReadFailure("configured_collector_returned_no_limits"))
    } else {
        Ok(out)
    }
}

/// `usage._pseudonym`: an account identity as the observation may carry it.
pub fn pseudonym(provider: &str, value: &str) -> String {
    let digest = Sha256::digest(format!("{provider}\0{value}").as_bytes());
    format!("acct-{}", &hex::encode(digest)[..16])
}

/// An observation that says why there is no reading.
pub fn unavailable(provider: &str, reason: &str, now: TsUs) -> Value {
    json!({"provider": provider, "observed_at": rfc3339(now), "availability": "unavailable", "reason": reason})
}

/// A read wrapped as the account observation a worker reports (v1's shape).
pub fn observation(
    provider: &str,
    source: Source,
    read: Result<Vec<Reading>, ReadFailure>,
    account_ref: Option<&str>,
    now: TsUs,
) -> Value {
    let readings = match read {
        Ok(r) if !r.is_empty() => r,
        Ok(_) => return unavailable(provider, "rate_limits_not_returned", now),
        Err(ReadFailure(reason)) => {
            let mut v = unavailable(provider, reason, now);
            v["source"] = json!(source.as_str());
            return v;
        }
    };
    let limits: Vec<Value> = readings
        .iter()
        .map(|r| {
            json!({"name": r.window, "used_percent": r.utilization_pct, "reset_at": r.reset_at,
                "window_minutes": r.window_minutes})
        })
        .collect();
    let mut v = json!({"provider": provider, "observed_at": rfc3339(now), "availability": "available",
        "source": source.as_str(), "limits": limits});
    if let Some(r) = account_ref.filter(|r| !r.is_empty()) {
        v["account_ref"] = json!(pseudonym(provider, r));
    }
    v
}

/// `usage.collect`'s gate: the observation of a harness whose collection is off or whose executor is disabled, which
/// is reported without starting anything; `None` when it may be read.
pub fn disabled(provider: &str, settings: &Value, now: TsUs) -> Option<Value> {
    if !settings.is_object() {
        return Some(unavailable(provider, "invalid_harness_settings", now));
    }
    if settings.get("usage_enabled") == Some(&Value::Bool(false)) {
        return Some(unavailable(provider, "collection_disabled", now));
    }
    if settings.get("enabled") == Some(&Value::Bool(false)) {
        let reason = if settings.get("unavailable_reason").and_then(Value::as_str) == Some("login_required") {
            "login_required"
        } else {
            "executor_disabled"
        };
        return Some(unavailable(provider, reason, now));
    }
    None
}

/// The latest reading per window of a stream: the Claude stream's events, the Codex connection's notifications, or
/// the broker's headers are fed in as they arrive and read when the worker reports.
#[derive(Debug, Clone)]
pub struct StreamReader {
    provider: String,
    source: Source,
    latest: BTreeMap<String, Reading>,
}

impl StreamReader {
    pub fn new(provider: &str, source: Source) -> StreamReader {
        StreamReader {
            provider: provider.to_string(),
            source,
            latest: BTreeMap::new(),
        }
    }

    /// A raw Claude stream event; anything else is ignored.
    pub fn feed_event(&mut self, event: &Value) {
        if let Ok(r) = from_claude_event(event) {
            self.latest.insert(r.window.clone(), r);
        }
    }

    /// A driver's canonical rate-limit event.
    pub fn feed(&mut self, limit: &RateLimit) {
        if let Some(r) = from_rate_limit(limit) {
            self.latest.insert(r.window.clone(), r);
        }
    }

    /// The broker's captured response headers.
    pub fn feed_headers(&mut self, headers: &[(String, String)]) {
        for r in from_headers(headers) {
            self.latest.insert(r.window.clone(), r);
        }
    }
}

impl UsageReader for StreamReader {
    fn provider(&self) -> &str {
        &self.provider
    }

    fn source(&self) -> Source {
        self.source
    }

    fn read(&mut self, _now_s: i64) -> Result<Vec<Reading>, ReadFailure> {
        let out: Vec<Reading> = std::mem::take(&mut self.latest).into_values().collect();
        if out.is_empty() {
            Err(ReadFailure("rate_limit_utilization_not_returned"))
        } else {
            Ok(out)
        }
    }
}

/// The JSON-RPC connection a Codex session already holds (`codex app-server`). The reader sends only
/// `account/rateLimits/read` on it; it never starts a process.
pub trait RateLimitConnection {
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String>;
}

/// The Codex rate-limit call on the open connection. `provider` is the harness name of the provider's spec.
pub struct CodexReader<C: RateLimitConnection> {
    pub provider: String,
    pub conn: C,
}

impl<C: RateLimitConnection> UsageReader for CodexReader<C> {
    fn provider(&self) -> &str {
        &self.provider
    }

    fn source(&self) -> Source {
        Source::CodexConnection
    }

    fn read(&mut self, _now_s: i64) -> Result<Vec<Reading>, ReadFailure> {
        let answer = self
            .conn
            .request("account/rateLimits/read", json!({}))
            .map_err(|_| ReadFailure("account_reader_unavailable"))?;
        from_codex_rate_limits(&answer, &self.provider)
    }
}

/// A configured command failed, of any cause; its text is never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandFailed;

/// Runs a configured command: an argument vector, no shell, a deadline and an output bound.
pub trait CommandRunner {
    fn run(&self, argv: &[String], deadline: Duration, max_output: usize) -> Result<Vec<u8>, CommandFailed>;
}

/// `usage._command`'s check of a configured command: a list of 1 to 50 arguments, each 1 to 2048 characters and
/// without NUL. A string is refused: it would need a shell.
pub fn command_argv(value: &Value) -> Option<Vec<String>> {
    let list = value.as_array().filter(|l| !l.is_empty() && l.len() <= 50)?;
    list.iter()
        .map(|a| {
            a.as_str()
                .filter(|s| !s.is_empty() && s.chars().count() <= 2048 && !s.contains('\0'))
                .map(str::to_string)
        })
        .collect()
}

/// A configured `usage_command`.
pub struct CommandReader<R: CommandRunner> {
    provider: String,
    argv: Option<Vec<String>>,
    runner: R,
    deadline: Duration,
}

impl<R: CommandRunner> CommandReader<R> {
    pub fn new(provider: &str, usage_command: &Value, runner: R) -> CommandReader<R> {
        CommandReader {
            provider: provider.to_string(),
            argv: command_argv(usage_command),
            runner,
            deadline: TIMEOUT,
        }
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }
}

impl<R: CommandRunner> UsageReader for CommandReader<R> {
    fn provider(&self) -> &str {
        &self.provider
    }

    fn source(&self) -> Source {
        Source::UsageCommand
    }

    fn read(&mut self, _now_s: i64) -> Result<Vec<Reading>, ReadFailure> {
        let failed = ReadFailure("account_reader_unavailable");
        let argv = self.argv.as_ref().ok_or(failed)?;
        let out = self
            .runner
            .run(argv, self.deadline, MAX_OUTPUT)
            .map_err(|CommandFailed| failed)?;
        if out.len() > MAX_OUTPUT {
            return Err(failed);
        }
        let value: Value = serde_json::from_slice(&out).map_err(|_| failed)?;
        if !value.is_object() {
            return Err(failed);
        }
        from_command(&value)
    }
}

/// The production [`CommandRunner`]: `kordlet_proc::run` with the inherited, stripped environment.
pub struct ProcRunner {
    pub cwd: PathBuf,
}

impl CommandRunner for ProcRunner {
    fn run(&self, argv: &[String], deadline: Duration, max_output: usize) -> Result<Vec<u8>, CommandFailed> {
        struct Bounded {
            out: Vec<u8>,
            max: usize,
            over: bool,
        }
        impl kordlet_proc::run::OutputSink for Bounded {
            fn stdout(&mut self, chunk: &[u8]) {
                if self.out.len() + chunk.len() > self.max {
                    self.over = true;
                } else {
                    self.out.extend_from_slice(chunk);
                }
            }
            fn stderr(&mut self, _: &[u8]) {}
        }
        let cmd = kordlet_proc::run::BoundedCommand::new(argv.iter().cloned(), &self.cwd, deadline);
        let mut sink = Bounded {
            out: Vec::new(),
            max: max_output,
            over: false,
        };
        let result = kordlet_proc::run::run(&cmd, &mut sink, &kordlet_proc::run::CancelToken::new())
            .map_err(|_| CommandFailed)?;
        if result.success() && !sink.over {
            Ok(sink.out)
        } else {
            Err(CommandFailed)
        }
    }
}

impl<R: CommandRunner + ?Sized> CommandRunner for &R {
    fn run(&self, argv: &[String], deadline: Duration, max_output: usize) -> Result<Vec<u8>, CommandFailed> {
        (**self).run(argv, deadline, max_output)
    }
}

/// The arguments after the Codex binary of the idle quota reader (v1 `_codex_rate_limits`).
pub const CODEX_READER_ARGS: [&str; 3] = ["app-server", "--listen", "stdio://"];

/// What the idle reader has seen of the app server so far.
enum Phase {
    /// `initialize` is sent; its answer is awaited.
    Initializing,
    /// `account/rateLimits/read` is sent; its answer is awaited.
    Reading,
    /// The read answered with an object.
    Answered(Value),
    /// Anything else: an error answer, a line that is not JSON-RPC, too much output. Its text is never kept.
    Failed,
}

/// The idle reader's side of the app server's stdout: one complete line per call.
struct ReaderSink {
    writer: kordlet_proc::run::StdinWriter,
    cancel: kordlet_proc::run::CancelToken,
    phase: Phase,
    seen: usize,
}

impl ReaderSink {
    const INITIALIZE: i64 = 0;
    const READ: i64 = 1;

    fn send(&self, message: &kordlet_types::jsonrpc::Message) {
        let _ = self
            .writer
            .write(message.encode_in(kordlet_types::jsonrpc::Dialect::Lite));
    }

    fn end(&mut self, phase: Phase) {
        self.phase = phase;
        self.cancel.cancel();
    }

    fn line(&mut self, line: &[u8]) {
        use kordlet_types::jsonrpc::{Id, Message, Notification, Request, Response, codes};
        if !matches!(self.phase, Phase::Initializing | Phase::Reading) {
            return;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(message) = Message::decode_line(line) else {
            return self.end(Phase::Failed);
        };
        match message {
            // Never satisfy a request of the provider: credentials, approvals and tools are not the reader's to give.
            Message::Request(request) => self.send(&Message::Response(Response::err(
                Some(request.id),
                codes::METHOD_NOT_FOUND,
                "Read-only quota client",
            ))),
            Message::Notification(_) => {}
            Message::Response(response) => {
                let waiting = match self.phase {
                    Phase::Initializing => Self::INITIALIZE,
                    _ => Self::READ,
                };
                if response.id != Some(Id::Num(waiting)) {
                    return;
                }
                match (response.outcome, waiting) {
                    (Ok(_), Self::INITIALIZE) => {
                        self.phase = Phase::Reading;
                        self.send(&Message::Notification(Notification::new(
                            "initialized",
                            Some(json!({})),
                        )));
                        self.send(&Message::Request(Request::new(
                            Id::Num(Self::READ),
                            "account/rateLimits/read",
                            None,
                        )));
                    }
                    (Ok(result), _) if result.is_object() => self.end(Phase::Answered(result)),
                    _ => self.end(Phase::Failed),
                }
            }
        }
    }
}

impl kordlet_proc::run::OutputSink for ReaderSink {
    fn stdout(&mut self, chunk: &[u8]) {
        self.seen = self.seen.saturating_add(chunk.len());
        if self.seen > MAX_OUTPUT {
            return self.end(Phase::Failed);
        }
        self.line(chunk);
    }

    fn stderr(&mut self, _: &[u8]) {}
}

/// v1 `_codex_rate_limits`: starts `binary app-server --listen stdio://` in `cwd`, sends `initialize`, then
/// `initialized` and `account/rateLimits/read`, and ends the process as soon as the read answered, or at `deadline`.
/// Every request of the server is answered "method not found"; at most [`MAX_OUTPUT`] bytes are read. Any failure is
/// `account_reader_unavailable`, never the server's own text.
pub fn read_codex_app_server(binary: &str, cwd: &Path, deadline: Duration) -> Result<Value, ReadFailure> {
    use kordlet_proc::run::{BoundedCommand, CancelToken, LongLines, StdinSpec, StreamCaps};
    use kordlet_types::jsonrpc::{Id, Message, Request};
    let failed = ReadFailure("account_reader_unavailable");
    if binary.is_empty() {
        return Err(failed);
    }
    let initialize = Message::Request(Request::new(
        Id::Num(ReaderSink::INITIALIZE),
        "initialize",
        Some(
            json!({"clientInfo": {"name": "kordlet_quota", "title": "Kordlet quota observation",
            "version": env!("CARGO_PKG_VERSION")}}),
        ),
    ));
    let (stdin, writer) = StdinSpec::feed(initialize.encode_in(kordlet_types::jsonrpc::Dialect::Lite));
    let mut cmd = BoundedCommand::new(std::iter::once(binary).chain(CODEX_READER_ARGS), cwd, deadline);
    cmd.stdin = stdin;
    cmd.caps = StreamCaps {
        line: MAX_OUTPUT,
        general: MAX_OUTPUT,
        session: MAX_OUTPUT,
        long_lines: LongLines::Kill,
    };
    let cancel = CancelToken::new();
    let mut sink = ReaderSink {
        writer: writer.clone(),
        cancel: cancel.clone(),
        phase: Phase::Initializing,
        seen: 0,
    };
    // The run ends cancelled once the read answered: the server is stopped, never left running.
    let _ = kordlet_proc::run::run(&cmd, &mut sink, &cancel);
    writer.close();
    match sink.phase {
        Phase::Answered(answer) => Ok(answer),
        _ => Err(failed),
    }
}

/// The observation of an answer of `account/rateLimits/read` (v1 `normalize_codex`): the account is named only by
/// a pseudonym of its `accountId`.
pub fn codex_observation(provider: &str, answer: Result<Value, ReadFailure>, now: TsUs) -> Value {
    let account = answer
        .as_ref()
        .ok()
        .and_then(|a| a.get("accountId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let read = answer.and_then(|a| from_codex_rate_limits(&a, provider));
    let mut obs = observation(provider, Source::CodexConnection, read, account.as_deref(), now);
    // The server's whole percentages stay whole, as v1 publishes them (`25`, never `25.0`).
    if let Some(limits) = obs.get_mut("limits").and_then(Value::as_array_mut) {
        for used in limits.iter_mut().filter_map(|l| l.get_mut("used_percent")) {
            if let Some(whole) = used.as_f64().filter(|u| u.fract() == 0.0) {
                *used = json!(whole as i64);
            }
        }
    }
    obs
}

/// v1's truthiness of a setting.
fn set(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

/// The providers an idle worker reads (v1 `collect`: Codex, then Claude), by the harness names of the registry's
/// built-in CLIs: each with the binary searched on `PATH` when the enrollment names none, and whether the read-only
/// app server reads it.
fn idle_providers() -> Vec<(String, String, bool)> {
    [
        (crate::registry::codex(), true),
        (crate::registry::claude_code(), false),
    ]
    .into_iter()
    .filter_map(|(spec, app_server)| spec.cli.map(|c| (c.harness, c.binary, app_server)))
    .collect()
}

/// v1 `collect`: one observation per enrolled harness of the built-in CLIs, without reading session logs or
/// credential files and without running a turn. A harness whose collection is off or whose executor is disabled is
/// reported without starting anything ([`disabled`]); a configured `usage_command` runs through `commands`; the
/// app-server CLI is read by `app_server` (in production [`read_codex_app_server`] with the harness's configured
/// `binary`, else the registry's binary name); any other harness has no supported reader.
pub fn collect(
    harnesses: &BTreeMap<String, Value>,
    app_server: &dyn Fn(&str) -> Result<Value, ReadFailure>,
    commands: &dyn CommandRunner,
    now: TsUs,
) -> Vec<Value> {
    let mut out = Vec::new();
    for (provider, default_binary, reads_app_server) in idle_providers() {
        let provider = provider.as_str();
        let Some(settings) = harnesses.get(provider) else {
            continue;
        };
        if let Some(gated) = disabled(provider, settings, now) {
            out.push(gated);
            continue;
        }
        let observation = if set(settings.get("usage_command")) {
            let command = settings.get("usage_command").cloned().unwrap_or(Value::Null);
            let read = CommandReader::new(provider, &command, commands).read(now.0.div_euclid(TsUs::SECOND));
            observation(provider, Source::UsageCommand, read, None, now)
        } else if reads_app_server {
            let binary = settings
                .get("binary")
                .and_then(Value::as_str)
                .filter(|b| !b.is_empty())
                .unwrap_or(&default_binary);
            codex_observation(provider, app_server(binary), now)
        } else {
            unavailable(provider, "no_supported_account_reader_configured", now)
        };
        out.push(observation);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    const NOW: TsUs = TsUs(1_800_000_000_000_000);

    /// The built-in providers' harness names, from the registry.
    fn claude() -> String {
        crate::registry::claude_code()
            .cli
            .map(|c| c.harness)
            .unwrap_or_default()
    }

    fn codex() -> String {
        crate::registry::codex().cli.map(|c| c.harness).unwrap_or_default()
    }

    #[test]
    fn claude_stream_uses_only_genuine_fraction_and_known_window() {
        let mut value = json!({"type": "rate_limit_event", "session_id": "private-session", "rate_limit_info": {
            "status": "allowed_warning", "rateLimitType": "five_hour", "utilization": 0.82,
            "resetsAt": 1_900_000_000, "raw_auth": "NEVER_PUBLISH"}});
        let r = from_claude_event(&value).unwrap();
        assert_eq!(
            (r.window.as_str(), r.utilization_pct, r.reset_at, r.window_minutes),
            ("five_hour", Some(82.0), Some(1_900_000_000), Some(300))
        );
        let obs = observation(&claude(), Source::ClaudeStream, Ok(vec![r]), None, NOW);
        assert_eq!(obs["availability"], "available");
        assert_eq!(obs["source"], "harness_stream");
        let text = obs.to_string();
        assert!(!text.contains("NEVER_PUBLISH") && !text.contains("private-session"));
        for missing in [Value::Null, json!(true), json!(-1), json!(1.1), json!("0.5")] {
            value["rate_limit_info"]["utilization"] = missing;
            let read = from_claude_event(&value);
            assert!(read.is_err(), "{read:?}");
            assert_eq!(
                observation(&claude(), Source::ClaudeStream, read.map(|r| vec![r]), None, NOW)["availability"],
                "unavailable"
            );
        }
        value["rate_limit_info"]["utilization"] = json!(0.01);
        value["rate_limit_info"]["rateLimitType"] = json!("private-customer-window");
        assert!(from_claude_event(&value).is_err());
        // A rejection is an exhausted window until its reset, with or without a fraction.
        let rejected = json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "seven_day",
            "status": "rejected", "resetsAt": 1_800_100_000}});
        let r = from_claude_event(&rejected).unwrap();
        assert_eq!(
            (r.utilization_pct, r.rejected, r.window_minutes),
            (Some(100.0), true, Some(10_080))
        );
    }

    #[test]
    fn codex_prefers_multi_bucket_snapshot_and_pseudonymizes_account() {
        let value = json!({"accountId": "private-account-identity", "rateLimits": {"primary": {"usedPercent": 99}},
            "rateLimitsByLimitId": {"main": {"primary": {"usedPercent": 25, "resetsAt": 1_800_000_000,
                "windowDurationMins": 300}, "secondary": {"usedPercent": 75, "resetsAt": null, "windowDurationMins": null}},
                "other": {"primary": {"usedPercent": 0}}}});
        let read = from_codex_rate_limits(&value, &codex());
        let used: Vec<Option<f64>> = read.as_ref().unwrap().iter().map(|r| r.utilization_pct).collect();
        assert_eq!(used, [Some(25.0), Some(75.0), Some(0.0)]);
        assert_eq!(read.as_ref().unwrap()[1].reset_at, None, "unknown stays unknown");
        let obs = observation(
            &codex(),
            Source::CodexConnection,
            read,
            value["accountId"].as_str(),
            NOW,
        );
        assert!(!obs.to_string().contains("private-account"));
        assert!(obs["account_ref"].as_str().unwrap().starts_with("acct-"));
        assert_eq!(obs["account_ref"].as_str().unwrap().len(), 21);
    }

    #[test]
    fn missing_null_or_invalid_windows_are_unavailable_never_zero() {
        for value in [
            json!({}),
            json!({"rateLimits": null}),
            json!({"rateLimits": {"primary": {"usedPercent": null}}}),
            json!({"rateLimits": {"primary": {"usedPercent": true}}}),
            json!({"rateLimits": {"primary": {"usedPercent": 101}}}),
            json!([1]),
        ] {
            let read = from_codex_rate_limits(&value, &codex());
            assert!(read.is_err(), "{value}");
            let obs = observation(&codex(), Source::CodexConnection, read, None, NOW);
            assert_eq!(obs["availability"], "unavailable");
            assert!(obs.get("limits").is_none());
        }
    }

    struct Conn(Rc<RefCell<Vec<String>>>, Result<Value, String>);

    impl RateLimitConnection for Conn {
        fn request(&mut self, method: &str, _: Value) -> Result<Value, String> {
            self.0.borrow_mut().push(method.to_string());
            self.1.clone()
        }
    }

    #[test]
    fn the_codex_reader_asks_only_the_read_operation_on_the_open_connection() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let answer = json!({"rateLimits": {"primary": {"usedPercent": 12, "windowDurationMins": 300,
            "resetsAt": 1_800_000_000}}});
        let mut reader = CodexReader {
            provider: codex(),
            conn: Conn(calls.clone(), Ok(answer)),
        };
        let read = reader.read(0).unwrap();
        assert_eq!(read[0].utilization_pct, Some(12.0));
        assert_eq!(*calls.borrow(), ["account/rateLimits/read"]);
        // A failure never publishes its text.
        let mut failing = CodexReader {
            provider: codex(),
            conn: Conn(calls, Err("private-token".into())),
        };
        let obs = observation(&codex(), failing.source(), failing.read(0), None, NOW);
        assert_eq!(obs["availability"], "unavailable");
        assert!(!obs.to_string().contains("private-token"));
    }

    struct Runner(Rc<RefCell<usize>>, Result<Vec<u8>, CommandFailed>);

    impl CommandRunner for Runner {
        fn run(&self, argv: &[String], deadline: Duration, max: usize) -> Result<Vec<u8>, CommandFailed> {
            assert!(deadline <= TIMEOUT && max == MAX_OUTPUT && !argv.is_empty());
            *self.0.borrow_mut() += 1;
            self.1.clone()
        }
    }

    #[test]
    fn a_configured_command_is_validated_whitelisted_bounded_and_never_a_shell() {
        let runs = Rc::new(RefCell::new(0));
        let reply = json!({"availability": "available", "limits": [{"name": "week", "used_percent": 62.5,
            "window_minutes": 10080, "reset_at": 1_800_000_000}, {"name": "x", "used_percent": 400}],
            "raw_auth": "NEVER_PUBLISH", "account_ref": "private-email@example.com"});
        let ok = Ok(serde_json::to_vec(&reply).unwrap());
        let mut reader = CommandReader::new(&claude(), &json!(["approved-quota-helper"]), Runner(runs.clone(), ok));
        let read = reader.read(0);
        assert_eq!(read.as_ref().unwrap().len(), 1, "an impossible window is dropped");
        assert_eq!(read.as_ref().unwrap()[0].utilization_pct, Some(62.5));
        let obs = observation(&claude(), reader.source(), read, reply["account_ref"].as_str(), NOW);
        assert_eq!(obs["source"], "configured_reader");
        let text = obs.to_string();
        assert!(!text.contains("NEVER_PUBLISH") && !text.contains("private-email"));
        // A string would need a shell: refused before anything runs. So is an empty or oversized vector.
        for bad in [json!("echo data"), json!([]), json!([""]), json!(["a\u{0}b"])] {
            let mut reader = CommandReader::new(&claude(), &bad, Runner(runs.clone(), Ok(Vec::new())));
            assert_eq!(reader.read(0), Err(ReadFailure("account_reader_unavailable")));
        }
        assert_eq!(*runs.borrow(), 1);
        // Too much output, a hung reader (the runner's deadline) and garbage are all just unavailable.
        let big = Ok(vec![b' '; MAX_OUTPUT + 1]);
        for out in [big, Err(CommandFailed), Ok(b"not json".to_vec()), Ok(b"[1]".to_vec())] {
            let mut reader = CommandReader::new(&claude(), &json!(["helper"]), Runner(runs.clone(), out));
            assert!(reader.read(0).is_err());
        }
    }

    #[test]
    fn disabled_collection_and_executors_are_reported_without_starting_anything() {
        let login = disabled(
            &claude(),
            &json!({"enabled": false, "unavailable_reason": "login_required"}),
            NOW,
        )
        .unwrap();
        assert_eq!(
            (login["availability"].as_str(), login["reason"].as_str()),
            (Some("unavailable"), Some("login_required"))
        );
        assert_eq!(
            disabled(&codex(), &json!({"usage_enabled": false}), NOW).unwrap()["reason"],
            "collection_disabled"
        );
        assert_eq!(
            disabled(&codex(), &json!({"enabled": false}), NOW).unwrap()["reason"],
            "executor_disabled"
        );
        assert!(disabled(&codex(), &json!({}), NOW).is_none());
    }

    #[test]
    fn streams_and_headers_keep_the_latest_reading_per_window() {
        let mut stream = StreamReader::new(&claude(), Source::ClaudeStream);
        assert!(stream.read(0).is_err(), "nothing seen yet");
        for u in [0.2, 0.4] {
            stream.feed_event(
                &json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed",
                "rateLimitType": "five_hour", "utilization": u}}),
            );
        }
        stream.feed(&RateLimit {
            window: Some("seven_day".into()),
            status: "rejected".into(),
            utilization: None,
            resets_at: Some(1.9e9),
        });
        let read = stream.read(0).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].utilization_pct, Some(40.0));
        assert!(read[1].rejected);
        let mut headers = StreamReader::new("anthropic-api", Source::BrokerHeaders);
        headers.feed_headers(&[
            ("Anthropic-Ratelimit-Requests-Limit".to_string(), "50".to_string()),
            ("anthropic-ratelimit-requests-remaining".to_string(), "40".to_string()),
            (
                "anthropic-ratelimit-requests-reset".to_string(),
                "2027-01-15T08:00:00Z".to_string(),
            ),
        ]);
        let read = headers.read(0).unwrap();
        assert!((read[0].utilization_pct.unwrap() - 20.0).abs() < 1e-9);
        assert!(read[0].reset_at.is_some());
    }

    /// A fake `codex` by explicit path: logs its argv and every line it reads, answers `initialize` and then asks
    /// the client for an approval, and answers the rate-limit read with `read_reply` (a line of JSON, or nothing).
    #[cfg(unix)]
    /// A fake app server that logs every line it reads. Its approval request goes out before its `initialize` answer,
    /// so the reader's refusal reaches it ahead of `initialized` and the read, and is logged before the read is
    /// answered (and the reader stops it): sent after the answer, the refusal could arrive after the read's answer and
    /// went unlogged on a busy machine (a card's Test, 2026-12-05).
    fn fake_codex(dir: &Path, read_reply: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("fake-app-server");
        let script = format!(
            "#!/bin/sh\nd=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" > \"$d/argv.log\"\n\
             while IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> \"$d/in.log\"\n  case \"$line\" in\n    \
             *'\"method\":\"initialize\"'*) \
             echo '{{\"id\":\"srv-1\",\"method\":\"item/commandExecution/requestApproval\",\"params\":{{}}}}'; \
             echo '{{\"id\":0,\"result\":{{\"userAgent\":\"fake\"}}}}' ;;\n    \
             *'\"method\":\"account/rateLimits/read\"'*) printf '%s\\n' '{read_reply}' ;;\n  esac\ndone\n"
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[cfg(unix)]
    #[test]
    fn the_idle_reader_sends_only_the_handshake_and_the_read_and_refuses_every_server_request() {
        let dir = tempfile::tempdir().unwrap();
        let reply = json!({"id": 1, "result": {"accountId": "PRIVATE_ACCOUNT_0001", "rateLimitsByLimitId": {
            "main": {"primary": {"usedPercent": 25, "resetsAt": 1_800_000_000, "windowDurationMins": 300}}}}});
        let bin = fake_codex(dir.path(), &reply.to_string());
        let answer = read_codex_app_server(bin.to_str().unwrap(), dir.path(), TIMEOUT);
        assert!(answer.is_ok(), "{answer:?}");
        let argv = std::fs::read_to_string(dir.path().join("argv.log")).unwrap();
        assert_eq!(argv.trim(), CODEX_READER_ARGS.join(" "));
        let sent: Vec<Value> = std::fs::read_to_string(dir.path().join("in.log"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let methods: Vec<&str> = sent.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(methods, ["initialize", "initialized", "account/rateLimits/read"]);
        // The server's approval request is refused, never satisfied.
        let refusal = sent.iter().find(|m| m["id"] == "srv-1").unwrap();
        assert_eq!(refusal["error"]["code"], -32601);
        assert!(refusal.get("result").is_none());
        let obs = codex_observation(&codex(), answer, NOW);
        assert_eq!(
            (obs["availability"].as_str(), obs["source"].as_str()),
            (Some("available"), Some("supported_reader"))
        );
        assert_eq!(obs["limits"][0]["name"], "main:primary");
        assert!(
            obs["limits"][0]["used_percent"].is_i64(),
            "a whole percentage stays whole, as v1"
        );
        assert!(obs["account_ref"].as_str().unwrap().starts_with("acct-"));
        assert!(!obs.to_string().contains("PRIVATE_ACCOUNT_0001"));
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_silent_or_missing_idle_reader_is_unavailable_without_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let unavailable_reason = ReadFailure("account_reader_unavailable");
        let error = json!({"id": 1, "error": {"code": -32000, "message": "failed with PRIVATE_READER_TOKEN_0001"}});
        let bin = fake_codex(dir.path(), &error.to_string());
        let answer = read_codex_app_server(bin.to_str().unwrap(), dir.path(), TIMEOUT);
        assert_eq!(answer, Err(unavailable_reason));
        let obs = codex_observation(&codex(), answer, NOW);
        assert_eq!(obs["reason"], "account_reader_unavailable");
        assert!(!obs.to_string().contains("PRIVATE_READER_TOKEN"));
        // A server that never answers the read is stopped at the deadline.
        let silent = tempfile::tempdir().unwrap();
        let bin = fake_codex(silent.path(), "");
        let started = std::time::Instant::now();
        let answer = read_codex_app_server(bin.to_str().unwrap(), silent.path(), Duration::from_millis(500));
        assert_eq!(answer, Err(unavailable_reason));
        assert!(started.elapsed() < Duration::from_secs(10));
        // An answer that is not an object, and a binary that does not exist.
        let odd = tempfile::tempdir().unwrap();
        let bin = fake_codex(odd.path(), r#"{"id":1,"result":[1]}"#);
        assert_eq!(
            read_codex_app_server(bin.to_str().unwrap(), odd.path(), TIMEOUT),
            Err(unavailable_reason)
        );
        let missing = dir.path().join("no-such-cli");
        assert_eq!(
            read_codex_app_server(missing.to_str().unwrap(), dir.path(), TIMEOUT),
            Err(unavailable_reason)
        );
    }

    #[test]
    fn collect_reads_each_enrolled_harness_once_and_starts_nothing_for_a_disabled_one() {
        let binaries = RefCell::new(Vec::new());
        let codex_reader = |binary: &str| -> Result<Value, ReadFailure> {
            binaries.borrow_mut().push(binary.to_string());
            Ok(json!({"rateLimits": {"primary": {"usedPercent": 40}}}))
        };
        let runs = Rc::new(RefCell::new(0));
        let none = Runner(runs.clone(), Err(CommandFailed));
        let mut harnesses = BTreeMap::new();
        harnesses.insert(codex(), json!({"binary": "/fake/bin/app-server"}));
        harnesses.insert(claude(), json!({}));
        harnesses.insert("omp".to_string(), json!({}));
        let obs = collect(&harnesses, &codex_reader, &none, NOW);
        assert_eq!(obs.len(), 2, "only the providers v1 reads");
        assert_eq!(
            (obs[0]["provider"].as_str(), obs[0]["availability"].as_str()),
            (Some(codex().as_str()), Some("available"))
        );
        assert_eq!(obs[0]["limits"][0]["name"], format!("{}:primary", codex()));
        assert_eq!(obs[1]["reason"], "no_supported_account_reader_configured");
        assert_eq!(*binaries.borrow(), ["/fake/bin/app-server"]);
        // Off or disabled: reported, nothing started.
        harnesses.insert(
            codex(),
            json!({"binary": "/fake/bin/app-server", "usage_enabled": false}),
        );
        harnesses.insert(claude(), json!({"enabled": false}));
        let obs = collect(&harnesses, &codex_reader, &none, NOW);
        assert_eq!(obs[0]["reason"], "collection_disabled");
        assert_eq!(obs[1]["reason"], "executor_disabled");
        assert_eq!(binaries.borrow().len(), 1);
        // A configured command replaces the built-in reader; its failure is a fixed reason.
        harnesses.insert(codex(), json!({"usage_command": ["approved-quota-helper"]}));
        let obs = collect(&harnesses, &codex_reader, &none, NOW);
        assert_eq!(obs[0]["reason"], "account_reader_unavailable");
        assert_eq!(obs[0]["source"], "configured_reader");
        assert_eq!((*runs.borrow(), binaries.borrow().len()), (1, 1));
    }
}
