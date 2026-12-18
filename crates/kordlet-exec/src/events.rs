//! The canonical event vocabulary of an executor session.
//!
//! v1's nine entry kinds and six statuses (`swarmhub/live.py:15`, `docs/live.md`) plus the events of section 3.5:
//! `delta`, `usage`, `rate_limit`, `approval_request`, `child`. Every string that leaves this module has been
//! clipped on a bounded window and redacted through `kordlet-secrets`, so a driver that builds its entries here
//! cannot leak a planted secret by truncating in the middle of it (rule R6). The helpers are ports of
//! `swarmhub/adapters.py:685-887`: `clip`, `one_line`, `entry_id`, `usage_fields`, the tool titles and the open-tool
//! memory a stream mapper needs.

use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::task::{Context, Poll};

use kordlet_secrets::redact::redact_with;
use kordlet_types::{FailureCode, SessionStart};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

/// Bound of a text entry, in characters (`adapters.TEXT_CHARS`).
pub const TEXT_CHARS: usize = 16_000;
/// Bound of a turn's final result outside the planning stages: v1's `adapters.MAX_SUMMARY_CHARS` (24000) plus the one
/// character [`clip`] spends on its cut mark, so the first 24000 characters of a long answer survive whole.
pub const RESULT_CHARS: usize = 24_001;
/// Bound of a planning stage's final result (`plan`, `brainstorm`): v1's `final_limit` in `adapters.run_agent`, one
/// over the structured answer's bound (`brainstorm.MAX_RESPONSE_CHARS`, 80000). A plan of any size the worker accepts
/// arrives whole; a longer one arrives over that bound and is refused as a whole, never cut into a shorter document
/// that might still parse.
pub const PLAN_RESULT_CHARS: usize = 80_001;
/// Bound of a tool output (`adapters.OUTPUT_CHARS`).
pub const OUTPUT_CHARS: usize = 8_000;
/// Bound of a tool input (`adapters.INPUT_CHARS`).
pub const INPUT_CHARS: usize = 4_000;
/// Bound of a title (`adapters.TITLE_CHARS`).
pub const TITLE_CHARS: usize = 240;
/// Bound of a list in an entry (`adapters.LIST_ITEMS`).
pub const LIST_ITEMS: usize = 100;
/// Entries of the open-tool memory (`adapters._remember`).
pub const MEMORY_ENTRIES: usize = 512;
/// The longest entry id (`adapters.entry_id`).
pub const ENTRY_ID_CHARS: usize = 160;

/// The nine kinds of a transcript entry (`live.KINDS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Message,
    Reasoning,
    Tool,
    Todo,
    Command,
    User,
    System,
    Result,
    Error,
}

impl EntryKind {
    /// Every kind.
    pub const ALL: [EntryKind; 9] = [
        EntryKind::Message,
        EntryKind::Reasoning,
        EntryKind::Tool,
        EntryKind::Todo,
        EntryKind::Command,
        EntryKind::User,
        EntryKind::System,
        EntryKind::Result,
        EntryKind::Error,
    ];

    /// The wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            EntryKind::Message => "message",
            EntryKind::Reasoning => "reasoning",
            EntryKind::Tool => "tool",
            EntryKind::Todo => "todo",
            EntryKind::Command => "command",
            EntryKind::User => "user",
            EntryKind::System => "system",
            EntryKind::Result => "result",
            EntryKind::Error => "error",
        }
    }

    /// The kind of a wire name.
    pub fn parse(name: &str) -> Option<EntryKind> {
        EntryKind::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

/// The six statuses of a transcript entry (`live.normalize` accepts exactly these).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    Running,
    Ok,
    Error,
    Pending,
    Applied,
    Rejected,
}

impl EntryStatus {
    /// Every status.
    pub const ALL: [EntryStatus; 6] = [
        EntryStatus::Running,
        EntryStatus::Ok,
        EntryStatus::Error,
        EntryStatus::Pending,
        EntryStatus::Applied,
        EntryStatus::Rejected,
    ];

    /// The wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            EntryStatus::Running => "running",
            EntryStatus::Ok => "ok",
            EntryStatus::Error => "error",
            EntryStatus::Pending => "pending",
            EntryStatus::Applied => "applied",
            EntryStatus::Rejected => "rejected",
        }
    }
}

/// The tool a `tool` entry reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input: String,
}

/// A file a tool touched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    /// `add`, `update` or `delete`.
    pub change: String,
}

/// One item of a `todo` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoItem {
    pub text: String,
    pub done: bool,
}

/// One entry of a transcript, in v1's nine kinds and six statuses. Entries are upserted by `id`: a tool that later
/// completes is one entry whose `status` changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    /// Stable within the session; see [`entry_id`].
    pub id: String,
    pub kind: EntryKind,
    /// Seconds since the epoch, rounded to milliseconds.
    pub ts: f64,
    pub turn: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<EntryStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<TodoItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub usage: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The Remote Control URL of a `remote-control` entry that succeeded (v1 `_remote`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl TranscriptEntry {
    /// An entry with nothing but its identity.
    pub fn new(kind: EntryKind, id: impl Into<String>, ts: f64, turn: u32) -> Self {
        TranscriptEntry {
            id: id.into(),
            kind,
            ts: round_ms(ts),
            turn,
            status: None,
            text: None,
            output: None,
            tool: None,
            files: Vec::new(),
            items: Vec::new(),
            exit_code: None,
            usage: BTreeMap::new(),
            steer_id: None,
            session_id: None,
            url: None,
        }
    }

    /// The v1 wire shape (`_entry`: empty fields are left out).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Whether the entry has a valid id and kind-specific bounds: what a consumer such as the live feed accepts.
    pub fn is_valid(&self) -> bool {
        valid_entry_id(&self.id)
            && self.text.as_ref().is_none_or(|t| t.chars().count() <= TEXT_CHARS)
            && self.output.as_ref().is_none_or(|t| t.chars().count() <= OUTPUT_CHARS)
            && self.files.len() <= LIST_ITEMS
            && self.items.len() <= LIST_ITEMS
    }
}

/// An incremental piece of output of a message or a reasoning entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    /// The id of the entry the text belongs to.
    pub entry_id: String,
    pub kind: EntryKind,
    pub text: String,
}

/// A usage increment: numeric counters only (see [`usage_fields`]), and the billed cost when it is real.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageDelta {
    pub fields: BTreeMap<String, f64>,
}

/// A rate-limit signal of the provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateLimit {
    /// The window the provider names (`five_hour`, `weekly`, ...), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// `allowed`, `warning` or `rejected`, as the provider says.
    pub status: String,
    /// Fraction used, when the provider reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
    /// Seconds since the epoch when the window resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<f64>,
}

/// A request for a permission. A driver in parity mode declines every one and says so in the transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub request_id: String,
    pub tool: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input: String,
}

/// A child session (a subagent) started by the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildSession {
    pub session_id: String,
    /// The id of the tool entry that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry: Option<String>,
    pub title: String,
}

