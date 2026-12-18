//! The Claude Code driver: one supervised `claude` process (stream-json) or one per turn (exec), the steering turns
//! and the canonical events (`swarmhub/adapters.py:1117-1229` `_ClaudeStream`, `1534-1855` `run_harness`).
//!
//! # Shape
//!
//! [`ClaudeCli::start`] checks what can be checked without a model call (binary, isolation probes, layer), then a
//! supervisor thread runs the process through a [`Runner`] and feeds every output line to the session [`Core`]. The
//! core is the one place the session's state lives; the async calls (`send`, `interrupt`, `close`) and the watchdog
//! lock it for a moment, collect the events it made and send them after they let go of it, so a slow consumer never
//! holds the lock. Exactly one terminal event ends the stream: the supervisor decides it when the process is gone.
//!
//! Usage: a `Usage` event carries the increment of each finished turn; the terminal `Result` carries the session's
//! total. Time on entries and deadlines come from the injected clock; nothing here reads the system clock.
//!
//! The pieces the Codex drivers share (event emitter, sandbox wrapping, native launcher, line sink) are `pub(crate)`
//! here because no neutral module exists for them.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kordlet_net::LiveGrant;
use kordlet_proc::EnvSpec;
use kordlet_proc::run::{
    BoundedCommand, CancelToken, OutputSink, RunError, RunResult, Runner, StdinSpec, StdinWriter, Stream, StreamCaps,
    SystemRunner, WindowMode,
};
use kordlet_proc::sandbox::exec::{ProfileFile, support, wrap};
use kordlet_proc::sandbox::profile::{SandboxLayer, SandboxProfile};
use kordlet_types::{BoxFut, Clock, Entropy, FailureClass, FailureCode, Known};
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use super::argv::{self, ArgvSpec, Transport};
use super::map::{ClaudeMapper, child_of, rate_limit, result_is_error};
use crate::attest::{AttestProbe, Attestation};
use crate::contract::{
    Close, Delivery, DeliveryAck, Executor, InstanceView, InterruptMode, Readiness, Refusal, SandboxMode,
    SessionHandle, SessionRecord, SessionSpec, TurnInput, default_readiness,
};
use crate::events::{
    Delta, EntryKind, EntryStatus, ExecEvent, ExecEventSender, ExecEventStream, LIVE_DELTA_US, LiveText, TEXT_CHARS,
    TranscriptState, TurnResult, UsageDelta, clip, entry_id, entry_id_str, result_chars, sum_usage, transcript_entries,
    usage_fields,
};
use crate::failure_map::{DriverSignal, FailureMap, V1FailureMap, diagnose};
use crate::probe::{self, Env, ProbeRunner};
use crate::registry::{ExecutorConfig, ProviderSpec, Registry, claude_code};
use crate::session_links::{command_persistent, valid_session_id};
use crate::steer::{Lead, Offer, STEERABLE_STAGES, Steer, Steering, steer_entry};
use crate::usage::UsageReport;

/// The time a job gets when the spec names no deadline (v1's `timeout_s`).
pub(crate) const DEFAULT_DEADLINE: Duration = Duration::from_secs(1800);
/// Less than this and a new turn is not started (v1 `remaining() < 30`).
const MIN_TURN_SECONDS: f64 = 30.0;
/// COMPUTER-USE-REQUEST-01: the tools of Claude in Chrome (`--chrome`), whose prompts a session granted browser use
/// answers against the card's sites.
pub const CHROME_TOOL_PREFIX: &str = "mcp__claude-in-chrome__";

/// COMPUTER-USE-REQUEST-01: the site a browser tool's `url` is declined for, if any. Only a request that lists sites
/// limits them: one that lists none (approved as it is, or an older `computer_use: true` step) limits no site, as
/// computer use did before requests existed. `back` and `forward` name no site.
fn declined_site(request: &kordlet_types::link::ComputerUseRequest, url: Option<&str>) -> Option<String> {
    url.filter(|u| !matches!(*u, "back" | "forward"))
        .filter(|u| !request.sites.is_empty() && !request.allows_site(u))
        .map(site_name)
}

/// COMPUTER-USE-REQUEST-01: the site a URL is on, as the card's notes name it: its scheme and host (and port), lower
/// case, without user info, path, query or fragment; at most 253 characters.
fn site_name(url: &str) -> String {
    let url = url.trim();
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, url),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, h)| h)
        .to_ascii_lowercase();
    let name = match scheme {
        Some(scheme) => format!("{scheme}://{host}"),
        None => host,
    };
    let name: String = name.chars().filter(|c| !c.is_control()).take(253).collect();
    if name.is_empty() {
        "an unnamed site".into()
    } else {
        name
    }
}
/// A written message that never started a turn ends the session after this long.
const AWAIT_TURN_US: u64 = 30_000_000;
/// An interrupt that was not answered by a result in this time lets the guidance go in live.
const INTERRUPT_WAIT_US: u64 = 20_000_000;
/// How often the watchdog looks at the timers.
const WATCHDOG_TICK: Duration = Duration::from_millis(250);

/// The code of a closed-table failure; a name that is not in the table becomes `internal.unclassified`.
pub(crate) fn code(class: FailureClass, name: &str) -> FailureCode {
    FailureCode::new(class, name).unwrap_or_else(|_| FailureCode::unclassified())
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sends events from the supervisor thread (blocking) or from an async call.
#[derive(Clone)]
pub(crate) struct Emitter {
    tx: ExecEventSender,
    handle: Handle,
}

impl Emitter {
    pub(crate) fn new(tx: ExecEventSender, handle: Handle) -> Self {
        Emitter { tx, handle }
    }

    /// From a thread outside the runtime: waits for room in the stream.
    pub(crate) fn blocking(&self, events: Vec<ExecEvent>) {
        for event in events {
            let _ = self.handle.block_on(self.tx.send(event));
        }
    }

    pub(crate) async fn send(&self, events: Vec<ExecEvent>) {
        for event in events {
            let _ = self.tx.send(event).await;
        }
    }
}

/// The profile Kordlet applies around the CLI under the `kordlet_os` layer, and the helper binary that applies it.
#[derive(Debug, Clone)]
pub struct SandboxLaunch {
    pub profile: SandboxProfile,
    pub helper: PathBuf,
}

/// The command under the layer's rule: `kordlet_os` runs it through the sandbox helper and refuses to run it at all
/// when no profile can be applied (a CLI whose own tool sandbox is off is never started unconfined).
pub(crate) fn wrap_sandbox(
    cmd: BoundedCommand,
    layer: SandboxLayer,
    mode: SandboxMode,
    launch: Option<&SandboxLaunch>,
) -> Result<(BoundedCommand, Option<ProfileFile>), FailureCode> {
    if layer != SandboxLayer::KordletOs || mode == SandboxMode::Bypass {
        return Ok((cmd, None));
    }
    let denied = || code(FailureClass::Env, "sandbox_denied");
    let launch = launch.ok_or_else(denied)?;
    support(&launch.profile).map_err(|_| denied())?;
    let file = ProfileFile::write(&launch.profile).map_err(|_| denied())?;
    Ok((wrap(&launch.helper, &file, &cmd), Some(file)))
}

/// The argv prefix that starts the CLI without a shell. On Windows an npm-installed CLI is started through its native
/// executable (`resolve_native`) and a `.cmd` or `.bat` shim is refused with `env.tool_missing` naming the native
/// path that was looked for.
pub fn native_launcher(
    binary: &Path,
    name: &str,
    configured: bool,
    windows: bool,
) -> Result<Vec<OsString>, FailureCode> {
    let missing = |looked_for: &str| code(FailureClass::Env, "tool_missing").with_param("looked_for", looked_for);
    if !windows {
        return Ok(vec![binary.as_os_str().to_os_string()]);
    }
    if kordlet_proc::windows::is_shell_shim(binary) {
        let native = binary.with_extension("exe");
        return Err(missing(&native.to_string_lossy()));
    }
    if configured {
        return Ok(vec![binary.as_os_str().to_os_string()]);
    }
    match kordlet_proc::windows::resolve_native(name) {
        Ok(resolved) => Ok(resolved.argv()),
        Err(_) => Err(missing(&format!("{name}.exe"))),
    }
}

/// A random version-4 UUID.
pub(crate) fn uuid4(entropy: &mut dyn Entropy) -> String {
    let mut b = [0u8; 16];
    entropy.fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Hands each complete line of the child's output to a function that returns events, and sends them; tells
/// `spawned` the leader of each process it starts ([`crate::registry::ExecutorConfig::on_spawn`]).
pub(crate) struct LineSink<'a, F: FnMut(Stream, &str) -> Vec<ExecEvent>> {
    pub(crate) handler: F,
    pub(crate) emit: &'a Emitter,
    pub(crate) spawned: &'a crate::registry::SpawnObserver,
}

impl<F: FnMut(Stream, &str) -> Vec<ExecEvent>> LineSink<'_, F> {
    fn line(&mut self, stream: Stream, chunk: &[u8]) {
        // The runner hands over one line per call; a scripted one may hand over several at once.
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            let text = String::from_utf8_lossy(part);
            let events = (self.handler)(stream, text.trim_end_matches(['\r', '\n']));
            self.emit.blocking(events);
        }
    }
}

impl<F: FnMut(Stream, &str) -> Vec<ExecEvent>> OutputSink for LineSink<'_, F> {
    fn stdout(&mut self, chunk: &[u8]) {
        self.line(Stream::Out, chunk);
    }
    fn stderr(&mut self, chunk: &[u8]) {
        self.line(Stream::Err, chunk);
    }
    fn spawned(&mut self, leader: kordlet_proc::tree::ProcIdentity) {
        self.spawned.observe(leader);
    }
}

/// What a finished session tells `close`.
#[derive(Debug, Clone)]
pub(crate) struct Finished {
    pub(crate) failure: Option<FailureCode>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) session_id: Option<String>,
    pub(crate) turns: u32,
}

/// The settings every Claude session process gets: no background commands (a headless session that backgrounds a
/// build ends its turn waiting for a notification no one delivers, and the session ends with no result), and a
/// foreground command may run up to 25 minutes, so a long build runs to its end in the foreground; that stays below
/// the stall watchdog's tool timeout (`kordlet-worker` `stall::DEFAULT_TOOL_TIMEOUT`, 30 minutes without a sign of
/// life), so a quiet command is ended by the CLI, not the whole session by the watchdog.
pub const SESSION_SETTINGS: &[(&str, &str)] = &[
    ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1"),
    ("BASH_MAX_TIMEOUT_MS", "1500000"),
];

