//! The oh-my-pi driver: one supervised `omp --mode rpc` process per session (`BUILD_PLAN` P9-04).
//!
//! # Shape
//!
//! As the Claude Code driver: [`OmpRpc::start`] checks what it can without a model call, then a supervisor thread
//! runs the process through a [`Runner`] and feeds every output line to the session [`Core`], which holds all of the
//! session's state. The prompt is the first command on the agent's standard input; a steer goes into the running turn
//! with `steer` (or `abort_and_prompt` when it interrupts), and a steer that waits past the turn's end starts the next
//! turn with `prompt`. When a turn ends and nothing waits, standard input is closed and omp exits.
//!
//! # Approvals
//!
//! An enrollment says where the agent's approvals happen ([`Approvals`]). With [`Approvals::Kordlet`] a dialog the
//! agent puts on the wire (`extension_ui_request` `confirm` or `select`) is declined and shown to the owner as an
//! approval request, as every permission prompt Kordlet cannot classify is. With [`Approvals::External`] (Swifty) the
//! agent runs its extensions headless and asks through its own channel: Kordlet never answers a dialog on the owner's
//! behalf, opens no approval, records none, and says nothing about whether one happened. A dialog that reaches it
//! anyway is left unanswered; the session's time limit bounds the wait.
//!
//! # Screen control
//!
//! omp drives a browser and the desktop from its `eval` tool, each behind a setting (`browser.enabled`,
//! `computer.enabled`). A session not granted computer use writes a settings overlay that turns both off into a
//! private directory of the session (0700, the file 0600) and starts omp with `--config=<overlay>`, which omp lays
//! over every other settings layer for that run; the directory is removed when the session ends. An overlay that
//! cannot be written fails the session before omp starts.
//!
//! # Subagents
//!
//! omp's own subagents run from its `task` tool. A writing stage whose step may not use them gets the overlay setting
//! that turns them off (`frames::SUBAGENTS_OFF`, written with the screen-off settings into the same private file); a
//! read-only stage lists its tools without `task` and its transcript says so when the step allows subagents.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_net::LiveGrant;
use kordlet_proc::EnvSpec;
use kordlet_proc::run::{
    BoundedCommand, CancelToken, RunError, RunResult, Runner, StdinSpec, StdinWriter, Stream, StreamCaps, SystemRunner,
    WindowMode,
};
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_types::{BoxFut, Clock, Entropy, FailureClass, FailureCode, Known};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use super::frames::{self, ArgvSpec, Chunks};
use crate::attest::{AttestProbe, Attestation};
use crate::claude::argv::session_mode;
use crate::claude::stream::{
    DEFAULT_DEADLINE, Emitter, FailureFacts, Finished, LineSink, SandboxLaunch, code, exit_ok, failure_for, lock,
    native_launcher, wrap_sandbox,
};
use crate::contract::{
    Close, Delivery, DeliveryAck, Executor, InstanceView, InterruptMode, Readiness, Refusal, SandboxMode,
    SessionHandle, SessionRecord, SessionSpec, TurnInput, default_readiness,
};
use crate::events::{
    Delta, EntryKind, EntryStatus, ExecEvent, ExecEventSender, ExecEventStream, LIVE_DELTA_US, LiveText,
    PermissionRequest, TEXT_CHARS, TranscriptState, TurnResult, UsageDelta, clip, result_chars, sum_usage,
};
use crate::failure_map::{DriverSignal, FailureMap, V1FailureMap, diagnose};
use crate::probe::{self, Env, ProbeRunner};
use crate::registry::{Approvals, ExecutorConfig, ProviderSpec, Registry, omp};
use crate::session_links::valid_session_id;
use crate::steer::{Lead, Offer, STEERABLE_STAGES, Steer, Steering, steer_entry};
use crate::usage::UsageReport;

/// Less than this and a waiting steer does not start a new turn.
const MIN_TURN_SECONDS: f64 = 30.0;

/// What the configuration and the environment give the driver.
#[derive(Clone)]
pub struct OmpOptions {
    pub config: ExecutorConfig,
    pub env: Env,
    /// Runs `--version`; never a model.
    pub probes: Arc<dyn ProbeRunner + Send + Sync>,
    pub runner: Arc<dyn Runner>,
    pub layer: SandboxLayer,
    pub sandbox: Option<SandboxLaunch>,
    pub child_env: EnvSpec,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<Mutex<Box<dyn Entropy>>>,
    /// Where each session's private directory for its screen-off settings overlay is made (the system's temporary
    /// directory by default).
    pub scratch: PathBuf,
}

impl OmpOptions {
    /// Options with the running system's binary lookup, process runner, clock and entropy.
    pub fn system(config: ExecutorConfig, layer: SandboxLayer, sandbox: Option<SandboxLaunch>) -> Self {
        OmpOptions {
            config,
            env: Env::current(),
            probes: Arc::new(probe::ProcRunner::default()),
            runner: Arc::new(SystemRunner),
            layer,
            sandbox,
            child_env: EnvSpec::InheritStripped,
            clock: Arc::new(kordlet_proc::clock::SystemClock),
            entropy: Arc::new(Mutex::new(Box::new(kordlet_secrets::sign::OsEntropy))),
            scratch: std::env::temp_dir(),
        }
    }
}

/// A session's private directory, removed with everything in it when it is dropped.
struct PrivateDir(PathBuf);

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes `overlay` (`frames::screen_off_overlay`) into a new private directory under `scratch`: the directory 0700,
/// the file 0600. Returns the directory, which removes itself when dropped, and the file.
fn write_overlay(
    scratch: &Path,
    entropy: &Mutex<Box<dyn Entropy>>,
    overlay: &str,
) -> std::io::Result<(PrivateDir, PathBuf)> {
    let mut name = [0u8; 12];
    lock(entropy).fill(&mut name);
    let path = scratch.join(format!("kordlet-omp-{}", hex::encode(name)));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&path)?;
    let dir = PrivateDir(path);
    let file = dir.0.join("screen-off.yml");
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    open.open(&file).and_then(|mut f| f.write_all(overlay.as_bytes()))?;
    Ok((dir, file))
}