/// The bound of a stage's final result text: [`PLAN_RESULT_CHARS`] for `plan` and `brainstorm`, whose answer is a
/// structured document read whole, [`RESULT_CHARS`] for every other stage (v1 `adapters.run_agent`'s `final_limit`).
pub fn result_chars(stage: &str) -> usize {
    if matches!(stage, "plan" | "brainstorm") {
        PLAN_RESULT_CHARS
    } else {
        RESULT_CHARS
    }
}

/// The result of a turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnResult {
    /// The final text, clipped to [`result_chars`] of the session's stage.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub is_error: bool,
    pub turn: u32,
    pub usage: UsageDelta,
}

/// Everything an executor session emits.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ExecEvent {
    Entry(TranscriptEntry),
    Delta(Delta),
    Usage(UsageDelta),
    RateLimit(RateLimit),
    ApprovalRequest(PermissionRequest),
    Child(ChildSession),
    SessionStarted(SessionStart),
    Result(TurnResult),
    Failure(FailureCode),
    /// AGENT-KORDLET-01: the ids of Kordlet's notes the session never took (dropped at its end, refused, or held by a
    /// plan or review), so the worker gives back what they carried. Never shown.
    NotesDropped(Vec<String>),
    /// COMPUTER-USE-EVIDENCE-01: private tool image, consumed by the worker's existing evidence path only.
    /// Never serialize image bytes into the transcript, live feed or diagnostic output.
    #[serde(skip)]
    SessionScreenshot(SessionScreenshot),
}

/// A tool-returned image of a session granted computer use. Image validation and privacy processing belong to the
/// worker. An empty payload reports an invalid/oversized image so its skipped count remains accurate.
#[derive(Clone)]
pub struct SessionScreenshot {
    pub ts: f64,
    pub tool: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for SessionScreenshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionScreenshot")
            .field("ts", &self.ts)
            .field("tool", &self.tool)
            .field("mime_type", &self.mime_type)
            .field("byte_count", &self.bytes.len())
            .finish()
    }
}

/// The decoded image cap; granted sessions allow a bounded line large enough for its base64 representation.
pub const SESSION_SCREENSHOT_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const SESSION_SCREENSHOT_LINE_BYTES: usize = SESSION_SCREENSHOT_MAX_BYTES * 4 / 3 + 64 * 1024;

/// Whole words of a tool name that mark a computer-use or browser tool.
const SCREEN_TOOL_WORDS: [&str; 3] = ["browser", "computer", "screenshot"];

/// Whole words of a tool name that mark a tool that runs code or reads or makes files and images. Such a tool can
/// return any local image, so its result is never screen evidence, even inside a browser or computer-use server
/// (`playwright.browser_evaluate`, `mcp__Claude_Browser__javascript_tool`, Codex's `cua_repl.js`).
const NOT_SCREEN_TOOL_WORDS: [&str; 21] = [
    "eval",
    "evaluate",
    "exec",
    "execute",
    "repl",
    "js",
    "javascript",
    "script",
    "code",
    "shell",
    "bash",
    "python",
    "node",
    "terminal",
    "command",
    "file",
    "files",
    "upload",
    "download",
    "image",
    "imagegen",
];

/// Whether `tool` is a computer-use or browser tool whose images are screen evidence. The name is split into whole
/// words at every character that is not an ASCII letter or digit (so `__`, `.`, `/`, `-` and `_` all separate):
/// one word must be a screen word (`mcp__playwright__browser_take_screenshot`, `mcp__computer-use__app_screenshot`,
/// `mcp__claude-in-chrome__computer`) and none may mark a code-running or file tool. Substrings never count:
/// `mcp__retrieval__search` and `evaluate_script` are not screen tools, and neither are `eval`, `node_repl`, `exec` or
/// `exec_command`.
pub(crate) fn is_screen_tool(tool: &str) -> bool {
    let name = tool.to_ascii_lowercase();
    let words = || {
        name.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
    };
    words().any(|w| SCREEN_TOOL_WORDS.contains(&w)) && !words().any(|w| NOT_SCREEN_TOOL_WORDS.contains(&w))
}

/// Extracts inline image blocks only from a computer-use or browser tool's result ([`is_screen_tool`]). It never
/// follows a URL or reads a tool-supplied path. The grant check precedes traversal and decoding; ordinary sessions
/// collect nothing.
pub fn session_screenshots(content: &Value, ts: f64, tool: &str, granted: bool) -> Vec<ExecEvent> {
    if !granted || !is_screen_tool(tool) {
        return Vec::new();
    }
    fn visit(value: &Value, depth: usize, ts: f64, tool: &str, out: &mut Vec<ExecEvent>) {
        if depth > 4 || out.len() >= 64 {
            return;
        }
        if let Some(items) = value.as_array() {
            for item in items.iter().take(64) {
                visit(item, depth + 1, ts, tool, out);
            }
            return;
        }
        let Some(block) = value.as_object() else { return };
        if matches!(
            block.get("type").and_then(Value::as_str),
            Some("image" | "image_url" | "inputImage")
        ) {
            let source = block.get("source").unwrap_or(value);
            let mime = source
                .get("media_type")
                .or_else(|| source.get("mimeType"))
                .or_else(|| source.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            let encoded = source.get("data").and_then(Value::as_str);
            let url = block
                .get("url")
                .or_else(|| block.get("imageUrl"))
                .or_else(|| {
                    block
                        .get("image_url")
                        .and_then(|v| v.as_str().map(|_| v).or_else(|| v.get("url")))
                })
                .and_then(Value::as_str);
            let (mime, encoded) = if let Some(url) = url {
                url.strip_prefix("data:")
                    .and_then(|s| s.split_once(";base64,"))
                    .map_or((mime, None), |(m, b)| (m, Some(b)))
            } else {
                (mime, encoded)
            };
            let bytes = encoded
                .filter(|s| s.len() <= SESSION_SCREENSHOT_MAX_BYTES.div_ceil(3) * 4)
                .and_then(crate::omp::frames::base64_decode)
                .filter(|b| b.len() <= SESSION_SCREENSHOT_MAX_BYTES)
                .unwrap_or_default();
            out.push(ExecEvent::SessionScreenshot(SessionScreenshot {
                ts: round_ms(ts),
                tool: tool.to_string(),
                mime_type: match mime {
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif" => mime.to_string(),
                    _ => "application/octet-stream".into(),
                },
                bytes,
            }));
        } else if let Some(content) = block.get("content") {
            visit(content, depth + 1, ts, tool, out);
        }
    }
    let mut out = Vec::new();
    visit(content, 0, ts, tool, &mut out);
    out
}

impl ExecEvent {
    /// Whether this event ends a turn.
    pub fn is_terminal(&self) -> bool {
        matches!(self, ExecEvent::Result(_) | ExecEvent::Failure(_))
    }
}

/// A stream of executor events. It is bounded: a driver that outruns its consumer waits in [`ExecEventSender::send`].
pub struct ExecEventStream {
    rx: mpsc::Receiver<ExecEvent>,
}

/// The sending half of an [`ExecEventStream`].
#[derive(Clone)]
pub struct ExecEventSender {
    tx: mpsc::Sender<ExecEvent>,
}

impl ExecEventStream {
    /// A bounded channel of `capacity` events (at least one).
    pub fn channel(capacity: usize) -> (ExecEventSender, ExecEventStream) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (ExecEventSender { tx }, ExecEventStream { rx })
    }

    /// The next event, or `None` once every sender is gone and the buffer is drained.
    pub async fn recv(&mut self) -> Option<ExecEvent> {
        self.rx.recv().await
    }

    /// An event that is already buffered.
    pub fn try_recv(&mut self) -> Option<ExecEvent> {
        self.rx.try_recv().ok()
    }
}

