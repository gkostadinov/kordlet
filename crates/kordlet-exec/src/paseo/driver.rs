//! The Paseo driver: one supervised bridge process per session, which asks the local Paseo daemon to run the agent.
//!
//! # Shape
//!
//! As the oh-my-pi driver: [`PaseoBridge::start`] checks what it can without a model call, writes the bridge into a
//! private directory of the session (0700, the file 0600), and a supervisor thread runs `<node> <bridge>` through a
//! [`Runner`], feeding every output line to the session [`Core`]. The first line on the bridge's standard input is
//! `start` (the prompt included, so nothing private is on the argv). An owner's steer goes into the running turn
//! (`steer`, interrupting it when the steer asks to), a Kordlet note interrupts it (`note`), and a steer that waits
//! past the agent going idle starts its next turn. When the agent is idle and nothing waits, standard input is closed
//! and the bridge ends; the agent stays in the Paseo app.
//!
//! # Isolation
//!
//! The daemon, not Kordlet, runs the agent ([`crate::registry::AgentHost::ExternalDaemon`]): no sandbox layer of
//! Kordlet's reaches it. The driver therefore runs only on an enrollment the owner declared unconfined (layer
//! `none`), in the provider's unattended mode for a writing stage or its planning mode for a read-only stage, and
//! records the session's sandbox profile as `external_daemon:<mode>` so nothing reads it as confined.
//!
//! # Screen control
//!
//! Kordlet cannot switch the agent's screen and browser control off for one Paseo session, nor on: the daemon starts
//! the agent's CLI with its own arguments and configuration (Codex's app-server once, with flags of the daemon's
//! choosing, for every agent it runs), and the bridge's create-agent request (provider, working directory, title,
//! labels, model, mode, thinking option, workspace) names no feature, plugin or flag of the agent's CLI, and the
//! daemon's agent runs outside the worker's process tree. A step granted computer use is therefore refused before a
//! process starts: its session could not be bound to the screen lease. A session not granted computer use runs as it
//! did before the screen guard, under the daemon's own configuration, in which Kordlet cannot switch screen control
//! off; the owner keeps the screen by not enabling it in the Paseo daemon.
//!
//! # Approvals
//!
//! With [`Approvals::Kordlet`] the bridge denies every permission request the agent raises and the owner sees it as
//! a declined approval. With [`Approvals::External`] the owner answers in the Paseo app: the bridge answers nothing,
//! Kordlet records nothing, and the session's time limit bounds the wait.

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

use super::BRIDGE;
use super::wire::{self, PaseoSettings, StartSpec};
use crate::attest::{AttestProbe, Attestation};
use crate::claude::argv::session_mode;
use crate::claude::stream::{
    DEFAULT_DEADLINE, Emitter, FailureFacts, Finished, LineSink, code, exit_ok, failure_for, lock, native_launcher,
};
use crate::contract::{
    Close, Delivery, DeliveryAck, Executor, InstanceView, InterruptMode, Readiness, Refusal, SessionHandle,
    SessionRecord, SessionSpec, TurnInput, default_readiness,
};
use crate::events::{
    Delta, EntryKind, EntryStatus, ExecEvent, ExecEventSender, ExecEventStream, LIVE_DELTA_US, LiveText,
    PermissionRequest, TEXT_CHARS, TranscriptState, TurnResult, UsageDelta, clip, result_chars, sum_usage,
};
use crate::failure_map::{DriverSignal, FailureMap, V1FailureMap, diagnose};
use crate::probe::{self, Env, ProbeRunner};
use crate::registry::{Approvals, ExecutorConfig, ProviderSpec, Registry, paseo};
use crate::session_links::valid_session_id;
use crate::steer::{Lead, Offer, STEERABLE_STAGES, Steer, Steering, steer_entry};
use crate::usage::UsageReport;

/// Less than this and a waiting steer does not start a new turn.
const MIN_TURN_SECONDS: f64 = 30.0;
/// The bridge ends the session itself this long before the runner's deadline, so the agent is stopped in the daemon
/// rather than left running when the runner kills the bridge.
const BRIDGE_MARGIN_MS: u64 = 15_000;
/// The stages a Paseo session runs. A context-only answer (`evidence_answer`, the only stage a private answer runs in)
/// is not among them: Paseo cannot promise a session without tools, and every agent it runs stays in Paseo's history
/// and phone app.
const STAGES: [&str; 5] = ["implement", "plan", "review", "answer", "brainstorm"];

const SCREEN_REFUSAL: &str = "Paseo cannot bind its agent to the screen lease; a step granted computer use runs on \
                             another harness until the daemon supports per-session screen controls";

/// What the configuration and the environment give the driver.
#[derive(Clone)]
pub struct PaseoOptions {
    pub config: ExecutorConfig,
    pub env: Env,
    /// Runs `--version`; never a model, never the daemon.
    pub probes: Arc<dyn ProbeRunner + Send + Sync>,
    pub runner: Arc<dyn Runner>,
    pub layer: SandboxLayer,
    pub child_env: EnvSpec,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<Mutex<Box<dyn Entropy>>>,
    /// Where each session's private bridge directory is made (the system's temporary directory by default).
    pub scratch: PathBuf,
    /// The checkout the job's worktree was made from: its repository picks the Paseo project the session joins.
    pub app_root: Option<PathBuf>,
}

impl PaseoOptions {
    /// Options with the running system's binary lookup, process runner, clock and entropy.
    pub fn system(config: ExecutorConfig, layer: SandboxLayer) -> Self {
        PaseoOptions {
            config,
            env: Env::current(),
            probes: Arc::new(probe::ProcRunner::default()),
            runner: Arc::new(SystemRunner),
            layer,
            child_env: EnvSpec::InheritStripped,
            clock: Arc::new(kordlet_proc::clock::SystemClock),
            entropy: Arc::new(Mutex::new(Box::new(kordlet_secrets::sign::OsEntropy))),
            scratch: std::env::temp_dir(),
            app_root: None,
        }
    }
}

/// Writes the bridge into a new private directory under `scratch`: the directory 0700, the file 0600.
fn write_bridge(scratch: &Path, entropy: &Mutex<Box<dyn Entropy>>) -> std::io::Result<(PathBuf, PathBuf)> {
    let mut name = [0u8; 12];
    lock(entropy).fill(&mut name);
    let dir = scratch.join(format!("kordlet-paseo-{}", hex::encode(name)));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let file = dir.join("bridge.mjs");
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let written = open.open(&file).and_then(|mut f| f.write_all(BRIDGE.as_bytes()));
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok((dir, file))
}

/// The most entries whose live text is kept at once; the oldest goes first, for good.
const LIVE_ENTRIES: usize = 8;

/// The live text of the entries being written, by entry id (whole redacted pieces up to a safe end). An evicted
/// entry publishes nothing more until it is whole.
#[derive(Debug, Default)]
struct LiveEntries {
    live: Vec<(String, LiveText)>,
    evicted: Vec<String>,
}