/// The session process's environment: the child's spec with [`SESSION_SETTINGS`].
fn session_env(spec: EnvSpec) -> Result<EnvSpec, FailureCode> {
    spec.with_cli_settings(SESSION_SETTINGS)
        .map_err(|_| code(FailureClass::Env, "preflight_failed"))
}

/// What the configuration and the environment give a driver.
#[derive(Clone)]
pub struct ClaudeOptions {
    pub config: ExecutorConfig,
    /// Where the binary is looked up.
    pub env: Env,
    /// Runs the capability probes (`--help`); never a model.
    pub probes: Arc<dyn ProbeRunner + Send + Sync>,
    /// Runs the session process.
    pub runner: Arc<dyn Runner>,
    pub layer: SandboxLayer,
    pub sandbox: Option<SandboxLaunch>,
    /// The environment of the child.
    pub child_env: EnvSpec,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<Mutex<Box<dyn Entropy>>>,
    /// Ask the CLI for a Remote Control URL when a stream-json session starts (v1's default).
    pub remote_control: bool,
}

impl ClaudeOptions {
    /// Options with the running system's binary lookup, process runner, clock and entropy.
    pub fn system(config: ExecutorConfig, layer: SandboxLayer, sandbox: Option<SandboxLaunch>) -> Self {
        ClaudeOptions {
            config,
            env: Env::current(),
            probes: Arc::new(probe::ProcRunner::default()),
            runner: Arc::new(SystemRunner),
            layer,
            sandbox,
            child_env: EnvSpec::InheritStripped,
            clock: Arc::new(kordlet_proc::clock::SystemClock),
            entropy: Arc::new(Mutex::new(Box::new(kordlet_secrets::sign::OsEntropy))),
            remote_control: true,
        }
    }
}

/// Everything the supervisor needs besides the core.
struct Ctx {
    runner: Arc<dyn Runner>,
    program: Vec<OsString>,
    cwd: PathBuf,
    child_env: EnvSpec,
    layer: SandboxLayer,
    sandbox: Option<SandboxLaunch>,
    mode: SandboxMode,
    stage: String,
    prompt: String,
    model: Option<String>,
    effort: Option<String>,
    schema: Option<Value>,
    args: Vec<String>,
    /// The session kit's arguments (`ExecutorConfig::kit_args`), after the enrollment's.
    kit_args: Vec<String>,
    inherit_permission: bool,
    title: Option<String>,
    names_sessions: bool,
    transport: Transport,
    resume: Option<String>,
    cli: crate::registry::CliSpec,
    /// `RoutedPermissionPrompts`: the session's envelope; the CLI's permission prompts are answered against it.
    envelope: Option<kordlet_kit::hooks::Envelope>,
    /// `TokenDeltas`: the CLI writes its partial messages (`--include-partial-messages`).
    partial_messages: bool,
    /// The machine runs in bypass mode (`SessionSpec::machine_bypass`).
    machine_bypass: bool,
    /// The session was granted computer use and holds the screen lease (`SessionSpec::computer_use`); otherwise
    /// every process of the session gets the spec's screen-off flags.
    computer_use: bool,
    /// COMPUTER-USE-REQUEST-01: the requested level's flags of a session granted computer use
    /// (`ComputerUseSpec::session_args`); empty otherwise.
    level_args: Vec<String>,
    /// The step may use Claude Code's own subagents (`SessionSpec::subagents_on`).
    subagents: bool,
    /// AGENT-KORDLET-01: the session's relay URL to Kordlet's tools (`SessionSpec::kordlet_mcp_url`).
    kordlet_mcp: Option<String>,
    /// Told the leader of each process the session starts (`ExecutorConfig::on_spawn`).
    on_spawn: crate::registry::SpawnObserver,
}

/// The mutable state of one session.
struct Core {
    collect_screenshots: bool,
    stage: String,
    secrets: Vec<String>,
    label: String,
    clock: Arc<dyn Clock>,
    entropy: Arc<Mutex<Box<dyn Entropy>>>,
    deadline_us: Option<u64>,
    transport: Transport,
    remote_control: bool,
    steering: Steering,
    ts: TranscriptState,
    out: Vec<ExecEvent>,
    // The process of the current turn.
    writer: Option<StdinWriter>,
    feed_closed: bool,
    cancel: CancelToken,
    running: bool,
    // Session facts.
    session_id: Option<String>,
    initialized: bool,
    started_sent: bool,
    start: kordlet_types::SessionStart,
    in_turn: bool,
    interrupt_sent_us: Option<u64>,
    interrupt_stale: bool,
    interrupt_request: Option<String>,
    exec_interrupt: bool,
    remote_request: Option<String>,
    outstanding: HashSet<String>,
    awaiting_us: Option<u64>,
    ended: bool,
    owner_cancelled: bool,
    // The current turn.
    finished: bool,
    failed: bool,
    final_text: String,
    usage: BTreeMap<String, f64>,
    total_usage: BTreeMap<String, f64>,
    diagnostic: Option<(String, String)>,
    stderr_diagnostic: Option<(String, String)>,
    /// The CLI's own `Error: ...` line, said on stderr before any stream event ([`startup_refusal`]).
    startup_error: Option<String>,
    api_key_source: Option<String>,
    events_seen: u64,
    evidence_violation: bool,
    // Facts about the finished process.
    last_exit: Option<i32>,
    /// `RoutedPermissionPrompts`: the envelope permission prompts are answered against.
    envelope: Option<kordlet_kit::hooks::Envelope>,
    /// COMPUTER-USE-REQUEST-01: the request of a session granted computer use, which its browser tools' prompts are
    /// answered against ([`Core::computer_use_permission`]); `None` otherwise.
    computer_use: Option<kordlet_types::link::ComputerUseRequest>,
    /// The session's working directory (a command runs there).
    cwd: String,
    /// `TokenDeltas`: the messages being streamed and their entries' live text; `None` when the flag is off.
    live: Option<LiveMessages>,
}

/// The messages a stream-json session is writing, read from its partial messages (`stream_event` lines). The session
/// and each of its subagents (`parent_tool_use_id`) write one message at a time, and their messages interleave, so a
/// message is kept per writer: its id, and the live text of each text or thinking block by index, keyed as the
/// transcript keys the block's entry (`<message id>:<block index>`) so the entry the whole block becomes replaces what
/// the deltas showed. No writer's events touch another's message.
#[derive(Debug, Default)]
struct LiveMessages {
    writers: Vec<LiveMessage>,
}

/// The message one writer (the session, or one subagent) is writing.
#[derive(Debug)]
struct LiveMessage {
    parent: Option<String>,
    message: String,
    /// Each block by index: its kind and its live text; `None` once its events came out of order, after which nothing
    /// more of it is published (the whole block arrives as its entry).
    blocks: Vec<(u64, EntryKind, Option<LiveText>)>,
}

/// The most writers whose message is kept at once; the oldest goes first.
const LIVE_WRITERS: usize = 16;
/// The most content blocks of one message whose live text is kept.
const LIVE_BLOCKS: usize = 64;

/// The permission prompt a Claude Code tool call asks, as declared data; `None` (a decline) for a tool or an input
/// that is not understood. `Bash` is read as the Codex app-server reads a command line (whitespace only, in the
/// session's directory); the editing tools by the file they write; `Read`, `Grep` and `Glob` by the path they read.
pub fn claude_permission_ask(tool: &str, input: &Value, cwd: &str) -> Option<kordlet_kit::hooks::PermissionAsk> {
    use kordlet_kit::hooks::PermissionAsk;
    let path = |k: &str| input.get(k).and_then(Value::as_str).map(str::to_string);
    match tool {
        "Bash" => crate::codex::appserver::permission_ask(
            "item/commandExecution/requestApproval",
            &json!({"command": input.get("command").cloned().unwrap_or(Value::Null), "cwd": cwd}),
        ),
        "Edit" | "Write" | "MultiEdit" => Some(PermissionAsk::FileChange {
            paths: vec![path("file_path")?],
        }),
        "NotebookEdit" => Some(PermissionAsk::FileChange {
            paths: vec![path("notebook_path")?],
        }),
        "Read" | "Grep" | "Glob" => {
            // A glob pattern that is absolute or climbs out would read outside the path that is classified (Grep's
            // pattern is a regular expression, not a path).
            if tool == "Glob"
                && let Some(pattern) = path("pattern")
                && (pattern.starts_with('/') || pattern.starts_with('~') || pattern.split('/').any(|s| s == ".."))
            {
                return None;
            }
            Some(PermissionAsk::FileChange {
                paths: vec![
                    path("file_path")
                        .or_else(|| path("path"))
                        .unwrap_or_else(|| cwd.to_string()),
                ],
            })
        }
        "WebFetch" => {
            let url = path("url")?;
            let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
            let authority = rest.split(['/', '?', '#', '\\']).next()?;
            // Userinfo (`user:pass@host`) is declined: the host is what follows it, not what precedes it.
            if authority.contains('@') {
                return None;
            }
            let host = match authority.strip_prefix('[') {
                Some(v6) => v6.split(']').next()?.to_string(),
                None => authority.split(':').next()?.to_string(),
            };
            (!host.is_empty()).then_some(PermissionAsk::Network { host })
        }
        _ => None,
    }
}

/// The keys each tool's input may carry when it is allowed; `None` for a tool not handled or an input with any
/// other key (a request to leave the sandbox among them).
pub fn clean_tool_input(tool: &str, input: &Value) -> Option<Value> {
    let keys: &[&str] = match tool {
        "Bash" => &["command", "description", "timeout"],
        "Edit" => &["file_path", "old_string", "new_string", "replace_all"],
        "Write" => &["file_path", "content"],
        "MultiEdit" => &["file_path", "edits"],
        "NotebookEdit" => &["notebook_path", "new_source", "cell_id", "cell_type", "edit_mode"],
        "Read" => &["file_path", "offset", "limit"],
        "Grep" => &[
            "pattern",
            "path",
            "glob",
            "type",
            "output_mode",
            "-i",
            "-n",
            "-A",
            "-B",
            "-C",
            "multiline",
            "head_limit",
        ],
        "Glob" => &["pattern", "path"],
        "WebFetch" => &["url", "prompt"],
        _ => return None,
    };
    let map = input.as_object()?;
    if map.keys().any(|k| !keys.contains(&k.as_str())) {
        return None;
    }
    Some(Value::Object(map.clone()))
}

fn secs(us: i64) -> f64 {
    us as f64 / 1e6
}