impl futures_util::Stream for ExecEventStream {
    type Item = ExecEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<ExecEvent>> {
        self.rx.poll_recv(cx)
    }
}

impl ExecEventSender {
    /// Sends an event; `false` when the consumer is gone.
    pub async fn send(&self, event: ExecEvent) -> bool {
        self.tx.send(event).await.is_ok()
    }

    /// Sends without waiting; `false` when the buffer is full or the consumer is gone.
    pub fn try_send(&self, event: ExecEvent) -> bool {
        self.tx.try_send(event).is_ok()
    }
}

fn round_ms(ts: f64) -> f64 {
    if ts.is_finite() {
        (ts * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

/// The text of `value`, redacted on a bounded window and cut to `limit` characters (`adapters.clip`). The window is
/// redacted before it is cut, so a cut never splits a secret into a shape the patterns miss. `tail` keeps the end
/// (tool output) instead of the start.
pub fn clip(value: &str, limit: usize, secrets: &[&str], tail: bool) -> String {
    let window_chars = limit + 2048;
    let total = value.chars().count();
    let window: &str = if total <= window_chars {
        value
    } else if tail {
        let skip = total - window_chars;
        let at = value.char_indices().nth(skip).map_or(0, |(i, _)| i);
        &value[at..]
    } else {
        let at = value.char_indices().nth(window_chars).map_or(value.len(), |(i, _)| i);
        &value[..at]
    };
    let redacted = redact_with(window, secrets);
    let count = redacted.chars().count();
    if count <= limit {
        return redacted.into_owned();
    }
    let keep = limit.saturating_sub(1);
    if tail {
        let skip = count - keep;
        let at = redacted.char_indices().nth(skip).map_or(redacted.len(), |(i, _)| i);
        format!("…{}", &redacted[at..])
    } else {
        let at = redacted.char_indices().nth(keep).map_or(redacted.len(), |(i, _)| i);
        format!("{}…", &redacted[..at])
    }
}

/// How often a driver publishes the live text of one message or reasoning entry while `TokenDeltas` streams it: the
/// worker coalesces what it gets every 30 to 50 ms (`kordlet_worker::link::COALESCE`), so a piece waits little here.
pub const LIVE_DELTA_US: u64 = 25_000;

/// The text of one message or reasoning entry as its deltas arrive, and what of it was published.
#[derive(Debug, Default, Clone)]
pub struct LiveText {
    /// Everything received, at most [`TEXT_CHARS`] and 2048 more characters.
    pub acc: String,
    /// The redacted text of the safe prefix that was already published.
    pub published: String,
    /// When a piece was last published ([`Clock::continuous_us`](kordlet_types::Clock::continuous_us)).
    pub last_us: u64,
}

impl LiveText {
    /// Adds a delta, keeping the first [`TEXT_CHARS`] and 2048 characters (the entry's own bound and the window
    /// [`clip`] redacts in).
    pub fn push(&mut self, delta: &str) {
        let limit = TEXT_CHARS + 2048;
        self.acc.push_str(delta);
        if let Some((at, _)) = self.acc.char_indices().nth(limit) {
            self.acc.truncate(at);
        }
    }

    /// Whether `interval_us` passed since the last piece; when it did, the next piece is counted from `now_us`.
    pub fn due(&mut self, interval_us: u64, now_us: u64) -> bool {
        if now_us.saturating_sub(self.last_us) >= interval_us {
            self.last_us = now_us;
            true
        } else {
            false
        }
    }

    /// The piece that can be published now ([`live_piece`]).
    pub fn piece(&mut self, secrets: &[&str]) -> Option<String> {
        live_piece(&self.acc, &mut self.published, secrets)
    }
}

/// The piece of a growing text that can be published now: the redacted text up to a safe end ([`live_safe_end`]),
/// minus what was published before (`published`, updated). A secret split across two deltas is never published in two
/// harmless-looking halves: what is published was redacted whole, and a later match that would rewrite text already
/// published publishes nothing of that rewrite.
pub fn live_piece(acc: &str, published: &mut String, secrets: &[&str]) -> Option<String> {
    let safe = live_safe_end(acc, secrets);
    if safe == 0 {
        return None;
    }
    let red = clip(&acc[..safe], TEXT_CHARS, secrets, false);
    let piece = red.strip_prefix(published.as_str()).map(str::to_string);
    *published = red;
    piece.filter(|p| !p.is_empty())
}

/// Where a growing text can be cut for publishing: after its last whitespace (a token, a key or a URL is whole only
/// once something follows it), but before a private key block that has begun and not ended, and before a tail that
/// begins one of the session's explicit secrets (one that holds whitespace would otherwise be cut inside).
pub fn live_safe_end(acc: &str, secrets: &[&str]) -> usize {
    let mut safe = acc
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let text = &acc[..safe];
    let closed = text
        .rfind("-----END")
        .and_then(|end| text[end + 8..].find("-----").map(|close| end + 8 + close + 5))
        .unwrap_or(0);
    if let Some(open) = text[closed..].find("-----BEGIN") {
        safe = closed + open;
    }
    for secret in secrets.iter().filter(|s| s.chars().count() >= 6) {
        let text = &acc[..safe];
        let held = secret
            .char_indices()
            .map(|(i, _)| i)
            .skip(1)
            .filter(|&k| text.ends_with(&secret[..k]))
            .max();
        if let Some(k) = held {
            safe -= k;
        }
    }
    safe
}

/// [`clip`] for a value that may not be text: a string is used as it is, null is empty, anything else is its JSON.
pub fn clip_value(value: &Value, limit: usize, secrets: &[&str], tail: bool) -> String {
    match value {
        Value::String(s) => clip(s, limit, secrets, tail),
        Value::Null => String::new(),
        other => clip(&other.to_string(), limit, secrets, tail),
    }
}

/// The text on one line: whitespace runs become one space, then [`clip`] (`adapters.one_line`).
pub fn one_line(value: &str, secrets: &[&str], limit: usize) -> String {
    let head: String = value.chars().take(limit * 4).collect();
    let joined = head.split_whitespace().collect::<Vec<_>>().join(" ");
    clip(&joined, limit, secrets, false)
}

/// Whether `id` is a valid entry id: `[A-Za-z0-9_.:-]{1,160}`.
pub fn valid_entry_id(id: &str) -> bool {
    let n = id.chars().count();
    (1..=ENTRY_ID_CHARS).contains(&n) && id.chars().all(entry_id_char)
}

fn entry_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')
}

/// A stable entry id from a provider's id (`adapters.entry_id`): any other character becomes `_`, at most 160
/// characters. A string or an integer is accepted; anything else, and an empty result, is `None`.
pub fn entry_id(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        _ => return None,
    };
    entry_id_str(&text)
}

/// [`entry_id`] of a string.
pub fn entry_id_str(text: &str) -> Option<String> {
    let id: String = text
        .chars()
        .map(|c| if entry_id_char(c) { c } else { '_' })
        .take(ENTRY_ID_CHARS)
        .collect();
    (!id.is_empty()).then_some(id)
}

/// Numeric usage counters only (`adapters.usage_fields`): names of `[A-Za-z0-9_]{1,64}`, finite numbers in
/// `[0, 1e15)`, at most 16 of them; provider metadata stays out of the transcript. A billed `cost` is added as
/// `total_cost_usd` when it is finite and in `[0, 1e9)`.
pub fn usage_fields(value: &Value, cost: Option<f64>) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    if let Value::Object(map) = value {
        for (key, number) in map {
            if out.len() >= 16 {
                break;
            }
            let ok_key =
                (1..=64).contains(&key.chars().count()) && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if let (true, Value::Number(n)) = (ok_key, number)
                && let Some(f) = n.as_f64()
                && f.is_finite()
                && (0.0..1e15).contains(&f)
            {
                out.insert(key.clone(), f);
            }
        }
    }
    if let Some(c) = cost
        && c.is_finite()
        && (0.0..1e9).contains(&c)
    {
        out.insert("total_cost_usd".to_string(), c);
    }
    out
}