/// The mutable state of one session.
struct Core {
    computer_use: bool,
    stage: String,
    secrets: Vec<String>,
    clock: Arc<dyn Clock>,
    deadline_us: u64,
    approvals: Approvals,
    steering: Steering,
    ts: TranscriptState,
    out: Vec<ExecEvent>,
    writer: Option<StdinWriter>,
    feed_closed: bool,
    cancel: CancelToken,
    next_id: u64,
    chunks: Chunks,
    session_id: Option<String>,
    started_sent: bool,
    start: kordlet_types::SessionStart,
    in_turn: bool,
    ended: bool,
    owner_cancelled: bool,
    finished: bool,
    failed: bool,
    final_text: String,
    message_entry: Option<String>,
    usage: BTreeMap<String, f64>,
    total_usage: BTreeMap<String, f64>,
    diagnostic: Option<(String, String)>,
    stderr_diagnostic: Option<(String, String)>,
    /// An `abort_and_prompt` was written: the aborted run's end starts the replacement turn, not the session's end.
    replacing: bool,
    /// `TokenDeltas`: the message's text and thinking are published as they are written; off, no delta is.
    token_deltas: bool,
    /// The live text of the entries being written ([`LiveEntries`]).
    live: LiveEntries,
    /// IDEAS-01: why this session runs without the subagents its step allows; told once, after the session starts.
    subagents_note: Option<String>,
}

/// The most entries whose live text is kept at once; the oldest goes first, for good.
const LIVE_ENTRIES: usize = 8;
/// The most evicted entries remembered; entry ids are serial, so one forgotten here is long finished.
const EVICTED_ENTRIES: usize = 256;

/// The live text of the entries being written, by entry id ([`LiveText`]: whole redacted pieces up to a safe end).
/// At most [`LIVE_ENTRIES`] are kept; the oldest beyond them is dropped for good, as the Claude driver drops a writer:
/// its later deltas would restart its text mid-way, so nothing more of it is published (its whole text arrives as its
/// entry).
#[derive(Debug, Default)]
struct LiveEntries {
    live: Vec<(String, LiveText)>,
    evicted: Vec<String>,
}

impl LiveEntries {
    /// The live text of `id`, made on its first delta; `None` once it was evicted.
    fn get(&mut self, id: &str) -> Option<&mut LiveText> {
        if self.evicted.iter().any(|k| k == id) {
            return None;
        }
        let slot = match self.live.iter().position(|(k, _)| k == id) {
            Some(slot) => slot,
            None => {
                if self.live.len() >= LIVE_ENTRIES {
                    let (gone, _) = self.live.remove(0);
                    if self.evicted.len() >= EVICTED_ENTRIES {
                        self.evicted.remove(0);
                    }
                    self.evicted.push(gone);
                }
                self.live.push((id.to_string(), LiveText::default()));
                self.live.len() - 1
            }
        };
        Some(&mut self.live[slot].1)
    }

    /// The entries became whole: their live text, and their eviction, are forgotten.
    fn end(&mut self, ids: &[&str]) {
        self.live.retain(|(k, _)| !ids.contains(&k.as_str()));
        self.evicted.retain(|k| !ids.contains(&k.as_str()));
    }
}

fn secs(us: i64) -> f64 {
    us as f64 / 1e6
}

impl Core {
    fn now(&self) -> f64 {
        secs(self.clock.now().0)
    }

    fn remaining_s(&self) -> f64 {
        (self.deadline_us as f64 - self.clock.continuous_us() as f64) / 1e6
    }

    fn refs(&self) -> Vec<String> {
        self.secrets.clone()
    }

    fn take_events(&mut self) -> Vec<ExecEvent> {
        let mut out = std::mem::take(&mut self.out);
        let dropped = self.steering.take_dropped();
        if !dropped.is_empty() {
            out.push(ExecEvent::NotesDropped(dropped));
        }
        out
    }