impl Core {
    fn now(&self) -> f64 {
        secs(self.clock.now().0)
    }

    fn remaining_s(&self) -> f64 {
        match self.deadline_us {
            None => f64::MAX,
            Some(d) => (d as f64 - self.clock.continuous_us() as f64) / 1e6,
        }
    }

    fn secrets_ref(&self) -> Vec<&str> {
        self.secrets.iter().map(String::as_str).collect()
    }

    fn take_events(&mut self) -> Vec<ExecEvent> {
        let mut out = std::mem::take(&mut self.out);
        let dropped = self.steering.take_dropped();
        if !dropped.is_empty() {
            out.push(ExecEvent::NotesDropped(dropped));
        }
        out
    }

    fn push_entry(&mut self, entry: crate::events::TranscriptEntry) {
        self.out.push(ExecEvent::Entry(entry));
    }

    fn system_entry(&mut self, id: &str, status: EntryStatus, text: &str) {
        let now = self.now();
        self.ts.set_time(now);
        let mut entry = self.ts.entry(EntryKind::System, id);
        entry.status = Some(status);
        entry.text = Some(self.ts.clip(text, TEXT_CHARS, false));
        self.push_entry(entry);
    }

    fn ensure_started(&mut self) {
        if self.started_sent {
            return;
        }
        self.started_sent = true;
        let start = self.start.clone();
        self.out.push(ExecEvent::SessionStarted(start));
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

    fn user_line(&mut self, text: &str, track: bool) -> String {
        let id = uuid4(&mut **lock(&self.entropy));
        if track {
            self.outstanding.insert(id.clone());
        }
        json!({"type": "user", "uuid": id, "session_id": self.session_id, "parent_tool_use_id": null,
               "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
        .to_string()
    }

    /// A permission prompt of the CLI (`can_use_tool`): answered by the envelope, never by the CLI's own mode. Inside
    /// it, allowed at once; outside, denied with the message that names `effect.request`; a class needing a decision,
    /// denied for now with an approval request in the events. Without an envelope every prompt is denied (v1).
    fn permission(&mut self, request_id: &str, request: &Value) {
        use kordlet_kit::hooks::{OUTSIDE_ENVELOPE, PermissionAnswer, classify_permission};
        let tool = request
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let input = request.get("input").cloned().unwrap_or(Value::Null);
        if self.computer_use_permission(request_id, &tool, &input) {
            return;
        }
        // What is allowed is exactly the input that was classified: the tool's known keys, nothing that changes how
        // it runs (a key outside the list, or a request to leave the sandbox, is declined).
        let clean = clean_tool_input(&tool, &input);
        let ask = clean.as_ref().and_then(|c| claude_permission_ask(&tool, c, &self.cwd));
        let answer = match (&self.envelope, ask) {
            (Some(env), Some(ask)) => classify_permission(&ask, env),
            _ => PermissionAnswer::Decline(OUTSIDE_ENVELOPE.into()),
        };
        let input = clean.unwrap_or(Value::Null);
        let (response, title, decision) = match answer {
            PermissionAnswer::Allow => (
                json!({"behavior": "allow", "updatedInput": input}),
                format!("Allowed {tool} by policy"),
                None,
            ),
            PermissionAnswer::Decline(message) => (
                json!({"behavior": "deny", "message": message}),
                format!("Declined {tool}: outside the session's envelope"),
                None,
            ),
            PermissionAnswer::NeedsDecision(what) => (
                json!({"behavior": "deny", "message": "This needs the owner's decision; an approval was requested. Continue with other work."}),
                format!("{tool} needs a decision: an approval was requested"),
                Some(what),
            ),
        };
        let line = json!({"type": "control_response", "response": {"subtype": "success", "request_id": request_id,
            "response": response}})
        .to_string();
        self.write(&line);
        let rid = crate::events::entry_id_str(request_id).unwrap_or_else(|| "request".into());
        self.out
            .push(ExecEvent::ApprovalRequest(crate::events::PermissionRequest {
                request_id: rid.clone(),
                tool: tool.clone(),
                title: title.clone(),
                input: decision.unwrap_or_default(),
            }));
        self.system_entry(&format!("approval-{rid}"), EntryStatus::Ok, &title);
    }

    /// COMPUTER-USE-REQUEST-01: a prompt for a Claude in Chrome tool ([`CHROME_TOOL_PREFIX`]) in a session granted
    /// computer use at the browser level or above, answered against the card's request; `false` for any other prompt,
    /// which the envelope answers. A tool that names a URL on a site the request lists, or none (it acts on the page
    /// it is on), is allowed, and so is every URL when the request lists no site ([`declined_site`]); a URL on any
    /// other site is declined with a message the agent reads, said in the
    /// transcript, and emitted as an approval request of tool [`crate::contract::SITE_NOTE_TOOL`] naming the site, which the worker
    /// posts to the card. The session goes on; nothing waits for the owner.
    fn computer_use_permission(&mut self, request_id: &str, tool: &str, input: &Value) -> bool {
        use kordlet_types::link::ComputerUseLevel;
        let Some(policy) = self.computer_use.as_ref() else {
            return false;
        };
        if !tool.starts_with(CHROME_TOOL_PREFIX) || policy.level < ComputerUseLevel::Browser || !input.is_object() {
            return false;
        }
        let url = input.get("url").and_then(Value::as_str).map(str::trim);
        let declined = declined_site(policy, url);
        let rid = crate::events::entry_id_str(request_id).unwrap_or_else(|| "request".into());
        let (response, title, note) = match declined {
            None => (
                json!({"behavior": "allow", "updatedInput": input}),
                match url {
                    Some(_) => format!("Allowed {tool} on a site the card lists"),
                    None => format!("Allowed {tool}: the card asked for browser use"),
                },
                None,
            ),
            Some(site) => (
                json!({"behavior": "deny", "message": format!(
                    "Kordlet declined this: {site} is not one of the sites this card may use. Continue with the \
                     sites the card lists, or finish without this one."
                )}),
                format!("Declined {tool}: {site} is not one of the card's sites"),
                Some(site),
            ),
        };
        let line = json!({"type": "control_response", "response": {"subtype": "success", "request_id": request_id,
            "response": response}})
        .to_string();
        self.write(&line);
        self.out
            .push(ExecEvent::ApprovalRequest(crate::events::PermissionRequest {
                request_id: rid.clone(),
                tool: if note.is_some() {
                    crate::contract::SITE_NOTE_TOOL.to_string()
                } else {
                    tool.to_string()
                },
                title: title.clone(),
                input: note.unwrap_or_default(),
            }));
        self.system_entry(&format!("approval-{rid}"), EntryStatus::Ok, &title);
        true
    }

    fn control(&mut self, request: Value) -> String {
        let mut bytes = [0u8; 8];
        lock(&self.entropy).fill(&mut bytes);
        let id = format!("kordlet-{}", hex::encode(bytes));
        let line = json!({"type": "control_request", "request_id": id, "request": request}).to_string();
        self.write(&line);
        id
    }

    /// Folds the finished turn into the totals and starts a clean one (`run_harness.new_turn`).
    fn new_turn(&mut self) {
        self.total_usage = sum_usage(&self.total_usage, &self.usage);
        self.final_text.clear();
        self.finished = false;
        self.failed = false;
        self.usage.clear();
        self.diagnostic = None;
        self.stderr_diagnostic = None;
    }

    fn reject_batch(&mut self, batch: &[Steer], reason: &str) {
        let now = self.now();
        let secrets: Vec<String> = self.secrets.clone();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        for e in self.steering.reject(batch, reason, now, &refs) {
            self.out.push(ExecEvent::Entry(e));
        }
    }

    /// Writes the queued steers as one user message (`_ClaudeStream._deliver`).
    fn deliver(&mut self, lead: Lead) -> bool {
        let batch = self.steering.take();
        if batch.is_empty() {
            return false;
        }
        if !self.in_turn && self.remaining_s() < MIN_TURN_SECONDS {
            self.reject_batch(&batch, "not enough job time remains for another turn");
            return false;
        }
        let line = self.user_line(&self.steering.prompt(&batch, lead), true);
        if !self.write(&line) {
            self.reject_batch(&batch, "the agent session is no longer accepting messages");
            return false;
        }
        if !self.in_turn {
            self.new_turn();
            self.in_turn = true;
        }
        let now = self.now();
        let secrets = self.secrets.clone();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let (turn, entries) = self.steering.ack(&batch, now, &refs);
        self.ts.turn = turn;
        for e in entries {
            self.out.push(ExecEvent::Entry(e));
        }
        true
    }

    /// What the timers and a waiting steer ask for now (`_ClaudeStream.tick`).
    fn try_deliver(&mut self) {
        if self.feed_closed || self.transport != Transport::StreamJson {
            return;
        }
        let now = self.clock.continuous_us();
        if let Some(at) = self.awaiting_us
            && now.saturating_sub(at) > AWAIT_TURN_US
        {
            self.close_feed();
            return;
        }
        if !self.in_turn {
            // Between turns: a plan or review starts none for another card's agent message (AGENT-KORDLET-01).
            self.steering.turn_ended();
        }
        if self.steering.queued().is_empty() || !self.initialized {
            return;
        }
        if self.steering.interrupt() && self.in_turn {
            if self.interrupt_sent_us.is_none() {
                let request = self.control(json!({"subtype": "interrupt"}));
                self.interrupt_request = Some(request);
                self.interrupt_sent_us = Some(now);
            }
            let waited = self.interrupt_sent_us.map_or(0, |at| now.saturating_sub(at));
            if !self.interrupt_stale && waited < INTERRUPT_WAIT_US {
                return; // the interrupted turn's result delivers the guidance
            }
        }
        let lead = if self.in_turn { Lead::Live } else { Lead::Queued };
        self.deliver(lead);
    }

    /// Time passes: the timers of the stream-json session.
    fn tick(&mut self) {
        self.try_deliver();
    }

    fn settle(&mut self, error: bool) -> bool {
        let interrupted = self.interrupt_sent_us.is_some();
        self.interrupt_sent_us = None;
        self.interrupt_stale = false;
        self.in_turn = false;
        if interrupted && error {
            let id = format!("interrupted-{}", self.steering.turns());
            let text = if self.steering.owner_queued() {
                "Turn interrupted for the owner's guidance"
            } else {
                "Turn interrupted for a note from Kordlet"
            };
            self.system_entry(&id, EntryStatus::Ok, text);
        }
        // AGENT-KORDLET-01: a plan or review starts no turn for another card's agent message.
        self.steering.turn_ended();
        if !self.steering.queued().is_empty() {
            if error && !interrupted {
                let batch = self.steering.take();
                self.reject_batch(&batch, "the agent turn did not finish successfully");
            } else if self.deliver(if interrupted { Lead::Interrupted } else { Lead::Queued }) {
                return true;
            }
        }
        if !self.outstanding.is_empty() {
            // A message written as the turn ended starts the next turn by itself.
            self.new_turn();
            self.in_turn = true;
            self.awaiting_us = Some(self.clock.continuous_us());
            return true;
        }
        self.close_feed();
        self.cancel.terminal();
        false
    }

    fn remote(&mut self, response: &serde_json::Map<String, Value>) {
        let payload = response.get("response").and_then(Value::as_object);
        let url = payload.and_then(|p| p.get("session_url")).and_then(Value::as_str);
        let ok = response.get("subtype").and_then(Value::as_str) == Some("success");
        let mut entry = self.ts.entry(EntryKind::System, "remote-control");
        entry.turn = self.steering.turns();
        match (ok, url) {
            (true, Some(url)) if remote_url_ok(url) => {
                entry.status = Some(EntryStatus::Ok);
                entry.text = Some(format!("Remote Control: {url}"));
                entry.url = Some(url.to_string());
            }
            _ => {
                let reason = if ok {
                    "no session URL returned".to_string()
                } else {
                    response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_string()
                };
                entry.status = Some(EntryStatus::Error);
                entry.text = Some(format!(
                    "Remote Control unavailable: {}",
                    self.ts.one_line(&reason, 300)
                ));
            }
        }
        self.push_entry(entry);
    }

    /// One line of the child's standard output.
    fn on_stdout(&mut self, line: &str) {
        let now = self.now();
        self.ts.set_time(now);
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if self.evidence_violation {
            return; // the answer is rejected; whatever the dying process still says is not read
        }
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let subtype = event.get("subtype").and_then(Value::as_str).map(str::to_string);
        let init = kind == "system" && subtype.as_deref() == Some("init");
        if self.stage == "evidence_answer" && exposes_tool(&event, &kind, init) {
            self.evidence_violation = true;
            self.failed = true;
            self.diagnostic = Some((
                "Context-only harness exposed or attempted a tool; answer rejected".into(),
                "isolation".into(),
            ));
            self.cancel.cancel();
            return;
        }
        if kind == "stream_event" && self.live.is_some() {
            // A partial message: live text for the viewers, never a transcript entry, a sign of progress or a turn's
            // end. The whole block arrives after it as an `assistant` event.
            let parent = event
                .get("parent_tool_use_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            self.stream_event(event.get("event").unwrap_or(&Value::Null), parent);
            return;
        }
        // The CLI's replay of the message it was given is not something the session ran: a process that echoes its
        // prompt and exits before its init still falls back to the per-turn CLI (v1 decides on `initialized` alone).
        let replay = kind == "user" && event.get("isReplay").and_then(Value::as_bool) == Some(true);
        if !replay {
            self.events_seen += 1;
        }
        if init {
            if let Some(model) = event
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty() && m.chars().count() <= 200 && !m.chars().any(char::is_control))
            {
                self.start.model = Known::Value(model.to_string());
            }
            if let Some(source) = event.get("apiKeySource").and_then(Value::as_str) {
                self.api_key_source = Some(source.to_string());
            }
        }
        if let Some(id) = event
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| valid_session_id(s))
        {
            self.session_id = Some(id.to_string());
        }
        self.ensure_started();
        if let Some(limit) = rate_limit(&event) {
            self.out.push(ExecEvent::RateLimit(limit));
        }
        match kind.as_str() {
            "result" => self.read_result(&event),
            "error" => {
                self.failed = true;
                let error = event.get("error").unwrap_or(&Value::Null);
                let message = match error {
                    Value::Object(o) => o.get("message").and_then(Value::as_str),
                    other => other.as_str().or_else(|| event.get("message").and_then(Value::as_str)),
                };
                if let Some(m) = message.filter(|m| !m.trim().is_empty()) {
                    self.diagnostic = Some((m.to_string(), "error".into()));
                }
            }
            _ => {}
        }
        let value = Value::Object(event.clone());
        self.out.extend(super::map::session_screenshots(
            &value,
            &self.ts,
            self.now(),
            self.collect_screenshots,
        ));
        for entry in transcript_entries(&ClaudeMapper, &value, &mut self.ts) {
            let child = child_of(&entry);
            self.out.push(ExecEvent::Entry(entry));
            if let Some(child) = child {
                self.out.push(ExecEvent::Child(child));
            }
        }
        // What follows the event (`_ClaudeStream.after`).
        match kind.as_str() {
            "assistant" | "user" => {
                self.awaiting_us = None;
                if kind == "user"
                    && event.get("isReplay") == Some(&Value::Bool(true))
                    && let Some(id) = event.get("uuid").and_then(Value::as_str)
                {
                    self.outstanding.remove(id);
                }
            }
            "system" if init => {
                self.initialized = true;
                if self.transport == Transport::StreamJson {
                    if self.remote_control && self.remote_request.is_none() {
                        let label = self.label.clone();
                        let id = self.control(json!({"subtype": "remote_control", "enabled": true, "name": label}));
                        self.remote_request = Some(id);
                    }
                    self.try_deliver();
                }
            }
            "control_request" => {
                let id = event
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                match event.get("request") {
                    Some(request) if request.get("subtype").and_then(Value::as_str) == Some("can_use_tool") => {
                        self.permission(&id, request);
                    }
                    // Any other request of the CLI is answered, so it never waits on Kordlet.
                    _ => {
                        let line = json!({"type": "control_response", "response": {"subtype": "error",
                            "request_id": id, "error": "not supported by this session"}})
                        .to_string();
                        self.write(&line);
                    }
                }
            }
            "control_response" => {
                if let Some(response) = event.get("response").and_then(Value::as_object) {
                    let id = response.get("request_id").and_then(Value::as_str);
                    if id.is_some() && id == self.remote_request.as_deref() {
                        self.remote(response);
                    } else if id.is_some()
                        && id == self.interrupt_request.as_deref()
                        && response.get("subtype").and_then(Value::as_str) != Some("success")
                    {
                        self.interrupt_stale = true; // deliver now as live guidance
                    }
                }
            }
            "result" => {
                let error = result_is_error(&event);
                self.out.push(ExecEvent::Usage(UsageDelta {
                    fields: self.usage.clone(),
                }));
                if self.transport == Transport::StreamJson {
                    self.settle(error);
                } else {
                    self.cancel.terminal();
                }
            }
            _ => {}
        }
    }

    /// One event of a partial message of `parent`'s writer (`TokenDeltas`; `None` is the session itself): a text or
    /// thinking delta grows its block's live text, published every [`LIVE_DELTA_US`] as a redacted piece
    /// ([`LiveText::piece`]). Events out of their order (a delta of a block that did not start, a block that starts
    /// twice, a delta of another kind than its block) drop that block's buffer instead of publishing a fragment of it.
    fn stream_event(&mut self, event: &Value, parent: Option<String>) {
        let now = self.clock.continuous_us();
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let index = event.get("index").and_then(Value::as_u64);
        let writer = live.writers.iter().position(|w| w.parent == parent);
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                // A writer starts one message at a time: a message it did not stop is dropped with its buffers.
                if let Some(w) = writer {
                    live.writers.remove(w);
                }
                if let Some(message) = event.get("message").and_then(|m| m.get("id")).and_then(entry_id) {
                    if live.writers.len() >= LIVE_WRITERS {
                        live.writers.remove(0);
                    }
                    live.writers.push(LiveMessage {
                        parent,
                        message,
                        blocks: Vec::new(),
                    });
                }
            }
            Some("content_block_start") => {
                let (Some(w), Some(i)) = (writer, index) else {
                    return;
                };
                let kind = match event
                    .get("content_block")
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str)
                {
                    Some("text") => EntryKind::Message,
                    Some("thinking") => EntryKind::Reasoning,
                    _ => return,
                };
                let blocks = &mut live.writers[w].blocks;
                match blocks.iter().position(|(b, _, _)| *b == i) {
                    // A block that starts twice: its buffer is dropped, and nothing more of it is published.
                    Some(at) => blocks[at].2 = None,
                    None if blocks.len() < LIVE_BLOCKS => blocks.push((i, kind, Some(LiveText::default()))),
                    None => {}
                }
            }
            Some("content_block_delta") => {
                let (Some(w), Some(i)) = (writer, index) else {
                    return;
                };
                let message = live.writers[w].message.clone();
                let Some(block) = live.writers[w].blocks.iter_mut().find(|(b, _, _)| *b == i) else {
                    return;
                };
                let kind = block.1;
                let delta = event.get("delta");
                let text = match (kind, delta.and_then(|d| d.get("type")).and_then(Value::as_str)) {
                    (EntryKind::Message, Some("text_delta")) => delta.and_then(|d| d.get("text")),
                    (EntryKind::Reasoning, Some("thinking_delta")) => delta.and_then(|d| d.get("thinking")),
                    (_, Some("signature_delta")) => return,
                    _ => None,
                };
                let (Some(text), Some(id)) = (text.and_then(Value::as_str), entry_id_str(&format!("{message}:{i}")))
                else {
                    block.2 = None;
                    return;
                };
                let Some(item) = block.2.as_mut() else {
                    return;
                };
                item.push(text);
                if !item.due(LIVE_DELTA_US, now) {
                    return;
                }
                let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
                if let Some(piece) = item.piece(&refs) {
                    self.out.push(ExecEvent::Delta(Delta {
                        entry_id: id,
                        kind,
                        text: piece,
                    }));
                }
            }
            Some("content_block_stop") => {
                if let (Some(w), Some(i)) = (writer, index) {
                    live.writers[w].blocks.retain(|(b, _, _)| *b != i);
                }
            }
            Some("message_stop") => {
                if let Some(w) = writer {
                    live.writers.remove(w);
                }
            }
            _ => {}
        }
    }

    fn read_result(&mut self, event: &serde_json::Map<String, Value>) {
        self.finished = true;
        self.failed = result_is_error(event);
        self.final_text = event.get("result").and_then(Value::as_str).unwrap_or("").to_string();
        let cost = event.get("total_cost_usd").and_then(Value::as_f64);
        let mut usage = usage_fields(event.get("usage").unwrap_or(&Value::Null), cost);
        // Claude prices every session at API rates; a subscription login ("none") bills nothing per token.
        if let Some(c) = usage.get("total_cost_usd").copied()
            && self.api_key_source.as_deref() != Some("none")
        {
            usage.insert("billed_cost_usd".into(), c);
        }
        self.usage = usage;
        if let Some(structured) = event.get("structured_output").filter(|v| v.is_object()) {
            self.final_text = crate::events::py_json(structured);
        }
        if self.failed {
            let message = event
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|errors| {
                    errors
                        .iter()
                        .take(8)
                        .find_map(|e| e.as_str().filter(|s| !s.trim().is_empty()))
                })
                .or_else(|| event.get("result").and_then(Value::as_str));
            if let Some(m) = message.filter(|m| !m.trim().is_empty()) {
                self.diagnostic = Some((m.to_string(), "result".into()));
            }
        }
    }

    fn on_stderr(&mut self, line: &str) {
        // Only recognizable runtime failures qualify; arbitrary stderr may carry tool output or private content.
        let secrets = self.secrets_ref();
        if let Some(d) = diagnose(line, "stderr", &secrets)
            && d.category != "provider"
        {
            self.stderr_diagnostic = Some((line.chars().take(4000).collect(), "stderr".into()));
        }
        // Before the first stream event nothing has run, so an `Error:` line is the CLI's own refusal to start.
        let trimmed = line.trim();
        if self.events_seen == 0
            && self.startup_error.is_none()
            && trimmed.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("error:"))
        {
            self.startup_error = Some(trimmed.chars().take(4000).collect());
        }
    }

    /// A steer from the owner (`send`), or with `note` a note from Kordlet (`note`): the latter only into a live
    /// stream-json session, where an interrupt does not end the process; on the per-turn transport it is refused and
    /// nothing is interrupted. A note interrupts the turn only when it is sent as an interrupt.
    fn offer(&mut self, input: crate::contract::TurnInput, note: bool) -> Result<DeliveryAck, FailureCode> {
        if note && (self.transport != Transport::StreamJson || self.ended || self.feed_closed) {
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
            // A note keeps the mode it was sent with: the stall watchdog's interrupts the turn, another card agent's
            // message (AGENT-KORDLET-01) waits for the next step of the turn.
            mode: input.mode,
        };
        let ack = |delivery, turn| DeliveryAck {
            id: input.id.clone(),
            delivery,
            turn,
        };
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
                let now = self.now();
                let secrets = self.secrets.clone();
                let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
                let entry = steer_entry(&steer, self.steering.turns(), now, &refs, Some(&reason));
                self.push_entry(entry);
                Err(code(FailureClass::Policy, "scope_denied"))
            }
            Offer::Queued if self.ended => {
                let now = self.now();
                let secrets = self.secrets.clone();
                let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
                for e in self.steering.close("the agent session already ended", now, &refs) {
                    self.out.push(ExecEvent::Entry(e));
                }
                Err(code(FailureClass::Policy, "scope_denied"))
            }
            Offer::Queued => {
                let was_in_turn = self.in_turn;
                let id = steer.id.clone();
                match self.transport {
                    Transport::StreamJson => self.try_deliver(),
                    Transport::Exec => {
                        // Interrupt only a live, resumable turn with time left for its successor.
                        let resumable = self.session_id.is_some() && self.running && !self.finished;
                        if steer.mode == crate::steer::SteerMode::Interrupt
                            && resumable
                            && self.remaining_s() > MIN_TURN_SECONDS
                        {
                            self.exec_interrupt = true;
                            self.cancel.cancel();
                        }
                    }
                }
                let turn = self.steering.turns();
                let delivery = match self.steering.state(&id) {
                    Some(crate::steer::SteerState::Applied) if was_in_turn => Delivery::Live,
                    Some(crate::steer::SteerState::Rejected(_)) => {
                        return Err(code(FailureClass::Policy, "scope_denied"));
                    }
                    _ if self.interrupt_sent_us.is_some() || self.exec_interrupt => Delivery::Interrupted,
                    _ => Delivery::Queued,
                };
                Ok(ack(delivery, turn))
            }
        }
    }

    /// The failure of a finished session, from what the stream said and how the process ended.
    fn failure(&self, run: &Result<RunResult, RunError>, map: &dyn FailureMap) -> FailureCode {
        let secrets = self.secrets_ref();
        let diagnostic = self.diagnostic.as_ref().or(self.stderr_diagnostic.as_ref());
        // What the stream or a recognised stderr line said comes first; a refusal counts only when nothing ran.
        if diagnostic.is_none()
            && !self.owner_cancelled
            && !self.evidence_violation
            && !self.failed
            && !self.finished
            && self.events_seen == 0
            && let Some(line) = &self.startup_error
            && let Some(refusal) = startup_refusal(line, run, &secrets)
        {
            return refusal;
        }
        failure_for(
            &FailureFacts {
                secrets: &secrets,
                owner_cancelled: self.owner_cancelled,
                evidence_violation: self.evidence_violation,
                diagnostic,
                failed: self.failed,
                finished: self.finished,
            },
            run,
            map,
        )
    }

    fn terminal(&mut self, run: &Result<RunResult, RunError>, map: &dyn FailureMap) -> (ExecEvent, Finished) {
        self.ensure_started();
        let cleanup = matches!(run, Ok(r) if r.exit_code.is_none() && self.cancel.is_terminal() && !r.timed_out);
        let exit_ok = matches!(run, Ok(r) if r.exit_code == Some(0)) || cleanup;
        let ok =
            exit_ok && self.finished && !self.failed && !self.final_text.trim().is_empty() && !self.owner_cancelled;
        let usage = sum_usage(&self.total_usage, &self.usage);
        let exit_code = match run {
            Ok(r) => r.exit_code,
            Err(_) => None,
        };
        let turns = self.steering.turns();
        if ok {
            let text = clip(&self.final_text, result_chars(&self.stage), &self.secrets_ref(), false);
            let event = ExecEvent::Result(TurnResult {
                text,
                session_id: self.session_id.clone(),
                is_error: false,
                turn: turns,
                usage: UsageDelta { fields: usage },
            });
            (
                event,
                Finished {
                    failure: None,
                    exit_code,
                    session_id: self.session_id.clone(),
                    turns,
                },
            )
        } else {
            let failure = self.failure(run, map);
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
}

/// What a finished session knows about why it failed.
pub(crate) struct FailureFacts<'a> {
    pub(crate) secrets: &'a [&'a str],
    pub(crate) owner_cancelled: bool,
    pub(crate) evidence_violation: bool,
    /// The raw error text of the stream or of stderr and where it came from; never published as it is.
    pub(crate) diagnostic: Option<&'a (String, String)>,
    pub(crate) failed: bool,
    pub(crate) finished: bool,
}