/// Adds two usage maps key by key (`adapters._sum_usage`).
pub fn sum_usage(total: &BTreeMap<String, f64>, turn: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut out = total.clone();
    for (key, value) in turn {
        *out.entry(key.clone()).or_insert(0.0) += value;
    }
    out
}

/// A map that forgets its oldest entry past a bound (`adapters._remember`).
#[derive(Debug, Clone)]
pub struct Memory<V> {
    map: BTreeMap<String, V>,
    order: VecDeque<String>,
    limit: usize,
}

impl<V> Memory<V> {
    /// An empty memory of at most `limit` entries.
    pub fn new(limit: usize) -> Self {
        Memory {
            map: BTreeMap::new(),
            order: VecDeque::new(),
            limit: limit.max(1),
        }
    }

    /// Stores `value`, making `key` the newest, and forgets the oldest entries past the bound.
    pub fn remember(&mut self, key: &str, value: V) {
        if self.map.insert(key.to_string(), value).is_some() {
            self.order.retain(|k| k != key);
        }
        self.order.push_back(key.to_string());
        while self.order.len() > self.limit {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }

    /// The value of `key`.
    pub fn get(&self, key: &str) -> Option<&V> {
        self.map.get(key)
    }

    /// Entries held.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether nothing is held.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Bounded per-session memory of a stream mapper (`adapters.transcript_state`): open tools, per-message block
/// counts, a serial for ids it has to make up, the turn number and the time stamped on new entries. The time is
/// set by the driver (`set_time`) so a mapper does not read a clock itself.
#[derive(Debug, Clone)]
pub struct TranscriptState {
    pub turn: u32,
    secrets: Vec<String>,
    cwd: Option<String>,
    pub tools: Memory<TranscriptEntry>,
    pub blocks: Memory<u32>,
    pub last_text: String,
    serial: u32,
    now: f64,
}

impl TranscriptState {
    /// A state for a session in `cwd`, redacting `secrets` (values of at least six characters) besides the patterns.
    pub fn new(secrets: &[String], cwd: Option<&str>, turn: u32) -> Self {
        TranscriptState {
            turn,
            secrets: secrets.to_vec(),
            cwd: cwd.map(str::to_string),
            tools: Memory::new(MEMORY_ENTRIES),
            blocks: Memory::new(MEMORY_ENTRIES),
            last_text: String::new(),
            serial: 0,
            now: 0.0,
        }
    }

    /// Sets the time stamped on entries made from now on, in seconds since the epoch.
    pub fn set_time(&mut self, now: f64) {
        self.now = now;
    }

    /// The explicit secrets, as the slice [`clip`] takes.
    pub fn secrets(&self) -> Vec<&str> {
        self.secrets.iter().map(String::as_str).collect()
    }

    /// [`clip`] with this state's secrets.
    pub fn clip(&self, value: &str, limit: usize, tail: bool) -> String {
        clip(value, limit, &self.secrets(), tail)
    }

    /// [`one_line`] with this state's secrets.
    pub fn one_line(&self, value: &str, limit: usize) -> String {
        one_line(value, &self.secrets(), limit)
    }

    /// A bare entry of this turn (`adapters._entry`).
    pub fn entry(&self, kind: EntryKind, id: &str) -> TranscriptEntry {
        TranscriptEntry::new(kind, id, self.now, self.turn)
    }

    /// An id for something the provider gave no id: `<prefix>-<turn>-<serial>`.
    pub fn serial(&mut self, prefix: &str) -> String {
        self.serial += 1;
        format!("{prefix}-{}-{}", self.turn, self.serial)
    }

    /// `path` relative to the session's directory when it lies inside it (`adapters._relative`).
    pub fn relative(&self, path: &str) -> String {
        if let Some(root) = &self.cwd {
            let trimmed = root.trim_end_matches(['/', '\\']);
            let sep = if root.contains('\\') { '\\' } else { '/' };
            if let Some(rest) = path.strip_prefix(&format!("{trimmed}{sep}")) {
                return rest.to_string();
            }
        }
        path.to_string()
    }

    /// The title of a tool call (`adapters._tool_title`).
    pub fn tool_title(&self, name: &str, payload: &Value) -> String {
        let mut value: Option<String> = None;
        match payload {
            Value::Object(map) => {
                let low = name.to_lowercase();
                let get = |k: &str| map.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
                if matches!(
                    low.as_str(),
                    "bash" | "shell" | "exec_command" | "local_shell" | "bashoutput"
                ) {
                    value = self.command_title(map.get("command").or_else(|| map.get("cmd")));
                } else if matches!(
                    name,
                    "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "NotebookRead"
                ) {
                    value = get("file_path")
                        .or_else(|| get("notebook_path"))
                        .or_else(|| get("path"))
                        .map(|p| self.relative(p));
                } else if matches!(low.as_str(), "grep" | "glob") {
                    value = get("pattern").map(str::to_string);
                } else if matches!(low.as_str(), "webfetch" | "websearch" | "web_search") {
                    value = get("url").or_else(|| get("query")).map(str::to_string);
                } else if matches!(name, "Task" | "Agent") {
                    value = get("description").or_else(|| get("subagent_type")).map(str::to_string);
                }
                if value.as_ref().is_none_or(|v| v.trim().is_empty()) {
                    value = map
                        .values()
                        .take(32)
                        .filter_map(Value::as_str)
                        .find(|s| {
                            let n = s.trim().chars().count();
                            n > 0 && s.chars().count() <= 200
                        })
                        .map(str::to_string);
                }
            }
            Value::String(s) => value = Some(s.clone()),
            _ => {}
        }
        let text = value.filter(|v| !v.is_empty()).unwrap_or_else(|| name.to_string());
        self.one_line(&text, TITLE_CHARS)
    }

    /// The title of a shell command: its script (see [`shell_title`]) without the plain `cd <dir> &&` prefixes agents
    /// put before it when they lead into the session's own directory, which say nothing the row needs. Prefixes that
    /// lead below it stay as one `cd` with the path relative to the directory, as file titles are; any other command
    /// is its script as it is. The input keeps the whole command, and the clients split what is left the same way
    /// (`splitCd` in `web/src/transcript/model.js`), showing the directory beside the command.
    pub fn command_title(&self, command: Option<&Value>) -> Option<String> {
        let script = shell_title(command)?;
        Some(self.without_own_cd(&script).unwrap_or(script))
    }

    fn without_own_cd(&self, script: &str) -> Option<String> {
        let root = self.cwd.as_deref()?.trim_end_matches('/');
        if root.is_empty() {
            return None;
        }
        let (dir, rest) = split_cd(script)?;
        let dir = dir.trim_end_matches('/');
        if dir == root {
            return Some(rest.to_string());
        }
        let below = dir.strip_prefix(root)?.strip_prefix('/')?.trim_start_matches('/');
        if below.chars().all(bare_dir_char) {
            Some(format!("cd {below} && {rest}"))
        } else if !below.contains('\'') {
            Some(format!("cd '{below}' && {rest}"))
        } else {
            None
        }
    }

    /// The entries of a changed-files list (`adapters._files`).
    pub fn files(&self, changes: &Value) -> Vec<FileChange> {
        let mut out = Vec::new();
        for change in changes.as_array().into_iter().flatten().take(LIST_ITEMS) {
            let Some(path) = change.get("path").and_then(Value::as_str) else {
                continue;
            };
            let kind = change.get("kind").or_else(|| change.get("change"));
            let kind = match kind {
                Some(Value::Object(o)) => o.get("type").and_then(Value::as_str),
                Some(Value::String(s)) => Some(s.as_str()),
                _ => None,
            };
            let kind = kind
                .filter(|k| matches!(*k, "add" | "update" | "delete"))
                .unwrap_or("update");
            out.push(FileChange {
                path: self.clip(&self.relative(path), 1000, false),
                change: kind.to_string(),
            });
        }
        out
    }

    /// The `tool` (or `todo`) entry of a tool call that starts (`adapters._tool_start`); the entry is remembered so
    /// [`TranscriptState::tool_finish`] can complete it.
    pub fn tool_start(&mut self, id: &str, name: &str, payload: &Value, status: EntryStatus) -> TranscriptEntry {
        let name = match self.one_line(name, 80) {
            n if n.is_empty() => "tool".to_string(),
            n => n,
        };
        let input = self.clip(&json_text(payload), INPUT_CHARS, false);
        let title = self.tool_title(&name, payload);
        let mut entry = self.entry(EntryKind::Tool, id);
        entry.status = Some(status);
        entry.tool = Some(ToolInfo {
            name: name.clone(),
            title,
            input,
        });
        if let Value::Object(map) = payload {
            let path = map
                .get("file_path")
                .or_else(|| map.get("notebook_path"))
                .and_then(Value::as_str);
            if let (true, Some(path)) = (
                matches!(name.as_str(), "Edit" | "Write" | "MultiEdit" | "NotebookEdit"),
                path,
            ) {
                let kind = if name == "Write" { "add" } else { "update" };
                entry.files = self.files(&serde_json::json!([{"path": path, "kind": kind}]));
            }
            if let Some(Value::Array(todos)) = map.get("todos") {
                entry.kind = EntryKind::Todo;
                entry.items = todos
                    .iter()
                    .take(LIST_ITEMS)
                    .filter_map(Value::as_object)
                    .map(|item| {
                        let text = item.get("content").or_else(|| item.get("text")).and_then(Value::as_str);
                        TodoItem {
                            text: self.one_line(text.unwrap_or(""), 500),
                            done: item.get("status").and_then(Value::as_str) == Some("completed")
                                || item.get("completed") == Some(&Value::Bool(true)),
                        }
                    })
                    .collect();
                let done = entry.items.iter().filter(|i| i.done).count();
                if let Some(tool) = entry.tool.as_mut() {
                    tool.title = format!("{done}/{} todos done", entry.items.len());
                }
            }
        }
        self.tools.remember(id, entry.clone());
        entry
    }

    /// The entry of a tool call that finishes (`adapters._tool_finish`): the remembered entry with its output and a
    /// status of `ok` or `error`. `detail_type` is the provider's `create` or `update` file detail, if any.
    pub fn tool_finish(&mut self, id: &str, output: &str, error: bool, detail_type: Option<&str>) -> TranscriptEntry {
        let mut entry = match self.tools.get(id) {
            Some(prior) => prior.clone(),
            None => {
                let mut e = self.entry(EntryKind::Tool, id);
                e.tool = Some(ToolInfo {
                    name: "tool".into(),
                    title: "tool".into(),
                    input: String::new(),
                });
                e
            }
        };
        entry.ts = round_ms(self.now);
        entry.status = Some(if error { EntryStatus::Error } else { EntryStatus::Ok });
        let text = self.clip(output, OUTPUT_CHARS, true);
        if !text.is_empty() {
            entry.output = Some(text);
        }
        if let Some(kind) = detail_type.filter(|k| matches!(*k, "create" | "update")) {
            let change = if kind == "create" { "add" } else { "update" };
            for file in &mut entry.files {
                file.change = change.to_string();
            }
        }
        self.tools.remember(id, entry.clone());
        entry
    }
}

/// A tool payload or result as text (`adapters._json_text`): a string as it is, anything else as JSON, bounded.
pub fn json_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_json(other).chars().take(INPUT_CHARS + 4096).collect(),
    }
}

