//! v1's live agent feed as the `/api/v1` facade renders it (`swarmhub/live.py`): readable one-line descriptions of
//! transcript entries, the job views and the `live` payload, the instant replies to progress questions, the
//! workspace facts an answer agent gets, and the markdown export.
//!
//! Everything here is a pure function of what a [`LiveSource`] reads: entity documents in their v1 shape, the live
//! transcript and the clock. The routes ([`crate::api::live`], [`crate::api::stream`], [`crate::api::transcript`],
//! [`crate::api::ask`]) build a source over the controller's `LiveState` and the transcript database and call
//! these functions, so the renderers are tested without a controller.
//!
//! Python's text rules are kept where they show: truthiness of `a or b`, `str.title()`, `round()` half to even,
//! `strip()`, slicing by characters, and the one regular expression (`_PROGRESS`), which runs on a small
//! backtracking matcher ([`pyre`]) built from v1's own pattern text.
//!
//! Known differences from v1, all noted where they happen: the markdown export writes times in UTC (v1 used the
//! server's local zone); stored entries are scrubbed again on the way out with `kordlet_secrets::redact` (a no-op
//! for text v1 already scrubbed, and the guard for provider-key shapes v1 did not know).

use std::collections::{BTreeSet, HashMap};

use kordlet_api::errors::{py_float, py_json};
use kordlet_types::{Envelope, TsUs, parse_rfc3339};
use serde_json::{Map, Value, json};

use crate::import::events::python_isoformat;

/// v1 `live.KINDS`: the nine kinds of a transcript entry.
pub const KINDS: [&str; 9] = [
    "message",
    "reasoning",
    "tool",
    "todo",
    "command",
    "user",
    "system",
    "result",
    "error",
];
/// v1 `live.STEERABLE`: the stages an agent can be steered in.
pub const STEERABLE: [&str; 4] = ["implement", "plan", "review", "answer"];
/// v1 `live.MAX_STEERS`.
pub const MAX_STEERS: usize = 10;
/// v1 `live.RECENT_S`: how long a finished job stays in the `recent` list, in seconds.
pub const RECENT_S: f64 = 30.0 * 60.0;
/// v1 `STAGE_ORDER`.
pub const STAGE_ORDER: [&str; 6] = ["plan", "implement", "test", "review", "merge", "deploy"];
/// The most transcript entries one read returns (v1 `store.transcript`: `max(1, min(limit, 1000))`).
pub const MAX_PAGE: usize = 1000;
/// The run statuses that end a run (v1 `controller.TERMINAL`).
const TERMINAL: [&str; 4] = ["completed", "failed", "cancelled", "blocked"];

/// The four counters of a job's transcript (v1 `store.transcript_counts`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub messages: u64,
    pub tools: u64,
    pub edits: u64,
    pub errors: u64,
}

impl Counts {
    /// Counts rows of `(kind, status, tool name)`, as v1 does.
    pub fn of<'a>(rows: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>, Option<&'a str>)>) -> Counts {
        let mut counts = Counts::default();
        for (kind, status, tool) in rows {
            if kind == Some("message") {
                counts.messages += 1;
            }
            if kind == Some("tool") {
                counts.tools += 1;
                let name = tool.unwrap_or("").to_lowercase();
                if ["edit", "write", "multiedit", "notebookedit", "apply_patch"].contains(&name.as_str()) {
                    counts.edits += 1;
                }
            }
            if kind == Some("error") || (kind == Some("tool") && status == Some("error")) {
                counts.errors += 1;
            }
        }
        counts
    }

    /// The JSON object v1 answers.
    pub fn to_value(self) -> Value {
        json!({"messages": self.messages, "tools": self.tools, "edits": self.edits, "errors": self.errors})
    }
}

/// What the renderers read. Documents come in their v1 shape (`jobs.data`, `runs.data`, ...), transcript entries in
/// the shape v1 streams them (`seq` is the v1 cursor, `job_id` and `run_id` are set).
pub trait LiveSource {
    /// `time.time()`.
    fn now(&self) -> f64;
    /// Every job (v1's table order).
    fn jobs(&self) -> Vec<Value>;
    /// The jobs of one run, in table order.
    fn jobs_of_run(&self, run_id: &str) -> Vec<Value>;
    /// One job.
    fn job(&self, id: &str) -> Option<Value>;
    /// One run.
    fn run(&self, id: &str) -> Option<Value>;
    /// Every run.
    fn runs(&self) -> Vec<Value>;
    /// One board card.
    fn card(&self, id: &str) -> Option<Value>;
    /// One worker.
    fn worker(&self, id: &str) -> Option<Value>;
    /// Every worker.
    fn workers(&self) -> Vec<Value>;
    /// Every node.
    fn nodes(&self) -> Vec<Value>;
    /// The worker's last contact in unix seconds (0 when never seen).
    fn last_seen(&self, worker: &Value) -> f64;
    /// The messages of a run, in table order.
    fn messages(&self, run_id: &str) -> Vec<Value>;
    /// A setting.
    fn setting(&self, key: &str) -> Option<Value>;
    /// The release the controller serves (`release.version()`).
    fn release(&self) -> Value;
    /// How young a worker's last contact must be for it to count as online (`FRESH_SECONDS`).
    fn fresh_seconds(&self) -> f64;
    /// The project that questions with no project go to (`live._default_project`).
    fn default_project(&self) -> Option<String>;
    /// The newest `limit` entries of a job, oldest first.
    fn tail(&self, job_id: &str, limit: usize) -> Vec<Value>;
    /// The first `limit` entries of a job in cursor order (`store.transcript(job_id=..., limit=...)`).
    fn entries(&self, job_id: &str, limit: usize) -> Vec<Value>;
    /// The counters of a job's transcript.
    fn counts(&self, job_id: &str) -> Counts;
}

/// A [`LiveSource`] over plain values: the renderers' tests and the differential harness build one from the same
/// JSON state they give v1.
#[derive(Debug, Clone, Default)]
pub struct MemorySource {
    /// `time.time()`.
    pub now: f64,
    pub jobs: Vec<Value>,
    pub runs: Vec<Value>,
    pub cards: Vec<Value>,
    pub workers: Vec<Value>,
    pub nodes: Vec<Value>,
    pub messages: Vec<Value>,
    /// Settings by key.
    pub settings: Map<String, Value>,
    pub release: Value,
    /// `FRESH_SECONDS`; 0 means the default of 45.
    pub fresh_seconds: f64,
    pub default_project: Option<String>,
    /// Every transcript entry, each with `job_id` and `seq`, in cursor order.
    pub transcript: Vec<Value>,
}

impl MemorySource {
    fn by_id(docs: &[Value], id: &str) -> Option<Value> {
        docs.iter().find(|d| text(d, "id") == id).cloned()
    }

    fn of_job(&self, job_id: &str) -> Vec<&Value> {
        let mut rows: Vec<&Value> = self.transcript.iter().filter(|e| text(e, "job_id") == job_id).collect();
        rows.sort_by_key(|e| e.get("seq").and_then(Value::as_i64).unwrap_or(0));
        rows
    }
}

impl LiveSource for MemorySource {
    fn now(&self) -> f64 {
        self.now
    }
    fn jobs(&self) -> Vec<Value> {
        self.jobs.clone()
    }
    fn jobs_of_run(&self, run_id: &str) -> Vec<Value> {
        self.jobs
            .iter()
            .filter(|j| text(j, "run_id") == run_id)
            .cloned()
            .collect()
    }
    fn job(&self, id: &str) -> Option<Value> {
        Self::by_id(&self.jobs, id)
    }
    fn run(&self, id: &str) -> Option<Value> {
        Self::by_id(&self.runs, id)
    }
    fn runs(&self) -> Vec<Value> {
        self.runs.clone()
    }
    fn card(&self, id: &str) -> Option<Value> {
        Self::by_id(&self.cards, id)
    }
    fn worker(&self, id: &str) -> Option<Value> {
        Self::by_id(&self.workers, id)
    }
    fn workers(&self) -> Vec<Value> {
        self.workers.clone()
    }
    fn nodes(&self) -> Vec<Value> {
        self.nodes.clone()
    }
    fn last_seen(&self, worker: &Value) -> f64 {
        number(worker.get("last_seen"))
    }
    fn messages(&self, run_id: &str) -> Vec<Value> {
        self.messages
            .iter()
            .filter(|m| text(m, "run_id") == run_id)
            .cloned()
            .collect()
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.settings.get(key).cloned()
    }
    fn release(&self) -> Value {
        self.release.clone()
    }
    fn fresh_seconds(&self) -> f64 {
        if self.fresh_seconds > 0.0 {
            self.fresh_seconds
        } else {
            45.0
        }
    }
    fn default_project(&self) -> Option<String> {
        self.default_project.clone()
    }
    fn tail(&self, job_id: &str, limit: usize) -> Vec<Value> {
        let rows = self.of_job(job_id);
        rows[rows.len().saturating_sub(limit)..]
            .iter()
            .map(|e| (*e).clone())
            .collect()
    }
    fn entries(&self, job_id: &str, limit: usize) -> Vec<Value> {
        self.of_job(job_id).into_iter().take(limit).cloned().collect()
    }
    fn counts(&self, job_id: &str) -> Counts {
        let rows = self.of_job(job_id);
        Counts::of(rows.iter().map(|e| {
            let field = |k: &str| e.get(k).and_then(Value::as_str);
            (
                field("kind"),
                field("status"),
                e.get("tool").and_then(|t| t.get("name")).and_then(Value::as_str),
            )
        }))
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

// ---------------------------------------------------------------------------------------------------------------
// Python text rules
// ---------------------------------------------------------------------------------------------------------------

/// Python truthiness of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_none_or(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(value)`: `None`, `True` and `False` as Python writes them, numbers as `repr`, containers as JSON (Python
/// would write `repr`, which differs in quoting only).
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) if n.is_f64() => py_float(n.as_f64().unwrap_or(0.0)),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => String::from_utf8_lossy(&py_json(other)).into_owned(),
    }
}

fn first_truthy<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    values.iter().flatten().copied().find(|v| truthy(v))
}

/// `value.get(key)` as text: the string, or `""` when absent or not a string.
fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `str(value.get(key) or "")`.
fn text_or_empty(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(v) if truthy(v) => py_str(v),
        _ => String::new(),
    }
}

fn number(value: Option<&Value>) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(0.0)
}

/// The first `n` characters (Python `text[:n]`).
pub fn clip(value: &str, n: usize) -> String {
    value.chars().take(n).collect()
}