/// The failure of a session that did not end in a usable answer: the owner's cancel, an isolation violation, how the
/// process ended (time, output, start), what the provider said, and else how far the stream got.
pub(crate) fn failure_for(
    facts: &FailureFacts<'_>,
    run: &Result<RunResult, RunError>,
    map: &dyn FailureMap,
) -> FailureCode {
    let secrets = facts.secrets;
    if facts.owner_cancelled {
        // A stop the runner could not confirm (a leader that would not die, or children that outlived it) is not
        // a clean cancel: the worker must not take the session for ended.
        if matches!(
            run,
            Err(RunError::Cancelled { clean: false } | RunError::CleanupFailed { .. })
        ) {
            return code(FailureClass::Workspace, "cleanup_failed");
        }
        return kordlet_types::failure::from_v1_reason("cancelled");
    }
    if facts.evidence_violation {
        // v1 publishes the breach as `{category: runtime, message, source: isolation}`; the fixed text rides along.
        let base = code(FailureClass::Env, "runtime_error");
        return match facts.diagnostic {
            Some((text, source)) => base
                .with_param("diagnostic_category", "runtime")
                .with_param("diagnostic_message", text.as_str())
                .with_param("diagnostic_source", source.as_str()),
            None => base,
        };
    }
    match run {
        Ok(r) if r.timed_out => return map.map(&DriverSignal::Timeout, secrets),
        Ok(r) if r.stdout_truncated || r.stderr_truncated => return map.map(&DriverSignal::OutputLimit, secrets),
        Err(RunError::Spawn(e)) => {
            let signal = if e.kind() == std::io::ErrorKind::NotFound {
                DriverSignal::ExecutableMissing
            } else {
                DriverSignal::ProcessStart
            };
            return map.map(&signal, secrets);
        }
        Err(RunError::Refused(_)) => return map.map(&DriverSignal::ProcessStart, secrets),
        Err(RunError::CleanupFailed { .. }) => {
            return kordlet_types::failure::from_v1_reason("completed_cleanup_failed");
        }
        _ => {}
    }
    if let Some((text, source)) = facts.diagnostic {
        return map.map(
            &DriverSignal::Message {
                text: text.clone(),
                source: source.clone(),
            },
            secrets,
        );
    }
    if !facts.failed && !facts.finished {
        map.map(&DriverSignal::IncompleteStream, secrets)
    } else {
        map.map(&DriverSignal::NoFinalResult, secrets)
    }
}