/// Python's `json.dumps(value, ensure_ascii=False)`: the default separators `", "` and `": "`, which is how v1
/// writes the structured answer and tool inputs into texts the controller reads back.
pub fn py_json(value: &Value) -> String {
    fn write(out: &mut String, value: &Value) {
        match value {
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write(out, item);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                for (i, (key, item)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&Value::String(key.clone()).to_string());
                    out.push_str(": ");
                    write(out, item);
                }
                out.push('}');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    write(&mut out, value);
    out
}

/// The text of a tool result's content blocks (`adapters._result_text`).
pub fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Object(_) => result_text(&Value::Array(vec![content.clone()])),
        Value::Array(items) => items
            .iter()
            .take(64)
            .filter_map(|item| match item {
                Value::Object(o) if o.get("text").is_some_and(Value::is_string) => {
                    o.get("text").and_then(Value::as_str).map(str::to_string)
                }
                Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("image") => Some("[image]".into()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The script of a shell tool call (`adapters._shell_title`): Codex wraps commands as `/bin/zsh -lc '<script>'`,
/// and the script is what to show.
pub fn shell_title(command: Option<&Value>) -> Option<String> {
    let text = match command? {
        Value::Array(parts) => parts.iter().take(64).map(value_text).collect::<Vec<_>>().join(" "),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    let bounded: String = text.chars().take(8000).collect();
    match shell_split(&bounded) {
        Some(argv) if argv.len() == 3 => {
            let shell = argv[0].rsplit('/').next().unwrap_or("");
            if matches!(shell, "bash" | "zsh" | "sh") && matches!(argv[1].as_str(), "-lc" | "-c") {
                return Some(argv[2].clone());
            }
            Some(text)
        }
        _ => Some(text),
    }
}

/// Whether `c` may stand in a bare `cd` directory: not a blank, and nothing the shell would expand or read specially
/// (a quote, `$`, backquote, backslash, separator, redirection, paren, brace, glob, history or comment character).
fn bare_dir_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '\'' | '"'
                | '$'
                | '`'
                | '\\'
                | ';'
                | '&'
                | '|'
                | '<'
                | '>'
                | '('
                | ')'
                | '{'
                | '}'
                | '['
                | ']'
                | '*'
                | '?'
                | '!'
                | '#'
        )
}

/// One plain `cd <dir> &&` (or `cd <dir>;`) at the start of `text`: the directory word, unquoted, and what follows
/// the separator and its blanks. The word is bare (see [`bare_dir_char`]), single-quoted, or double-quoted with no
/// `$`, backquote, backslash or `!` inside.
fn cd_prefix(text: &str) -> Option<(&str, &str)> {
    let after = text.strip_prefix("cd")?;
    let word = after.trim_start_matches([' ', '\t']);
    if word.len() == after.len() {
        return None;
    }
    let (dir, rest) = match word.chars().next()? {
        '\'' => {
            let end = word[1..].find('\'')? + 1;
            (&word[1..end], &word[end + 1..])
        }
        '"' => {
            let end = word[1..].find(['"', '$', '`', '\\', '!'])? + 1;
            if !word[end..].starts_with('"') {
                return None;
            }
            (&word[1..end], &word[end + 1..])
        }
        _ => {
            let end = word.find(|c: char| !bare_dir_char(c)).unwrap_or(word.len());
            if end == 0 {
                return None;
            }
            (&word[..end], &word[end..])
        }
    };
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix("&&").or_else(|| rest.strip_prefix(';'))?;
    Some((dir, rest.trim_start()))
}

/// A shell script without the plain `cd <dir> &&` prefixes at its start, and the directory they lead to (a relative
/// `cd` after another is joined to it); `None` when there is no such prefix or nothing that reads as a command
/// follows it. A subshell, `pushd`, `cd -`, a `cd` with `||`, in a pipeline or to a computed path is no plain prefix.
/// The clients read titles by the same rules (`splitCd` in `web/src/transcript/model.js`).
pub fn split_cd(script: &str) -> Option<(String, &str)> {
    let mut rest = script.trim_start();
    let mut dir = String::new();
    while let Some((word, after)) = cd_prefix(rest) {
        if word.is_empty() || word.starts_with('-') {
            break;
        }
        dir = if dir.is_empty() || word.starts_with(['/', '~']) {
            word.to_string()
        } else {
            format!("{}/{word}", dir.trim_end_matches('/'))
        };
        rest = after;
    }
    if dir.is_empty() || rest.trim().is_empty() || rest.starts_with([';', '&', '|', ')']) {
        return None;
    }
    Some((dir, rest.trim_end()))
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `shlex.split` in POSIX mode; `None` for an unbalanced quote.
pub fn shell_split(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => cur.push(other),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            e @ ('"' | '\\') => cur.push(e),
                            other => {
                                cur.push('\\');
                                cur.push(other);
                            }
                        },
                        other => cur.push(other),
                    }
                }
            }
            '\\' => {
                in_word = true;
                cur.push(chars.next()?);
            }
            other => {
                in_word = true;
                cur.push(other);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Some(out)
}

/// A mapper from one provider's parsed stream event to transcript entries; the driver supplies it.
pub trait EventMapper {
    /// The entries of one parsed event. A malformed event yields none; the mapper never panics.
    fn entries(&self, event: &Map<String, Value>, state: &mut TranscriptState) -> Vec<TranscriptEntry>;
}

/// Maps one parsed event with `mapper` (`adapters.transcript_entries`): a value that is not an object yields no
/// entries, and a mapper that panics on a hostile event is contained, so the stream goes on.
pub fn transcript_entries(
    mapper: &dyn EventMapper,
    event: &Value,
    state: &mut TranscriptState,
) -> Vec<TranscriptEntry> {
    let Some(map) = event.as_object() else {
        return Vec::new();
    };
    let mut scratch = state.clone();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| mapper.entries(map, &mut scratch))) {
        Ok(entries) => {
            *state = scratch;
            entries
        }
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clip_redacts_before_it_cuts() {
        let key = format!("sk-{}", "a".repeat(40));
        let text = format!("{}{key}", "x".repeat(10));
        // A cut inside the key would leave "sk-aaa" under the pattern's length; redaction runs first.
        let out = clip(&text, 14, &[], false);
        assert!(!out.contains("sk-a"), "{out}");
        assert!(out.chars().count() <= 14);
    }

    #[test]
    fn clip_keeps_the_tail_and_counts_characters() {
        let out = clip("0123456789", 5, &[], true);
        assert_eq!(out, "…6789");
        assert_eq!(clip("ééééé", 3, &[], false), "éé…");
    }

    #[test]
    fn entry_ids_are_sanitised_and_bounded() {
        assert_eq!(entry_id(&json!("toolu 01/a")), Some("toolu_01_a".into()));
        assert_eq!(entry_id(&json!(7)), Some("7".into()));
        assert_eq!(entry_id(&json!(true)), None);
        assert_eq!(entry_id(&json!("")), None);
        assert_eq!(entry_id_str(&"a".repeat(300)).map(|s| s.len()), Some(160));
    }

    #[test]
    fn usage_fields_keep_numbers_only() {
        let value =
            json!({"input_tokens": 5, "bad key": 1, "flag": true, "text": "x", "neg": -1, "output_tokens": 2.5});
        let out = usage_fields(&value, Some(0.25));
        assert_eq!(out.len(), 3);
        assert_eq!(out["input_tokens"], 5.0);
        assert_eq!(out["total_cost_usd"], 0.25);
        assert!(!usage_fields(&value, Some(f64::NAN)).contains_key("total_cost_usd"));
    }

    #[test]
    fn tool_start_and_finish_make_one_upserted_entry() {
        let mut state = TranscriptState::new(&[], Some("/work/demo"), 1);
        state.set_time(10.0004);
        let start = state.tool_start(
            "t1",
            "Read",
            &json!({"file_path": "/work/demo/src/lib.rs"}),
            EntryStatus::Running,
        );
        assert_eq!(start.tool.as_ref().map(|t| t.title.as_str()), Some("src/lib.rs"));
        assert_eq!(start.ts, 10.0);
        let done = state.tool_finish("t1", "ok", false, None);
        assert_eq!(done.id, "t1");
        assert_eq!(done.status, Some(EntryStatus::Ok));
        assert_eq!(done.output.as_deref(), Some("ok"));
    }

    #[test]
    fn todo_payloads_become_todo_entries() {
        let mut state = TranscriptState::new(&[], None, 0);
        let e = state.tool_start(
            "t",
            "TodoWrite",
            &json!({"todos": [{"content": "a", "status": "completed"}, {"content": "b"}]}),
            EntryStatus::Running,
        );
        assert_eq!(e.kind, EntryKind::Todo);
        assert_eq!(e.tool.map(|t| t.title), Some("1/2 todos done".into()));
    }

    #[test]
    fn shell_titles_unwrap_the_login_shell() {
        let v = json!("/bin/zsh -lc 'cargo test -q'");
        assert_eq!(shell_title(Some(&v)).as_deref(), Some("cargo test -q"));
        assert_eq!(shell_title(Some(&json!(["ls", "-la"]))).as_deref(), Some("ls -la"));
        assert_eq!(shell_split("a 'b"), None);
    }

    #[test]
    fn split_cd_takes_only_plain_cd_prefixes() {
        let split = |s: &str| split_cd(s).map(|(dir, rest)| (dir, rest.to_string()));
        let some = |dir: &str, rest: &str| Some((dir.to_string(), rest.to_string()));
        assert_eq!(split("cd /w && cargo test"), some("/w", "cargo test"));
        assert_eq!(split("  cd /w;git status  "), some("/w", "git status"));
        assert_eq!(split("cd /w&&ls"), some("/w", "ls"));
        assert_eq!(split("cd /w/ && cd a && cd b && make"), some("/w/a/b", "make"));
        assert_eq!(split("cd /a && cd /b && make"), some("/b", "make"));
        assert_eq!(split("cd \"/my dir\" && ls"), some("/my dir", "ls"));
        assert_eq!(split("cd '/x $y' && ls"), some("/x $y", "ls"));
        assert_eq!(split("cd ~/src && make"), some("~/src", "make"));
        assert_eq!(split("cd /w && make || echo failed"), some("/w", "make || echo failed"));
        assert_eq!(split("cd /w && cd - && make"), some("/w", "cd - && make"));
        for kept in [
            "cargo test",
            "(cd /w && make)",
            "pushd /w && make",
            "cd - && make",
            "cd -P /w && make",
            "cd $HOME && ls",
            "cd \"$DIR\" && ls",
            "cd `pwd` && ls",
            "cd ~/x* && ls",
            "cd /a/{b,c} && ls",
            "cd /a\\ b && ls",
            "cd /w || exit 1; make",
            "cd /w | cat",
            "cd /w & make",
            "cd /w 2>/dev/null && make",
            "ls && cd /w && make",
            "cd /w",
            "cd /w && ",
            "cd /w && && make",
            "cd /w ; ; make",
            "cd '' && ls",
            "cd && ls",
            "cdx /w && ls",
            "cd 'open && ls",
        ] {
            assert_eq!(split(kept), None, "{kept}");
        }
    }

    #[test]
    fn a_shell_title_drops_a_cd_into_the_session_directory_only() {
        let state = TranscriptState::new(&[], Some("/work/demo/"), 0);
        let title = |command: &str| state.tool_title("Bash", &json!({"command": command, "description": "Run it"}));
        assert_eq!(
            title("cd /work/demo && cargo test --workspace"),
            "cargo test --workspace"
        );
        assert_eq!(title("cd /work/demo/; git status"), "git status");
        assert_eq!(title("cd /tmp && cd /work/demo && make"), "make");
        assert_eq!(
            title("cd /work/demo && cargo build\ncargo test"),
            "cargo build cargo test"
        );
        assert_eq!(
            title("cd /work/demo/crates/x && cargo test"),
            "cd crates/x && cargo test"
        );
        assert_eq!(title("cd /work/demo && cd crates && make"), "cd crates && make");
        assert_eq!(title("cd \"/work/demo/my dir\" && ls"), "cd 'my dir' && ls");
        assert_eq!(title("cd /work/demo//x && ls"), "cd x && ls");
        for kept in [
            "cd /elsewhere && rm -rf build",
            "cd /work/demo-2 && make",
            "cd /work && make",
            "(cd /work/demo && make)",
            "cd /work/demo || exit 1; make",
            "cd /work/demo",
            "cd \"/work/demo/it's\" && ls",
        ] {
            assert_eq!(title(kept), kept, "{kept}");
        }
        let codex = json!({"cmd": "/bin/zsh -lc 'cd /work/demo && npm test'"});
        assert_eq!(state.tool_title("exec_command", &codex), "npm test");
        let elsewhere = TranscriptState::new(&[], None, 0);
        let command = json!({"command": "cd /work/demo && make"});
        assert_eq!(
            elsewhere.tool_title("Bash", &command),
            "cd /work/demo && make",
            "no directory, no change"
        );
        let root = TranscriptState::new(&[], Some("/"), 0);
        assert_eq!(root.tool_title("Bash", &json!({"command": "cd / && ls"})), "cd / && ls");
    }

    struct Panics;
    impl EventMapper for Panics {
        fn entries(&self, _: &Map<String, Value>, _: &mut TranscriptState) -> Vec<TranscriptEntry> {
            panic!("hostile event");
        }
    }

    #[test]
    fn a_panicking_mapper_is_contained() {
        let mut state = TranscriptState::new(&[], None, 0);
        assert!(transcript_entries(&Panics, &json!({"type": "x"}), &mut state).is_empty());
        assert!(transcript_entries(&Panics, &json!([1]), &mut state).is_empty());
    }

    #[test]
    fn entries_serialise_to_the_v1_shape() {
        let mut e = TranscriptEntry::new(EntryKind::Message, "m1", 1.5, 2);
        e.text = Some("hi".into());
        assert_eq!(
            e.to_json(),
            json!({"id": "m1", "kind": "message", "ts": 1.5, "turn": 2, "text": "hi"})
        );
        assert!(e.is_valid());
    }

    #[test]
    fn structured_answers_are_written_with_pythons_separators() {
        let value = json!({"approved": true, "summary": "a, b: c", "tasks": [1, {"k": null}]});
        assert_eq!(
            py_json(&value),
            "{\"approved\": true, \"summary\": \"a, b: c\", \"tasks\": [1, {\"k\": null}]}"
        );
    }

    #[test]
    fn the_stream_is_bounded_and_ends() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let (tx, mut rx) = ExecEventStream::channel(1);
            assert!(tx.try_send(ExecEvent::Failure(FailureCode::unclassified())));
            assert!(!tx.try_send(ExecEvent::Failure(FailureCode::unclassified())));
            assert!(rx.recv().await.is_some_and(|e| e.is_terminal()));
            drop(tx);
            assert!(rx.recv().await.is_none());
        });
    }

    // P5-06: a live text is published in redacted pieces cut after whitespace; a secret split across deltas, a private
    // key block not yet ended, and an explicit secret that holds a space are never published in part.
    #[test]
    fn live_text_is_published_in_whole_redacted_pieces() {
        let secret = "open sesame 42";
        let mut live = LiveText::default();
        let mut out = String::new();
        let feed = |live: &mut LiveText, delta: &str, out: &mut String| {
            live.push(delta);
            if let Some(piece) = live.piece(&[secret]) {
                out.push_str(&piece);
            }
        };
        for delta in [
            "Hello wor",
            "ld, the key is sk-ant-abc",
            "defghijklmnopqrstuvw and ",
            "the rest",
        ] {
            feed(&mut live, delta, &mut out);
            assert!(!out.contains("sk-ant"), "{out}");
        }
        assert!(out.starts_with("Hello world, the key is [redacted] and "), "{out}");
        assert!(!out.contains("rest"), "the last word waits for what follows it");
        // An explicit secret with a space is held back until it is whole, then published redacted.
        for delta in ["say open ", "sesame 42 now "] {
            feed(&mut live, delta, &mut out);
            assert!(!out.contains("open "), "{out}");
        }
        assert!(out.ends_with("say [redacted] now "), "{out}");
        // A private key block is held back until its end line.
        let mut pem = LiveText::default();
        let mut shown = String::new();
        for delta in [
            "key:\n-----BEGIN PRIVATE KEY-----\n",
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n",
            "-----END PRIVATE KEY-----\n done ",
        ] {
            feed(&mut pem, delta, &mut shown);
            assert!(!shown.contains("MIIEvQ"), "{shown}");
        }
        assert!(shown.contains("done"), "{shown}");
        let mut live = LiveText::default();
        assert!(live.due(LIVE_DELTA_US, 1_000_000));
        assert!(!live.due(LIVE_DELTA_US, 1_010_000));
        assert!(live.due(LIVE_DELTA_US, 1_025_000));
    }
}