    fn id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("kordlet-{prefix}-{}", self.next_id)
    }

    fn ensure_started(&mut self) {
        if !self.started_sent {
            self.started_sent = true;
            self.out.push(ExecEvent::SessionStarted(self.start.clone()));
            if let Some(note) = self.subagents_note.take() {
                self.system_entry("subagents", EntryStatus::Ok, &note);
            }
        }
    }

    fn system_entry(&mut self, id: &str, status: EntryStatus, text: &str) {
        let now = self.now();
        self.ts.set_time(now);
        let mut entry = self.ts.entry(EntryKind::System, id);
        entry.status = Some(status);
        entry.text = Some(self.ts.clip(text, TEXT_CHARS, false));
        self.out.push(ExecEvent::Entry(entry));
    }

    fn write(&mut self, line: &str) -> bool {
        match &self.writer {
            Some(w) if !self.feed_closed => w.write_line(line).is_ok(),
            _ => false,
        }
    }

    fn close_feed(&mut self) {
        if let Some(w) = &self.writer
            && !self.feed_closed
        {
            w.close();
        }
        self.feed_closed = true;
    }

    fn reject_batch(&mut self, batch: &[Steer], reason: &str) {
        let now = self.now();
        let secrets = self.refs();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        for e in self.steering.reject(batch, reason, now, &refs) {
            self.out.push(ExecEvent::Entry(e));
        }
    }

    fn ack(&mut self, batch: &[Steer]) {
        let now = self.now();
        let secrets = self.refs();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let (turn, entries) = self.steering.ack(batch, now, &refs);
        self.ts.turn = turn;
        for e in entries {
            self.out.push(ExecEvent::Entry(e));
        }
    }

    /// Folds the finished turn into the totals.
    fn new_turn(&mut self) {
        self.total_usage = sum_usage(&self.total_usage, &self.usage);
        self.usage.clear();
        self.final_text.clear();
        self.finished = false;
        self.failed = false;
        self.diagnostic = None;
    }

    /// Delivers the waiting steers into the running turn.
    fn try_deliver(&mut self) {
        if !self.in_turn || self.feed_closed || self.steering.queued().is_empty() {
            return;
        }
        let interrupt = self.steering.interrupt();
        let batch = self.steering.take();
        let lead = if interrupt { Lead::Interrupted } else { Lead::Live };
        let text = self.steering.prompt(&batch, lead);
        let id = self.id("steer");
        let line = if interrupt {
            frames::abort_and_prompt(&id, &text)
        } else {
            frames::steer(&id, &text)
        };
        if self.write(&line) {
            self.replacing = self.replacing || interrupt;
            self.ack(&batch);
        } else {
            self.reject_batch(&batch, "the agent session is no longer accepting messages");
        }
    }

    /// A turn ended: a waiting steer starts the next one, else the session ends.
    fn settle(&mut self) {
        self.in_turn = false;
        let batch = self.steering.take();
        if !batch.is_empty() {
            let reason = if !self.finished || self.failed {
                Some("the agent turn did not finish successfully")
            } else if self.remaining_s() < MIN_TURN_SECONDS {
                Some("not enough job time remains for another turn")
            } else {
                None
            };
            if let Some(reason) = reason {
                self.reject_batch(&batch, reason);
            } else {
                let text = self.steering.prompt(&batch, Lead::Queued);
                let id = self.id("prompt");
                if self.write(&frames::prompt(&id, &text)) {
                    self.ack(&batch);
                    self.new_turn();
                    self.in_turn = true;
                    return;
                }
                self.reject_batch(&batch, "the agent session is no longer accepting messages");
            }
        }
        self.close_feed();
        self.cancel.terminal();
    }

    /// A dialog the agent puts on the wire.
    fn dialog(&mut self, frame: &serde_json::Map<String, Value>) {
        let Some(request_id) = frame.get("id").and_then(Value::as_str).map(str::to_string) else {
            return;
        };
        let method = frame.get("method").and_then(Value::as_str).unwrap_or_default();
        match method {
            "confirm" | "select" => match self.approvals {
                Approvals::External => {
                    // The agent's own channel decides: nothing is answered, recorded or said here, not even that a
                    // dialog arrived. The session's time limit bounds the wait.
                }
                Approvals::Kordlet => {
                    let line = if method == "confirm" {
                        frames::ui_confirm(&request_id, false)
                    } else {
                        frames::ui_cancelled(&request_id)
                    };
                    self.write(&line);
                    let text = [frame.get("title"), frame.get("message")]
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(": ");
                    let title = format!("Declined: {}", self.ts.one_line(&text, 200));
                    let rid = crate::events::entry_id_str(&request_id).unwrap_or_else(|| "request".into());
                    self.out.push(ExecEvent::ApprovalRequest(PermissionRequest {
                        request_id: rid.clone(),
                        tool: "omp".into(),
                        title: title.clone(),
                        input: String::new(),
                    }));
                    self.system_entry(&format!("approval-{rid}"), EntryStatus::Ok, &title);
                }
            },
            "input" | "editor" => {
                self.write(&frames::ui_cancelled(&request_id));
            }
            _ => {} // fire-and-forget: status, widgets, notifications
        }
    }

    /// One line of the agent's standard output.
    fn on_stdout(&mut self, line: &str) {
        let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(line) else {
            return;
        };
        self.frame(&frame);
    }

    fn frame(&mut self, frame: &serde_json::Map<String, Value>) {
        let now = self.now();
        self.ts.set_time(now);
        self.ensure_started();
        let kind = frame.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "response" => self.response(frame),
            "session_info_update" => {
                if let Some(id) = frame.get("sessionId").and_then(Value::as_str)
                    && valid_session_id(id)
                {
                    self.session_id = Some(id.to_string());
                }
            }
            "agent_start" => {
                self.in_turn = true;
                self.try_deliver();
            }
            "message_start" => {
                if frame.get("message").is_some_and(frames::is_assistant) {
                    self.message_entry = Some(self.ts.serial("message"));
                }
            }
            "message_update" => self.update(frame),
            "message_end" => {
                if let Some(message) = frame.get("message").filter(|m| frames::is_assistant(m)) {
                    self.message_end(message);
                }
            }
            "tool_execution_start" => {
                let id = frame.get("toolCallId").and_then(Value::as_str).unwrap_or("tool");
                let name = frame.get("toolName").and_then(Value::as_str).unwrap_or("tool");
                let args = frame.get("args").cloned().unwrap_or(Value::Null);
                let entry = self.ts.tool_start(id, name, &args, EntryStatus::Running);
                self.out.push(ExecEvent::Entry(entry));
            }
            "tool_execution_end" => {
                let id = frame.get("toolCallId").and_then(Value::as_str).unwrap_or("tool");
                let tool = self
                    .ts
                    .tools
                    .get(id)
                    .and_then(|e| e.tool.as_ref())
                    .map(|t| t.name.as_str())
                    .unwrap_or("");
                self.out.extend(frames::session_screenshots(
                    &Value::Object(frame.clone()),
                    now,
                    tool,
                    self.computer_use,
                ));
                let output = frame.get("result").map(frames::tool_output).unwrap_or_default();
                let error = frame.get("isError").and_then(Value::as_bool).unwrap_or(false);
                let entry = self.ts.tool_finish(id, &output, error, None);
                self.out.push(ExecEvent::Entry(entry));
            }
            "agent_end" => {
                if frame.get("isTerminal").and_then(Value::as_bool) == Some(false) {
                    return;
                }
                if self.replacing {
                    // The interrupted run ended; the guidance that interrupted it is the next turn.
                    self.replacing = false;
                    if !self.usage.is_empty() {
                        self.out.push(ExecEvent::Usage(UsageDelta {
                            fields: self.usage.clone(),
                        }));
                    }
                    self.new_turn();
                    self.in_turn = true;
                    return;
                }
                if !self.failed {
                    self.finished = true;
                }
                if !self.usage.is_empty() {
                    self.out.push(ExecEvent::Usage(UsageDelta {
                        fields: self.usage.clone(),
                    }));
                }
                self.settle();
            }
            "auto_retry_start" => {
                let attempt = frame.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                let max = frame.get("maxAttempts").and_then(Value::as_u64).unwrap_or(0);
                let id = self.ts.serial("retry");
                self.system_entry(
                    &id,
                    EntryStatus::Error,
                    &format!("The provider failed; retrying (attempt {attempt} of {max})"),
                );
            }
            "extension_error" => {
                let id = self.ts.serial("extension");
                self.system_entry(&id, EntryStatus::Error, "An agent extension failed");
            }
            "extension_ui_request" => self.dialog(frame),
            "host_tool_call" => {
                if let Some(id) = frame.get("id").and_then(Value::as_str) {
                    let call = frame.get("toolCallId").and_then(Value::as_str).unwrap_or_default();
                    self.write(&frames::host_tool_refused(id, call));
                }
            }
            "host_uri_request" => {
                if let Some(id) = frame.get("id").and_then(Value::as_str) {
                    self.write(&frames::host_uri_refused(id));
                }
            }
            "rpc_chunk" => match self.chunks.take(&Value::Object(frame.clone())) {
                Ok(Some(Value::Object(inner))) if inner.get("type").and_then(Value::as_str) != Some("rpc_chunk") => {
                    self.frame(&inner)
                }
                Ok(_) => {}
                Err(why) => {
                    let id = self.ts.serial("chunk");
                    self.system_entry(
                        &id,
                        EntryStatus::Error,
                        &format!("An unreadable frame was dropped: {why}"),
                    );
                }
            },
            _ => {} // other events are informational; unknown ones are never fatal
        }
    }

    fn response(&mut self, frame: &serde_json::Map<String, Value>) {
        let command = frame.get("command").and_then(Value::as_str).unwrap_or_default();
        let ok = frame.get("success").and_then(Value::as_bool).unwrap_or(false);
        if ok {
            if command == "get_state"
                && let Some(id) = frame
                    .get("data")
                    .and_then(|d| d.get("sessionId"))
                    .and_then(Value::as_str)
                && valid_session_id(id)
            {
                self.session_id = Some(id.to_string());
            }
            return;
        }
        let error = frame
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the agent refused a command");
        match command {
            // Guidance the agent would not take: the turn it was meant for goes on (or already ended) as it was.
            "steer" | "abort_and_prompt" => {
                self.replacing = false;
                let id = self.ts.serial("guidance");
                self.system_entry(&id, EntryStatus::Error, "The agent did not take the owner's guidance");
            }
            "prompt" | "negotiate_protocol" | "parse" => {
                self.failed = true;
                self.diagnostic = Some((error.chars().take(4000).collect(), "stream".into()));
                // No turn runs on a refused prompt or protocol: nothing will end the session but closing its input.
                if !self.in_turn || command == "negotiate_protocol" {
                    self.close_feed();
                    self.cancel.terminal();
                }
            }
            _ => {}
        }
    }

    fn update(&mut self, frame: &serde_json::Map<String, Value>) {
        let Some(event) = frame.get("assistantMessageEvent") else {
            return;
        };
        let (kind, field) = match event.get("type").and_then(Value::as_str) {
            Some("text_delta") => (EntryKind::Message, "delta"),
            Some("thinking_delta") => (EntryKind::Reasoning, "delta"),
            _ => return,
        };
        let Some(text) = event.get(field).and_then(Value::as_str) else {
            return;
        };
        let entry_id = match &self.message_entry {
            Some(id) => id.clone(),
            None => {
                let id = self.ts.serial("message");
                self.message_entry = Some(id.clone());
                id
            }
        };
        let entry_id = if kind == EntryKind::Reasoning {
            format!("{entry_id}-reasoning")
        } else {
            entry_id
        };
        if !self.token_deltas {
            return;
        }
        // Published as the other drivers publish: whole redacted pieces up to a safe end, so a secret split across
        // two tokens never shows in halves; an evicted entry publishes nothing more.
        let now = self.clock.continuous_us();
        let Some(item) = self.live.get(&entry_id) else {
            return;
        };
        item.push(text);
        if !item.due(LIVE_DELTA_US, now) {
            return;
        }
        let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        if let Some(text) = item.piece(&refs) {
            self.out.push(ExecEvent::Delta(Delta { entry_id, kind, text }));
        }
    }

    fn message_end(&mut self, message: &Value) {
        self.usage = sum_usage(&self.usage, &frames::usage_of(message));
        let text = frames::message_text(message);
        let id = self.message_entry.take().unwrap_or_else(|| self.ts.serial("message"));
        // The whole message is its entry now: what was not published of it is dropped, never sent as a fragment.
        let reasoning = format!("{id}-reasoning");
        self.live.end(&[&id, &reasoning]);
        if !text.trim().is_empty() {
            let mut entry = self.ts.entry(EntryKind::Message, &id);
            entry.status = Some(EntryStatus::Ok);
            entry.text = Some(self.ts.clip(&text, TEXT_CHARS, false));
            self.out.push(ExecEvent::Entry(entry));
            self.final_text = text;
        }
        match message.get("stopReason").and_then(Value::as_str) {
            Some("error") => {
                let error = message
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("the model call failed");
                self.failed = true;
                self.diagnostic = Some((error.chars().take(4000).collect(), "stream".into()));
            }
            Some("aborted") if !self.replacing => self.failed = true,
            _ => {}
        }
    }

    fn on_stderr(&mut self, line: &str) {
        // Only recognizable runtime failures qualify; stderr may carry private content.
        let secrets = self.refs();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        if let Some(d) = diagnose(line, "stderr", &refs)
            && d.category != "provider"
        {
            self.stderr_diagnostic = Some((line.chars().take(4000).collect(), "stderr".into()));
        }
    }

    /// A steer from the owner (`send`), or with `note` a note from Kordlet (`note`): into the one RPC process, whose
    /// turn it replaces (`abort_and_prompt`) without ending the process.
    fn offer(&mut self, input: TurnInput, note: bool) -> Result<DeliveryAck, FailureCode> {
        if note && (self.ended || self.feed_closed) {
            return Err(code(FailureClass::Policy, "scope_denied"));
        }
        let steer = Steer {
            id: input.id.clone(),
            text: input
                .text
                .trim()
                .chars()
                .take(crate::steer::STEER_INPUT_CHARS)
                .collect(),
            mode: if note {
                crate::steer::SteerMode::Interrupt
            } else {
                input.mode
            },
        };
        let ack = |delivery, turn| DeliveryAck {
            id: input.id.clone(),
            delivery,
            turn,
        };
        let secrets = self.refs();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let offered = if note {
            self.steering.offer_note(steer.clone())
        } else {
            self.steering.offer_steer(steer.clone())
        };
        match offered {
            Offer::Duplicate => Ok(ack(Delivery::Duplicate, self.steering.turns())),
            Offer::Invalid => Err(code(FailureClass::Policy, "scope_denied")),
            Offer::Rejected(_) if note => Err(code(FailureClass::Policy, "scope_denied")),
            Offer::Rejected(reason) => {
                let entry = steer_entry(&steer, self.steering.turns(), self.now(), &refs, Some(&reason));
                self.out.push(ExecEvent::Entry(entry));
                Err(code(FailureClass::Policy, "scope_denied"))
            }
            Offer::Queued if self.ended || self.feed_closed => {
                let now = self.now();
                for e in self.steering.close("the agent session already ended", now, &refs) {
                    self.out.push(ExecEvent::Entry(e));
                }
                Err(code(FailureClass::Policy, "scope_denied"))
            }
            Offer::Queued => {
                let interrupt = steer.mode == crate::steer::SteerMode::Interrupt;
                let was_in_turn = self.in_turn;
                self.try_deliver();
                let turn = self.steering.turns();
                match self.steering.state(&steer.id) {
                    Some(crate::steer::SteerState::Rejected(_)) => Err(code(FailureClass::Policy, "scope_denied")),
                    Some(crate::steer::SteerState::Applied) if was_in_turn && interrupt => {
                        Ok(ack(Delivery::Interrupted, turn))
                    }
                    Some(crate::steer::SteerState::Applied) if was_in_turn => Ok(ack(Delivery::Live, turn)),
                    _ => Ok(ack(Delivery::Queued, turn)),
                }
            }
        }
    }

    fn terminal(&mut self, run: &Result<RunResult, RunError>) -> (ExecEvent, Finished) {
        self.ensure_started();
        let (ok_exit, _) = exit_ok(run, self.cancel.is_terminal());
        let ok =
            ok_exit && self.finished && !self.failed && !self.final_text.trim().is_empty() && !self.owner_cancelled;
        let usage = sum_usage(&self.total_usage, &self.usage);
        let exit_code = run.as_ref().ok().and_then(|r| r.exit_code);
        let turns = self.steering.turns();
        let secrets = self.refs();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        if ok {
            let event = ExecEvent::Result(TurnResult {
                text: clip(&self.final_text, result_chars(&self.stage), &refs, false),
                session_id: self.session_id.clone(),
                is_error: false,
                turn: turns,
                usage: UsageDelta { fields: usage },
            });
            return (
                event,
                Finished {
                    failure: None,
                    exit_code,
                    session_id: self.session_id.clone(),
                    turns,
                },
            );
        }
        let failure = failure_for(
            &FailureFacts {
                secrets: &refs,
                owner_cancelled: self.owner_cancelled,
                evidence_violation: false,
                diagnostic: self.diagnostic.as_ref().or(self.stderr_diagnostic.as_ref()),
                failed: self.failed,
                finished: self.finished,
            },
            run,
            &V1FailureMap,
        );
        (
            ExecEvent::Failure(failure.clone()),
            Finished {
                failure: Some(failure),
                exit_code,
                session_id: self.session_id.clone(),
                turns,
            },
        )
    }
}

