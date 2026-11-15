//! Usage readers: how much of an account's windows is used (`ARCHITECTURE.md` 4.5, P5-02).
//!
//! In order of trust: what the provider reports (the Claude stream's rate-limit events; the Codex rate-limit call on
//! the already-open app-server connection; response headers the broker captures for metered accounts; a configured
//! `usage_command`), then local accounting between readings, and rejections, which are authoritative. Each
//! [`UsageReader`] turns what it got into [`Reading`]s, one per window; a value the source does not give stays
//! unknown, never zero. [`observation`] wraps a read in the account observation a worker reports on its heartbeat
//! (v1's shape, which `kordlet_domain::usage` merges and the controller's accounts service applies to the ledger).
//! Nothing of a raw provider payload, an account identity or a reader's error text leaves this module: an identity
//! becomes a pseudonym and a failure a fixed reason. No reader starts a provider CLI: the Codex reader asks on the
//! connection the session already holds, and a configured command runs only through a [`CommandRunner`] with an
//! argument vector (never a shell), a deadline and an output bound. Ported from `swarmhub/usage.py:54-150, 204-344`.

use std::collections::BTreeMap;
use std::path::PathBuf;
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
}