#[cfg(test)]
mod session_screenshot_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_screenshots_stay_private_and_use_only_tool_image_blocks() {
        let blocks = json!([
            {"type":"image","data":"c2Vzc2lvbi1pbWFnZQ==","mimeType":"image/png"},
            {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,aGk="}},
            {"type":"text","text":"image"}
        ]);
        assert!(session_screenshots(&blocks, 2.0, "browser", false).is_empty());
        assert!(session_screenshots(&blocks, 2.0, "imagegen", true).is_empty());
        assert!(session_screenshots(&blocks, 2.0, "functions.exec", true).is_empty());
        let out = session_screenshots(&blocks, 2.0, "browser", true);
        assert_eq!(out.len(), 2);
        let ExecEvent::SessionScreenshot(first) = &out[0] else {
            panic!("image expected")
        };
        assert_eq!(first.bytes, b"session-image");
        assert!(!format!("{:?}", out[0]).contains("session-image"));
        assert!(
            serde_json::to_value(&out[0]).is_err(),
            "private events cannot enter a transcript"
        );
        let ExecEvent::SessionScreenshot(second) = &out[1] else {
            panic!("image expected")
        };
        assert_eq!(second.bytes, b"hi");
        assert_eq!(second.mime_type, "image/jpeg");
    }