/// The failure of a CLI that refused to start (BRAIN-BYPASS-01). Claude Code checks its arguments before it reads
/// anything and exits non-zero with one `Error: ...` line on stderr, such as "bypassPermissions not supported in
/// restricted mode". Its text matches no category, so it was dropped and the session read as a stream that stopped
/// early, which v1's table files under `network`: the card blamed the network for what the CLI had said. `line` is
/// the CLI's own (said before the first stream event, so no tool ran); it is published bounded and redacted, as a
/// runtime failure, which the controller retries and fails over like the network failure it replaces. `None` when
/// the process did not end with a plain non-zero exit (a timeout, an output limit, a stop or a spawn failure keeps
/// its own failure).
pub(crate) fn startup_refusal(line: &str, run: &Result<RunResult, RunError>, secrets: &[&str]) -> Option<FailureCode> {
    let refused = matches!(run, Ok(r) if !r.timed_out
        && !r.stdout_truncated
        && !r.stderr_truncated
        && r.exit_code.is_some_and(|c| c != 0));
    if !refused {
        return None;
    }
    let d = diagnose(line, "stderr", secrets)?;
    Some(
        code(FailureClass::Env, "runtime_error")
            .with_param("diagnostic_category", "runtime")
            .with_param("diagnostic_message", d.message.as_str())
            .with_param("diagnostic_source", "stderr"),
    )
}

