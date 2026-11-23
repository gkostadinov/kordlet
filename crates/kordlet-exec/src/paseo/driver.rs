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
        std::mem::take(&mut self.out)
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
            text: input.text.trim().chars().take(crate::steer::STEER_TEXT_CHARS).collect(),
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