/// Python `str.title()`: the first cased letter of each run of letters upper case, the rest lower case.
pub fn py_title(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut previous_cased = false;
    for c in value.chars() {
        let cased = c.is_lowercase() || c.is_uppercase();
        if cased {
            if previous_cased {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
        } else {
            out.push(c);
        }
        previous_cased = cased;
    }
    out
}

/// Python `round(x)`: half to even.
pub fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// Collapses every run of whitespace to one space and trims: `re.sub(r"\s+", " ", text).strip()`.
fn squash(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first line of text (`splitlines()[0]`), splitting where Python does.
fn first_line(value: &str) -> &str {
    let end = value
        .find(|c: char| {
            matches!(
                c,
                '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
            )
        })
        .unwrap_or(value.len());
    &value[..end]
}

/// `_ts(value)`: the unix time of an ISO text, `None` for anything else.
pub fn ts_of(value: Option<&Value>) -> Option<f64> {
    let text = value?.as_str()?;
    if text.is_empty() {
        return None;
    }
    parse_rfc3339(text).map(|t| t.0 as f64 / 1e6)
}

/// `_duration(seconds)`.
pub fn duration(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds else {
        return String::new();
    };
    let s = seconds.max(0.0).trunc() as i64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    }
}

/// `_age(entry)`: how long ago an entry was written, as ` (5m ago)`.
fn age(src: &dyn LiveSource, entry: Option<&Value>) -> String {
    match entry.and_then(|e| e.get("ts")).and_then(Value::as_f64) {
        Some(ts) => format!(" ({} ago)", duration(Some(src.now() - ts))),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Scrubbing and entry shapes
// ---------------------------------------------------------------------------------------------------------------

/// Keys whose values are structure, not text: never scrubbed.
const STRUCTURAL: [&str; 10] = [
    "id",
    "kind",
    "job_id",
    "run_id",
    "worker_id",
    "session_id",
    "steer_id",
    "status",
    "mode",
    "seq",
];

/// Scrubs every string of a value with `kordlet_secrets::redact` (v1's `live.scrub` and `adapters.redact`, plus the
/// provider-key shapes). Strings under [`STRUCTURAL`] keys of the top-level object are left alone.
pub fn scrub_value(value: &mut Value) {
    fn walk(value: &mut Value) {
        match value {
            Value::String(s) => {
                if let std::borrow::Cow::Owned(clean) = kordlet_secrets::redact::redact(s) {
                    *s = clean;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            Value::Object(map) => map.values_mut().for_each(walk),
            _ => {}
        }
    }
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if !STRUCTURAL.contains(&key.as_str()) {
                    walk(item);
                }
            }
        }
        other => walk(other),
    }
}

/// A stored transcript row as v1 streams it, not yet scrubbed: the entry with `seq` (the v1 cursor), `job_id` and
/// `run_id` set. A renderer that shows only part of an entry scrubs what it shows ([`scrub_entry`]); everything that
/// sends whole entries out uses [`entry_view`].
pub fn entry_shape(data: &Value, v1_seq: i64, job_id: &str, run_id: &str) -> Value {
    let mut entry = data.clone();
    if !entry.is_object() {
        entry = Value::Object(Map::new());
    }
    if let Value::Object(map) = &mut entry {
        map.insert("seq".into(), json!(v1_seq));
        map.insert("job_id".into(), json!(job_id));
        map.insert("run_id".into(), json!(run_id));
    }
    entry
}

/// [`entry_shape`] with every string scrubbed: a stored row as it may leave the controller.
pub fn entry_view(data: &Value, v1_seq: i64, job_id: &str, run_id: &str) -> Value {
    scrub_entry(&entry_shape(data, v1_seq, job_id, run_id))
}

/// A copy of an entry with every string scrubbed (see [`scrub_value`]).
pub fn scrub_entry(entry: &Value) -> Value {
    let mut clean = entry.clone();
    scrub_value(&mut clean);
    clean
}

/// One journaled v1 event as v1's `events` table row reads: `{id, run_id, kind, data, created_at}`. `created` holds
/// the `created_at` texts the import kept where Python's rendering of the time differs. `None` for an event v1
/// cannot see.
pub fn event_row(envelope: &Envelope, created: &Map<String, Value>) -> Option<Value> {
    let cursor = envelope.v1_cursor?;
    let mut data = envelope.payload.get("data").cloned().unwrap_or(Value::Null);
    scrub_value(&mut data);
    let created_at = created
        .get(&cursor.to_string())
        .cloned()
        .unwrap_or_else(|| Value::String(python_isoformat(envelope.ts)));
    Some(json!({
        "id": cursor,
        "run_id": envelope.payload.get("run_id").cloned().unwrap_or(Value::Null),
        "kind": envelope.kind,
        "data": data,
        "created_at": created_at,
    }))
}

// ---------------------------------------------------------------------------------------------------------------
// One-line descriptions
// ---------------------------------------------------------------------------------------------------------------

/// `short_command(text, limit)`: a readable command line, absolute executable and script paths shortened to their
/// file names.
pub fn short_command(value: &str, limit: usize) -> String {
    let words: Vec<String> = value
        .split_whitespace()
        .map(|word| {
            if is_rooted(word) && word.chars().count() > 24 {
                word.rsplit(['/', '\\']).next().unwrap_or("").to_string()
            } else {
                word.to_string()
            }
        })
        .collect();
    let line = words.join(" ").replace('`', "'");
    if line.chars().count() <= limit {
        line
    } else {
        format!("{}…", clip(&line, limit.saturating_sub(1)))
    }
}

/// `re.match(r"^([A-Za-z]:)?[\\/]", word)`.
fn is_rooted(word: &str) -> bool {
    let chars: Vec<char> = word.chars().take(3).collect();
    let slash = |c: Option<&char>| matches!(c, Some('/' | '\\'));
    if chars.len() >= 2 && chars[0].is_ascii_alphabetic() && chars[1] == ':' && slash(chars.get(2)) {
        return true;
    }
    slash(chars.first())
}

/// `describe(entry)`: one readable line for an entry, used by tiles and instant replies.
pub fn describe(entry: Option<&Value>) -> String {
    let Some(entry) = entry.filter(|e| truthy(e)) else {
        return String::new();
    };
    let kind = entry.get("kind").and_then(Value::as_str);
    let empty = Value::Object(Map::new());
    let tool = entry.get("tool").filter(|t| truthy(t)).unwrap_or(&empty);
    match kind {
        Some("tool") => {
            let name = tool.get("name").map_or("tool".to_string(), py_str);
            let mut title = text_or_empty(tool, "title");
            let verb = match name.to_lowercase().as_str() {
                "bash" | "shell" => "running".to_string(),
                "edit" | "multiedit" => "editing".to_string(),
                "write" => "writing".to_string(),
                "read" => "reading".to_string(),
                "grep" => "searching".to_string(),
                "glob" => "finding files".to_string(),
                "webfetch" => "fetching".to_string(),
                "web_search" | "websearch" => "searching the web".to_string(),
                "task" | "agent" => "delegating".to_string(),
                "todowrite" => "updating its plan".to_string(),
                _ => format!("using {name}"),
            };
            if title.is_empty()
                && let Some(files) = entry.get("files").and_then(Value::as_array).filter(|f| !f.is_empty())
            {
                title = files
                    .iter()
                    .take(3)
                    .map(|f| text_or_empty(f, "path"))
                    .collect::<Vec<_>>()
                    .join(", ");
            }
            let shown = if title.is_empty() {
                String::new()
            } else {
                format!(" `{}`", clip(&title, 120).replace('`', "'"))
            };
            format!("{verb}{shown}").trim().to_string()
        }
        Some("command") => {
            let shown = first_truthy(&[tool.get("title"), entry.get("text")]).map_or("a check".to_string(), py_str);
            let verb = if entry.get("status").and_then(Value::as_str) == Some("running") {
                "running"
            } else {
                "ran"
            };
            format!("{verb} `{}`", short_command(&shown, 120))
        }
        Some("todo") => {
            let items = entry
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                "updating its plan".to_string()
            } else {
                let done = items.iter().filter(|i| i.get("done").is_some_and(truthy)).count();
                format!("plan: {done} of {} steps done", items.len())
            }
        }
        Some("reasoning") => "thinking".to_string(),
        Some(k @ ("message" | "result" | "error" | "user" | "system")) => {
            let flat = squash(&text_or_empty(entry, "text"));
            let sentence = first_sentence(&flat);
            let label = match k {
                "error" => "error: ",
                "user" => "you: ",
                _ => "",
            };
            let more = if sentence.chars().count() > 180 { "…" } else { "" };
            format!("{label}{}{more}", clip(sentence, 180))
        }
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// `re.split(r"(?<=[.!?])\s", text, maxsplit=1)[0]`: up to the first whitespace that follows `.`, `!` or `?`.
fn first_sentence(flat: &str) -> &str {
    let mut previous = None;
    for (i, c) in flat.char_indices() {
        if c.is_whitespace() && matches!(previous, Some('.' | '!' | '?')) {
            return &flat[..i];
        }
        previous = Some(c);
    }
    flat
}

/// `_finding(summary, limit)`: the informative part of a test or review summary, without its "Reviewed <sha>."
/// preamble.
pub fn finding(summary: &Value, limit: usize) -> String {
    let flat = squash(&if truthy(summary) {
        py_str(summary)
    } else {
        String::new()
    });
    let text = strip_review_preamble(&flat).trim_start().to_string();
    if text.chars().count() <= limit {
        text
    } else {
        format!("{}…", clip(&text, limit.saturating_sub(1)).trim_end())
    }
}

/// `re.sub(r"^Reviewed (exact )?tested head [0-9a-f]{7,64}\.\s*", "", text)`.
fn strip_review_preamble(value: &str) -> &str {
    let Some(rest) = value.strip_prefix("Reviewed ") else {
        return value;
    };
    let rest = rest.strip_prefix("exact ").unwrap_or(rest);
    let Some(rest) = rest.strip_prefix("tested head ") else {
        return value;
    };
    let hex = rest
        .find(|c: char| !matches!(c, '0'..='9' | 'a'..='f'))
        .unwrap_or(rest.len());
    if !(7..=64).contains(&hex) || !rest[hex..].starts_with('.') {
        return value;
    }
    rest[hex + 1..].trim_start()
}

/// `_latest(tail)`: the agent's own latest action; the owner's steering messages are not agent activity.
pub fn latest(tail: &[Value]) -> Option<&Value> {
    let kind = |e: &Value| e.get("kind").and_then(Value::as_str).map(str::to_string);
    tail.iter()
        .rev()
        .find(|e| {
            matches!(
                kind(e).as_deref(),
                Some("message" | "tool" | "command" | "todo" | "error" | "result")
            )
        })
        .or_else(|| tail.iter().rev().find(|e| kind(e).as_deref() != Some("user")))
}

// ---------------------------------------------------------------------------------------------------------------
// Steering
// ---------------------------------------------------------------------------------------------------------------

/// `_steers(job, *statuses)`.
pub fn steers<'a>(job: &'a Value, statuses: &[&str]) -> Vec<&'a Value> {
    job.get("steering")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| {
            s.get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| statuses.contains(&status))
        })
        .collect()
}