    fn image() -> Value {
        json!([{"type":"image","data":"c2Vzc2lvbi1pbWFnZQ==","mimeType":"image/png"}])
    }

    fn collected(tool: &str) -> usize {
        session_screenshots(&image(), 1.0, tool, true).len()
    }

    #[test]
    fn session_screenshots_ignore_eval_tools() {
        for tool in [
            "eval",
            "evaluate_script",
            "mcp__chrome-devtools__evaluate_script",
            "playwright.browser_evaluate",
            "mcp__playwright__browser_run_code",
        ] {
            assert_eq!(collected(tool), 0, "{tool}");
        }
    }

    #[test]
    fn session_screenshots_ignore_node_repl_tools() {
        // Codex's browser and unified computer-use plugins run JavaScript in a Node REPL (`node_repl`, `cua_repl`)
        // that can return any local image; their results are not screen evidence.
        for tool in [
            "node_repl",
            "node_repl.js",
            "cua_repl.js",
            "mcp__node_repl__js",
            "mcp__cua_repl__js",
            "mcp__node_repl_js",
        ] {
            assert_eq!(collected(tool), 0, "{tool}");
        }
    }

    #[test]
    fn session_screenshots_ignore_exec_tools() {
        for tool in [
            "exec",
            "functions.exec",
            "mcp__code_mode__exec",
            "exec_command",
            "functions.exec_command",
            "shell",
            "bash",
        ] {
            assert_eq!(collected(tool), 0, "{tool}");
        }
    }