/// Everything the supervisor needs besides the core.
struct Ctx {
    runner: Arc<dyn Runner>,
    argv: Vec<OsString>,
    cwd: PathBuf,
    child_env: EnvSpec,
    layer: SandboxLayer,
    sandbox: Option<SandboxLaunch>,
    mode: SandboxMode,
    first_lines: String,
    /// Told the leader of the session's process (`ExecutorConfig::on_spawn`).
    on_spawn: crate::registry::SpawnObserver,
    /// The private directory of the screen-off settings overlay; removed when the session ends.
    _screen_off: Option<PrivateDir>,
}

/// Runs the session's process and returns how it ended. Emits the one terminal event.
fn supervise(core: &Arc<Mutex<Core>>, ctx: &Ctx, emit: &Emitter) -> Finished {
    let built = {
        let c = lock(core);
        let (stdin, writer) = StdinSpec::feed(ctx.first_lines.clone().into_bytes());
        let deadline = Duration::from_secs_f64(c.remaining_s().clamp(0.1, 1.0e9));
        let mut cmd = BoundedCommand::new(ctx.argv.clone(), ctx.cwd.clone(), deadline);
        cmd.env = ctx.child_env.clone();
        cmd.stdin = stdin;
        cmd.caps = StreamCaps::SESSION;
        if c.computer_use {
            cmd.caps.line = crate::events::SESSION_SCREENSHOT_LINE_BYTES;
        }
        cmd.window = WindowMode::Hidden;
        wrap_sandbox(cmd, ctx.layer, ctx.mode, ctx.sandbox.as_ref()).map(|(cmd, file)| (cmd, writer, file))
    };
    let (cmd, writer, _profile) = match built {
        Ok(v) => v,
        Err(failure) => {
            let mut c = lock(core);
            c.ensure_started();
            c.ended = true;
            let mut events = c.take_events();
            events.push(ExecEvent::Failure(failure.clone()));
            let finished = Finished {
                failure: Some(failure),
                exit_code: None,
                session_id: c.session_id.clone(),
                turns: c.steering.turns(),
            };
            drop(c);
            emit.blocking(events);
            return finished;
        }
    };
    let cancel = {
        let mut c = lock(core);
        c.writer = Some(writer);
        c.cancel.clone()
    };
    let mut sink = LineSink {
        handler: |stream, line: &str| {
            let mut c = lock(core);
            match stream {
                Stream::Out => c.on_stdout(line),
                Stream::Err => c.on_stderr(line),
            }
            c.take_events()
        },
        emit,
        spawned: &ctx.on_spawn,
    };
    let run = ctx.runner.run(&cmd, &mut sink, &cancel);
    let (events, finished) = {
        let mut c = lock(core);
        c.close_feed();
        c.ended = true;
        let now = c.now();
        let secrets = c.refs();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        for e in c.steering.close("the agent session ended", now, &refs) {
            c.out.push(ExecEvent::Entry(e));
        }
        let (terminal, finished) = c.terminal(&run);
        let mut events = c.take_events();
        events.push(terminal);
        (events, finished)
    };
    emit.blocking(events);
    finished
}