/// `_public_steer(item)`.
pub fn public_steer(item: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "id",
        "text",
        "mode",
        "status",
        "created_at",
        "applied_at",
        "reason",
        "attachments",
    ] {
        if let Some(v) = item.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

/// `pending_steer(job)`: the steering a running job's worker has not received yet.
pub fn pending_steer(job: &Value) -> Vec<Value> {
    if job.get("status").and_then(Value::as_str) != Some("running") {
        return Vec::new();
    }
    steers(job, &["pending"])
        .into_iter()
        .map(|s| {
            let mut out = Map::new();
            for key in ["id", "text", "mode", "created_at", "attachments"] {
                if let Some(v) = s.get(key) {
                    out.insert(key.to_string(), v.clone());
                }
            }
            Value::Object(out)
        })
        .collect()
}

/// `steer_block_reason(c, job)`: why a job cannot be steered now, in v1's order of checks. `has_transcript` answers
/// whether the worker has reported anything yet; it is asked last.
pub fn steer_block_reason(job: &Value, has_transcript: impl FnOnce() -> bool) -> Option<&'static str> {
    if job.get("status").and_then(Value::as_str) != Some("running") {
        return Some("The agent is not running");
    }
    let stage = job.get("stage").and_then(Value::as_str).unwrap_or("");
    if !STEERABLE.contains(&stage) || !job.get("harness").is_some_and(truthy) {
        return Some("Trusted command stages cannot be steered");
    }
    if job.get("evidence_only").is_some_and(truthy) {
        return Some("Context-only answers cannot be steered");
    }
    if steers(job, &["pending", "applied"]).len() >= MAX_STEERS {
        return Some("This agent already received the maximum of 10 steering messages");
    }
    if !has_transcript() {
        return Some("This worker has not reported a live session yet");
    }
    None
}

/// [`steer_block_reason`] with the steering cap in force (`kordlet_domain::config::steer_limit`): v1's 10, and its
/// answers, unless `SteerLimit` lets the configuration set the cap.
pub fn steer_block_reason_limited(job: &Value, limit: usize, has_transcript: impl FnOnce() -> bool) -> Option<String> {
    if limit == MAX_STEERS {
        return steer_block_reason(job, has_transcript).map(str::to_string);
    }
    // Every check but the cap's, in v1's order: the cap is asked with a transcript that never refuses, so a job at
    // v1's cap is not refused for it here, and the transcript is asked at its own place afterwards.
    let capped = steers(job, &["pending", "applied"]).len() >= limit;
    let mut unbounded = job.clone();
    if let Some(map) = unbounded.as_object_mut() {
        map.remove("steering");
    }
    if let Some(reason) = steer_block_reason(&unbounded, || true) {
        return Some(reason.to_string());
    }
    if capped {
        return Some(kordlet_domain::config::steer_limit_reason(limit));
    }
    (!has_transcript()).then(|| "This worker has not reported a live session yet".to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Job views and the live payload
// ---------------------------------------------------------------------------------------------------------------

/// `_headline(run, card, limit)`: the task's one-line title.
pub fn headline(run: &Value, card: Option<&Value>, limit: usize) -> String {
    let picked = first_truthy(&[card.and_then(|c| c.get("title")), run.get("title"), run.get("idea")]);
    let title = picked.map_or(String::new(), py_str);
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return "Untitled task".to_string();
    }
    let line = first_line(trimmed);
    if line.chars().count() <= limit {
        line.to_string()
    } else {
        format!("{}…", clip(line, limit.saturating_sub(1)).trim_end())
    }
}

/// Runs, cards and workers looked up while one payload is built.
#[derive(Default)]
pub struct ViewCache {
    runs: HashMap<String, Value>,
    cards: HashMap<String, Option<Value>>,
    workers: HashMap<String, Value>,
}

impl ViewCache {
    fn run(&mut self, src: &dyn LiveSource, id: &str) -> Value {
        self.runs
            .entry(id.to_string())
            .or_insert_with(|| src.run(id).unwrap_or_else(|| Value::Object(Map::new())))
            .clone()
    }

    fn card(&mut self, src: &dyn LiveSource, id: Option<&str>) -> Option<Value> {
        let id = id.filter(|i| !i.is_empty())?;
        self.cards.entry(id.to_string()).or_insert_with(|| src.card(id)).clone()
    }

    fn worker(&mut self, src: &dyn LiveSource, id: Option<&str>) -> Value {
        let Some(id) = id.filter(|i| !i.is_empty()) else {
            return Value::Object(Map::new());
        };
        self.workers
            .entry(id.to_string())
            .or_insert_with(|| src.worker(id).unwrap_or_else(|| Value::Object(Map::new())))
            .clone()
    }
}

/// `session_links(job, session_id, remote_url)`: ways to open a worker's provider session outside the hub.
pub fn session_links(job: &Value, session_id: Option<&Value>, remote_url: Option<&str>) -> Value {
    let mut links = Map::new();
    links.insert("machine".into(), job.get("machine").cloned().unwrap_or(Value::Null));
    if let Some(url) = remote_url {
        links.insert("remote_url".into(), json!(url));
    }
    let session = session_id.and_then(Value::as_str).filter(|s| is_session_token(s));
    let Some(session) = session else {
        return Value::Object(links);
    };
    if job.get("evidence_only").is_some_and(truthy) {
        return Value::Object(links);
    }
    match job.get("harness").and_then(Value::as_str) {
        Some("claude") => {
            links.insert("app_url".into(), json!(format!("claude://resume?session={session}")));
            links.insert("resume_command".into(), json!(format!("claude --resume {session}")));
        }
        Some("codex") => {
            links.insert("app_url".into(), json!(format!("codex://threads/{session}")));
            links.insert("resume_command".into(), json!(format!("codex resume {session}")));
        }
        _ => {}
    }
    Value::Object(links)
}

/// `re.fullmatch(r"[A-Za-z0-9_.:-]{1,160}", text)`.
fn is_session_token(value: &str) -> bool {
    let n = value.chars().count();
    (1..=160).contains(&n) && value.chars().all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

/// `job_view(c, job, ...)`: the owner's tile of one job.
pub fn job_view(src: &dyn LiveSource, job: &Value, cache: &mut ViewCache, counts: bool) -> Value {
    let job_id = text(job, "id");
    let run = cache.run(src, text(job, "run_id"));
    let card = cache.card(src, run.get("card_id").and_then(Value::as_str));
    let worker = cache.worker(src, job.get("worker_id").and_then(Value::as_str));
    let started = ts_of(job.get("started_at")).filter(|t| *t != 0.0);
    let finished = ts_of(first_truthy(&[job.get("completed_at"), job.get("finished_at")]));
    // The tail is stored text; what the tile shows of it is scrubbed.
    let tail = src.tail(job_id, 30);
    let last = latest(&tail).map(scrub_entry);
    let steerable = job.get("status").and_then(Value::as_str) == Some("running")
        && steer_block_reason(job, || !tail.is_empty()).is_none();
    let result_session = job
        .get("result")
        .filter(|r| truthy(r))
        .and_then(|r| r.get("session_id"));
    let mut session_id = first_truthy(&[result_session, job.get("session_id")]).cloned();
    if session_id.is_none() {
        session_id = tail
            .iter()
            .rev()
            .filter_map(|e| e.get("session_id"))
            .find(|s| truthy(s))
            .cloned();
    }
    let remote_url = tail
        .iter()
        .rev()
        .filter_map(|e| e.get("url").and_then(Value::as_str))
        .next()
        .map(|url| kordlet_secrets::redact::redact(url).into_owned());
    let title = match job.get("title") {
        Some(t) if truthy(t) => t.clone(),
        _ => json!(py_title(text(job, "stage"))),
    };
    let mut view = Map::new();
    let mut put = |key: &str, value: Value| {
        view.insert(key.to_string(), value);
    };
    put("id", job.get("id").cloned().unwrap_or(Value::Null));
    put("run_id", job.get("run_id").cloned().unwrap_or(Value::Null));
    put("card_id", run.get("card_id").cloned().unwrap_or(Value::Null));
    put(
        "project",
        first_truthy(&[run.get("project"), job.get("project")])
            .cloned()
            .unwrap_or_else(|| job.get("project").cloned().unwrap_or(Value::Null)),
    );
    put("task_title", json!(headline(&run, card.as_ref(), 160)));
    put("title", title);
    put("stage", job.get("stage").cloned().unwrap_or(Value::Null));
    put("status", job.get("status").cloned().unwrap_or(Value::Null));
    put("harness", job.get("harness").cloned().unwrap_or(Value::Null));
    put("worker_id", job.get("worker_id").cloned().unwrap_or(Value::Null));
    put(
        "machine",
        first_truthy(&[job.get("machine"), worker.get("machine")])
            .cloned()
            .unwrap_or_else(|| worker.get("machine").cloned().unwrap_or(Value::Null)),
    );
    put("attempt", job.get("attempt").cloned().unwrap_or(json!(0)));
    put("started_at", job.get("started_at").cloned().unwrap_or(Value::Null));
    put(
        "finished_at",
        first_truthy(&[job.get("completed_at"), job.get("finished_at")])
            .cloned()
            .unwrap_or_else(|| job.get("finished_at").cloned().unwrap_or(Value::Null)),
    );
    put(
        "elapsed_s",
        started.map_or(Value::Null, |s| {
            json!(py_round(finished.unwrap_or_else(|| src.now()) - s))
        }),
    );
    put("session_id", session_id.clone().unwrap_or(Value::Null));
    put("steerable", json!(steerable));
    put("pending_steer", json!(steers(job, &["pending"]).len()));
    put(
        "steering",
        Value::Array(
            job.get("steering")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(public_steer)
                .collect(),
        ),
    );
    put("last", last.clone().unwrap_or(Value::Null));
    put("activity", json!(describe(last.as_ref())));
    put("evidence_only", json!(job.get("evidence_only").is_some_and(truthy)));
    put("links", session_links(job, session_id.as_ref(), remote_url.as_deref()));
    if counts {
        put("counts", src.counts(job_id).to_value());
    }
    Value::Object(view)
}

/// `live(c)`: the whole picture, workers with their running jobs, the active and recent jobs and the queue.
pub fn live(src: &dyn LiveSource) -> Value {
    let workers = src.workers();
    let nodes: HashMap<String, Value> = src
        .nodes()
        .into_iter()
        .filter_map(|n| {
            n.get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), n.clone()))
        })
        .collect();
    let jobs = src.jobs();
    let mut cache = ViewCache::default();
    let status = |j: &Value| j.get("status").and_then(Value::as_str).unwrap_or("").to_string();
    let started_key = |j: &Value| j.get("started_at").filter(|v| truthy(v)).map_or(String::new(), py_str);
    let mut running: Vec<&Value> = jobs.iter().filter(|j| status(j) == "running").collect();
    running.sort_by_key(|j| started_key(j));
    let active: Vec<Value> = running
        .into_iter()
        .map(|job| job_view(src, job, &mut cache, true))
        .collect();
    let horizon = src.now() - RECENT_S;
    let completed_key = |j: &Value| {
        j.get("completed_at")
            .filter(|v| truthy(v))
            .map_or(String::new(), py_str)
    };
    let mut finished: Vec<&Value> = jobs
        .iter()
        .filter(|j| {
            ["succeeded", "failed", "blocked", "cancelled", "lost"].contains(&status(j).as_str())
                && ts_of(j.get("completed_at")).unwrap_or(0.0) >= horizon
                && j.get("worker_id").is_some_and(truthy)
        })
        .collect();
    finished.sort_by_key(|j| std::cmp::Reverse(completed_key(j)));
    let recent: Vec<Value> = finished
        .into_iter()
        .take(12)
        .map(|job| job_view(src, job, &mut cache, false))
        .collect();
    let mut sorted: Vec<&Value> = workers.iter().collect();
    sorted.sort_by_key(|w| text(w, "id").to_string());
    let rows: Vec<Value> = sorted
        .into_iter()
        .map(|worker| {
            let id = text(worker, "id");
            let node = nodes.get(id);
            let seen_age = src.now() - src.last_seen(worker);
            let enabled = node.and_then(|n| n.get("enabled")).is_none_or(truthy)
                && !node.and_then(|n| n.get("revoked")).is_some_and(truthy);
            json!({
                "id": worker.get("id").cloned().unwrap_or(Value::Null),
                "machine": worker.get("machine").cloned().unwrap_or(Value::Null),
                "online": seen_age < src.fresh_seconds(),
                "last_seen_s": py_round(seen_age),
                "capacity": worker.get("capacity").cloned().unwrap_or(json!(1)),
                "harnesses": worker.get("harnesses").cloned().unwrap_or(json!([])),
                "enabled": enabled,
                "interactive_lane": worker.get("interactive_lane").is_some_and(truthy),
                "version": worker.get("version").cloned().unwrap_or(Value::Null),
                "update": worker.get("update").cloned().unwrap_or(Value::Null),
                "jobs": active.iter().filter(|v| v.get("worker_id") == worker.get("id")).cloned().collect::<Vec<_>>(),
            })
        })
        .collect();
    let queue: Map<String, Value> = ["queued", "running", "blocked"]
        .iter()
        .map(|s| ((*s).to_string(), json!(jobs.iter().filter(|j| status(j) == *s).count())))
        .collect();
    json!({
        "server_time": python_isoformat(TsUs((src.now() * 1e6) as i64)),
        "release": src.release(),
        "workers": rows,
        "active": active,
        "recent": recent,
        "queue": queue,
        "paused": src.setting("paused").is_some_and(|v| truthy(&v)),
    })
}