/// Whether the process ended the way a good turn ends: exit code 0, or stopped by the runner after the terminal
/// result (`completed_cleanup`). The second value says which.
pub(crate) fn exit_ok(run: &Result<RunResult, RunError>, terminal_reported: bool) -> (bool, bool) {
    let cleanup = matches!(run, Ok(r) if r.exit_code.is_none() && terminal_reported && !r.timed_out);
    (matches!(run, Ok(r) if r.exit_code == Some(0)) || cleanup, cleanup)
}

fn remote_url_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host_ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    host_ok
        && !rest.is_empty()
        && rest.contains('/')
        && path.chars().count() <= 400
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '/' | '%' | ':' | '@' | '+' | '-'))
}

/// Whether an event shows the CLI exposing or using a tool in a context-only session (`run_harness.handle`).
fn exposes_tool(event: &serde_json::Map<String, Value>, kind: &str, init: bool) -> bool {
    let tool_block = |v: Option<&Value>| v.and_then(|b| b.get("type")).and_then(Value::as_str) == Some("tool_use");
    let message_tool = event
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|p| tool_block(Some(p))));
    (kind == "system"
        && init
        && event
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|t| !t.is_empty()))
        || tool_block(event.get("content_block"))
        || message_tool
}

/// The driver of the Claude Code CLI.
pub struct ClaudeCli {
    spec: ProviderSpec,
    opts: ClaudeOptions,
    tx: Option<ExecEventSender>,
    rx: Option<ExecEventStream>,
    core: Option<Arc<Mutex<Core>>>,
    emit: Option<Emitter>,
    done: Option<oneshot::Receiver<Finished>>,
    finished: Option<Finished>,
    stop_watchdog: Arc<AtomicBool>,
}

impl ClaudeCli {
    /// A driver for one session.
    pub fn new(opts: ClaudeOptions) -> Self {
        let (tx, rx) = ExecEventStream::channel(256);
        ClaudeCli {
            spec: claude_code(),
            opts,
            tx: Some(tx),
            rx: Some(rx),
            core: None,
            emit: None,
            done: None,
            finished: None,
            stop_watchdog: Arc::new(AtomicBool::new(false)),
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
        if !matches!(
            spec.stage.as_str(),
            "implement" | "plan" | "review" | "answer" | "brainstorm" | "evidence_answer"
        ) {
            return Some(format!("the `{}` stage does not run an agent session", spec.stage));
        }
        if let Err(e) = argv::check_enrollment_args(&cfg.args) {
            return Some(e.0);
        }
        if spec.stage == "evidence_answer" && (!cfg.context_only_enabled || !cfg.args.is_empty()) {
            return Some("Installed harness cannot safely answer from evidence without tools".into());
        }
        if spec.stage == "brainstorm" && !cfg.args.is_empty() {
            return Some("Brainstorm isolation does not accept additional harness arguments".into());
        }
        if let Some(resume) = &spec.resume
            && (!STEERABLE_STAGES.contains(&spec.stage.as_str()) || !valid_session_id(resume))
        {
            return Some("Only a provider session of a steerable stage can be resumed".into());
        }
        let mode = argv::claude_mode(&spec.stage, spec.sandbox, spec.machine_bypass);
        if !self.spec.supports_sandbox(mode) {
            return Some("the requested sandbox mode is not supported".into());
        }
        if self.opts.layer == SandboxLayer::KordletOs && mode != SandboxMode::Bypass && self.opts.sandbox.is_none() {
            return Some("the kordlet_os layer needs a sandbox profile and none was given".into());
        }
        None
    }

    fn start_fields(&self, spec: &SessionSpec, mode: SandboxMode) -> kordlet_types::SessionStart {
        let mut start = spec.start.clone();
        start.executor = Known::Value("claude-cli".into());
        start.provider = Known::Value(self.spec.id.clone());
        if !start.model.is_known() {
            start.model = spec.model.clone().into();
        }
        if !start.effort.is_known() {
            start.effort = spec.effort.clone().into();
        }
        if !start.sandbox_profile.is_known() {
            let layer = match self.opts.layer {
                SandboxLayer::ProviderTool => "provider_tool",
                SandboxLayer::KordletOs => "kordlet_os",
                SandboxLayer::None => "none",
            };
            start.sandbox_profile = Known::Value(format!("{layer}:{}", mode_name(mode)));
        }
        start
    }
}

fn mode_name(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::ReadOnly => "read_only",
        SandboxMode::WorkspaceWrite => "workspace_write",
        SandboxMode::Bypass => "bypass",
    }
}

impl FailureMap for ClaudeCli {
    fn map(&self, signal: &DriverSignal, secrets: &[&str]) -> FailureCode {
        V1FailureMap.map(signal, secrets)
    }
}

impl Executor for ClaudeCli {
    fn manifest(&self) -> &ProviderSpec {
        &self.spec
    }