/// The driver of `omp --mode rpc`.
pub struct OmpRpc {
    spec: ProviderSpec,
    opts: OmpOptions,
    tx: Option<ExecEventSender>,
    rx: Option<ExecEventStream>,
    core: Option<Arc<Mutex<Core>>>,
    emit: Option<Emitter>,
    done: Option<oneshot::Receiver<Finished>>,
    finished: Option<Finished>,
}

/// The stages an omp session runs.
const STAGES: [&str; 6] = ["implement", "plan", "review", "answer", "brainstorm", "evidence_answer"];

impl OmpRpc {
    /// A driver for one session.
    pub fn new(opts: OmpOptions) -> Self {
        let (tx, rx) = ExecEventStream::channel(256);
        OmpRpc {
            spec: omp(),
            opts,
            tx: Some(tx),
            rx: Some(rx),
            core: None,
            emit: None,
            done: None,
            finished: None,
        }
    }

    fn cli(&self) -> &crate::registry::CliSpec {
        self.spec.cli.as_ref().expect("the built-in spec has a cli table")
    }

    /// The reason a spec cannot run, without touching the system.
    fn check(&self, spec: &SessionSpec) -> Option<String> {
        let cfg = &self.opts.config;
        if !cfg.enabled {
            return Some("Harness executor is disabled in local enrollment".into());
        }
        if !STAGES.contains(&spec.stage.as_str()) {
            return Some(format!("the `{}` stage does not run an agent session", spec.stage));
        }
        if let Err(e) = frames::check_enrollment_args(&cfg.args) {
            return Some(e);
        }
        if spec.stage == "evidence_answer" && !cfg.context_only_enabled {
            return Some("Installed harness cannot safely answer from evidence without tools".into());
        }
        if let Some(resume) = &spec.resume
            && (!STEERABLE_STAGES.contains(&spec.stage.as_str()) || !valid_session_id(resume))
        {
            return Some("Only a provider session of a steerable stage can be resumed".into());
        }
        let mode = session_mode(&spec.stage, spec.sandbox, spec.machine_bypass);
        if !self.spec.supports_sandbox(mode) {
            return Some("the requested sandbox mode is not supported".into());
        }
        if mode == SandboxMode::WorkspaceWrite && self.opts.layer != SandboxLayer::KordletOs {
            // omp has no workspace sandbox of its own: writing within the workspace only is Kordlet's to enforce.
            return Some("omp keeps writes in the workspace only under the kordlet_os layer".into());
        }
        if self.opts.layer == SandboxLayer::KordletOs && mode != SandboxMode::Bypass && self.opts.sandbox.is_none() {
            return Some("the kordlet_os layer needs a sandbox profile and none was given".into());
        }
        None
    }