/// What changes in a `live` payload that is worth a new frame: everything but the server time, the elapsed times,
/// the last-seen ages and each worker's job list (`fingerprint`'s input in v1's stream).
pub fn live_fingerprint(payload: &Value) -> Value {
    let mut map = payload.as_object().cloned().unwrap_or_default();
    map.remove("server_time");
    let blank = |value: &Value, key: &str, with: Value| {
        let mut object = value.as_object().cloned().unwrap_or_default();
        object.insert(key.to_string(), with);
        Value::Object(object)
    };
    let active: Vec<Value> = payload
        .get("active")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|job| blank(job, "elapsed_s", Value::Null))
        .collect();
    let workers: Vec<Value> = payload
        .get("workers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|w| {
            let mut object = blank(w, "last_seen_s", Value::Null);
            if let Value::Object(map) = &mut object {
                map.insert("jobs".into(), json!([]));
            }
            object
        })
        .collect();
    map.insert("active".into(), Value::Array(active));
    map.insert("workers".into(), Value::Array(workers));
    Value::Object(map)
}

// ---------------------------------------------------------------------------------------------------------------
// Instant replies
// ---------------------------------------------------------------------------------------------------------------

/// v1's `_PROGRESS`, verbatim (it is compiled with `re.I | re.X`).
const PROGRESS_PATTERN: &str = r#"^\s*(
    (hi|hey|so|ok|okay)[,!.\s]+.*|
    how('?s|\s+is|\s+are)?\s+(it|things|everything|we|you|this|that|the\s+\w+)\s+(going|doing|progressing|coming(\s+along)?)|
    how('?s|\s+is)\s+(it|progress)|
    any\s+(updates?|progress|news)|
    (status|progress)(\s+update|\s+report|\s+check)?|
    updates?|
    where\s+are\s+(we|you|things)(\s+at)?|
    what('?s|\s+is)\s+(happening|going\s+on|the\s+status|the\s+progress|left|next)|
    what\s+are\s+(you|they|the\s+agents?|the\s+workers?)\s+(doing|working\s+on)|
    eta|when\s+will\s+(it|this|you)\s+be\s+(done|ready|finished)|how\s+(far|long)\b.*|
    (are\s+you|is\s+it|is\s+this|are\s+they)\s+(done|finished|stuck|working|still\s+\w+).*|
    still\s+(working|running|going).*
)\s*[?!.]*\s*$"#;

/// `is_progress_question(text)`: a short status question the controller can answer from what it knows.
pub fn is_progress_question(question: &str) -> bool {
    use std::sync::LazyLock;
    static PROGRESS: LazyLock<pyre::Regex> = LazyLock::new(|| pyre::Regex::new(PROGRESS_PATTERN, true, true));
    static GREETING: LazyLock<pyre::Regex> =
        LazyLock::new(|| pyre::Regex::new(r"^\s*(hi|hey|so|ok|okay)[,!.\s]+", false, true));
    static TASK_WORD: LazyLock<pyre::Regex> = LazyLock::new(|| {
        pyre::Regex::new(
            r"\b(why|explain|implement|change|fix|add|remove|merge|deploy)\b",
            false,
            true,
        )
    });
    let mut stripped = question.trim().to_string();
    if stripped.chars().count() > 120 {
        return false;
    }
    if let Some(end) = GREETING.match_len(&stripped) {
        stripped = stripped.chars().skip(end).collect();
    }
    PROGRESS.match_len(&stripped).is_some() && !TASK_WORD.search(&stripped)
}

fn harness_name(name: Option<&Value>) -> String {
    match name.and_then(Value::as_str) {
        Some("codex") => "Codex".to_string(),
        Some("claude") => "Claude".to_string(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "agent".to_string(),
    }
}

fn run_label(status: &str) -> String {
    match status {
        "planning" => "Planning".into(),
        "implementing" => "Implementing".into(),
        "running" => "Working".into(),
        "testing" => "Testing".into(),
        "reviewing" => "In review".into(),
        "merging" => "Merging".into(),
        "deploying" => "Deploying".into(),
        "completed" => "Done".into(),
        "failed" => "Failed".into(),
        "blocked" => "Needs your attention".into(),
        "cancelled" => "Cancelled".into(),
        "queued" => "Queued".into(),
        other => py_title(&other.replace('_', " ")),
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// `run_status_text(c, run)`: where one task stands, in markdown.
pub fn run_status_text(src: &dyn LiveSource, run: &Value) -> String {
    let run_id = text(run, "id");
    let run_cycle = number(run.get("cycle"));
    let status_of = |j: &Value| j.get("status").and_then(Value::as_str).unwrap_or("").to_string();
    let stage_of = |j: &Value| j.get("stage").and_then(Value::as_str).unwrap_or("").to_string();
    let all = src.jobs_of_run(run_id);
    let jobs: Vec<&Value> = all
        .iter()
        .filter(|j| number(j.get("cycle")) == run_cycle || status_of(j) == "running")
        .collect();
    let work: Vec<&Value> = jobs.iter().copied().filter(|j| stage_of(j) != "answer").collect();
    let running: Vec<&Value> = work.iter().copied().filter(|j| status_of(j) == "running").collect();
    let current = work
        .iter()
        .filter(|j| status_of(j) != "cancelled")
        .filter_map(|j| STAGE_ORDER.iter().position(|s| *s == stage_of(j)))
        .max()
        .unwrap_or(0);
    let stage = if work.is_empty() { "plan" } else { STAGE_ORDER[current] };
    let run_status = text(run, "status").to_string();
    let label = run_label(&run_status);
    let started = ts_of(run.get("created_at")).filter(|t| *t != 0.0);
    let mut head = format!("**{label}**");
    if !TERMINAL.contains(&run_status.as_str()) && !label.to_lowercase().contains(stage) {
        head.push_str(&format!(" · {stage}"));
    }
    if let Some(started) = started {
        head.push_str(&format!(" · started {} ago", duration(Some(src.now() - started))));
    }
    let mut lines = vec![head];
    if !running.is_empty() {
        lines.push(String::new());
        lines.push("Working right now:".to_string());
        for job in &running {
            let tail = src.tail(text(job, "id"), 30);
            let shown = latest(&tail).map(scrub_entry);
            let last = shown.as_ref();
            let started_at = ts_of(job.get("started_at"))
                .filter(|t| *t != 0.0)
                .unwrap_or_else(|| src.now());
            let elapsed = duration(Some(src.now() - started_at));
            let machine = job.get("machine").filter(|m| truthy(m)).map(py_str);
            let where_ = if job.get("harness").is_some_and(truthy) {
                let on = machine.map_or(String::new(), |m| format!(" on {m}"));
                format!("{}{on}", harness_name(job.get("harness")))
            } else {
                machine.unwrap_or_else(|| "worker".to_string())
            };
            let doing = describe(last);
            let title = match job.get("title") {
                Some(t) if truthy(t) => py_str(t),
                _ => py_title(&stage_of(job)),
            };
            let tail_text = if doing.is_empty() {
                String::new()
            } else {
                format!(": {doing}{}", age(src, last))
            };
            lines.push(format!("- **{title}** — {where_}, {elapsed}{tail_text}"));
        }
    }
    let every: Vec<&Value> = all.iter().filter(|j| stage_of(j) != "answer").collect();
    let planned: Vec<&&Value> = every
        .iter()
        .filter(|j| stage_of(j) == "implement" && number(j.get("cycle")) == 0.0 && status_of(j) != "cancelled")
        .collect();
    if !planned.is_empty() {
        let done = planned.iter().filter(|j| status_of(j) == "succeeded").count();
        let failed = planned.iter().filter(|j| status_of(j) == "failed").count();
        lines.push(String::new());
        let failed_text = if failed > 0 {
            format!(", {failed} failed")
        } else {
            String::new()
        };
        lines.push(format!(
            "Plan: {done} of {} tasks implemented{failed_text}.",
            planned.len()
        ));
    }
    if run_cycle > 0.0 {
        let prior: Vec<&&Value> = every
            .iter()
            .filter(|j| {
                number(j.get("cycle")) == run_cycle - 1.0
                    && ["test", "review"].contains(&stage_of(j).as_str())
                    && status_of(j) == "failed"
            })
            .collect();
        let why = prior
            .last()
            .map(|j| {
                let summary = j
                    .get("result")
                    .filter(|r| truthy(r))
                    .and_then(|r| r.get("summary"))
                    .cloned()
                    .unwrap_or(json!(""));
                finding(&summary, 240)
            })
            .unwrap_or_default();
        let round = py_str(run.get("cycle").unwrap_or(&Value::Null));
        let what = match prior.last() {
            Some(j) => {
                let why_text = if why.is_empty() {
                    String::new()
                } else {
                    format!(" ({why})")
                };
                format!("{} asked for changes{why_text}", stage_of(j))
            }
            None => "fixing earlier findings".to_string(),
        };
        lines.push(format!("Repair round {round}: {what}."));
    }
    let queued: Vec<&Value> = work.iter().copied().filter(|j| status_of(j) == "queued").collect();
    if !queued.is_empty() {
        let by_id: HashMap<&str, &Value> = jobs.iter().map(|j| (text(j, "id"), *j)).collect();
        let waiting = queued
            .iter()
            .filter(|j| {
                j.get("depends_on")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|d| {
                        d.as_str()
                            .and_then(|d| by_id.get(d))
                            .and_then(|dep| dep.get("status"))
                            .and_then(Value::as_str)
                            != Some("succeeded")
                    })
            })
            .count();
        let ready = queued.len() - waiting;
        let mut bits = Vec::new();
        if ready > 0 {
            let paused = if src.setting("paused").is_some_and(|v| truthy(&v)) {
                " (dispatch is paused)"
            } else {
                ""
            };
            bits.push(format!("{ready} ready and waiting for a free worker{paused}"));
        }
        if waiting > 0 {
            bits.push(format!("{waiting} waiting on earlier steps"));
        }
        lines.push(format!("Queued: {}.", bits.join("; ")));
    }
    let summary = run.get("summary");
    if run_status == "blocked" || run_status == "failed" {
        lines.push(String::new());
        let shown = first_truthy(&[summary]).map_or("no summary recorded".to_string(), py_str);
        lines.push(format!("Needs attention: {}", clip(&shown, 400)));
    } else if run
        .get("recovery")
        .filter(|r| truthy(r))
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        == Some("waiting")
    {
        let recovery = run.get("recovery").cloned().unwrap_or(Value::Null);
        let shown = first_truthy(&[recovery.get("summary"), summary]).map_or("waiting".to_string(), py_str);
        lines.push(format!("Recovery: {}", clip(&shown, 300)));
    } else if run_status == "completed" {
        lines.push(String::new());
        let shown = first_truthy(&[summary]).map_or("Finished.".to_string(), py_str);
        lines.push(clip(&shown, 600));
    }
    let next = match stage {
        "plan" => Some("Next: implementation starts as soon as the plan is validated."),
        "implement" => {
            Some("Next: trusted tests run on the combined result once every task finishes, then an independent review.")
        }
        "test" => Some("Next: an independent review of the exact tested commit."),
        "review" => Some("Next: the project's completion step (verify, merge or deploy) once the review approves."),
        _ => None,
    };
    if let Some(next) = next
        && !TERMINAL.contains(&run_status.as_str())
    {
        lines.push(next.to_string());
    }
    lines.join("\n")
}

/// `workspace_status_text(c, project)`: every task in flight, in markdown.
pub fn workspace_status_text(src: &dyn LiveSource, project: Option<&str>, archived: &BTreeSet<String>) -> String {
    let project = project.filter(|p| !p.is_empty());
    let now = src.now();
    let runs: Vec<Value> = src
        .runs()
        .into_iter()
        .filter(|r| {
            !["session_history", "brainstorm", "workspace"].contains(&text(r, "kind"))
                && project.is_none_or(|p| text(r, "project") == p)
                && !archived.contains(text(r, "project"))
        })
        .collect();
    let jobs = src.jobs();
    let running: Vec<&Value> = jobs
        .iter()
        .filter(|j| {
            text(j, "status") == "running"
                && text(j, "stage") != "answer"
                && project.is_none_or(|p| text(j, "project") == p)
        })
        .collect();
    let active_runs = runs.iter().filter(|r| !TERMINAL.contains(&text(r, "status"))).count();
    let day = now - 86400.0;
    let updated = |r: &Value| ts_of(r.get("updated_at")).unwrap_or(0.0);
    let mut attention: Vec<&Value> = runs
        .iter()
        .filter(|r| ["blocked", "failed"].contains(&text(r, "status")) && updated(r) >= day)
        .collect();
    let finished = runs
        .iter()
        .filter(|r| text(r, "status") == "completed" && updated(r) >= day)
        .count();
    let workers = src.workers();
    let online = workers
        .iter()
        .filter(|w| now - src.last_seen(w) < src.fresh_seconds())
        .count();
    let paused = if src.setting("paused").is_some_and(|v| truthy(&v)) {
        " · dispatch paused"
    } else {
        ""
    };
    let mut lines = vec![format!(
        "**{active_runs} task{} in flight**, {} agent{} working, {online} of {} machines online{paused}.",
        plural(active_runs),
        running.len(),
        plural(running.len()),
        workers.len()
    )];
    if !running.is_empty() {
        lines.push(String::new());
        lines.push("Working right now:".to_string());
        for job in &running {
            let run = src
                .run(text(job, "run_id"))
                .unwrap_or_else(|| Value::Object(Map::new()));
            let card = src.card(text(&run, "card_id"));
            let tail = src.tail(text(job, "id"), 30);
            let shown = latest(&tail).map(scrub_entry);
            let last = shown.as_ref();
            let doing = describe(last);
            let who = if job.get("harness").is_some_and(truthy) {
                harness_name(job.get("harness"))
            } else {
                "trusted checks".to_string()
            };
            let machine = first_truthy(&[job.get("machine"), job.get("worker_id")]).map_or("None".to_string(), py_str);
            let started = ts_of(job.get("started_at")).filter(|t| *t != 0.0).unwrap_or(now);
            let title = match job.get("title") {
                Some(t) if truthy(t) => py_str(t),
                _ => String::new(),
            };
            let tail_text = if doing.is_empty() {
                String::new()
            } else {
                format!(": {doing}{}", age(src, last))
            };
            lines.push(format!(
                "- **{}** · {} ({title}) — {who} on {machine}, {}{tail_text}",
                headline(&run, card.as_ref(), 80),
                text(job, "stage"),
                duration(Some(now - started)),
            ));
        }
    }
    if !attention.is_empty() {
        lines.push(String::new());
        lines.push("Needs you:".to_string());
        attention.sort_by_key(|r| std::cmp::Reverse(text_or_empty(r, "updated_at")));
        for run in attention.into_iter().take(6) {
            let card = src.card(text(run, "card_id"));
            let said = first_truthy(&[run.get("summary"), run.get("status")])
                .cloned()
                .unwrap_or(Value::Null);
            let entry = json!({"kind": "message", "text": said});
            lines.push(format!(
                "- **{}** — {}",
                headline(run, card.as_ref(), 80),
                describe(Some(&entry))
            ));
        }
    }
    if finished > 0 {
        lines.push(String::new());
        lines.push(format!("Finished in the last 24h: {finished}."));
    }
    lines.join("\n")
}

/// `live_activity(c, job, limit)`: short recent activity lines for answer-agent evidence.
pub fn live_activity(src: &dyn LiveSource, job: &Value, limit: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for entry in src.tail(text(job, "id"), 60) {
        if matches!(entry.get("kind").and_then(Value::as_str), Some("reasoning" | "system")) {
            continue;
        }
        let line = describe(Some(&scrub_entry(&entry)));
        if !line.is_empty() && lines.last().is_none_or(|last| *last != line) {
            lines.push(clip(&line, 240));
        }
    }
    let skip = lines.len().saturating_sub(limit);
    lines.split_off(skip)
}

/// `workspace_facts(c, project)`: what a context-only answer agent is told about a project's workspace, bounded to
/// 7,500 characters of JSON.
pub fn workspace_facts(src: &dyn LiveSource, project: &str, archived: &BTreeSet<String>) -> Value {
    let mut agents: Vec<Value> = Vec::new();
    for job in src.jobs() {
        if text(&job, "status") != "running" || text(&job, "stage") == "answer" || text(&job, "project") != project {
            continue;
        }
        let run = src
            .run(text(&job, "run_id"))
            .unwrap_or_else(|| Value::Object(Map::new()));
        let card = src.card(text(&run, "card_id"));
        agents.push(json!({
            "task": headline(&run, card.as_ref(), 160),
            "run_id": job.get("run_id").cloned().unwrap_or(Value::Null),
            "stage": job.get("stage").cloned().unwrap_or(Value::Null),
            "job": job.get("title").cloned().unwrap_or(Value::Null),
            "harness": job.get("harness").cloned().unwrap_or(Value::Null),
            "machine": job.get("machine").cloned().unwrap_or(Value::Null),
            "recent_activity": live_activity(src, &job, 6),
        }));
    }
    let status = clip(&workspace_status_text(src, Some(project), archived), 4000);
    let mut omitted = 0u64;
    loop {
        let mut facts = json!({"project": project, "workspace_status": status, "active_agents": agents});
        if omitted > 0 {
            facts["omitted_agents"] = json!(omitted);
        }
        let size = String::from_utf8_lossy(&py_json(&facts)).chars().count();
        if size <= 7500 || agents.is_empty() {
            return facts;
        }
        agents.pop();
        omitted += 1;
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Markdown export
// ---------------------------------------------------------------------------------------------------------------

fn fence(value: &str) -> Vec<String> {
    vec![
        String::new(),
        "~~~~".to_string(),
        value.replace("~~~~", "~~~"),
        "~~~~".to_string(),
    ]
}

fn clock_time(entry: &Value) -> String {
    let Some(ts) = entry.get("ts").and_then(Value::as_f64) else {
        return String::new();
    };
    jiff::Timestamp::from_microsecond((ts * 1e6) as i64)
        .map(|t| t.strftime("%H:%M:%S").to_string())
        .unwrap_or_default()
}

fn entry_markdown(entry: &Value) -> Vec<String> {
    let kind = entry.get("kind").and_then(Value::as_str);
    let empty = Value::Object(Map::new());
    let tool = entry.get("tool").filter(|t| truthy(t)).unwrap_or(&empty);
    let when = clock_time(entry);
    match kind {
        Some("tool") => {
            let name = tool.get("name").map_or("tool".to_string(), py_str);
            let title = text_or_empty(tool, "title");
            let status = entry.get("status").map_or(String::new(), py_str);
            let head = format!("- `{when}` **{name}** {title} — {status}");
            let mut lines = vec![head.trim_end_matches([' ', '—']).to_string()];
            if let Some(input) = tool.get("input").filter(|v| truthy(v)) {
                lines.push("  <details><summary>input</summary>".to_string());
                lines.extend(fence(&py_str(input)));
                lines.push("  </details>".to_string());
            }
            if let Some(output) = entry.get("output").filter(|v| truthy(v)) {
                lines.push("  <details><summary>output</summary>".to_string());
                lines.extend(fence(&py_str(output)));
                lines.push("  </details>".to_string());
            }
            lines
        }
        Some("command") => {
            let shown = first_truthy(&[tool.get("title"), entry.get("text")]).map_or(String::new(), py_str);
            let code = entry.get("exit_code").map_or("?".to_string(), py_str);
            let mut lines = vec![format!("- `{when}` **command** `{shown}` — exit {code}")];
            lines.extend(fence(&entry.get("output").map_or(String::new(), py_str)));
            lines
        }
        Some("todo") => {
            let mut lines = vec![format!("- `{when}` **plan**")];
            for item in entry.get("items").and_then(Value::as_array).into_iter().flatten() {
                let mark = if item.get("done").is_some_and(truthy) { "x" } else { " " };
                lines.push(format!(
                    "  - [{mark}] {}",
                    item.get("text").map_or("None".to_string(), py_str)
                ));
            }
            lines
        }
        other => {
            let label = match other {
                Some("message") => "Agent".to_string(),
                Some("reasoning") => "Thinking".to_string(),
                Some("user") => "You".to_string(),
                Some("system") => "System".to_string(),
                Some("result") => "Result".to_string(),
                Some("error") => "Error".to_string(),
                Some(k) => k.to_string(),
                None => "None".to_string(),
            };
            let status = match entry.get("status") {
                Some(s) if other == Some("user") && truthy(s) => format!(" ({})", py_str(s)),
                _ => String::new(),
            };
            vec![
                format!("**{label}** `{when}`{status}"),
                String::new(),
                text_or_empty(entry, "text"),
                String::new(),
            ]
        }
    }
}

/// `transcript_markdown(c, job_id=..., run_id=...)`: a readable export of a job's or a whole task's transcript;
/// `None` when the job or run is unknown. Times are UTC (v1 wrote the server's local time).
pub fn transcript_markdown(src: &dyn LiveSource, job_id: Option<&str>, run_id: Option<&str>) -> Option<String> {
    let (jobs, run): (Vec<Value>, Value) = match job_id {
        Some(id) => {
            let job = src.job(id)?;
            let run = src
                .run(text(&job, "run_id"))
                .unwrap_or_else(|| Value::Object(Map::new()));
            (vec![job], run)
        }
        None => {
            let run = src.run(run_id?)?;
            let mut jobs = src.jobs_of_run(text(&run, "id"));
            jobs.sort_by_key(|j| {
                first_truthy(&[j.get("started_at"), j.get("created_at")]).map_or(String::new(), py_str)
            });
            (jobs, run)
        }
    };
    let card = src.card(text(&run, "card_id"));
    let shown = |key: &str| run.get(key).map_or("None".to_string(), py_str);
    let mut lines = vec![
        format!("# {}", headline(&run, card.as_ref(), 160)),
        String::new(),
        format!(
            "Run `{}` · project `{}` · status {}",
            shown("id"),
            shown("project"),
            shown("status")
        ),
        String::new(),
    ];
    if job_id.is_none() {
        lines.push("## Conversation".to_string());
        lines.push(String::new());
        for msg in src.messages(text(&run, "id")) {
            let who = if text(&msg, "role") == "user" { "You" } else { "Kordlet" };
            lines.push(format!("**{who}** `{}`", clip(text(&msg, "created_at"), 19)));
            lines.push(String::new());
            lines.push(text(&msg, "text").to_string());
            lines.push(String::new());
        }
    }
    for job in &jobs {
        let entries = src.entries(text(job, "id"), MAX_PAGE);
        if entries.is_empty() && job_id.is_none() {
            continue;
        }
        let who = if job.get("harness").is_some_and(truthy) {
            harness_name(job.get("harness"))
        } else {
            "trusted commands".to_string()
        };
        let where_ = [
            Some(who),
            job.get("machine").filter(|m| truthy(m)).map(py_str),
            job.get("status").filter(|m| truthy(m)).map(py_str),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let title = match job.get("title") {
            Some(t) if truthy(t) => py_str(t),
            _ => py_title(text(job, "stage")),
        };
        lines.push(format!("## {title} ({})", text(job, "stage")));
        lines.push(String::new());
        lines.push(where_);
        lines.push(String::new());
        for entry in &entries {
            lines.extend(entry_markdown(&scrub_entry(entry)));
        }
        lines.push(String::new());
    }
    Some(lines.join("\n"))
}

// ---------------------------------------------------------------------------------------------------------------
// A small backtracking matcher for v1's `_PROGRESS` pattern
// ---------------------------------------------------------------------------------------------------------------

/// Just enough of Python's `re` for the patterns of this module: literals, `.`, `\s`, `\w`, `\b`, classes, groups,
/// alternation, `?`, `+`, `*`, `^` and `$`, with `re.I` and `re.X`. The pattern text is v1's own, so the language
/// is the same by construction; a differential test compares answers with v1's.
mod pyre {
    #[derive(Debug, Clone)]
    enum Item {
        Char(char),
        Space,
        Word,
    }

    #[derive(Debug, Clone)]
    enum Node {
        Char(char),
        Any,
        Space,
        Word,
        Boundary,
        Start,
        End,
        Class {
            negate: bool,
            items: Vec<Item>,
        },
        Group(Vec<Vec<Node>>),
        Repeat {
            node: Box<Node>,
            min: usize,
            max: Option<usize>,
        },
    }

    /// A compiled pattern.
    #[derive(Debug)]
    pub struct Regex {
        top: Vec<Vec<Node>>,
        ignore_case: bool,
    }

    struct Parser<'p> {
        chars: &'p [char],
        at: usize,
        verbose: bool,
    }

    impl Parser<'_> {
        fn peek(&self) -> Option<char> {
            self.chars.get(self.at).copied()
        }

        fn alternatives(&mut self) -> Vec<Vec<Node>> {
            let mut alts = vec![self.sequence()];
            while self.peek() == Some('|') {
                self.at += 1;
                alts.push(self.sequence());
            }
            alts
        }

        fn sequence(&mut self) -> Vec<Node> {
            let mut nodes = Vec::new();
            while let Some(c) = self.peek() {
                if c == '|' || c == ')' {
                    break;
                }
                if self.verbose && c.is_whitespace() {
                    self.at += 1;
                    continue;
                }
                let atom = self.atom();
                nodes.push(self.quantified(atom));
            }
            nodes
        }

        fn quantified(&mut self, atom: Node) -> Node {
            let (min, max) = match self.peek() {
                Some('?') => (0, Some(1)),
                Some('+') => (1, None),
                Some('*') => (0, None),
                _ => return atom,
            };
            self.at += 1;
            Node::Repeat {
                node: Box::new(atom),
                min,
                max,
            }
        }

        fn atom(&mut self) -> Node {
            let c = self.chars[self.at];
            self.at += 1;
            match c {
                '(' => {
                    let alts = self.alternatives();
                    assert_eq!(self.peek(), Some(')'), "unbalanced group in a built-in pattern");
                    self.at += 1;
                    Node::Group(alts)
                }
                '[' => self.class(),
                '\\' => {
                    let e = self.chars[self.at];
                    self.at += 1;
                    match e {
                        's' => Node::Space,
                        'w' => Node::Word,
                        'b' => Node::Boundary,
                        other => Node::Char(other),
                    }
                }
                '.' => Node::Any,
                '^' => Node::Start,
                '$' => Node::End,
                other => Node::Char(other),
            }
        }

        fn class(&mut self) -> Node {
            let negate = self.peek() == Some('^');
            if negate {
                self.at += 1;
            }
            let mut items = Vec::new();
            while let Some(c) = self.peek() {
                self.at += 1;
                match c {
                    ']' => break,
                    '\\' => {
                        let e = self.chars[self.at];
                        self.at += 1;
                        items.push(match e {
                            's' => Item::Space,
                            'w' => Item::Word,
                            other => Item::Char(other),
                        });
                    }
                    other => items.push(Item::Char(other)),
                }
            }
            Node::Class { negate, items }
        }
    }

    fn is_word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    impl Regex {
        /// Compiles a built-in pattern; a malformed one is a programming error and panics.
        pub fn new(pattern: &str, verbose: bool, ignore_case: bool) -> Regex {
            let chars: Vec<char> = pattern.chars().collect();
            let mut parser = Parser {
                chars: &chars,
                at: 0,
                verbose,
            };
            let top = parser.alternatives();
            assert_eq!(parser.at, chars.len(), "stray text in a built-in pattern");
            Regex { top, ignore_case }
        }

        fn same(&self, a: char, b: char) -> bool {
            a == b || (self.ignore_case && a.to_lowercase().eq(b.to_lowercase()))
        }

        fn item_matches(&self, item: &Item, c: char) -> bool {
            match item {
                Item::Char(p) => self.same(c, *p),
                Item::Space => c.is_whitespace(),
                Item::Word => is_word(c),
            }
        }

        fn run(&self, nodes: &[Node], t: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
            let Some((first, rest)) = nodes.split_first() else {
                return k(i);
            };
            let here = t.get(i).copied();
            match first {
                Node::Char(p) => here.is_some_and(|c| self.same(c, *p)) && self.run(rest, t, i + 1, k),
                Node::Any => here.is_some_and(|c| c != '\n') && self.run(rest, t, i + 1, k),
                Node::Space => here.is_some_and(char::is_whitespace) && self.run(rest, t, i + 1, k),
                Node::Word => here.is_some_and(is_word) && self.run(rest, t, i + 1, k),
                Node::Boundary => {
                    let before = i > 0 && is_word(t[i - 1]);
                    let after = here.is_some_and(is_word);
                    before != after && self.run(rest, t, i, k)
                }
                Node::Start => i == 0 && self.run(rest, t, i, k),
                Node::End => (i == t.len() || (i + 1 == t.len() && t[i] == '\n')) && self.run(rest, t, i, k),
                Node::Class { negate, items } => {
                    here.is_some_and(|c| items.iter().any(|item| self.item_matches(item, c)) != *negate)
                        && self.run(rest, t, i + 1, k)
                }
                Node::Group(alts) => alts
                    .iter()
                    .any(|alt| self.run(alt, t, i, &mut |j| self.run(rest, t, j, &mut *k))),
                Node::Repeat { node, min, max } => self.repeat(node, *min, *max, 0, rest, t, i, k),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn repeat(
            &self,
            node: &Node,
            min: usize,
            max: Option<usize>,
            count: usize,
            rest: &[Node],
            t: &[char],
            i: usize,
            k: &mut dyn FnMut(usize) -> bool,
        ) -> bool {
            if max.is_none_or(|m| count < m) {
                let one = std::slice::from_ref(node);
                let more = self.run(one, t, i, &mut |j| {
                    // An empty repetition would loop forever.
                    if j == i && count >= min {
                        return false;
                    }
                    self.repeat(node, min, max, count + 1, rest, t, j, &mut *k)
                });
                if more {
                    return true;
                }
            }
            count >= min && self.run(rest, t, i, k)
        }

        /// The length in characters of a match anchored at the start (Python `re.match`), if there is one.
        pub fn match_len(&self, text: &str) -> Option<usize> {
            let t: Vec<char> = text.chars().collect();
            let mut end = None;
            let found = self.run(&[Node::Group(self.top.clone())], &t, 0, &mut |j| {
                end = Some(j);
                true
            });
            found.then_some(end).flatten()
        }

        /// Whether the pattern matches anywhere (Python `re.search`).
        pub fn search(&self, text: &str) -> bool {
            let t: Vec<char> = text.chars().collect();
            let top = [Node::Group(self.top.clone())];
            (0..=t.len()).any(|start| self.run(&top, &t, start, &mut |_| true))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn groups_alternation_and_repetition_backtrack_like_python() {
            let re = Regex::new(r"^(hi|hey|so|ok|okay)[,!.\s]+", false, true);
            assert_eq!(re.match_len("okay, how"), Some(6));
            assert_eq!(re.match_len("OK!  x"), Some(5));
            assert_eq!(re.match_len("history"), None);
            let re = Regex::new(r"a*ab", false, false);
            assert_eq!(re.match_len("aaab"), Some(4));
            let re = Regex::new(r"^(a|ab)(c|bcd)$", false, false);
            assert!(re.match_len("abcd").is_some());
            assert!(re.search("abcd"));
        }

        #[test]
        fn anchors_and_boundaries() {
            let re = Regex::new(r"\b(fix|add)\b", false, true);
            assert!(re.search("please FIX it"));
            assert!(!re.search("prefix"));
            assert!(!re.search("additional"));
            let end = Regex::new(r"^x$", false, false);
            assert!(end.match_len("x\n").is_some(), "$ matches before a final newline");
            assert!(end.match_len("x\ny").is_none());
        }

        #[test]
        fn verbose_mode_ignores_whitespace_outside_classes() {
            let re = Regex::new("^ a b [ x] $", true, false);
            assert!(
                re.match_len("ab ").is_some(),
                "the space inside the class is a character"
            );
            assert!(re.match_len("abx").is_some());
            assert!(re.match_len("ab").is_none(), "the class needs a character");
            assert!(
                re.match_len("a b x").is_none(),
                "spaces outside the class are not characters"
            );
        }

        #[test]
        fn nullable_repetitions_terminate() {
            let re = Regex::new(r"^(a*)*b$", false, false);
            assert!(re.match_len("aaab").is_some());
            assert!(re.match_len("aaa").is_none());
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn source() -> MemorySource {
        MemorySource {
            now: 1_800_000_000.0,
            ..MemorySource::default()
        }
    }

    #[test]
    fn python_text_rules() {
        assert_eq!(py_title("ci_repair"), "Ci_Repair");
        assert_eq!(py_title("hello wORLD"), "Hello World");
        assert_eq!(py_title("it's 2nd"), "It'S 2Nd");
        assert_eq!(py_title(""), "");
        assert_eq!([0.5, 1.5, 2.5, -0.5, 2.4, 2.6].map(py_round), [0, 2, 2, 0, 2, 3]);
        assert_eq!(duration(None), "");
        assert_eq!(
            [-3.0, 59.9, 60.0, 3599.0, 3600.0, 7325.0].map(|s| duration(Some(s))),
            ["0s", "59s", "1m", "59m", "1h 0m", "2h 2m"]
        );
        assert!(!truthy(&json!(0)) && !truthy(&json!("")) && !truthy(&json!([])) && !truthy(&Value::Null));
        assert!(truthy(&json!(0.1)) && truthy(&json!("0")) && truthy(&json!({"a": 1})));
        assert_eq!(py_str(&Value::Null), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(2.0)), "2.0");
        assert_eq!(py_str(&json!("x")), "x");
        assert_eq!(first_line("one\ntwo"), "one");
        assert_eq!(first_line("one\u{2028}two"), "one");
        assert_eq!(squash("  a \t b\n\nc "), "a b c");
    }

    #[test]
    fn entries_read_as_one_line() {
        let line = |e: Value| describe(Some(&e));
        assert_eq!(
            line(json!({"kind": "tool", "tool": {"name": "Bash", "title": "npm test"}})),
            "running `npm test`"
        );
        assert_eq!(
            line(json!({"kind": "tool", "tool": {"name": "Read"}, "files": [{"path": "a.py"}, {"path": "b.py"}]})),
            "reading `a.py, b.py`"
        );
        assert_eq!(
            line(json!({"kind": "tool", "tool": {"name": "Mystery"}})),
            "using Mystery"
        );
        assert_eq!(
            line(json!({"kind": "tool", "tool": {"name": "WebSearch", "title": "a `b`"}})),
            "searching the web `a 'b'`"
        );
        assert_eq!(
            line(
                json!({"kind": "command", "status": "running", "tool": {"title": "/usr/local/bin/some/deep/dir/python3 -m pytest"}})
            ),
            "running `python3 -m pytest`"
        );
        assert_eq!(
            line(json!({"kind": "command", "tool": {"title": "/usr/bin/python3 -m pytest"}})),
            "ran `/usr/bin/python3 -m pytest`",
            "short paths stay"
        );
        assert_eq!(line(json!({"kind": "command", "text": "make"})), "ran `make`");
        assert_eq!(line(json!({"kind": "command"})), "ran `a check`");
        assert_eq!(
            line(json!({"kind": "todo", "items": [{"text": "a", "done": true}, {"text": "b", "done": false}]})),
            "plan: 1 of 2 steps done"
        );
        assert_eq!(line(json!({"kind": "todo"})), "updating its plan");
        assert_eq!(line(json!({"kind": "reasoning"})), "thinking");
        assert_eq!(
            line(json!({"kind": "message", "text": "Done. The rest is detail."})),
            "Done."
        );
        assert_eq!(
            line(json!({"kind": "user", "text": "Focus on the API"})),
            "you: Focus on the API"
        );
        assert_eq!(line(json!({"kind": "error", "text": "boom"})), "error: boom");
        assert_eq!(
            line(json!({"kind": "message", "text": "x".repeat(200)})),
            format!("{}…", "x".repeat(180))
        );
        assert_eq!(line(json!({"kind": "weird"})), "weird");
        assert_eq!(describe(None), "");
        assert_eq!(describe(Some(&json!({}))), "");
    }

    #[test]
    fn the_latest_action_is_the_agents_not_the_owners() {
        let tail = vec![
            json!({"kind": "message", "text": "first"}),
            json!({"kind": "user", "text": "steer"}),
            json!({"kind": "reasoning"}),
        ];
        assert_eq!(latest(&tail).unwrap()["text"], json!("first"));
        let only = vec![
            json!({"kind": "user"}),
            json!({"kind": "reasoning"}),
            json!({"kind": "user"}),
        ];
        assert_eq!(latest(&only).unwrap()["kind"], json!("reasoning"));
        assert!(latest(&[json!({"kind": "user"})]).is_none());
    }

    #[test]
    fn steering_is_refused_in_the_order_v1_checks() {
        let running = |extra: Value| {
            let mut job = json!({"status": "running", "stage": "implement", "harness": "codex"});
            job.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            job
        };
        let ten: Vec<Value> = (0..10).map(|_| json!({"status": "pending"})).collect();
        let nine: Vec<Value> = (0..9).map(|_| json!({"status": "applied"})).collect();
        let rejected: Vec<Value> = (0..10).map(|_| json!({"status": "rejected"})).collect();
        let cases = [
            (json!({"status": "queued"}), Some("The agent is not running")),
            (
                running(json!({"stage": "test"})),
                Some("Trusted command stages cannot be steered"),
            ),
            (
                running(json!({"harness": null})),
                Some("Trusted command stages cannot be steered"),
            ),
            (
                running(json!({"evidence_only": true})),
                Some("Context-only answers cannot be steered"),
            ),
            (
                running(json!({"steering": ten})),
                Some("This agent already received the maximum of 10 steering messages"),
            ),
            (running(json!({"steering": nine})), None),
            (running(json!({"steering": rejected})), None),
            (running(json!({})), None),
        ];
        for (job, expected) in cases {
            assert_eq!(steer_block_reason(&job, || true), expected, "{job}");
        }
        // The transcript is asked last, and only when nothing else refused.
        assert_eq!(
            steer_block_reason(&running(json!({})), || false),
            Some("This worker has not reported a live session yet")
        );
        assert_eq!(
            steer_block_reason(&json!({"status": "queued"}), || panic!("asked too early")),
            Some("The agent is not running")
        );
        for stage in STEERABLE {
            assert_eq!(
                steer_block_reason(&running(json!({"stage": stage})), || true),
                None,
                "{stage}"
            );
        }
    }

    // `SteerLimit`: at v1's cap the route answers exactly as v1; with a configured cap the eleventh steer passes, the
    // cap's own count is refused with its number, and every other reason keeps v1's order.
    #[test]
    fn a_configured_steer_cap_moves_only_the_caps_refusal() {
        let running = |n: usize| {
            json!({"status": "running", "stage": "implement", "harness": "codex",
                "steering": (0..n).map(|_| json!({"status": "applied"})).collect::<Vec<_>>()})
        };
        for job in [running(9), running(10), json!({"status": "queued"}), running(0)] {
            for transcript in [true, false] {
                assert_eq!(
                    steer_block_reason_limited(&job, MAX_STEERS, || transcript).as_deref(),
                    steer_block_reason(&job, || transcript),
                    "{job}"
                );
            }
        }
        assert_eq!(steer_block_reason_limited(&running(10), 12, || true), None);
        assert_eq!(
            steer_block_reason_limited(&running(12), 12, || true).as_deref(),
            Some("This agent already received the maximum of 12 steering messages")
        );
        assert_eq!(
            steer_block_reason_limited(&running(10), 12, || false).as_deref(),
            Some("This worker has not reported a live session yet")
        );
        let mut finished = running(12);
        finished["status"] = json!("done");
        assert_eq!(
            steer_block_reason_limited(&finished, 12, || panic!("asked too early")).as_deref(),
            Some("The agent is not running")
        );
        assert_eq!(
            steer_block_reason_limited(&running(3), 2, || true).as_deref(),
            Some("This agent already received the maximum of 2 steering messages")
        );
    }

    #[test]
    fn steering_items_show_only_their_public_fields() {
        let item = json!({"id": "s1", "key": "secret-key", "text": "t", "mode": "queue", "status": "pending", "created_at": "x", "other": 1});
        assert_eq!(
            public_steer(&item),
            json!({"id": "s1", "text": "t", "mode": "queue", "status": "pending", "created_at": "x"})
        );
        let job = json!({"status": "running", "steering": [item.clone(), {"id": "s2", "status": "applied", "text": "a", "mode": "interrupt", "created_at": "y"}]});
        assert_eq!(
            pending_steer(&job),
            vec![json!({"id": "s1", "text": "t", "mode": "queue", "created_at": "x"})]
        );
        assert!(pending_steer(&json!({"status": "succeeded", "steering": [item]})).is_empty());
    }

    #[test]
    fn counters_count_what_v1_counts() {
        let rows = [
            (Some("message"), None, None),
            (Some("message"), None, None),
            (Some("tool"), Some("ok"), Some("Edit")),
            (Some("tool"), Some("error"), Some("bash")),
            (Some("tool"), Some("ok"), Some("apply_patch")),
            (Some("error"), None, None),
            (Some("command"), Some("error"), None),
            (None, None, None),
        ];
        let counts = Counts::of(rows);
        assert_eq!(
            counts,
            Counts {
                messages: 2,
                tools: 3,
                edits: 2,
                errors: 2
            }
        );
        assert_eq!(
            counts.to_value(),
            json!({"messages": 2, "tools": 3, "edits": 2, "errors": 2})
        );
    }

    #[test]
    fn stored_entries_leave_with_v1s_cursor_and_no_secret() {
        let marker = ["Authorization: Bearer ", "abcdefghijklmnopqrstuvwxyz0123456789ABCD"].concat();
        let data = json!({"id": "e1", "kind": "message", "text": marker, "tool": {"title": marker}, "status": "ok", "seq": 99,
            "session_id": "abc"});
        let view = entry_view(&data, 7, "job-1", "run-1");
        assert_eq!(view["seq"], json!(7), "the v1 cursor replaces whatever the data held");
        assert_eq!(
            (view["job_id"].as_str(), view["run_id"].as_str()),
            (Some("job-1"), Some("run-1"))
        );
        assert!(!view.to_string().contains("abcdefghijklmnopqrstuvwxyz"), "{view}");
        assert_eq!(view["id"], json!("e1"));
        assert_eq!(view["session_id"], json!("abc"));
        assert_eq!(entry_view(&json!("not an object"), 1, "j", "r")["seq"], json!(1));
    }

    #[test]
    fn a_journaled_event_reads_as_the_row_v1_stored() {
        let envelope = |cursor: Option<i64>| Envelope {
            seq: 40,
            v1_cursor: cursor,
            id: "evt".into(),
            ts: TsUs(1_767_225_600_000_123),
            stream: "run:run-1".into(),
            stream_rev: 1,
            kind: "job.started".into(),
            ver: 1,
            actor: "system".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"run_id": "run-1", "data": {"job_id": "job-1"}}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        };
        let row = event_row(&envelope(Some(12)), &Map::new()).unwrap();
        assert_eq!(
            row,
            json!({"id": 12, "run_id": "run-1", "kind": "job.started", "data": {"job_id": "job-1"},
                   "created_at": "2026-01-01T00:00:00.000123+00:00"})
        );
        let kept: Map<String, Value> = json!({"12": "2026-01-01T00:00:00.5Z"}).as_object().cloned().unwrap();
        assert_eq!(
            event_row(&envelope(Some(12)), &kept).unwrap()["created_at"],
            json!("2026-01-01T00:00:00.5Z")
        );
        assert!(
            event_row(&envelope(None), &Map::new()).is_none(),
            "an event v1 cannot see has no row"
        );
        let mut system = envelope(Some(3));
        system.payload = json!({"run_id": null, "data": {"k": "v"}});
        assert_eq!(event_row(&system, &Map::new()).unwrap()["run_id"], Value::Null);
    }

    #[test]
    fn the_picture_changes_only_for_what_matters() {
        let payload = json!({"server_time": "t1", "release": "r", "queue": {"queued": 1},
            "active": [{"id": "j", "elapsed_s": 5, "activity": "a"}],
            "workers": [{"id": "w", "last_seen_s": 3, "online": true, "jobs": [{"id": "j"}]}]});
        let later = json!({"server_time": "t2", "release": "r", "queue": {"queued": 1},
            "active": [{"id": "j", "elapsed_s": 65, "activity": "a"}],
            "workers": [{"id": "w", "last_seen_s": 20, "online": true, "jobs": []}]});
        assert_eq!(live_fingerprint(&payload), live_fingerprint(&later));
        let mut changed = later.clone();
        changed["active"][0]["activity"] = json!("b");
        assert_ne!(live_fingerprint(&payload), live_fingerprint(&changed));
        let mut offline = later;
        offline["workers"][0]["online"] = json!(false);
        assert_ne!(live_fingerprint(&payload), live_fingerprint(&offline));
    }

    #[test]
    fn progress_questions_are_short_status_questions_and_nothing_else() {
        for yes in [
            "how is it going?",
            "how's everything going",
            "status",
            "Hi, status update?",
            "okay so what's happening",
            "what are you doing",
            "eta",
            "where are we at",
            "How long will this take",
            "are you stuck",
            "is it still running?",
            "any news",
            "what's left?",
            "  progress  ",
            "how are things coming along",
        ] {
            assert!(is_progress_question(yes), "{yes:?}");
        }
        for no in [
            "why did you pick json",
            "explain the status",
            "hey",
            "update please",
            "implement the status page",
            "how do I merge",
            "",
            &"status ".repeat(30),
        ] {
            assert!(!is_progress_question(no), "{no:?}");
        }
    }

    fn busy(n: usize) -> MemorySource {
        let mut src = source();
        src.runs = vec![json!({"id": "run-1", "project": "demo", "status": "implementing", "idea": "Work"})];
        for i in 0..n {
            let id = format!("job-{i}");
            src.jobs.push(
                json!({"id": id, "run_id": "run-1", "project": "demo", "stage": "implement", "status": "running",
                "title": "Implement", "harness": "codex", "machine": "host-a"}),
            );
            for k in 0..20 {
                src.transcript.push(json!({"id": format!("e{i}-{k}"), "job_id": id, "run_id": "run-1", "seq": (i * 20 + k) as i64 + 1,
                    "kind": "message", "text": format!("Step {k} of agent {i} with a sentence that is rather long to fill the page.")}));
            }
        }
        src
    }

    #[test]
    fn workspace_facts_stay_within_their_budget() {
        let small = workspace_facts(&busy(2), "demo", &BTreeSet::new());
        assert_eq!(small["active_agents"].as_array().unwrap().len(), 2);
        assert!(small.get("omitted_agents").is_none());
        assert_eq!(
            small["active_agents"][0]["recent_activity"].as_array().unwrap().len(),
            6
        );
        let big = workspace_facts(&busy(40), "demo", &BTreeSet::new());
        let kept = big["active_agents"].as_array().unwrap().len() as u64;
        assert!(kept < 40 && kept > 0);
        assert_eq!(
            big["omitted_agents"].as_u64().unwrap() + kept,
            40,
            "every agent is kept or counted"
        );
        assert!(String::from_utf8_lossy(&py_json(&big)).chars().count() <= 7500);
        let none = workspace_facts(&source(), "demo", &BTreeSet::new());
        assert_eq!(none["active_agents"], json!([]));
    }

    #[test]
    fn a_run_says_where_it_stands() {
        let mut src = source();
        src.runs = vec![
            json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 1,
            "created_at": "2027-01-15T07:00:00+00:00"}),
        ];
        src.jobs = vec![
            json!({"id": "a", "run_id": "run-1", "stage": "implement", "status": "running", "cycle": 1, "harness": "claude",
                "machine": "host-a", "title": "Implement", "started_at": "2027-01-15T07:50:00+00:00"}),
            json!({"id": "b", "run_id": "run-1", "stage": "test", "status": "queued", "cycle": 1, "depends_on": ["a"]}),
            json!({"id": "c", "run_id": "run-1", "stage": "review", "status": "failed", "cycle": 0,
                "result": {"summary": "Reviewed exact tested head abcdef1234567. Missing a test"}}),
        ];
        src.transcript = vec![
            json!({"id": "x", "job_id": "a", "run_id": "run-1", "seq": 1, "kind": "tool",
            "tool": {"name": "Edit", "title": "src/lib.rs"}, "ts": 1_799_999_000.0}),
        ];
        let text = run_status_text(&src, &src.runs[0]);
        // The queued test job puts the task in its test stage, whose hint is the review.
        let expected = "**Implementing** · test · started 1h 0m ago\n\nWorking right now:\n- **Implement** — Claude on host-a, 10m: editing `src/lib.rs` (16m ago)\n\
Repair round 1: review asked for changes (Missing a test).\nQueued: 1 waiting on earlier steps.\n\
Next: an independent review of the exact tested commit.";
        assert_eq!(text, expected);
    }

    #[test]
    fn the_workspace_counts_tasks_agents_and_machines() {
        let mut src = busy(2);
        src.workers = vec![
            json!({"id": "w1", "last_seen": 1_799_999_990.0}),
            json!({"id": "w2", "last_seen": 1_799_990_000.0}),
        ];
        src.runs.push(json!({"id": "run-9", "project": "demo", "status": "blocked", "summary": "Needs a decision", "updated_at": "2027-01-15T07:30:00+00:00"}));
        src.settings.insert("paused".into(), json!(true));
        let text = workspace_status_text(&src, None, &BTreeSet::new());
        assert!(
            text.starts_with("**1 task in flight**, 2 agents working, 1 of 2 machines online · dispatch paused."),
            "{text}"
        );
        assert!(
            text.contains("\nNeeds you:\n- **Untitled task** — Needs a decision"),
            "{text}"
        );
        let hidden = workspace_status_text(&src, None, &BTreeSet::from(["demo".to_string()]));
        assert!(
            hidden.starts_with("**0 tasks in flight**, 2 agents working"),
            "{hidden}"
        );
    }

    #[test]
    fn job_views_name_how_to_resume_the_session() {
        let job = json!({"harness": "claude", "machine": "host-a"});
        let links = session_links(&job, Some(&json!("abc-123")), Some("https://claude.ai/code/x"));
        assert_eq!(
            links,
            json!({"machine": "host-a", "remote_url": "https://claude.ai/code/x", "app_url": "claude://resume?session=abc-123",
                   "resume_command": "claude --resume abc-123"})
        );
        assert_eq!(
            session_links(&job, Some(&json!("bad id")), None),
            json!({"machine": "host-a"})
        );
        assert_eq!(
            session_links(
                &json!({"harness": "claude", "evidence_only": true}),
                Some(&json!("abc")),
                None
            ),
            json!({"machine": null})
        );
        assert_eq!(
            session_links(&json!({"harness": "other"}), Some(&json!("abc")), None),
            json!({"machine": null})
        );
    }
}