    fn validate(&self, cfg: &ExecutorConfig) -> Result<(), Refusal> {
        Registry::builtin().check_config(cfg)?;
        if cfg.provider != self.spec.id {
            return Err(Refusal {
                reason: format!("`{}` is not served by the Claude Code driver", cfg.provider),
            });
        }
        argv::check_enrollment_args(&cfg.args).map_err(|e| Refusal { reason: e.0 })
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
            let cfg = &self.opts.config;
            let binary = probe::resolve_binary(self.cli(), cfg.binary.as_deref(), &self.opts.env)
                .map_err(|_| code(FailureClass::Env, "tool_missing"))?;
            // `--version` spends no tokens; a binary that cannot even say what it is is not ready.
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
            let program = native_launcher(&binary, &cli.binary, cfg.binary.is_some(), cfg!(windows))?;
            let stage = spec.stage.clone();
            let mode = argv::claude_mode(&stage, spec.sandbox, spec.machine_bypass);
            // The probes: a context-only answer and brainstorming fail closed before any model call.
            let runner = &*self.opts.probes;
            match stage.as_str() {
                "evidence_answer" if !probe::evidence_supported(&cli, &cfg, &self.opts.env, runner) => {
                    return Err(code(FailureClass::Env, "preflight_failed"));
                }
                "brainstorm" if probe::isolation(&cli, probe::Isolation::Brainstorm, &binary, runner).is_err() => {
                    return Err(code(FailureClass::Env, "preflight_failed"));
                }
                _ => {}
            }
            let transport = if spec.resume.is_some() {
                Transport::Exec
            } else {
                match probe::transport_for(&cli, &cfg, &stage, &self.opts.env, runner).as_str() {
                    "stream-json" => Transport::StreamJson,
                    _ => Transport::Exec,
                }
            };
            let names_sessions = runner
                .output(&binary, &["--help"])
                .is_some_and(|help| probe::names_sessions(&help));
            let mut entropy = lock(&self.opts.entropy);
            let session_id = (transport == Transport::StreamJson).then(|| uuid4(&mut **entropy));
            drop(entropy);
            let label = probe::session_label(&spec.title, &stage);
            let mut secrets = spec.secrets.clone();
            secrets.retain(|s| s.chars().count() >= 6);
            let deadline = spec.deadline.unwrap_or(DEFAULT_DEADLINE);
            let now_c = self.opts.clock.continuous_us();
            let deadline_us = now_c.saturating_add(deadline.as_micros().min(u64::MAX as u128) as u64);
            let cwd_text = spec.cwd.to_string_lossy().into_owned();
            let ctx = Ctx {
                runner: self.opts.runner.clone(),
                program,
                cwd: spec.cwd.clone(),
                child_env: self.opts.child_env.clone(),
                layer: self.opts.layer,
                sandbox: self.opts.sandbox.clone(),
                mode,
                stage: stage.clone(),
                prompt: spec.prompt.clone(),
                model: spec.model.clone().or(cfg.model.clone()),
                effort: spec.effort.clone().or(cfg.effort.clone()),
                schema: spec.schema.clone(),
                args: cfg.args.clone(),
                kit_args: cfg.kit_args.clone(),
                inherit_permission: cfg.inherit_permission,
                title: Some(spec.title.clone()),
                names_sessions,
                transport,
                resume: spec.resume.clone(),
                cli,
                envelope: crate::registry::session_envelope(cfg.permission_envelope.as_ref(), &cwd_text),
                partial_messages: cfg.token_deltas && stage != "evidence_answer",
                machine_bypass: spec.machine_bypass,
                computer_use: spec.computer_use,
                level_args: spec
                    .computer_use_level()
                    .map(|level| self.spec.computer_use.session_args(level))
                    .unwrap_or_default(),
                subagents: spec.subagents_on(),
                kordlet_mcp: spec.kordlet_mcp_url().map(str::to_string),
                on_spawn: cfg.on_spawn.clone(),
            };
            // A resumed session continues the turn count of its provider session: it starts at turn 1.
            let first_turn = u32::from(spec.resume.is_some());
            let mut start = self.start_fields(&spec, mode);
            if let Some(model) = &ctx.model
                && !start.model.is_known()
            {
                start.model = Known::Value(model.clone());
            }
            let core = Core {
                collect_screenshots: spec.computer_use,
                envelope: crate::registry::session_envelope(cfg.permission_envelope.as_ref(), &cwd_text),
                computer_use: spec.computer_use_policy().cloned(),
                cwd: cwd_text.clone(),
                stage: stage.clone(),
                secrets: secrets.clone(),
                label: label.clone(),
                clock: self.opts.clock.clone(),
                entropy: self.opts.entropy.clone(),
                deadline_us: Some(deadline_us),
                transport,
                // The enrollment turns it off with `remote_control = false` (v1 `settings.get("remote_control", True)`).
                remote_control: self.opts.remote_control
                    && cfg.driver_settings.get("remote_control") != Some(&Value::Bool(false)),
                steering: Steering::new(&stage, spec.steer_cap),
                ts: TranscriptState::new(&secrets, Some(&cwd_text), first_turn),
                out: Vec::new(),
                writer: None,
                feed_closed: false,
                cancel: CancelToken::new(),
                running: false,
                session_id: session_id.clone().or(spec.resume.clone()),
                initialized: false,
                started_sent: false,
                start,
                in_turn: transport == Transport::StreamJson,
                interrupt_sent_us: None,
                interrupt_stale: false,
                interrupt_request: None,
                exec_interrupt: false,
                remote_request: None,
                outstanding: HashSet::new(),
                awaiting_us: None,
                ended: false,
                owner_cancelled: false,
                finished: false,
                failed: false,
                final_text: String::new(),
                usage: BTreeMap::new(),
                total_usage: BTreeMap::new(),
                diagnostic: None,
                stderr_diagnostic: None,
                startup_error: None,
                api_key_source: None,
                events_seen: 0,
                evidence_violation: false,
                last_exit: None,
                live: (cfg.token_deltas && stage != "evidence_answer").then(LiveMessages::default),
            };
            let core = Arc::new(Mutex::new(core));
            let tx = self
                .tx
                .take()
                .ok_or_else(|| code(FailureClass::Internal, "invariant_violation"))?;
            let emit = Emitter::new(tx, handle);
            let (done_tx, done_rx) = oneshot::channel();
            let sup_core = core.clone();
            let sup_emit = emit.clone();
            let stop = self.stop_watchdog.clone();
            let map = V1FailureMap;
            let persistent_probe = {
                // The saved session persists unless the argv carries the CLI's flag that turns saving off.
                let probe_argv = argv::build(&argv_spec(&ctx, session_id.as_deref().or(Some("probe")), None))
                    .map_err(|_| code(FailureClass::Env, "preflight_failed"))?;
                let mut full = vec!["claude".to_string()];
                full.extend(probe_argv);
                command_persistent(&ctx.cli, &full).unwrap_or(false)
            };
            std::thread::Builder::new()
                .name("kordlet-claude".into())
                .spawn(move || {
                    let finished = supervise(&sup_core, &ctx, &sup_emit, &map);
                    stop.store(true, Ordering::SeqCst);
                    let _ = done_tx.send(finished);
                })
                .map_err(|_| code(FailureClass::Env, "process_start_failed"))?;
            // The watchdog: the timers of a stream-json session.
            if transport == Transport::StreamJson {
                let wd_core = core.clone();
                let wd_emit = emit.clone();
                let stop = self.stop_watchdog.clone();
                let _ = std::thread::Builder::new()
                    .name("kordlet-claude-watch".into())
                    .spawn(move || {
                        let (_hold, rx) = mpsc::channel::<()>();
                        while !stop.load(Ordering::SeqCst) {
                            let _ = rx.recv_timeout(WATCHDOG_TICK);
                            let events = {
                                let mut c = lock(&wd_core);
                                c.tick();
                                c.take_events()
                            };
                            wd_emit.blocking(events);
                        }
                    });
            }
            self.core = Some(core);
            self.emit = Some(emit);
            self.done = Some(done_rx);
            Ok(SessionHandle {
                session_id,
                transport: transport.as_str().to_string(),
                persistent: persistent_probe,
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

    fn interrupt<'a>(&'a mut self, mode: InterruptMode) -> BoxFut<'a, Result<(), FailureCode>> {
        Box::pin(async move {
            let Some(core) = self.core.clone() else {
                return Err(code(FailureClass::Internal, "invariant_violation"));
            };
            let mut c = lock(&core);
            if c.ended {
                return Err(code(FailureClass::Policy, "scope_denied"));
            }
            match (c.transport, mode) {
                (Transport::StreamJson, _) if c.initialized && c.in_turn => {
                    if c.interrupt_sent_us.is_none() {
                        let now = c.clock.continuous_us();
                        let id = c.control(json!({"subtype": "interrupt"}));
                        c.interrupt_request = Some(id);
                        c.interrupt_sent_us = Some(now);
                    }
                    Ok(())
                }
                (Transport::Exec, _) if c.running => {
                    c.exec_interrupt = true;
                    c.cancel.cancel();
                    Ok(())
                }
                _ => Err(code(FailureClass::Policy, "scope_denied")),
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
                let grace = if how == Close::Kill {
                    Duration::from_secs(10)
                } else {
                    Duration::from_secs(8)
                };
                let finished = match tokio::time::timeout(grace, &mut rx).await {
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
                self.finished = finished;
            }
            self.stop_watchdog.store(true, Ordering::SeqCst);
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

/// The session's flags with its kit's arguments (`ExecutorConfig::kit_args`, `kordlet_kit::InstallReceipt::flags`).
///
/// A kit's arguments are exactly `--settings <kit>/settings.json --add-dir <kit>`: absolute paths, the settings file in
/// the kit's directory. They are the worker's own, written from the install receipt, so they are checked for that form
/// here instead of against the enrollment's rules (`argv::check_enrollment_args`), which refuse both flags; anything
/// else is refused. The CLI reads one settings file: the worker merged the stage's inline settings
/// ([`argv::stage_settings`]) into the kit's file when it installed the kit, so here the file is only read, never
/// written (a link in its place is refused), and the session gets the kit's `--settings` alone. A kit file that does
/// not hold the stage's settings refuses the session rather than run it without them.
fn with_kit_args(mut argv: Vec<String>, kit: &[String]) -> Result<Vec<String>, String> {
    if kit.is_empty() {
        return Ok(argv);
    }
    let refused = || "the kit's arguments are not a settings file and its directory".to_string();
    let [settings_flag, settings, add_dir_flag, root] = kit else {
        return Err(refused());
    };
    let (file, dir) = (Path::new(settings), Path::new(root));
    if settings_flag != "--settings"
        || add_dir_flag != "--add-dir"
        || !file.is_absolute()
        || !dir.is_absolute()
        || file.parent() != Some(dir)
        || file.file_name().and_then(|n| n.to_str()) != Some("settings.json")
        || kit.iter().any(|a| a.contains('\0'))
    {
        return Err(refused());
    }
    if let Some(at) = argv.iter().position(|a| a == "--settings") {
        let inline: Value = argv
            .get(at + 1)
            .and_then(|v| serde_json::from_str(v).ok())
            .filter(Value::is_object)
            .ok_or("the stage's settings are not a JSON object")?;
        let held: Value = kordlet_proc::fs::read_regular(file, KIT_SETTINGS_MAX)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .filter(Value::is_object)
            .ok_or("the kit's settings file is not a regular file holding a JSON object")?;
        if !argv::holds_settings(&held, &inline) {
            return Err("the kit's settings file does not hold the stage's settings".into());
        }
        argv.drain(at..at + 2);
    }
    argv.extend(kit.iter().cloned());
    Ok(argv)
}

/// The largest kit settings file a session reads.
const KIT_SETTINGS_MAX: u64 = 1 << 20;

fn argv_spec<'a>(ctx: &'a Ctx, session_id: Option<&'a str>, resume: Option<&'a str>) -> ArgvSpec<'a> {
    ArgvSpec {
        stage: &ctx.stage,
        sandbox: ctx.mode,
        layer: ctx.layer,
        transport: ctx.transport,
        model: ctx.model.as_deref(),
        effort: ctx.effort.as_deref(),
        resume,
        session_id,
        schema: ctx.schema.as_ref(),
        args: &ctx.args,
        title: ctx.title.as_deref(),
        names_sessions: ctx.names_sessions,
        inherit_permission: ctx.inherit_permission,
        permission_prompts: ctx.envelope.is_some(),
        partial_messages: ctx.partial_messages,
        machine_bypass: ctx.machine_bypass,
        computer_use: ctx.computer_use,
        screen_off_flags: &ctx.cli.screen_off_flags,
        level_args: &ctx.level_args,
        subagents: ctx.subagents,
        kordlet_mcp: ctx.kordlet_mcp.as_deref(),
    }
}

/// Runs the turns of one session and returns how it ended (`run_harness`'s loop). Emits the one terminal event.
fn supervise(core: &Arc<Mutex<Core>>, ctx: &Ctx, emit: &Emitter, map: &dyn FailureMap) -> Finished {
    let mut transport = ctx.transport;
    let mut resume = ctx.resume.clone();
    let mut prompt = ctx.prompt.clone();
    let result = loop {
        let session = lock(core).session_id.clone();
        let flags = {
            let spec = ArgvSpec {
                transport,
                ..argv_spec(ctx, session.as_deref(), resume.as_deref())
            };
            // The session kit's arguments go last, with the one settings file the session reads (`with_kit_args`).
            argv::build(&spec)
                .map_err(|_| "the session's arguments could not be built".to_string())
                .and_then(|argv| with_kit_args(argv, &ctx.kit_args))
        };
        let (cmd, writer, _profile) = {
            let mut c = lock(core);
            let built = flags
                .map_err(|_| code(FailureClass::Env, "preflight_failed"))
                .and_then(|flags| {
                    let mut argv = ctx.program.clone();
                    argv.extend(flags.into_iter().map(OsString::from));
                    let (stdin, writer) = if transport == Transport::StreamJson {
                        c.transport = Transport::StreamJson;
                        let line = format!("{}\n", c.user_line(&prompt, false));
                        let (spec, writer) = StdinSpec::feed(line.into_bytes());
                        (spec, Some(writer))
                    } else {
                        c.transport = Transport::Exec;
                        (StdinSpec::Bytes(prompt.clone().into_bytes()), None)
                    };
                    let remaining = c.remaining_s();
                    let deadline = Duration::from_secs_f64(remaining.clamp(0.1, 1.0e9));
                    let mut cmd = BoundedCommand::new(argv, ctx.cwd.clone(), deadline);
                    cmd.env = session_env(ctx.child_env.clone())?;
                    cmd.stdin = stdin;
                    cmd.caps = StreamCaps::SESSION;
                    if ctx.computer_use {
                        cmd.caps.line = crate::events::SESSION_SCREENSHOT_LINE_BYTES;
                    }
                    cmd.window = WindowMode::Hidden;
                    wrap_sandbox(cmd, ctx.layer, ctx.mode, ctx.sandbox.as_ref()).map(|(cmd, file)| (cmd, writer, file))
                });
            match built {
                Ok(v) => v,
                Err(failure) => {
                    c.ensure_started();
                    let events = {
                        c.ended = true;
                        let mut out = c.take_events();
                        out.push(ExecEvent::Failure(failure.clone()));
                        out
                    };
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
            }
        };
        let cancel = {
            let mut c = lock(core);
            c.new_turn_state(writer, transport);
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
        // Decide what follows, under the lock, so a steer arriving now is either taken or rejected.
        let mut c = lock(core);
        c.running = false;
        c.close_feed();
        let owner = c.owner_cancelled;
        let timed_out = matches!(&run, Ok(r) if r.timed_out);
        if transport == Transport::StreamJson
            && !c.initialized
            && c.events_seen == 0
            && !owner
            && !timed_out
            && !c.evidence_violation
            && c.remaining_s() > MIN_TURN_SECONDS
        {
            // Nothing ran yet: the per-turn exec transport takes the same prompt.
            c.ensure_started();
            c.system_entry(
                "transport-fallback",
                EntryStatus::Error,
                "Claude stream-json unavailable (session_exited_before_start); using the per-turn CLI",
            );
            c.ts.turn = 0;
            transport = Transport::Exec;
            let events = c.take_events();
            drop(c);
            emit.blocking(events);
            continue;
        }
        c.last_exit = match &run {
            Ok(r) => r.exit_code,
            Err(_) => None,
        };
        let interrupted = c.exec_interrupt && matches!(&run, Err(RunError::Cancelled { .. })) && !owner;
        c.exec_interrupt = false;
        let cleanup = matches!(&run, Ok(r) if r.exit_code.is_none() && c.cancel.is_terminal() && !r.timed_out);
        let turn_ok = matches!(&run, Ok(r) if r.exit_code == Some(0) || cleanup) && c.finished && !c.failed;
        // A Kordlet note never starts a process of its own: one the ended process did not take is dropped.
        c.steering.drop_notes();
        if c.steering.queued().is_empty() {
            c.ended = true;
            break run;
        }
        let reason = if owner {
            Some("the job was cancelled")
        } else if !interrupted && !turn_ok {
            Some("the agent turn did not finish successfully")
        } else if !c.session_id.as_deref().is_some_and(valid_session_id) {
            Some("no provider session to resume")
        } else if c.remaining_s() < MIN_TURN_SECONDS {
            Some("not enough job time remains for another turn")
        } else {
            None
        };
        if let Some(reason) = reason {
            let batch = c.steering.take();
            c.reject_batch(&batch, reason);
            c.ended = true;
            break run;
        }
        // Steers left after a session ended (or with exec) resume the provider session.
        let batch = c.steering.take();
        let now = c.now();
        let secrets = c.secrets.clone();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let (turn, entries) = c.steering.ack(&batch, now, &refs);
        c.ts.turn = turn;
        for e in entries {
            c.push_entry(e);
        }
        c.new_turn();
        prompt = c
            .steering
            .prompt(&batch, if interrupted { Lead::Interrupted } else { Lead::Queued });
        resume = c.session_id.clone();
        transport = Transport::Exec;
        let events = c.take_events();
        drop(c);
        emit.blocking(events);
    };
    let (events, finished) = {
        let mut c = lock(core);
        let now = c.now();
        let secrets = c.secrets.clone();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        for e in c.steering.close("the agent session ended", now, &refs) {
            c.push_entry(e);
        }
        let (terminal, finished) = c.terminal(&result, map);
        let mut events = c.take_events();
        events.push(terminal);
        (events, finished)
    };
    emit.blocking(events);
    finished
}

impl Core {
    /// The state a new process of the session starts with.
    fn new_turn_state(&mut self, writer: Option<StdinWriter>, transport: Transport) {
        self.writer = writer;
        self.feed_closed = false;
        self.cancel = CancelToken::new();
        self.running = true;
        self.initialized = false;
        self.transport = transport;
        self.in_turn = transport == Transport::StreamJson;
        self.interrupt_sent_us = None;
        self.interrupt_stale = false;
        self.interrupt_request = None;
        self.remote_request = None;
        self.awaiting_us = None;
        self.outstanding.clear();
        // A refusal is the line of the process that said it: the per-turn fallback says its own or none.
        self.startup_error = None;
        if transport == Transport::Exec {
            self.session_id = self.session_id.clone().filter(|s| valid_session_id(s));
        }
    }
}

#[cfg(test)]
mod site_tests {
    use super::*;

    fn request(sites: &[&str]) -> kordlet_types::link::ComputerUseRequest {
        kordlet_types::link::ComputerUseRequest::parse(&json!({"level": "browser", "sites": sites})).unwrap()
    }

    #[test]
    fn only_a_request_that_lists_sites_limits_them() {
        let listed = request(&["*.example.com"]);
        assert_eq!(declined_site(&listed, Some("https://docs.example.com/a")), None);
        assert_eq!(
            declined_site(&listed, Some("https://evil.test/x?pw=1")).as_deref(),
            Some("https://evil.test")
        );
        assert_eq!(declined_site(&listed, Some("back")), None);
        assert_eq!(declined_site(&listed, None), None);
        let open = request(&[]);
        assert_eq!(declined_site(&open, Some("https://evil.test/x")), None);
    }
}

#[cfg(test)]
mod failure_for_tests {
    use super::*;

    fn stopped(run: Result<RunResult, RunError>) -> FailureCode {
        let facts = FailureFacts {
            secrets: &[],
            owner_cancelled: true,
            evidence_violation: false,
            diagnostic: None,
            failed: false,
            finished: false,
        };
        failure_for(&facts, &run, &V1FailureMap)
    }

    #[test]
    fn a_kill_is_a_cancel_only_when_the_runner_confirmed_the_tree_stopped() {
        let cancelled = kordlet_types::failure::from_v1_reason("cancelled");
        assert_eq!(stopped(Err(RunError::Cancelled { clean: true })), cancelled);
        let unconfirmed = code(FailureClass::Workspace, "cleanup_failed");
        assert_eq!(stopped(Err(RunError::Cancelled { clean: false })), unconfirmed);
        let leftover = RunResult {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        assert_eq!(stopped(Err(RunError::CleanupFailed { result: leftover })), unconfirmed);
    }
}

#[cfg(test)]
mod kit_args_tests {
    use super::*;

    fn built(layer: SandboxLayer) -> Vec<String> {
        argv::build(&ArgvSpec {
            stage: "implement",
            sandbox: SandboxMode::WorkspaceWrite,
            layer,
            transport: Transport::Exec,
            model: None,
            effort: None,
            resume: None,
            session_id: None,
            schema: None,
            args: &[],
            title: None,
            names_sessions: false,
            inherit_permission: false,
            permission_prompts: false,
            partial_messages: false,
            machine_bypass: false,
            computer_use: false,
            screen_off_flags: &[],
            level_args: &[],
            subagents: true,
            kordlet_mcp: None,
        })
        .unwrap()
    }

    // #17 review: a kit session under Kordlet's OS layer gets one `--settings`, the kit's file, which the worker made
    // hold the stage's `sandbox.enabled = false` at install; the driver only reads it (never writes it, never through
    // a link) and refuses a file without the stage's settings. Under the CLI's own sandbox the kit's file is passed
    // as it is. Arguments of any other form are refused.
    #[test]
    fn a_kit_session_gets_one_settings_file_that_holds_the_stages_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kit");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("settings.json");
        let deny = json!({"permissions": {"deny": ["Read(~/.ssh/**)"]}});
        let kit = vec![
            "--settings".to_string(),
            file.display().to_string(),
            "--add-dir".to_string(),
            root.display().to_string(),
        ];
        let os = built(SandboxLayer::KordletOs);
        assert_eq!(os.iter().filter(|a| *a == "--settings").count(), 1, "the stage's own");
        std::fs::write(&file, deny.to_string()).unwrap();
        assert!(
            with_kit_args(os.clone(), &kit).is_err(),
            "a kit file without the stage's settings"
        );
        let mut merged = deny.clone();
        argv::merge_settings(&mut merged, &json!({"sandbox": {"enabled": false}}));
        std::fs::write(&file, merged.to_string()).unwrap();
        let before = std::fs::read(&file).unwrap();
        let argv = with_kit_args(os.clone(), &kit).unwrap();
        assert_eq!(argv.iter().filter(|a| *a == "--settings").count(), 1, "{argv:?}");
        assert!(argv.ends_with(&kit), "{argv:?}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "read, never written");
        #[cfg(unix)]
        {
            let real = dir.path().join("elsewhere.json");
            std::fs::write(&real, merged.to_string()).unwrap();
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(&real, &file).unwrap();
            assert!(with_kit_args(os, &kit).is_err(), "a link in the file's place");
            std::fs::remove_file(&file).unwrap();
        }

        std::fs::write(&file, deny.to_string()).unwrap();
        let tool = built(SandboxLayer::ProviderTool);
        let argv = with_kit_args(tool.clone(), &kit).unwrap();
        assert_eq!(argv.iter().filter(|a| *a == "--settings").count(), 1);
        let unchanged: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(unchanged, deny);
        assert_eq!(with_kit_args(tool.clone(), &[]).unwrap(), tool, "no kit, no change");

        let elsewhere = dir.path().join("settings.json").display().to_string();
        let root_text = root.display().to_string();
        let file_text = file.display().to_string();
        for bad in [
            vec!["--dangerously-skip-permissions".to_string()],
            vec![
                "--settings".into(),
                "settings.json".into(),
                "--add-dir".into(),
                root_text.clone(),
            ],
            vec!["--settings".into(), elsewhere, "--add-dir".into(), root_text.clone()],
            vec!["--add-dir".into(), root_text, "--settings".into(), file_text],
        ] {
            assert!(with_kit_args(tool.clone(), &bad).is_err(), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod permission_input_tests {
    use super::*;
    use kordlet_kit::hooks::PermissionAsk;

    #[test]
    fn only_the_tools_known_input_is_allowed_and_hosts_and_patterns_cannot_escape() {
        let bash = json!({"command": "cargo test", "description": "run the tests"});
        assert_eq!(clean_tool_input("Bash", &bash), Some(bash.clone()));
        for bad in [
            json!({"command": "cargo test", "dangerouslyDisableSandbox": true}),
            json!({"command": "cargo test", "run_in_background": true}),
            json!("cargo test"),
        ] {
            assert_eq!(clean_tool_input("Bash", &bad), None, "{bad}");
        }
        assert_eq!(clean_tool_input("Task", &json!({})), None, "a tool not handled");
        let host = |url: &str| claude_permission_ask("WebFetch", &json!({"url": url}), "/w");
        assert_eq!(
            host("https://api.example.com/x"),
            Some(PermissionAsk::Network {
                host: "api.example.com".into()
            })
        );
        assert_eq!(
            host("https://api.example.com:8443/x"),
            Some(PermissionAsk::Network {
                host: "api.example.com".into()
            })
        );
        assert_eq!(
            host("https://api.example.com:x@evil.example/"),
            None,
            "userinfo is declined"
        );
        assert_eq!(host("ftp://api.example.com/"), None);
        let glob = |pattern: &str| claude_permission_ask("Glob", &json!({"pattern": pattern}), "/w");
        assert!(glob("src/**/*.rs").is_some());
        for escape in ["/etc/**", "../../**", "~/x"] {
            assert_eq!(glob(escape), None, "{escape}");
        }
        assert_eq!(
            claude_permission_ask("Bash", &json!({"command": ["cargo", "test"]}), "/w"),
            Some(PermissionAsk::Command {
                argv: vec!["cargo".into(), "test".into()],
                cwd: Some("/w".into())
            }),
            "an argv array is read as argv"
        );
    }
}