    fn start_fields(
        &self,
        spec: &SessionSpec,
        mode: SandboxMode,
        model: Option<&String>,
    ) -> kordlet_types::SessionStart {
        let mut start = spec.start.clone();
        start.executor = Known::Value("omp-rpc".into());
        start.provider = Known::Value(self.spec.id.clone());
        if !start.model.is_known() {
            start.model = model.cloned().into();
        }
        if !start.effort.is_known() {
            start.effort = spec.effort.clone().or(self.opts.config.effort.clone()).into();
        }
        if !start.sandbox_profile.is_known() {
            let layer = match self.opts.layer {
                SandboxLayer::ProviderTool => "provider_tool",
                SandboxLayer::KordletOs => "kordlet_os",
                SandboxLayer::None => "none",
            };
            let mode = match mode {
                SandboxMode::ReadOnly => "read_only",
                SandboxMode::WorkspaceWrite => "workspace_write",
                SandboxMode::Bypass => "bypass",
            };
            start.sandbox_profile = Known::Value(format!("{layer}:{mode}"));
        }
        start
    }
}

impl FailureMap for OmpRpc {
    fn map(&self, signal: &DriverSignal, secrets: &[&str]) -> FailureCode {
        V1FailureMap.map(signal, secrets)
    }
}

impl Executor for OmpRpc {
    fn manifest(&self) -> &ProviderSpec {
        &self.spec
    }

    fn validate(&self, cfg: &ExecutorConfig) -> Result<(), Refusal> {
        Registry::builtin().check_config(cfg)?;
        if cfg.provider != self.spec.id {
            return Err(Refusal {
                reason: format!("`{}` is not served by the omp driver", cfg.provider),
            });
        }
        frames::check_enrollment_args(&cfg.args).map_err(|reason| Refusal { reason })
    }

    fn readiness(&self, view: &InstanceView) -> Readiness {
        default_readiness(view)
    }