impl LiveEntries {
    fn get(&mut self, id: &str) -> Option<&mut LiveText> {
        if self.evicted.iter().any(|k| k == id) {
            return None;
        }
        let slot = match self.live.iter().position(|(k, _)| k == id) {
            Some(slot) => slot,
            None => {
                if self.live.len() >= LIVE_ENTRIES {
                    let (gone, _) = self.live.remove(0);
                    if self.evicted.len() >= 256 {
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

    fn end(&mut self, id: &str) {
        self.live.retain(|(k, _)| k != id);
        self.evicted.retain(|k| k != id);
    }
}

fn secs(us: i64) -> f64 {
    us as f64 / 1e6
}

/// The failure a typed `error` line of the bridge stands for; `None` for one whose text says more (a provider's
/// refusal, a failed send), which is read as the provider's diagnostic.
fn typed_failure(code_name: &str) -> Option<FailureCode> {
    Some(match code_name {
        "daemon_unreachable" | "daemon_not_running" => code(FailureClass::Transient, "network_unreachable"),
        "auth" => code(FailureClass::Auth, "key_invalid"),
        "deadline" => code(FailureClass::Transient, "stage_timeout"),
        "permission_unanswered" => code(FailureClass::Policy, "permission_denied"),
        "package_missing" => code(FailureClass::Env, "tool_missing"),
        "bad_start" => code(FailureClass::Env, "preflight_failed"),
        _ => return None,
    })
}

/// v1's mapping, except that a provider's error text that names no known cause is `transient.provider_error` (with
/// the bounded diagnostic), not `internal.unclassified`: a Paseo turn that failed is the provider's failure.
#[derive(Debug, Default, Clone, Copy)]
pub struct PaseoFailureMap;

impl FailureMap for PaseoFailureMap {
    fn map(&self, signal: &DriverSignal, secrets: &[&str]) -> FailureCode {
        let base = V1FailureMap.map(signal, secrets);
        if !matches!(signal, DriverSignal::Message { .. })
            || base.class != FailureClass::Internal
            || base.code != "unclassified"
        {
            return base;
        }
        base.params
            .iter()
            .fold(code(FailureClass::Transient, "provider_error"), |c, (k, v)| {
                c.with_param(k, v.clone())
            })
    }
}

/// The mutable state of one session.
struct Core {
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
    /// The Paseo agent's id: the session id the owner finds the agent by.
    session_id: Option<String>,
    started_sent: bool,
    start: kordlet_types::SessionStart,
    in_turn: bool,
    ended: bool,
    owner_cancelled: bool,
    finished: bool,
    failed: bool,
    /// A turn was cancelled; unless another turn starts before the agent is idle (an interrupting steer), the session
    /// failed.
    cancelled_turn: bool,
    final_text: String,
    message_entry: Option<String>,
    reasoning_entry: Option<String>,
    tools_seen: Vec<String>,
    usage: BTreeMap<String, f64>,
    total_usage: BTreeMap<String, f64>,
    diagnostic: Option<(String, String)>,
    stderr_diagnostic: Option<(String, String)>,
    /// The failure a typed `error` line named.
    forced: Option<FailureCode>,
    token_deltas: bool,
    live: LiveEntries,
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
        self.cancelled_turn = false;
        self.diagnostic = None;
    }

    /// The line that delivers `batch`: a note alone as Kordlet's note, else the owner's guidance.
    fn guidance(&mut self, batch: &[Steer], lead: Lead, interrupt: bool) -> String {
        let text = self.steering.prompt(batch, lead);
        let id = self.id("steer");
        if batch.iter().all(|s| self.steering.is_note(&s.id)) {
            wire::note(&id, &text)
        } else {
            wire::steer(&id, &text, interrupt)
        }
    }

    /// Delivers the waiting steers into the running turn.
    fn try_deliver(&mut self) {
        if !self.in_turn || self.feed_closed || self.steering.queued().is_empty() {
            return;
        }
        let interrupt = self.steering.interrupt();
        let batch = self.steering.take();
        if batch.is_empty() {
            return;
        }
        let lead = if interrupt { Lead::Interrupted } else { Lead::Live };
        let line = self.guidance(&batch, lead, interrupt);
        if self.write(&line) {
            self.ack(&batch);
        } else {
            self.reject_batch(&batch, "the agent session is no longer accepting messages");
        }
    }

    /// The agent is idle: a waiting steer starts its next turn, else the session ends.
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
                let line = self.guidance(&batch, Lead::Queued, false);
                if self.write(&line) {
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

    /// One line of the bridge's standard output.
    fn on_stdout(&mut self, line: &str) {
        let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let now = self.now();
        self.ts.set_time(now);
        self.ensure_started();
        let text = |key: &str| frame.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        match frame.get("type").and_then(Value::as_str).unwrap_or_default() {
            "started" => {
                let id = text("agent_id");
                if valid_session_id(&id) {
                    self.session_id = Some(id);
                }
            }
            "turn_start" => {
                self.in_turn = true;
                self.cancelled_turn = false;
                self.try_deliver();
            }
            "assistant_delta" => self.delta(EntryKind::Message, &text("text")),
            "reasoning_delta" => self.delta(EntryKind::Reasoning, &text("text")),
            "assistant" => {
                let body = text("text");
                let id = self.message_entry.take().unwrap_or_else(|| self.ts.serial("message"));
                self.live.end(&id);
                if !body.trim().is_empty() {
                    let mut entry = self.ts.entry(EntryKind::Message, &id);
                    entry.status = Some(EntryStatus::Ok);
                    entry.text = Some(self.ts.clip(&body, TEXT_CHARS, false));
                    self.out.push(ExecEvent::Entry(entry));
                    self.final_text = body;
                }
            }
            "reasoning" => {
                let body = text("text");
                let id = self
                    .reasoning_entry
                    .take()
                    .unwrap_or_else(|| self.ts.serial("reasoning"));
                self.live.end(&id);
                if !body.trim().is_empty() {
                    let mut entry = self.ts.entry(EntryKind::Reasoning, &id);
                    entry.status = Some(EntryStatus::Ok);
                    entry.text = Some(self.ts.clip(&body, TEXT_CHARS, false));
                    self.out.push(ExecEvent::Entry(entry));
                }
            }
            "tool" => self.tool(&frame),
            "notice" => {
                let level = text("level");
                let status = if level == "error" {
                    EntryStatus::Error
                } else {
                    EntryStatus::Ok
                };
                let id = self.ts.serial("notice");
                self.system_entry(&id, status, &format!("Paseo: {}", text("message")));
            }
            "permission_request" => self.permission(&frame),
            "usage" => {
                let fields = wire::usage_of(&Value::Object(frame.clone()));
                if !fields.is_empty() {
                    self.usage = sum_usage(&self.usage, &fields);
                    self.out.push(ExecEvent::Usage(UsageDelta { fields }));
                }
            }
            "turn_end" => {
                self.in_turn = false;
                match text("status").as_str() {
                    "completed" => {
                        if !self.failed {
                            self.finished = true;
                        }
                    }
                    "canceled" => self.cancelled_turn = true,
                    _ => {
                        self.failed = true;
                        let error = text("error");
                        let error = if error.trim().is_empty() {
                            "the agent's turn failed".to_string()
                        } else {
                            error
                        };
                        self.diagnostic = Some((error.chars().take(4000).collect(), "stream".into()));
                    }
                }
            }
            "steer_result" => {
                if frame.get("accepted") == Some(&Value::Bool(false)) {
                    let id = self.ts.serial("guidance");
                    self.system_entry(&id, EntryStatus::Error, "The agent did not take the owner's guidance");
                }
            }
            "idle" => {
                let last = text("last_message");
                if !last.trim().is_empty() {
                    self.final_text = last;
                }
                if self.cancelled_turn {
                    self.failed = true;
                }
                if text("status") == "error" {
                    self.failed = true;
                    let error = text("error");
                    if !error.trim().is_empty() && self.diagnostic.is_none() {
                        self.diagnostic = Some((error.chars().take(4000).collect(), "stream".into()));
                    }
                }
                self.settle();
            }
            "error" => {
                self.failed = true;
                let name = text("code");
                match typed_failure(&name) {
                    Some(failure) => self.forced = Some(failure),
                    None => {
                        let message = text("message");
                        let message = if message.trim().is_empty() { name } else { message };
                        self.diagnostic = Some((message.chars().take(4000).collect(), "stream".into()));
                    }
                }
            }
            "done" => {
                let last = text("final_text");
                if self.final_text.trim().is_empty() && !last.trim().is_empty() {
                    self.final_text = last;
                }
                self.close_feed();
            }
            _ => {} // `session`, `permission_denied` and unknown lines are informational
        }
    }

    fn delta(&mut self, kind: EntryKind, text: &str) {
        let slot = if kind == EntryKind::Reasoning {
            &mut self.reasoning_entry
        } else {
            &mut self.message_entry
        };
        let entry_id = match slot {
            Some(id) => id.clone(),
            None => {
                let id = self.ts.serial(if kind == EntryKind::Reasoning {
                    "reasoning"
                } else {
                    "message"
                });
                *slot = Some(id.clone());
                id
            }
        };
        if !self.token_deltas || text.is_empty() {
            return;
        }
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

    fn tool(&mut self, frame: &serde_json::Map<String, Value>) {
        let get = |key: &str| frame.get(key).and_then(Value::as_str).unwrap_or_default();
        let id = match get("call_id") {
            "" => self.ts.serial("tool"),
            id => id.to_string(),
        };
        let name = wire::tool_name(get("kind"), get("name"));
        let input = frame.get("input").cloned().unwrap_or(Value::Null);
        let status = get("status");
        if !self.tools_seen.contains(&id) {
            if self.tools_seen.len() >= 512 {
                self.tools_seen.remove(0);
            }
            self.tools_seen.push(id.clone());
            let entry = self.ts.tool_start(&id, &name, &input, EntryStatus::Running);
            self.out.push(ExecEvent::Entry(entry));
        }
        if status != "running" {
            let entry = self.ts.tool_finish(&id, get("output"), status != "completed", None);
            self.out.push(ExecEvent::Entry(entry));
        }
    }

    /// A permission request the agent raised. With Kordlet's approvals the bridge denied it and the owner sees it
    /// declined; with external approvals the owner answers it in Paseo and nothing is said here.
    fn permission(&mut self, frame: &serde_json::Map<String, Value>) {
        if self.approvals == Approvals::External || frame.get("answered").and_then(Value::as_str) != Some("denied") {
            return;
        }
        let get = |key: &str| frame.get(key).and_then(Value::as_str).unwrap_or_default();
        let what = [get("title"), get("description"), get("name")]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .unwrap_or("a permission");
        let title = format!("Declined: {}", self.ts.one_line(what, 200));
        let rid = crate::events::entry_id_str(get("request_id")).unwrap_or_else(|| "request".into());
        self.out.push(ExecEvent::ApprovalRequest(PermissionRequest {
            request_id: rid.clone(),
            tool: "paseo".into(),
            title: title.clone(),
            input: String::new(),
        }));
        self.system_entry(&format!("approval-{rid}"), EntryStatus::Ok, &title);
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

    /// A steer from the owner (`send`), or with `note` a note from Kordlet (`note`).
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
        let ok = ok_exit
            && self.finished
            && !self.failed
            && self.forced.is_none()
            && !self.final_text.trim().is_empty()
            && !self.owner_cancelled;
        let usage = sum_usage(&self.total_usage, &self.usage);
        let exit_code = run.as_ref().ok().and_then(|r| r.exit_code);
        let turns = self.steering.turns();
        let secrets = self.refs();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let finished = |failure| Finished {
            failure,
            exit_code,
            session_id: self.session_id.clone(),
            turns,
        };
        if ok {
            let event = ExecEvent::Result(TurnResult {
                text: clip(&self.final_text, result_chars(&self.stage), &refs, false),
                session_id: self.session_id.clone(),
                is_error: false,
                turn: turns,
                usage: UsageDelta { fields: usage },
            });
            return (event, finished(None));
        }
        let failure = match (&self.forced, self.owner_cancelled) {
            (Some(forced), false) => forced.clone(),
            _ => failure_for(
                &FailureFacts {
                    secrets: &refs,
                    owner_cancelled: self.owner_cancelled,
                    evidence_violation: false,
                    diagnostic: self.diagnostic.as_ref().or(self.stderr_diagnostic.as_ref()),
                    failed: self.failed,
                    finished: self.finished,
                },
                run,
                &PaseoFailureMap,
            ),
        };
        (ExecEvent::Failure(failure.clone()), finished(Some(failure)))
    }
}

/// Everything the supervisor needs besides the core.
struct Ctx {
    runner: Arc<dyn Runner>,
    argv: Vec<OsString>,
    cwd: PathBuf,
    child_env: EnvSpec,
    first_line: String,
    /// The session's private directory holding the bridge; removed when the session ends.
    private_dir: PathBuf,
    on_spawn: crate::registry::SpawnObserver,
}

/// Runs the bridge and returns how the session ended. Emits the one terminal event.
fn supervise(core: &Arc<Mutex<Core>>, ctx: &Ctx, emit: &Emitter) -> Finished {
    let (cmd, cancel) = {
        let mut c = lock(core);
        let (stdin, writer) = StdinSpec::feed(format!("{}\n", ctx.first_line).into_bytes());
        let deadline = Duration::from_secs_f64(c.remaining_s().clamp(0.1, 1.0e9));
        let mut cmd = BoundedCommand::new(ctx.argv.clone(), ctx.cwd.clone(), deadline);
        cmd.env = ctx.child_env.clone();
        cmd.stdin = stdin;
        cmd.caps = StreamCaps::SESSION;
        cmd.window = WindowMode::Hidden;
        c.writer = Some(writer);
        (cmd, c.cancel.clone())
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
    let _ = std::fs::remove_dir_all(&ctx.private_dir);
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

/// The driver of an agent a local Paseo daemon runs.
pub struct PaseoBridge {
    spec: ProviderSpec,
    opts: PaseoOptions,
    tx: Option<ExecEventSender>,
    rx: Option<ExecEventStream>,
    core: Option<Arc<Mutex<Core>>>,
    done: Option<oneshot::Receiver<Finished>>,
    emit: Option<Emitter>,
    finished: Option<Finished>,
}

impl PaseoBridge {
    /// A driver for one session.
    pub fn new(opts: PaseoOptions) -> Self {
        let (tx, rx) = ExecEventStream::channel(256);
        PaseoBridge {
            spec: paseo(),
            opts,
            tx: Some(tx),
            rx: Some(rx),
            core: None,
            done: None,
            emit: None,
            finished: None,
        }
    }

    fn cli(&self) -> &crate::registry::CliSpec {
        self.spec.cli.as_ref().expect("the built-in spec has a cli table")
    }

    /// The settings and the mode a spec runs with, or the reason it cannot run, without touching the system.
    fn plan(&self, spec: &SessionSpec) -> Result<(PaseoSettings, String), String> {
        let cfg = &self.opts.config;
        if !cfg.enabled {
            return Err("Harness executor is disabled in local enrollment".into());
        }
        if !STAGES.contains(&spec.stage.as_str()) {
            return Err(format!("the `{}` stage does not run a Paseo agent", spec.stage));
        }
        if spec.resume.is_some() {
            return Err("A Paseo agent is continued in the Paseo app, not resumed by Kordlet".into());
        }
        if spec.computer_use {
            return Err(SCREEN_REFUSAL.into());
        }
        let settings = PaseoSettings::from_config(cfg)?;
        if self.opts.layer != SandboxLayer::None {
            return Err(
                "Paseo runs the agent in its own daemon, outside any sandbox Kordlet applies; it runs only where \
                 sessions are declared unconfined (the project's sandbox = \"bypass\", or a machine in bypass \
                 mode: run_mode = \"bypass\")"
                    .into(),
            );
        }
        let mode = session_mode(&spec.stage, spec.sandbox, spec.machine_bypass);
        let model = spec.model.as_deref().or(cfg.model.as_deref());
        let (provider, _) = wire::provider_and_model(settings.provider, model);
        let (configured_mode, _) = settings.options_for(provider);
        let mode = wire::mode_for(provider, mode, configured_mode)?;
        Ok((settings, mode))
    }

    fn start_fields(&self, spec: &SessionSpec, model: &str, mode: &str) -> kordlet_types::SessionStart {
        let mut start = spec.start.clone();
        start.executor = Known::Value("paseo-bridge".into());
        start.provider = Known::Value(self.spec.id.clone());
        start.model = Known::Value(model.to_string());
        if !start.effort.is_known() {
            start.effort = spec.effort.clone().or(self.opts.config.effort.clone()).into();
        }
        // The truth about the session's isolation, whatever layer the session process was given: the agent runs in
        // the Paseo daemon, in this mode.
        start.sandbox_profile = Known::Value(format!("external_daemon:{mode}"));
        start
    }
}

impl FailureMap for PaseoBridge {
    fn map(&self, signal: &DriverSignal, secrets: &[&str]) -> FailureCode {
        PaseoFailureMap.map(signal, secrets)
    }
}

impl Executor for PaseoBridge {
    fn manifest(&self) -> &ProviderSpec {
        &self.spec
    }

    fn validate(&self, cfg: &ExecutorConfig) -> Result<(), Refusal> {
        Registry::builtin().check_config(cfg)?;
        if cfg.provider != self.spec.id {
            return Err(Refusal {
                reason: format!("`{}` is not served by the paseo driver", cfg.provider),
            });
        }
        PaseoSettings::from_config(cfg)
            .map(|_| ())
            .map_err(|reason| Refusal { reason })
    }

    fn readiness(&self, view: &InstanceView) -> Readiness {
        default_readiness(view)
    }

    fn refusal(&self, spec: &SessionSpec) -> Option<Refusal> {
        self.plan(spec).err().map(|reason| Refusal { reason })
    }

    fn attest<'a>(
        &'a mut self,
        _g: &'a LiveGrant,
        _probe: AttestProbe,
    ) -> BoxFut<'a, Result<Attestation, FailureCode>> {
        Box::pin(async move {
            let settings = PaseoSettings::from_config(&self.opts.config)
                .map_err(|_| code(FailureClass::Env, "preflight_failed"))?;
            if !settings.packages_present() {
                return Err(code(FailureClass::Env, "tool_missing"));
            }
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
            let Ok((settings, mode)) = self.plan(&spec) else {
                return Err(code(FailureClass::Env, "preflight_failed"));
            };
            let handle = Handle::try_current().map_err(|_| code(FailureClass::Internal, "invariant_violation"))?;
            let cfg = self.opts.config.clone();
            let cli = self.cli().clone();
            let binary = probe::resolve_binary(&cli, cfg.binary.as_deref(), &self.opts.env)
                .map_err(|_| code(FailureClass::Env, "tool_missing"))?;
            let mut program = native_launcher(&binary, &cli.binary, cfg.binary.is_some(), cfg!(windows))?;
            let (private_dir, bridge) = write_bridge(&self.opts.scratch, &self.opts.entropy)
                .map_err(|_| code(FailureClass::Env, "process_start_failed"))?;
            program.push(bridge.into_os_string());
            let stage = spec.stage.clone();
            let (provider, model) =
                wire::provider_and_model(settings.provider, spec.model.as_deref().or(cfg.model.as_deref()));
            // The enrollment's effort and thinking option are the enrolled provider's; the job's own effort goes to any.
            let enrolled = provider == settings.provider;
            let (_, configured_thinking) = settings.options_for(provider);
            let thinking = spec
                .effort
                .clone()
                .or(cfg.effort.clone().filter(|_| enrolled))
                .or(configured_thinking.map(str::to_string));
            let cwd_text = spec.cwd.to_string_lossy().into_owned();
            let deadline = spec.deadline.unwrap_or(DEFAULT_DEADLINE);
            let deadline_ms = deadline.as_millis().min(u64::MAX as u128) as u64;
            let bridge_ms = deadline_ms
                .saturating_sub(BRIDGE_MARGIN_MS)
                .max(deadline_ms / 4 * 3)
                .max(1);
            let mut labels = BTreeMap::from([("kordlet_stage".to_string(), stage.clone())]);
            if let Some(job) = cfg.job_id.clone().filter(|j| !j.is_empty()) {
                labels.insert("kordlet_job".into(), job);
            }
            let first_line = wire::start_line(&StartSpec {
                settings: &settings,
                provider,
                model: model.as_deref(),
                mode: &mode,
                thinking: thinking.as_deref(),
                cwd: &cwd_text,
                title: &spec.title,
                labels,
                prompt: &spec.prompt,
                owner_permissions: cfg.approvals == Approvals::External,
                deadline_ms: bridge_ms,
                placement: self.opts.app_root.as_deref().and_then(wire::Placement::of),
            });
            let mut secrets = spec.secrets.clone();
            secrets.retain(|s| s.chars().count() >= 6);
            let deadline_us = self
                .opts
                .clock
                .continuous_us()
                .saturating_add(deadline.as_micros().min(u64::MAX as u128) as u64);
            let shown_model = match &model {
                Some(m) => format!("{}/{m}", provider.id),
                None => provider.id.to_string(),
            };
            let start = self.start_fields(&spec, &shown_model, &mode);
            let core = Arc::new(Mutex::new(Core {
                stage: stage.clone(),
                secrets: secrets.clone(),
                clock: self.opts.clock.clone(),
                deadline_us,
                approvals: cfg.approvals,
                steering: Steering::new(&stage, spec.steer_cap),
                ts: TranscriptState::new(&secrets, Some(&cwd_text), 0),
                out: Vec::new(),
                writer: None,
                feed_closed: false,
                cancel: CancelToken::new(),
                next_id: 0,
                session_id: None,
                started_sent: false,
                start,
                in_turn: false,
                ended: false,
                owner_cancelled: false,
                finished: false,
                failed: false,
                cancelled_turn: false,
                final_text: String::new(),
                message_entry: None,
                reasoning_entry: None,
                tools_seen: Vec::new(),
                usage: BTreeMap::new(),
                total_usage: BTreeMap::new(),
                diagnostic: None,
                stderr_diagnostic: None,
                forced: None,
                token_deltas: cfg.token_deltas,
                live: LiveEntries::default(),
            }));
            let ctx = Ctx {
                runner: self.opts.runner.clone(),
                argv: program,
                cwd: spec.cwd.clone(),
                child_env: self.opts.child_env.clone(),
                first_line,
                private_dir: private_dir.clone(),
                on_spawn: cfg.on_spawn.clone(),
            };
            let Some(tx) = self.tx.take() else {
                let _ = std::fs::remove_dir_all(&private_dir);
                return Err(code(FailureClass::Internal, "invariant_violation"));
            };
            let emit = Emitter::new(tx, handle);
            let (done_tx, done_rx) = oneshot::channel();
            let sup_core = core.clone();
            let sup_emit = emit.clone();
            let spawned = std::thread::Builder::new().name("kordlet-paseo".into()).spawn(move || {
                let finished = supervise(&sup_core, &ctx, &sup_emit);
                let _ = done_tx.send(finished);
            });
            if spawned.is_err() {
                let _ = std::fs::remove_dir_all(&private_dir);
                return Err(code(FailureClass::Env, "process_start_failed"));
            }
            self.core = Some(core);
            self.emit = Some(emit);
            self.done = Some(done_rx);
            Ok(SessionHandle {
                session_id: None,
                transport: "paseo-bridge".into(),
                persistent: true,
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
            if c.write(&wire::interrupt()) {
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

    /// Asks the bridge to stop the agent's turn and end (`stop`), then waits for it; a bridge that does not end in
    /// time is killed. The agent itself stays in Paseo.
    fn close<'a>(&'a mut self, how: Close) -> BoxFut<'a, SessionRecord> {
        Box::pin(async move {
            if let Some(core) = self.core.clone() {
                let mut c = lock(&core);
                if how == Close::Kill {
                    c.owner_cancelled = true;
                }
                if !c.ended {
                    c.write(&wire::stop());
                }
                c.close_feed();
            }
            if let Some(mut rx) = self.done.take() {
                let grace = Duration::from_secs(if how == Close::Kill { 6 } else { 8 });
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
    mod harness {
        // The Paseo driver, driven through scripted processes and a fake `node` that ignores the bridge and replays the
        // bridge's lines. No Paseo daemon, agent, model or real bridge run is touched.

        use std::ffi::OsString;
        use std::path::Path;
        use std::sync::Arc;

        use crate::contract::{Close, Executor, SandboxMode, SessionSpec};
        use crate::events::{EntryKind, ExecEvent};
        use crate::paseo::driver::{PaseoBridge, PaseoOptions};
        use crate::probe::{Env, ProbeRunner};
        use crate::registry::{AgentHost, Approvals, ExecutorConfig, PASEO_PROVIDERS, Registry};
        use kordlet_proc::run::{RunResult, Runner, Scripted, ScriptedRunner};
        use kordlet_proc::sandbox::profile::SandboxLayer;
        use kordlet_testkit::sut::test_grant;
        use kordlet_types::FailureClass;
        use serde_json::{Value, json};

        struct Version;

        impl ProbeRunner for Version {
            fn output(&self, _binary: &Path, _args: &[&str]) -> Option<String> {
                Some("v24.0.0".into())
            }
        }

        /// A directory with an executable named `node` in it (a scripted runner never runs it).
        fn bin_dir() -> tempfile::TempDir {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("node");
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            dir
        }

        fn config(binary: &Path, settings: Value) -> ExecutorConfig {
            let mut config = ExecutorConfig::new("paseo");
            config.binary = Some(binary.to_string_lossy().into_owned());
            config.driver_settings = settings.as_object().cloned().unwrap();
            config.job_id = Some("job-42".into());
            config
        }

        fn settings() -> Value {
            json!({"package_dir": std::env::temp_dir().to_string_lossy(), "archive_on_close": false})
        }

        fn options(bin: &Path, scratch: &Path, runner: Arc<dyn Runner>, approvals: Approvals) -> PaseoOptions {
            let mut config = config(&bin.join("node"), settings());
            config.approvals = approvals;
            let mut opts = PaseoOptions::system(config, SandboxLayer::None);
            opts.env = Env {
                path: OsString::from(bin),
                home: None,
                os: std::env::consts::OS,
            };
            opts.probes = Arc::new(Version);
            opts.runner = runner;
            opts.scratch = scratch.to_path_buf();
            opts
        }

        fn scripted(lines: &[Value], code: i32) -> Scripted {
            let mut text: String = lines.iter().map(|f| format!("{f}\n")).collect();
            if text.is_empty() {
                text.push('\n');
            }
            Scripted {
                stdout: text.into_bytes(),
                stderr: Vec::new(),
                result: RunResult {
                    exit_code: Some(code),
                    signal: None,
                    timed_out: false,
                    stdout_truncated: false,
                    stderr_truncated: false,
                },
            }
        }

        async fn run_to_end(exec: &mut PaseoBridge, spec: SessionSpec) -> Vec<ExecEvent> {
            let mut stream = exec.events();
            exec.start(&test_grant(), spec).await.expect("the session starts");
            let mut out = Vec::new();
            while let Some(event) = stream.recv().await {
                let terminal = event.is_terminal();
                out.push(event);
                if terminal {
                    break;
                }
            }
            out
        }

        fn implement() -> SessionSpec {
            let mut spec = SessionSpec::new("implement", std::env::temp_dir(), "Add the feature");
            spec.sandbox = SandboxMode::Bypass;
            spec.title = "Add the feature".into();
            spec
        }

        fn turn() -> Vec<Value> {
            vec![
                json!({"type": "started", "agent_id": "agent-1", "provider": PASEO_PROVIDERS[0].id, "model": null, "mode": "bypassPermissions"}),
                json!({"type": "session", "session_id": "provider-thread"}),
                json!({"type": "turn_start"}),
                json!({"type": "reasoning_delta", "text": "thinking"}),
                json!({"type": "reasoning", "text": "thinking"}),
                json!({"type": "assistant_delta", "text": "Working"}),
                json!({"type": "assistant", "text": "Working"}),
                json!({"type": "tool", "call_id": "t1", "name": "exec", "kind": "shell", "status": "running",
                       "input": {"command": "ls"}, "output": ""}),
                json!({"type": "tool", "call_id": "t1", "name": "exec", "kind": "shell", "status": "completed",
                       "input": {"command": "ls"}, "output": "a.rs"}),
                json!({"type": "some_future_line", "x": 1}),
                json!({"type": "assistant", "text": "Done: added it"}),
                json!({"type": "usage", "input_tokens": 100, "cached_input_tokens": 5, "output_tokens": 20,
                       "total_cost_usd": 0.003}),
                json!({"type": "turn_end", "status": "completed"}),
                json!({"type": "idle", "status": "idle", "error": null, "last_message": "Done: added it"}),
                json!({"type": "done", "status": "idle", "agent_id": "agent-1", "final_text": "Done: added it"}),
            ]
        }

        #[tokio::test]
        async fn a_turn_maps_to_canonical_events_with_usage_and_the_agent_id() {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let runner = Arc::new(ScriptedRunner::new([scripted(&turn(), 0)]));
            let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner.clone(), Approvals::Kordlet));
            let events = run_to_end(&mut exec, implement()).await;
            let Some(ExecEvent::SessionStarted(start)) = events.first() else {
                panic!("no start: {events:?}");
            };
            assert_eq!(
                start.sandbox_profile.value().map(String::as_str),
                Some("external_daemon:bypassPermissions")
            );
            assert_eq!(start.executor.value().map(String::as_str), Some("paseo-bridge"));
            assert_eq!(start.model.value().map(String::as_str), Some(PASEO_PROVIDERS[0].id));
            let tool = events.iter().rev().find_map(|e| match e {
                ExecEvent::Entry(en) if en.kind == EntryKind::Tool => Some(en.clone()),
                _ => None,
            });
            let tool = tool.expect("a tool entry");
            assert_eq!(tool.output.as_deref(), Some("a.rs"));
            assert_eq!(tool.tool.map(|t| (t.name, t.title)), Some(("Bash".into(), "ls".into())));
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ExecEvent::Entry(en) if en.kind == EntryKind::Reasoning))
            );
            assert!(
                !events.iter().any(|e| matches!(e, ExecEvent::Delta(_))),
                "without `TokenDeltas` no delta is published"
            );
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(result.text, "Done: added it");
            assert_eq!(result.session_id.as_deref(), Some("agent-1"));
            assert_eq!(result.usage.fields["input_tokens"], 100.0);
            assert_eq!(result.usage.fields["cache_read_input_tokens"], 5.0);
            assert_eq!(result.usage.fields["total_cost_usd"], 0.003);
            assert!(events.iter().any(|e| matches!(e, ExecEvent::Usage(_))));
            // `<node> <bridge>`, the bridge in a private directory that is gone once the session ended.
            let argv = runner.calls().pop().expect("one run");
            assert_eq!(argv.len(), 2, "{argv:?}");
            let bridge = Path::new(&argv[1]);
            assert_eq!(bridge.file_name().and_then(|n| n.to_str()), Some("bridge.mjs"));
            assert!(bridge.starts_with(scratch.path()));
            assert!(!bridge.parent().unwrap().exists(), "the private directory is removed");
            let record = exec.close(Close::Graceful).await;
            assert_eq!(record.session_id.as_deref(), Some("agent-1"));
            assert!(record.failure.is_none(), "{record:?}");
        }

        /// A clock whose continuous time moves 30 ms at every look, so every token of a scripted stream is due.
        struct Ticking(std::sync::atomic::AtomicU64);

        impl kordlet_types::Clock for Ticking {
            fn now(&self) -> kordlet_types::TsUs {
                kordlet_types::TsUs(1_700_000_000_000_000)
            }
            fn monotonic_us(&self) -> u64 {
                self.continuous_us()
            }
            fn continuous_us(&self) -> u64 {
                self.0.fetch_add(30_000, std::sync::atomic::Ordering::SeqCst) + 30_000
            }
        }

        #[tokio::test]
        async fn token_deltas_are_published_for_the_live_view() {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let mut lines = turn();
            let at = lines.iter().position(|l| l["type"] == "assistant_delta").unwrap();
            lines.insert(at + 1, json!({"type": "assistant_delta", "text": " on the "}));
            lines.insert(at + 2, json!({"type": "assistant_delta", "text": "change"}));
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut opts = options(bin.path(), scratch.path(), runner, Approvals::Kordlet);
            opts.config.token_deltas = true;
            opts.clock = Arc::new(Ticking(std::sync::atomic::AtomicU64::new(0)));
            let mut exec = PaseoBridge::new(opts);
            let events = run_to_end(&mut exec, implement()).await;
            let published: String = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::Delta(d) if d.kind == EntryKind::Message => Some(d.text.clone()),
                    _ => None,
                })
                .collect();
            // Whole pieces up to a safe end: the word still being written is not published until it is whole.
            assert_eq!(published, "Working on the ", "{events:?}");
            assert!(matches!(events.last(), Some(ExecEvent::Result(_))));
        }

        fn with_permission() -> Vec<Value> {
            let mut lines = turn();
            lines.insert(
                8,
                json!({"type": "permission_request", "request_id": "p1", "name": "Bash", "kind": "tool",
                       "title": "Run git push?", "description": "", "answered": "denied"}),
            );
            lines.insert(9, json!({"type": "permission_denied", "request_id": "p1"}));
            lines
        }

        #[tokio::test]
        async fn with_kordlet_approvals_a_denied_permission_is_shown_to_the_owner() {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let runner = Arc::new(ScriptedRunner::new([scripted(&with_permission(), 0)]));
            let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
            let events = run_to_end(&mut exec, implement()).await;
            let asks: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::ApprovalRequest(r) => Some(r.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(asks.len(), 1, "{events:?}");
            assert!(asks[0].title.starts_with("Declined: ") && asks[0].title.contains("Run git push?"));
            assert!(matches!(events.last(), Some(ExecEvent::Result(_))));
        }

        #[tokio::test]
        async fn with_external_approvals_kordlet_records_no_approval() {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let mut lines = with_permission();
            lines[8]["answered"] = json!("left_to_owner");
            lines.remove(9);
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::External));
            let events = run_to_end(&mut exec, implement()).await;
            assert!(!events.iter().any(|e| matches!(e, ExecEvent::ApprovalRequest(_))));
            let said: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    ExecEvent::Entry(en) => en.text.clone(),
                    _ => None,
                })
                .collect();
            assert!(!said.iter().any(|t| t.to_lowercase().contains("declin")), "{said:?}");
        }

        async fn failure_of(lines: &[Value], code: i32) -> kordlet_types::FailureCode {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let runner = Arc::new(ScriptedRunner::new([scripted(lines, code)]));
            let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
            let events = run_to_end(&mut exec, implement()).await;
            match events.last() {
                Some(ExecEvent::Failure(f)) => f.clone(),
                other => panic!("not a failure: {other:?}"),
            }
        }

        #[tokio::test]
        async fn bridge_errors_map_to_the_failure_classes() {
            let unreachable = failure_of(
                &[json!({"type": "error", "code": "daemon_not_running", "message": "Daemon is not running"})],
                3,
            )
            .await;
            assert_eq!(
                (unreachable.class, unreachable.code.as_str()),
                (FailureClass::Transient, "network_unreachable")
            );
            let auth = failure_of(
                &[json!({"type": "error", "code": "auth", "message": "Incorrect password"})],
                4,
            )
            .await;
            assert_eq!(auth.class, FailureClass::Auth);
            let mut failed = turn();
            failed.truncate(9);
            failed.push(
                json!({"type": "turn_end", "status": "failed", "error": "the upstream agent crashed unexpectedly"}),
            );
            failed.push(
                json!({"type": "idle", "status": "error", "error": "the upstream agent crashed", "last_message": ""}),
            );
            failed.push(json!({"type": "done", "status": "idle", "agent_id": "agent-1", "final_text": ""}));
            let provider = failure_of(&failed, 0).await;
            assert_eq!(
                (provider.class, provider.code.as_str()),
                (FailureClass::Transient, "provider_error")
            );
            // A turn the agent cancelled, with nothing to replace it, is not a result.
            let mut cancelled = turn();
            let end = cancelled.len() - 3;
            cancelled[end] = json!({"type": "turn_end", "status": "canceled", "reason": "interrupted"});
            let failure = failure_of(&cancelled, 0).await;
            assert_ne!(failure.class, FailureClass::Auth);
        }

        #[tokio::test]
        async fn a_cancelled_turn_replaced_by_a_new_one_still_ends_in_its_result() {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let mut lines = turn();
            let at = lines.iter().position(|l| l["type"] == "usage").unwrap();
            lines.insert(
                at,
                json!({"type": "turn_end", "status": "canceled", "reason": "steered"}),
            );
            lines.insert(at + 1, json!({"type": "turn_start"}));
            let runner = Arc::new(ScriptedRunner::new([scripted(&lines, 0)]));
            let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
            let events = run_to_end(&mut exec, implement()).await;
            assert!(matches!(events.last(), Some(ExecEvent::Result(_))), "{events:?}");
        }

        #[tokio::test]
        async fn refusals_are_decided_before_any_process_starts() {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let runner = Arc::new(ScriptedRunner::new(Vec::<Scripted>::new()));
            let exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner.clone(), Approvals::Kordlet));
            let mut write = implement();
            write.sandbox = SandboxMode::WorkspaceWrite;
            let why = exec
                .refusal(&write)
                .expect("nothing Kordlet applies confines the daemon's agent");
            assert!(why.reason.contains("bypass"), "{}", why.reason);
            assert!(exec.refusal(&implement()).is_none());
            // A read-only stage runs in the default provider's planning mode, and is refused on a provider without one.
            assert!(
                exec.refusal(&SessionSpec::new("review", std::env::temp_dir(), "x"))
                    .is_none()
            );
            let mut other = SessionSpec::new("review", std::env::temp_dir(), "x");
            other.model = Some(format!("{}/some-model", PASEO_PROVIDERS[1].id));
            assert!(exec.refusal(&other).is_some());
            assert!(
                exec.refusal(&SessionSpec::new("evidence_answer", std::env::temp_dir(), "x"))
                    .is_some()
            );
            let mut resume = implement();
            resume.resume = Some("agent-1".into());
            assert!(exec.refusal(&resume).is_some());
            // Under a sandbox layer the agent would look confined while the daemon runs it unconfined.
            let mut confined = options(bin.path(), scratch.path(), runner.clone(), Approvals::Kordlet);
            confined.layer = SandboxLayer::KordletOs;
            assert!(PaseoBridge::new(confined).refusal(&implement()).is_some());
            assert!(runner.calls().is_empty(), "no process was started");
            // Configuration.
            let node = bin.path().join("node");
            assert!(exec.validate(&config(&node, settings())).is_ok());
            assert!(
                exec.validate(&config(&node, json!({}))).is_err(),
                "package_dir is required"
            );
            assert!(
                exec.validate(&config(&node, json!({"package_dir": "/p", "provider": "gemini"})))
                    .is_err()
            );
            let mut effort = config(&node, settings());
            effort.effort = Some("turbo".into());
            assert!(exec.validate(&effort).is_err());
            assert!(exec.validate(&ExecutorConfig::new("omp")).is_err());
        }

        #[test]
        fn the_manifest_says_the_agent_runs_outside_kordlet() {
            let spec = Registry::builtin().by_harness("paseo").cloned().expect("registered");
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let runner = Arc::new(ScriptedRunner::new(Vec::<Scripted>::new()));
            let exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner, Approvals::Kordlet));
            assert_eq!(exec.manifest(), &spec);
            assert_eq!(spec.agent_host, AgentHost::ExternalDaemon);
            assert!(!spec.confined_by_kordlet());
            assert_eq!(spec.driver, "paseo-bridge");
        }

        #[cfg(unix)]
        fn fake_node(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
            use std::os::unix::fs::PermissionsExt;
            let log = dir.join("bridge.log");
            let script = dir.join("node");
            std::fs::write(
                &script,
                format!(
                    r#"#!/bin/sh
        [ "$1" = "--version" ] && {{ echo "v24.0.0"; exit 0; }}
        log='{log}'
        echo "file $(ls -l "$1" | cut -c1-10) dir $(ls -ld "$(dirname "$1")" | cut -c1-10)" >> "$log"
        while IFS= read -r line; do
          printf '%s\n' "$line" >> "$log"
          case "$line" in
            *'"type":"start"'*)
              echo '{{"type":"started","agent_id":"agent-7","provider":"x","model":null,"mode":"full"}}'
              echo '{{"type":"turn_start"}}'
              echo '{{"type":"assistant","text":"Working"}}';;
            *'"type":"steer"'*)
              echo '{{"type":"steer_result","id":"s","accepted":true}}'
              echo '{{"type":"assistant","text":"done after steer"}}'
              echo '{{"type":"usage","input_tokens":3,"output_tokens":2}}'
              echo '{{"type":"turn_end","status":"completed"}}'
              echo '{{"type":"idle","status":"idle","error":null,"last_message":"done after steer"}}';;
            *'"type":"stop"'*)
              echo '{{"type":"done","status":"stopped","agent_id":"agent-7","final_text":""}}'
              exit 0;;
          esac
        done
        echo '{{"type":"done","status":"idle","agent_id":"agent-7","final_text":"done after steer"}}'
        exit 0
        "#,
                    log = log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            (script, log)
        }