    #[test]
    fn session_screenshots_ignore_names_that_only_contain_a_screen_word() {
        for tool in [
            "mcp__retrieval__search",
            "evaluate_report",
            "mcp__screenshotter__read",
            "mcp__browser__upload_image",
            "mcp__browser__read_file",
            "imagegen",
        ] {
            assert_eq!(collected(tool), 0, "{tool}");
        }
    }

    #[test]
    fn session_screenshots_keep_each_drivers_screen_tools() {
        for tool in [
            "browser",
            "computer",
            // Claude Code's MCP servers (its browser servers are in tests/p2_05_claude.rs).
            "mcp__computer__screenshot",
            "mcp__computer-use__computer_batch",
            "mcp__computer-use__app_screenshot",
            // Codex: an MCP browser server's tools, named `server.tool`.
            "playwright.browser_screenshot",
            "playwright.browser_take_screenshot",
            "chrome-devtools.take_screenshot",
            // omp: MCP tools are named `mcp__<server>_<tool>`.
            "mcp__playwright_browser_take_screenshot",
            "mcp__playwright__browser_take_screenshot",
        ] {
            assert_eq!(collected(tool), 1, "{tool}");
        }
    }

    #[test]
    fn session_screenshots_count_invalid_and_oversized_inline_images_without_reading_urls() {
        let too_large = "A".repeat(SESSION_SCREENSHOT_MAX_BYTES.div_ceil(3) * 4 + 4);
        let out = session_screenshots(
            &json!([
                {"type":"image","data":too_large},
                {"type":"image","data":"bad$$"},
                {"type":"image_url","image_url":{"url":"https://example.invalid/private.png"}}
            ]),
            1.0,
            "computer",
            true,
        );
        assert_eq!(out.len(), 3);
        assert!(
            out.iter()
                .all(|e| matches!(e, ExecEvent::SessionScreenshot(i) if i.bytes.is_empty()))
        );
    }
}