    fn refusal(&self, spec: &SessionSpec) -> Option<Refusal> {
        self.check(spec).map(|reason| Refusal { reason })
    }

    fn attest<'a>(
        &'a mut self,
        _g: &'a LiveGrant,
        _probe: AttestProbe,
    ) -> BoxFut<'a, Result<Attestation, FailureCode>> {
        Box::pin(async move {
            let binary = probe::resolve_binary(self.cli(), self.opts.config.binary.as_deref(), &self.opts.env)
                .map_err(|_| code(FailureClass::Env, "tool_missing"))?;
            self.opts
                .probes
                .output(&binary, &["--version"])
                .map(|out| Attestation {
                    cli_version: crate::attest::version_line(&out),
                })
                .ok_or_else(|| code(FailureClass::Env, "process_start_failed"))
        })
    }

    fn start<'a>(&'a mut self, _g: &'a LiveGrant, spec: SessionSpec) -> BoxFut<'a, Result<SessionHandle, FailureCode>> {
        Box::pin(async move {
            if self.core.is_some() {
                return Err(code(FailureClass::Internal, "invariant_violation"));
            }
            if self.check(&spec).is_some() {
                return Err(code(FailureClass::Env, "preflight_failed"));
            }
            let handle = Handle::try_current().map_err(|_| code(FailureClass::Internal, "invariant_violation"))?;
            let cfg = self.opts.config.clone();
            let cli = self.cli().clone();
            let binary = probe::resolve_binary(&cli, cfg.binary.as_deref(), &self.opts.env)
                .map_err(|_| code(FailureClass::Env, "tool_missing"))?;
            let mut program = native_launcher(&binary, &cli.binary, cfg.binary.is_some(), cfg!(windows))?;
            let stage = spec.stage.clone();
            let mode = session_mode(&stage, spec.sandbox, spec.machine_bypass);
            let model = spec.model.clone().or(cfg.model.clone());
            let effort = spec.effort.clone().or(cfg.effort.clone());
            let persistent = STEERABLE_STAGES.contains(&stage.as_str());
            let cwd_text = spec.cwd.to_string_lossy().into_owned();
            // Screen control stays off unless the session was granted computer use and holds the screen lease.
            let mut overlay = String::new();
            if !(spec.computer_use || cli.screen_features.is_empty()) {
                overlay.push_str(
                    &frames::screen_off_overlay(&cli.screen_features)
                        .ok_or_else(|| code(FailureClass::Env, "preflight_failed"))?,
                );
            }
            // IDEAS-01: a writing stage whose step may not use subagents turns omp's off; a read-only stage has no
            // subagent tool, and its transcript says so when the step allows them.
            let task_tool = frames::has_task_tool(&stage, mode);
            if task_tool && !spec.subagents {
                overlay.push_str(frames::SUBAGENTS_OFF);
            }
            let subagents_note = (spec.subagents_on() && !task_tool).then(|| {
                crate::contract::subagents_note(
                    "omp's subagents may change files, so a read-only step runs without them",
                )
            });
            let screen_off = if overlay.is_empty() {
                None
            } else {
                Some(
                    write_overlay(&self.opts.scratch, &self.opts.entropy, &overlay)
                        .map_err(|_| code(FailureClass::Env, "preflight_failed"))?,
                )
            };
            let screen_off_config = screen_off.as_ref().map(|(_, file)| file.to_string_lossy().into_owned());
            let args = frames::argv(&ArgvSpec {
                stage: &stage,
                sandbox: mode,
                cwd: &cwd_text,
                model: model.as_deref(),
                effort: effort.as_deref(),
                resume: spec.resume.as_deref(),
                persistent,
                external_approvals: cfg.approvals == Approvals::External,
                args: &cfg.args,
                screen_off_config: screen_off_config.as_deref(),
            });
            program.extend(args.into_iter().map(OsString::from));
            let first_lines = format!(
                "{}\n{}\n{}\n",
                frames::negotiate("kordlet-negotiate"),
                frames::get_state("kordlet-state"),
                frames::prompt("kordlet-prompt", &spec.prompt)
            );
            let mut secrets = spec.secrets.clone();
            secrets.retain(|s| s.chars().count() >= 6);
            let deadline = spec.deadline.unwrap_or(DEFAULT_DEADLINE);
            let deadline_us = self
                .opts
                .clock
                .continuous_us()
                .saturating_add(deadline.as_micros().min(u64::MAX as u128) as u64);
            let first_turn = u32::from(spec.resume.is_some());
            let start = self.start_fields(&spec, mode, model.as_ref());
            let core = Arc::new(Mutex::new(Core {
                computer_use: spec.computer_use,
                stage: stage.clone(),
                secrets: secrets.clone(),
                clock: self.opts.clock.clone(),
                deadline_us,
                approvals: cfg.approvals,
                steering: Steering::new(&stage, spec.steer_cap),
                ts: TranscriptState::new(&secrets, Some(&cwd_text), first_turn),
                out: Vec::new(),
                writer: None,
                feed_closed: false,
                cancel: CancelToken::new(),
                next_id: 0,
                chunks: Chunks::default(),
                session_id: spec.resume.clone(),
                started_sent: false,
                start,
                in_turn: false,
                ended: false,
                owner_cancelled: false,
                finished: false,
                failed: false,
                final_text: String::new(),
                message_entry: None,
                usage: BTreeMap::new(),
                total_usage: BTreeMap::new(),
                diagnostic: None,
                stderr_diagnostic: None,
                replacing: false,
                token_deltas: cfg.token_deltas && stage != "evidence_answer",
                live: LiveEntries::default(),
                subagents_note,
            }));
            let ctx = Ctx {
                runner: self.opts.runner.clone(),
                argv: program,
                cwd: spec.cwd.clone(),
                child_env: self.opts.child_env.clone(),
                layer: self.opts.layer,
                sandbox: self.opts.sandbox.clone(),
                mode,
                first_lines,
                on_spawn: cfg.on_spawn.clone(),
                _screen_off: screen_off.map(|(dir, _)| dir),
            };
            let tx = self
                .tx
                .take()
                .ok_or_else(|| code(FailureClass::Internal, "invariant_violation"))?;
            let emit = Emitter::new(tx, handle);
            let (done_tx, done_rx) = oneshot::channel();
            let sup_core = core.clone();
            let sup_emit = emit.clone();
            std::thread::Builder::new()
                .name("kordlet-omp".into())
                .spawn(move || {
                    let finished = supervise(&sup_core, &ctx, &sup_emit);
                    // The screen-off overlay goes before the session is reported ended.
                    drop(ctx);
                    let _ = done_tx.send(finished);
                })
                .map_err(|_| code(FailureClass::Env, "process_start_failed"))?;
            let session_id = spec.resume.clone();
            self.core = Some(core);
            self.emit = Some(emit);
            self.done = Some(done_rx);
            Ok(SessionHandle {
                session_id,
                transport: "rpc".into(),
                persistent,
                steerable: STEERABLE_STAGES.contains(&stage.as_str()),
            })
        })
    }

    fn send<'a>(&'a mut self, input: TurnInput) -> BoxFut<'a, Result<DeliveryAck, FailureCode>> {
        Box::pin(async move {
            let (Some(core), Some(emit)) = (self.core.clone(), self.emit.clone()) else {
                return Err(code(FailureClass::Internal, "invariant_violation"));
            };
            let (result, events) = {
                let mut c = lock(&core);
                let result = c.offer(input, false);
                (result, c.take_events())
            };
            emit.send(events).await;
            result
        })
    }

    fn note<'a>(&'a mut self, input: TurnInput) -> BoxFut<'a, Result<DeliveryAck, FailureCode>> {
        Box::pin(async move {
            let (Some(core), Some(emit)) = (self.core.clone(), self.emit.clone()) else {
                return Err(code(FailureClass::Internal, "invariant_violation"));
            };
            let (result, events) = {
                let mut c = lock(&core);
                let result = c.offer(input, true);
                (result, c.take_events())
            };
            emit.send(events).await;
            result
        })
    }

    fn interrupt<'a>(&'a mut self, _mode: InterruptMode) -> BoxFut<'a, Result<(), FailureCode>> {
        Box::pin(async move {
            let Some(core) = self.core.clone() else {
                return Err(code(FailureClass::Internal, "invariant_violation"));
            };
            let mut c = lock(&core);
            if c.ended || !c.in_turn {
                return Err(code(FailureClass::Policy, "scope_denied"));
            }
            let id = c.id("abort");
            if c.write(&frames::abort(&id)) {
                Ok(())
            } else {
                Err(code(FailureClass::Policy, "scope_denied"))
            }
        })
    }

    fn events(&mut self) -> ExecEventStream {
        self.rx.take().expect("the event stream is taken once")
    }

    fn usage<'a>(&'a mut self) -> BoxFut<'a, UsageReport> {
        Box::pin(async { UsageReport })
    }

    fn close<'a>(&'a mut self, how: Close) -> BoxFut<'a, SessionRecord> {
        Box::pin(async move {
            if let Some(core) = self.core.clone() {
                let mut c = lock(&core);
                if how == Close::Kill {
                    c.owner_cancelled = true;
                    c.cancel.cancel();
                } else {
                    c.close_feed();
                }
            }
            if let Some(mut rx) = self.done.take() {
                let grace = Duration::from_secs(if how == Close::Kill { 10 } else { 8 });
                self.finished = match tokio::time::timeout(grace, &mut rx).await {
                    Ok(Ok(f)) => Some(f),
                    _ => {
                        if let Some(core) = &self.core {
                            let mut c = lock(core);
                            c.owner_cancelled = c.owner_cancelled || how == Close::Kill;
                            c.cancel.cancel();
                        }
                        tokio::time::timeout(Duration::from_secs(10), rx)
                            .await
                            .ok()
                            .and_then(Result::ok)
                    }
                };
            }
            match &self.finished {
                Some(f) => SessionRecord {
                    session_id: f.session_id.clone(),
                    exit_code: f.exit_code,
                    turns: f.turns,
                    closed: how,
                    failure: f.failure.clone(),
                },
                None => SessionRecord {
                    session_id: None,
                    exit_code: None,
                    turns: 0,
                    closed: how,
                    failure: Some(code(FailureClass::Workspace, "cleanup_failed")),
                },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SCREEN-GUARD-01: the screen-off overlay is written private (the directory 0700, the file 0600) and its directory
    // is removed with it when dropped.
    #[cfg(unix)]
    #[test]
    fn the_screen_off_overlay_is_written_private_and_removed_with_its_directory() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        let entropy: Mutex<Box<dyn Entropy>> = Mutex::new(Box::new(kordlet_secrets::sign::OsEntropy));
        let (dir, file) = write_overlay(scratch.path(), &entropy, "browser:\n  enabled: false\n").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir.0), mode(&file)), (0o700, 0o600));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "browser:\n  enabled: false\n");
        let path = dir.0.clone();
        drop(dir);
        assert!(!path.exists());
    }

    // Review of e2ece33: the oldest live entry beyond the eight kept is dropped for good; a later delta of it never
    // starts its text again mid-way, until the entry is whole.
    #[test]
    fn an_evicted_live_entry_is_dropped_for_good_never_restarted_mid_text() {
        let mut live = LiveEntries::default();
        live.get("m-1").unwrap().push("The first part ");
        for n in 2..=LIVE_ENTRIES + 1 {
            live.get(&format!("m-{n}")).unwrap().push("text");
        }
        assert!(live.get("m-1").is_none(), "evicted");
        assert!(live.get("m-1").is_none(), "and stays dropped");
        assert_eq!(live.live.len(), LIVE_ENTRIES);
        assert!(live.get("m-2").is_some(), "the others keep their text");
        live.end(&["m-1"]);
        assert!(live.get("m-1").is_some(), "a whole entry is forgotten");
    }
}