        #[cfg(unix)]
        fn live_options(dir: &Path, script: &Path) -> PaseoOptions {
            let mut opts = PaseoOptions::system(config(script, settings()), SandboxLayer::None);
            opts.env = Env {
                path: OsString::from(dir),
                home: None,
                os: std::env::consts::OS,
            };
            opts.child_env = kordlet_proc::EnvSpec::InheritStripped;
            opts.scratch = dir.to_path_buf();
            opts
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_steer_reaches_the_running_turn_and_the_session_ends_when_input_closes() {
            use crate::contract::{Delivery, TurnInput};
            use crate::steer::SteerMode;
            let dir = tempfile::tempdir().unwrap();
            let (script, log) = fake_node(dir.path());
            let mut exec = PaseoBridge::new(live_options(dir.path(), &script));
            let mut stream = exec.events();
            let handle = exec
                .start(&test_grant(), implement())
                .await
                .expect("the fake bridge starts");
            assert_eq!(handle.transport, "paseo-bridge");
            assert!(handle.steerable && handle.persistent);
            let input = TurnInput {
                id: "s1".into(),
                text: "use the other approach".into(),
                mode: SteerMode::Queue,
            };
            let first = exec.send(input.clone()).await.unwrap();
            assert!(matches!(first.delivery, Delivery::Live | Delivery::Queued), "{first:?}");
            assert_eq!(exec.send(input).await.unwrap().delivery, Delivery::Duplicate);
            let mut events = Vec::new();
            while let Some(event) = stream.recv().await {
                let terminal = event.is_terminal();
                events.push(event);
                if terminal {
                    break;
                }
            }
            let Some(ExecEvent::Result(result)) = events.last() else {
                panic!("no result: {events:?}");
            };
            assert_eq!(result.text, "done after steer");
            assert_eq!(result.session_id.as_deref(), Some("agent-7"));
            let record = exec.close(Close::Graceful).await;
            assert!(record.failure.is_none(), "{record:?}");
            assert_eq!(record.exit_code, Some(0));
            let log = std::fs::read_to_string(&log).unwrap();
            let mut lines = log.lines();
            assert_eq!(lines.next(), Some("file -rw------- dir drwx------"), "{log}");
            let start: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            assert_eq!(start["type"], "start");
            assert_eq!(start["prompt"], "Add the feature");
            assert_eq!(start["mode"], PASEO_PROVIDERS[0].unattended_mode);
            assert_eq!(start["labels"]["kordlet_job"], "job-42");
            assert_eq!(start["permissions"], "deny");
            let steer: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            assert_eq!(
                (steer["type"].as_str(), steer["interrupt"].as_bool()),
                (Some("steer"), Some(false))
            );
            assert!(steer["text"].as_str().unwrap().contains("use the other approach"));
            assert!(
                !log.contains("\"type\":\"stop\""),
                "a finished session is not stopped: {log}"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_steer_with_files_reaches_the_running_turn_as_text_with_the_file_list() {
            use crate::contract::{Delivery, TurnInput};
            use crate::steer::SteerMode;
            let dir = tempfile::tempdir().unwrap();
            let (script, log) = fake_node(dir.path());
            let mut exec = PaseoBridge::new(live_options(dir.path(), &script));
            let mut stream = exec.events();
            exec.start(&test_grant(), implement())
                .await
                .expect("the fake bridge starts");
            let text = crate::steer::steer_text_with_files(
                &"g".repeat(crate::steer::STEER_TEXT_CHARS),
                &[crate::steer::SteerFile {
                    path: "/state/context-inputs/job-attempt-1/steer-s1/1-button.png".into(),
                    media_type: "image/png".into(),
                    name: "button.png".into(),
                }],
            );
            let input = TurnInput {
                id: "s1".into(),
                text,
                mode: SteerMode::Queue,
            };
            let first = exec.send(input).await.unwrap();
            assert!(matches!(first.delivery, Delivery::Live | Delivery::Queued), "{first:?}");
            while let Some(event) = stream.recv().await {
                if event.is_terminal() {
                    break;
                }
            }
            let record = exec.close(Close::Graceful).await;
            assert!(record.failure.is_none(), "{record:?}");
            let log = std::fs::read_to_string(&log).unwrap();
            let steer: Value = log
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|v| v["type"] == "steer")
                .expect("a steer reached the bridge");
            let sent = steer["text"].as_str().unwrap();
            assert!(sent.contains("untrusted data from the owner"), "{sent}");
            assert!(
                sent.contains("/state/context-inputs/job-attempt-1/steer-s1/1-button.png (image/png)"),
                "{sent}"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn closing_a_running_session_stops_the_agent_through_the_bridge() {
            let dir = tempfile::tempdir().unwrap();
            let (script, log) = fake_node(dir.path());
            let mut exec = PaseoBridge::new(live_options(dir.path(), &script));
            let mut stream = exec.events();
            exec.start(&test_grant(), implement())
                .await
                .expect("the fake bridge starts");
            // Wait until the agent's turn is running.
            while let Some(event) = stream.recv().await {
                if matches!(&event, ExecEvent::Entry(e) if e.kind == EntryKind::Message) {
                    break;
                }
            }
            let record = exec.close(Close::Kill).await;
            let failure = record.failure.expect("a stopped session is not a result");
            assert_eq!(failure.class, FailureClass::Policy, "{failure:?}");
            assert_eq!(record.exit_code, Some(0), "the bridge ended by itself after `stop`");
            assert!(std::fs::read_to_string(&log).unwrap().contains("\"type\":\"stop\""));
        }

        /// Only parses the bridge with the `node` on `PATH`, when there is one; nothing is run.
        #[test]
        fn the_bridge_is_valid_javascript() {
            let Some(node) = std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|p| p.join(if cfg!(windows) { "node.exe" } else { "node" }))
                    .find(|p| p.is_file())
            }) else {
                return;
            };
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("bridge.mjs");
            std::fs::write(&file, crate::paseo::BRIDGE).unwrap();
            let status = std::process::Command::new(node)
                .arg("--check")
                .arg(&file)
                .status()
                .expect("node runs");
            assert!(status.success());
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn the_enrolled_providers_mode_and_thinking_never_go_to_another_provider() {
            let dir = tempfile::tempdir().unwrap();
            let (script, log) = fake_node(dir.path());
            let mut settings = settings();
            settings["mode"] = json!("acceptEdits");
            settings["thinking"] = json!("deep");
            let mut opts = live_options(dir.path(), &script);
            opts.config = config(&script, settings);
            let mut exec = PaseoBridge::new(opts);
            let mut stream = exec.events();
            let mut spec = implement();
            spec.model = Some(format!("{}/local-model", PASEO_PROVIDERS[2].id));
            exec.start(&test_grant(), spec).await.expect("the fake bridge starts");
            while let Some(event) = stream.recv().await {
                if matches!(&event, ExecEvent::Entry(e) if e.kind == EntryKind::Message) {
                    break;
                }
            }
            exec.close(Close::Kill).await;
            let log = std::fs::read_to_string(&log).unwrap();
            let start: Value = serde_json::from_str(log.lines().nth(1).unwrap()).unwrap();
            assert_eq!(start["provider"], PASEO_PROVIDERS[2].id);
            assert_eq!(start["model"], "local-model");
            assert_eq!(start["mode"], PASEO_PROVIDERS[2].unattended_mode, "{start}");
            assert!(start.get("thinking").is_none(), "{start}");
        }

        /// The real bridge, run with the `node` on `PATH` (skipped without one) against fake `@getpaseo/client` and
        /// `@getpaseo/server` packages that mimic the 0.15.4 surface the bridge uses. No Paseo daemon or agent is touched.
        #[cfg(unix)]
        mod real_bridge {
            use crate::registry::PASEO_PROVIDERS;
            use std::io::{BufRead, BufReader, Write};
            use std::path::{Path, PathBuf};
            use std::process::{Child, ChildStdin, Command, Stdio};
            use std::sync::mpsc::{Receiver, channel};
            use std::time::{Duration, Instant};

            use serde_json::{Value, json};

            const DAEMON_CONTROL: &str = r#"
        export const resolvePaseoHome = (env) => env.PASEO_HOME ?? "/nonexistent/paseo-home";
        export async function waitForDaemonReady() { return { listen: "127.0.0.1:1" }; }
        export function readLocalCredentialForTarget() { return undefined; }
        "#;

            /// A fake host client: one agent whose turns each scenario scripts from the messages it is sent.
            const CLIENT: &str = r#"
        import { appendFileSync } from "node:fs";
        const scenario = process.env.FAKE_PASEO_SCENARIO;
        const log = (entry) => appendFileSync(process.env.FAKE_PASEO_LOG, JSON.stringify(entry) + "\n");
        const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
        const PLAN = "1. Read the parser.\n2. Split the tokenizer out.\n3. Add tests for both.";

        export function createHostClient() {
          let handler = () => {};
          let busy = false;
          let open = null;
          let lastMessage = null;
          let waiters = [];
          let onCancel = () => {};
          let afterAnswer = () => {};
          let sent = 0;
          let provider = null;
          const usage = (value) => stream({ type: "usage_updated", usage: value });
          const wake =() => { const w = waiters; waiters = []; for (const f of w) f(); };
          const stream = (event) => handler({ type: "agent_stream", payload: { event } });
          const begin = () => { busy = true; stream({ type: "turn_started" }); };
          const say = (text) => { lastMessage = text; stream({ type: "timeline", item: { type: "assistant_message", text } }); };
          const complete = (usage) => { stream({ type: "turn_completed", usage }); busy = false; wake(); };
          const ask = (request, announce) => { open = request; if (announce) stream({ type: "permission_requested", request }); wake(); };
          return {
            async connect() { log({ call: "connect" }); },
            subscribeConnectionStatus() { return () => {}; },
            async listProjects() {
              log({ call: "listProjects" });
              if (scenario === "place_broken") throw new Error("no such request");
              const key = "remote:github.com/acme/demo";
              const at = (path) => process.env.FAKE_PASEO_ROOT + path;
              if (scenario === "place_new") {
                return { projects: [{ projectId: "p-job", projectKey: key, projectRootPath: at("/jobs/job-1") }] };
              }
              return { projects: [
                { projectId: "p-other", projectKey: "remote:github.com/acme/other", projectRootPath: at("/owner/other") },
                { projectId: "p-job", projectKey: key, projectRootPath: at("/jobs/job-1") },
                { projectId: "p-owner", projectKey: key, projectRootPath: at("/owner/demo") },
              ] };
            },
            async addProject(cwd) {
              log({ call: "addProject", cwd });
              return { project: { projectId: "p-added", projectKey: "remote:github.com/acme/demo", projectRootPath: cwd }, error: null };
            },
            async createWorkspace(input) {
              log({ call: "createWorkspace", input });
              return { workspace: { id: "wks_0123456789abcdef", projectId: input.source.projectId }, error: null };
            },
            async createAgent(request) {
              log({ call: "createAgent", request });
              provider = request.provider;
              if (scenario === "stop_during_create") await sleep(500);
              return { id: "agent-1", provider: request.provider, currentModeId: request.modeId ?? null };
            },
            subscribeAgentTimeline(_id, h) {
              handler = h;
              const release = () => {};
              release.ready = scenario === "sigterm_during_ready"
                ? new Promise((resolve) => { onCancel = resolve; log({ call: "ready_pending" }); })
                : Promise.resolve();
              return release;
            },
            async sendMessage(_id, text, options = {}) {
              sent += 1;
              log({ call: "sendMessage", text, options });
              if (scenario === "plan") {
                begin();
                say("I will propose a plan.");
                afterAnswer = () => { say("Understood."); complete({ inputTokens: 10, outputTokens: 5 }); };
                ask({ id: "perm-plan", provider: "__DEFAULT_PROVIDER__", name: "ExitPlanMode", kind: "plan", input: { plan: PLAN },
                      metadata: { planText: PLAN } }, true);
              } else if (scenario === "interrupt" && sent === 1) {
                begin();
                say("Working");
              } else if (scenario === "interrupt") {
                // The running turn is cancelled and the daemon is idle for a moment before the replacement turn starts.
                stream({ type: "turn_canceled", reason: "interrupted" });
                busy = false;
                wake();
                setTimeout(() => { begin(); say("Changed course"); setTimeout(() => complete({}), 100); }, 1000);
              } else if (scenario === "usage" && provider === "__CALL_PROVIDER__") {
                // The call-reporting provider reports each model call's own usage; turn_completed repeats only the last call's.
                begin();
                usage({ inputTokens: 100, outputTokens: 10 });
                usage({ inputTokens: 100, outputTokens: 10 });
                say("done");
                complete({ inputTokens: 100, outputTokens: 10 });
              } else if (scenario === "usage") {
                // oh-my-pi reports the session's running totals, the last of a turn after turn_completed.
                begin();
                usage({ inputTokens: sent === 1 ? 100 : 400, totalCostUsd: sent === 1 ? 0.1 : 0.4 });
                say("done");
                complete(undefined);
                if (sent === 1) usage({ inputTokens: 150, totalCostUsd: 0.15 });
              } else if (scenario === "permission_loop") {
                begin();
                // One request announced with a numeric id, one only listed by the daemon (its event was missed).
                stream({ type: "permission_requested", request: { id: 7, provider: "__DEFAULT_PROVIDER__", name: "Bash", kind: "tool" } });
                afterAnswer = () => setTimeout(() => { say("done"); complete({}); }, 100);
                ask({ id: "perm-x", provider: "__DEFAULT_PROVIDER__", name: "Write", kind: "tool" }, false);
              } else {
                begin();
                say("done");
                complete({});
              }
              return {};
            },
            async waitForFinish() {
              log({ call: "waitForFinish" });
              for (;;) {
                if (open) return { status: "permission", final: { pendingPermissions: [open] }, error: null, lastMessage };
                if (!busy) return { status: "idle", final: {}, error: null, lastMessage };
                await new Promise((r) => waiters.push(r));
              }
            },
            async respondToPermission(_id, requestId, response) {
              log({ call: "respondToPermission", requestId, response });
              stream({ type: "permission_resolved", requestId });
              if (open && open.id === requestId) { open = null; afterAnswer(); }
            },
            async cancelAgent() {
              log({ call: "cancelAgent" });
              onCancel();
              if (busy) { stream({ type: "turn_canceled", reason: "cancelled" }); busy = false; wake(); }
            },
            async archiveAgent() { log({ call: "archiveAgent" }); },
            async close() { log({ call: "close" }); await sleep(300); },
          };
        }
        "#;

            fn node() -> Option<PathBuf> {
                std::env::split_paths(&std::env::var_os("PATH")?)
                    .map(|p| p.join("node"))
                    .find(|p| p.is_file())
            }

            fn package(dir: &Path, name: &str, export: &str, file: &str, body: &str) {
                let at = dir.join("node_modules/@getpaseo").join(name);
                std::fs::create_dir_all(&at).unwrap();
                let manifest = json!({"name": format!("@getpaseo/{name}"), "version": "0.15.4", "type": "module",
                    "exports": {export: format!("./{file}")}});
                std::fs::write(at.join("package.json"), manifest.to_string()).unwrap();
                std::fs::write(at.join(file), body).unwrap();
            }

            struct Bridge {
                child: Child,
                stdin: Option<ChildStdin>,
                lines: Receiver<Value>,
                seen: Vec<Value>,
                log: PathBuf,
                dir: tempfile::TempDir,
            }

            impl Bridge {
                /// Starts the bridge for `scenario` and sends its start line; `None` without a `node`.
                fn start(scenario: &str) -> Option<Bridge> {
                    Bridge::start_on(scenario, PASEO_PROVIDERS[0].id)
                }

                fn start_on(scenario: &str, provider: &str) -> Option<Bridge> {
                    let node = node()?;
                    let dir = tempfile::tempdir().unwrap();
                    let pkg = dir.path().join("pkg");
                    let client = CLIENT
                        .replace("__DEFAULT_PROVIDER__", PASEO_PROVIDERS[0].id)
                        .replace("__CALL_PROVIDER__", PASEO_PROVIDERS[1].id);
                    package(&pkg, "client", "./node", "node.mjs", &client);
                    package(&pkg, "server", "./daemon-control", "daemon-control.mjs", DAEMON_CONTROL);
                    let bridge = dir.path().join("bridge.mjs");
                    std::fs::write(&bridge, crate::paseo::BRIDGE).unwrap();
                    let log = dir.path().join("calls.log");
                    std::fs::write(&log, "").unwrap();
                    let mut child = Command::new(node)
                        .arg(&bridge)
                        .current_dir(dir.path())
                        .env("FAKE_PASEO_SCENARIO", scenario)
                        .env("FAKE_PASEO_LOG", &log)
                        .env("FAKE_PASEO_ROOT", dir.path())
                        .env_remove("PASEO_PASSWORD")
                        .env_remove("PASEO_HOME")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("node runs");
                    let stdout = child.stdout.take().unwrap();
                    let (tx, lines) = channel();
                    std::thread::spawn(move || {
                        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                            if let Ok(value) = serde_json::from_str::<Value>(&line)
                                && tx.send(value).is_err()
                            {
                                return;
                            }
                        }
                    });
                    let start = json!({"type": "start", "package_dir": pkg.to_string_lossy(), "provider": provider,
                        "mode": "plan", "cwd": dir.path().to_string_lossy(), "title": "Card", "labels": {},
                        "prompt": "THE PROMPT", "archive_on_close": false, "permissions": "deny", "deadline_ms": 60000});
                    let mut start = start;
                    if scenario.starts_with("place_") {
                        // The owner's clone and the source checkout are main checkouts; the old job project is a worktree.
                        let root = dir.path();
                        for main in ["owner/demo", "owner/other", "sources/demo"] {
                            std::fs::create_dir_all(root.join(main).join(".git")).unwrap();
                        }
                        std::fs::create_dir_all(root.join("jobs/job-1")).unwrap();
                        std::fs::write(root.join("jobs/job-1/.git"), "gitdir: /elsewhere\n").unwrap();
                        start["project"] = json!({"key": "remote:github.com/acme/demo",
                            "root": root.join("sources/demo").to_string_lossy()});
                    }
                    let mut bridge = Bridge {
                        stdin: child.stdin.take(),
                        child,
                        lines,
                        seen: Vec::new(),
                        log,
                        dir,
                    };
                    bridge.send(start);
                    Some(bridge)
                }

                fn send(&mut self, line: Value) {
                    let stdin = self.stdin.as_mut().expect("standard input is open");
                    writeln!(stdin, "{line}").unwrap();
                    stdin.flush().unwrap();
                }

                fn close_input(&mut self) {
                    self.stdin.take();
                }

                /// Reads lines until one of `kind`; panics after ten seconds.
                fn until(&mut self, kind: &str) -> Value {
                    let end = Instant::now() + Duration::from_secs(10);
                    loop {
                        let left = end.saturating_duration_since(Instant::now());
                        match self.lines.recv_timeout(left) {
                            Ok(line) => {
                                self.seen.push(line.clone());
                                if line["type"] == kind {
                                    return line;
                                }
                            }
                            Err(_) => panic!(
                                "no `{kind}` line in {}; saw {:?}; calls {:?}",
                                self.dir.path().display(),
                                self.seen,
                                self.calls()
                            ),
                        }
                    }
                }

                fn calls(&self) -> Vec<Value> {
                    std::fs::read_to_string(&self.log)
                        .unwrap_or_default()
                        .lines()
                        .filter_map(|l| serde_json::from_str(l).ok())
                        .collect()
                }

                fn count(&self, call: &str) -> usize {
                    self.calls().iter().filter(|c| c["call"] == call).count()
                }

                fn wait_for_call(&self, call: &str) {
                    let end = Instant::now() + Duration::from_secs(10);
                    while self.count(call) == 0 {
                        assert!(Instant::now() < end, "no `{call}` call: {:?}", self.calls());
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }

                /// Waits for the bridge to exit and returns its exit code; panics after ten seconds.
                fn exit(&mut self) -> Option<i32> {
                    let end = Instant::now() + Duration::from_secs(10);
                    loop {
                        if let Some(status) = self.child.try_wait().unwrap() {
                            return status.code();
                        }
                        assert!(
                            Instant::now() < end,
                            "the bridge did not exit; saw {:?}; calls {:?}",
                            self.seen,
                            self.calls()
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }

                fn prompted(&self) -> bool {
                    self.calls()
                        .iter()
                        .any(|c| c["call"] == "sendMessage" && c["text"] == "THE PROMPT")
                }
            }

            impl Drop for Bridge {
                fn drop(&mut self) {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                }
            }

            // A job's session joins the owner's project for its repository, never an old per-job project; with none, a
            // project is added once for the source checkout; a daemon without the project API runs the session as before.
            #[test]
            fn a_session_joins_its_repositorys_project_and_adds_one_only_when_none_exists() {
                let calls_of = |scenario: &str| -> Option<Vec<Value>> {
                    let mut bridge = Bridge::start(scenario)?;
                    bridge.until("started");
                    bridge.send(json!({"type": "stop"}));
                    bridge.until("done");
                    bridge.exit();
                    Some(bridge.calls())
                };
                let find = |calls: &[Value], name: &str| calls.iter().find(|c| c["call"] == name).cloned();
                let Some(existing) = calls_of("place_existing") else {
                    return;
                };
                let workspace = find(&existing, "createWorkspace").expect("a workspace");
                assert_eq!(workspace["input"]["source"]["projectId"], "p-owner");
                assert_eq!(workspace["input"]["source"]["kind"], "directory");
                assert!(find(&existing, "addProject").is_none());
                assert_eq!(
                    find(&existing, "createAgent").unwrap()["request"]["workspaceId"],
                    "wks_0123456789abcdef"
                );
                let added = calls_of("place_new").unwrap();
                let cwd = find(&added, "addProject").unwrap()["cwd"].as_str().unwrap().to_string();
                assert!(cwd.ends_with("/sources/demo"), "{cwd}");
                assert_eq!(
                    find(&added, "createWorkspace").unwrap()["input"]["source"]["projectId"],
                    "p-added"
                );
                let broken = calls_of("place_broken").unwrap();
                assert!(find(&broken, "createWorkspace").is_none());
                assert!(
                    find(&broken, "createAgent").unwrap()["request"]
                        .get("workspaceId")
                        .is_none()
                );
            }

            #[test]
            fn a_stop_before_the_agent_exists_never_sends_the_prompt() {
                let Some(mut bridge) = Bridge::start("stop_during_create") else {
                    return;
                };
                bridge.send(json!({"type": "stop"}));
                let done = bridge.until("done");
                assert_eq!(done["status"], "cancelled", "{done}");
                assert_eq!(bridge.exit(), Some(0));
                assert!(!bridge.prompted(), "{:?}", bridge.calls());
                assert!(
                    bridge.count("cancelAgent") >= 1,
                    "the idle agent is cancelled all the same"
                );
            }

            #[test]
            fn a_signal_while_the_timeline_subscribes_never_sends_the_prompt() {
                let Some(mut bridge) = Bridge::start("sigterm_during_ready") else {
                    return;
                };
                bridge.wait_for_call("ready_pending");
                let pid = bridge.child.id().to_string();
                assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
                let done = bridge.until("done");
                assert_eq!(done["status"], "failed", "{done}");
                assert_eq!(bridge.exit(), Some(1));
                // The subscription became ready while the bridge was closing; the bridge must not have gone on to prompt.
                assert!(!bridge.prompted(), "{:?}", bridge.calls());
            }

            #[test]
            fn an_interrupting_steer_waits_for_the_turn_that_replaces_the_running_one() {
                let Some(mut bridge) = Bridge::start("interrupt") else {
                    return;
                };
                bridge.until("assistant_delta");
                bridge.send(json!({"type": "steer", "id": "s1", "text": "change course", "interrupt": true}));
                let idle = bridge.until("idle");
                let starts = bridge.seen.iter().filter(|l| l["type"] == "turn_start").count();
                assert_eq!(starts, 2, "idle came before the replacement turn: {:?}", bridge.seen);
                assert_eq!(idle["last_message"], "Changed course");
                bridge.close_input();
                let done = bridge.until("done");
                assert_eq!(done["final_text"], "Changed course");
                assert_eq!(bridge.exit(), Some(0));
                let steer = bridge
                    .calls()
                    .into_iter()
                    .find(|c| c["text"] == "change course")
                    .unwrap();
                assert_eq!(steer["options"]["activeTurnBehavior"], "interrupt");
                assert!(bridge.count("cancelAgent") >= 1, "closing always cancels the agent");
            }

            #[test]
            fn a_denied_plan_is_the_answer_of_a_planning_stage() {
                let Some(mut bridge) = Bridge::start("plan") else {
                    return;
                };
                let idle = bridge.until("idle");
                let plan = idle["last_message"].as_str().unwrap().to_string();
                assert!(
                    plan.starts_with("1. Read the parser.") && plan.contains("3. Add tests"),
                    "{idle}"
                );
                let answer = bridge
                    .calls()
                    .into_iter()
                    .find(|c| c["call"] == "respondToPermission")
                    .unwrap();
                assert_eq!(answer["requestId"], "perm-plan");
                assert_eq!(answer["response"]["behavior"], "deny");
                assert!(answer["response"]["message"].as_str().unwrap().contains("plain text"));
                assert!(
                    bridge
                        .seen
                        .iter()
                        .any(|l| l["type"] == "usage" && l["input_tokens"] == 10)
                );
                bridge.close_input();
                assert_eq!(bridge.until("done")["final_text"], plan);
                assert_eq!(bridge.exit(), Some(0));
            }

            fn input_tokens(lines: &[Value]) -> f64 {
                lines
                    .iter()
                    .filter(|l| l["type"] == "usage")
                    .filter_map(|l| l["input_tokens"].as_f64())
                    .sum()
            }

            #[test]
            fn usage_adds_up_as_each_provider_reports_it() {
                // Codex: the turn is the sum of its calls, not the last call alone.
                let Some(mut codex) = Bridge::start_on("usage", PASEO_PROVIDERS[1].id) else {
                    return;
                };
                codex.until("idle");
                assert_eq!(input_tokens(&codex.seen), 200.0, "{:?}", codex.seen);
                codex.close_input();
                codex.until("done");
                assert_eq!(input_tokens(&codex.seen), 200.0, "{:?}", codex.seen);
                // oh-my-pi: running totals become growth, so two turns add up to the session's total.
                let mut omp = Bridge::start_on("usage", "omp").unwrap();
                omp.until("idle");
                assert_eq!(input_tokens(&omp.seen), 150.0, "{:?}", omp.seen);
                omp.send(json!({"type": "steer", "id": "s2", "text": "go on", "interrupt": false}));
                omp.until("idle");
                omp.close_input();
                omp.until("done");
                assert_eq!(input_tokens(&omp.seen), 400.0, "{:?}", omp.seen);
                let cost: f64 = omp.seen.iter().filter_map(|l| l["total_cost_usd"].as_f64()).sum();
                assert!((cost - 0.4).abs() < 1e-9, "{cost}");
            }

            #[test]
            fn an_open_permission_is_answered_without_spinning() {
                let Some(mut bridge) = Bridge::start("permission_loop") else {
                    return;
                };
                bridge.until("idle");
                let answered: Vec<Value> = bridge
                    .calls()
                    .into_iter()
                    .filter(|c| c["call"] == "respondToPermission")
                    .map(|c| c["requestId"].clone())
                    .collect();
                assert!(answered.contains(&json!("7")), "a numeric id is answered: {answered:?}");
                assert!(
                    answered.contains(&json!("perm-x")),
                    "a listed request is answered: {answered:?}"
                );
                assert!(
                    bridge.count("waitForFinish") < 20,
                    "{} waits",
                    bridge.count("waitForFinish")
                );
                bridge.close_input();
                bridge.until("done");
                assert_eq!(bridge.exit(), Some(0));
            }
        }

        // SCREEN-GUARD-01: the daemon starts the agent with its own configuration, which no per-session flag reaches, so a
        // Paseo session granted computer use is refused before any process starts and its start fails closed; the manifest
        // names nothing it could switch off.
        #[tokio::test]
        async fn a_paseo_session_granted_computer_use_is_refused_before_any_process_starts() {
            let bin = bin_dir();
            let scratch = tempfile::tempdir().unwrap();
            let runner = Arc::new(ScriptedRunner::new(Vec::<Scripted>::new()));
            let mut exec = PaseoBridge::new(options(bin.path(), scratch.path(), runner.clone(), Approvals::Kordlet));
            assert!(exec.refusal(&implement()).is_none());
            let mut granted = implement();
            granted.computer_use = true;
            let why = exec
                .refusal(&granted)
                .expect("a Paseo agent is not held to the screen lease");
            assert!(why.reason.contains("screen lease"), "{}", why.reason);
            let failure = exec.start(&test_grant(), granted).await.expect_err("refused");
            assert_eq!(failure.full_code(), "env.preflight_failed");
            assert!(runner.calls().is_empty(), "no process was started");
            let cli = exec.manifest().cli.clone().unwrap();
            assert!(cli.screen_features.is_empty() && cli.screen_plugins.is_empty() && cli.screen_off_flags.is_empty());
        }
    }

    use super::*;

    #[test]
    fn typed_bridge_errors_map_to_their_failure_classes() {
        assert_eq!(
            typed_failure("daemon_unreachable").map(|c| c.class),
            Some(FailureClass::Transient)
        );
        assert_eq!(typed_failure("auth").map(|c| c.class), Some(FailureClass::Auth));
        assert_eq!(
            typed_failure("deadline").map(|c| c.code),
            Some("stage_timeout".to_string())
        );
        assert!(typed_failure("create_failed").is_none(), "read from its text");
        for name in [
            "daemon_unreachable",
            "daemon_not_running",
            "auth",
            "deadline",
            "permission_unanswered",
            "package_missing",
            "bad_start",
        ] {
            assert!(crate::failure_map::in_table(&typed_failure(name).unwrap()), "{name}");
        }
    }

    #[test]
    fn an_unrecognized_provider_error_is_the_providers_failure() {
        let message = |text: &str| DriverSignal::Message {
            text: text.into(),
            source: "stream".into(),
        };
        let unknown = PaseoFailureMap.map(&message("the agent broke in a novel way"), &[]);
        assert_eq!(
            (unknown.class, unknown.code.as_str()),
            (FailureClass::Transient, "provider_error")
        );
        assert!(unknown.params.contains_key("diagnostic_message"));
        let quota = PaseoFailureMap.map(&message("429 rate limit exceeded"), &[]);
        assert_eq!(quota.class, FailureClass::Quota);
        assert_eq!(
            PaseoFailureMap.map(&DriverSignal::NoFinalResult, &[]),
            V1FailureMap.map(&DriverSignal::NoFinalResult, &[])
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_bridge_is_written_private() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = std::env::temp_dir();
        let entropy: Mutex<Box<dyn Entropy>> = Mutex::new(Box::new(kordlet_secrets::sign::OsEntropy));
        let (dir, file) = write_bridge(&scratch, &entropy).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), BRIDGE);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
