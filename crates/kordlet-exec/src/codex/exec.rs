//! The Codex drivers: one session core, one supervisor, two transports (`swarmhub/adapters.py:1534-1855`).
//!
//! [`CodexExec`] runs one `codex exec --json` process per turn and resumes the provider session for the next turn.
//! [`super::appserver::CodexAppServer`] runs one `codex app-server` process for the whole session and falls back to
//! exec only before the first turn started. Both are [`CodexDriver`]s over the same [`CodexCore`]: the app-server's
//! messages are translated into exec events, so the stream state, the final answer, the usage, the steering and the
//! failure mapping exist once.
//!
//! The structure follows the Claude driver (`crate::claude::stream`): the async calls and the watchdog lock the core
//! for a moment and send the events it made after they let go of it; exactly one terminal event ends the stream and
//! the supervisor decides it when the process is gone.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_net::LiveGrant;
use kordlet_proc::EnvSpec;
use kordlet_proc::run::{
    BoundedCommand, CancelToken, OutputSink, RunError, RunResult, Runner, StdinSpec, Stream, StreamCaps, SystemRunner,
    WindowMode,
};
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_types::{BoxFut, Clock, Entropy, FailureClass, FailureCode, Known};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use super::appserver::{AppParams, AppServer, AppServerKind, strict_schema};
use super::argv::{self, ExecArgv};
use super::map::CodexMapper;
use crate::attest::{AttestProbe, Attestation};
use crate::claude::argv::check_enrollment_args;
use crate::claude::stream::{
    DEFAULT_DEADLINE, Emitter, FailureFacts, Finished, LineSink, SandboxLaunch, code, exit_ok, failure_for, lock,
    native_launcher, wrap_sandbox,
};
use crate::contract::{
    Close, Delivery, DeliveryAck, Executor, InstanceView, InterruptMode, Readiness, Refusal, SandboxMode,
    SessionHandle, SessionRecord, SessionSpec, TurnInput, default_readiness,
};
use crate::events::{
    EntryStatus, ExecEvent, ExecEventSender, ExecEventStream, TEXT_CHARS, TranscriptState, TurnResult, UsageDelta,
    clip, result_chars, sum_usage, transcript_entries, usage_fields,
};
use crate::failure_map::{DriverSignal, FailureMap, V1FailureMap, diagnose};
use crate::probe::{self, Env, ProbeRunner};
use crate::registry::{CliSpec, ExecutorConfig, ProviderSpec, Registry, codex};
use crate::session_links::{command_persistent, valid_session_id};
use crate::steer::{
    Lead, Offer, STEER_INPUT_CHARS, STEERABLE_STAGES, Steer, SteerMode, SteerState, Steering, steer_entry,
};
use crate::usage::UsageReport;

/// Less than this and a new turn is not started.
const MIN_TURN_SECONDS: f64 = 30.0;
/// The longest final answer kept (v1: 80,001 characters for a plan).
const FINAL_CHARS: usize = 80_001;
const WATCHDOG_TICK: Duration = Duration::from_millis(250);

/// How the session talks to the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// One process per turn.
    Exec,
    /// One `codex app-server` process for the session.
    AppServer,
}

impl Transport {
    fn name(self) -> &'static str {
        match self {
            Transport::Exec => "exec",
            Transport::AppServer => "app-server",
        }
    }
}

/// Decides whether a driver may use the native transport.
pub trait Kind: Send + 'static {
    /// The native transport is used when the CLI offers it.
    const NATIVE: bool;
}

/// Marks [`CodexExec`]: always one process per turn.
#[derive(Debug, Clone, Copy)]
pub struct ExecKind;

impl Kind for ExecKind {
    const NATIVE: bool = false;
}

impl Kind for AppServerKind {
    const NATIVE: bool = true;
}

/// The per-turn Codex driver: also the fallback of the app-server before its first turn.
pub type CodexExec = CodexDriver<ExecKind>;

/// What the configuration and the environment give a driver.
#[derive(Clone)]
pub struct CodexOptions {
    pub config: ExecutorConfig,
    /// Where the binary is looked up.
    pub env: Env,
    /// Runs the capability probes (`--help`, `features list`); never a model.
    pub probes: Arc<dyn ProbeRunner + Send + Sync>,
    /// Runs the session process.
    pub runner: Arc<dyn Runner>,
    pub layer: SandboxLayer,
    pub sandbox: Option<SandboxLaunch>,
    pub child_env: EnvSpec,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<Mutex<Box<dyn Entropy>>>,
    /// The checkout an existing Codex app project uses; its threads then show under that project.
    pub app_root: Option<PathBuf>,
    /// With `RoutedPermissionPrompts` on, the session's envelope: app-server approval requests inside it are allowed
    /// by policy. `None` (parity) declines every request, as v1 does.
    pub permission_envelope: Option<kordlet_kit::hooks::Envelope>,
}

impl CodexOptions {
    /// Options with the running system's binary lookup, process runner, clock and entropy.
    pub fn system(config: ExecutorConfig, layer: SandboxLayer, sandbox: Option<SandboxLaunch>) -> Self {
        CodexOptions {
            config,
            env: Env::current(),
            probes: Arc::new(probe::ProcRunner::default()),
            runner: Arc::new(SystemRunner),
            layer,
            sandbox,
            child_env: EnvSpec::InheritStripped,
            clock: Arc::new(kordlet_proc::clock::SystemClock),
            entropy: Arc::new(Mutex::new(Box::new(kordlet_secrets::sign::OsEntropy))),
            app_root: None,
            permission_envelope: None,
        }
    }
}

/// The mutable state of one session, shared by both transports.
pub(crate) struct CodexCore {
    pub(crate) stage: String,
    computer_use: bool,
    pub(crate) secrets: Vec<String>,
    pub(crate) clock: Arc<dyn Clock>,
    deadline_us: u64,
    pub(crate) transport: Transport,
    pub(crate) steering: Steering,
    pub(crate) ts: TranscriptState,
    pub(crate) out: Vec<ExecEvent>,
    pub(crate) cancel: CancelToken,
    running: bool,
    pub(crate) session_id: Option<String>,
    started_sent: bool,
    start: kordlet_types::SessionStart,
    pub(crate) app: Option<Box<AppServer>>,
    ended: bool,
    owner_cancelled: bool,
    exec_interrupt: bool,
    finished: bool,
    failed: bool,
    final_text: String,
    usage: BTreeMap<String, f64>,
    total_usage: BTreeMap<String, f64>,
    diagnostic: Option<(String, String)>,
    stderr_diagnostic: Option<(String, String)>,
    pub(crate) events_seen: u64,
    evidence_violation: bool,
    /// Lines over the line cap the runner dropped, across every process of the session (v1 `skipped_lines`).
    skipped_lines: u64,
    /// IDEAS-01: why this session runs without the subagents its step allows; told once, after the session starts.
    subagents_note: Option<String>,
}

impl CodexCore {
    pub(crate) fn now(&self) -> f64 {
        self.clock.now().0 as f64 / 1e6
    }

    pub(crate) fn remaining_s(&self) -> f64 {
        (self.deadline_us as f64 - self.clock.continuous_us() as f64) / 1e6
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

    pub(crate) fn system_entry(&mut self, id: &str, status: EntryStatus, text: &str) {
        let now = self.now();
        self.ts.set_time(now);
        let mut entry = self.ts.entry(crate::events::EntryKind::System, id);
        entry.status = Some(status);
        entry.text = Some(self.ts.clip(text, TEXT_CHARS, false));
        self.out.push(ExecEvent::Entry(entry));
    }

    fn ensure_started(&mut self) {
        if self.started_sent {
            return;
        }
        self.started_sent = true;
        let mut start = self.start.clone();
        start.executor = Known::Value(
            match self.transport {
                Transport::Exec => "codex-exec",
                Transport::AppServer => "codex-appserver",
            }
            .into(),
        );
        self.out.push(ExecEvent::SessionStarted(start));
        if let Some(note) = self.subagents_note.take() {
            self.system_entry("subagents", EntryStatus::Ok, &note);
        }
    }

    /// Folds the finished turn into the totals and starts a clean one.
    pub(crate) fn new_turn(&mut self) {
        self.total_usage = sum_usage(&self.total_usage, &self.usage);
        self.final_text.clear();
        self.finished = false;
        self.failed = false;
        self.usage.clear();
        self.diagnostic = None;
        self.stderr_diagnostic = None;
    }

    pub(crate) fn reject_batch(&mut self, batch: &[Steer], reason: &str) {
        let now = self.now();
        let secrets = self.secrets.clone();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        for e in self.steering.reject(batch, reason, now, &refs) {
            self.out.push(ExecEvent::Entry(e));
        }
    }

    pub(crate) fn ack_batch(&mut self, batch: &[Steer]) {
        let now = self.now();
        let secrets = self.secrets.clone();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let (turn, entries) = self.steering.ack(batch, now, &refs);
        self.ts.turn = turn;
        for e in entries {
            self.out.push(ExecEvent::Entry(e));
        }
    }

    /// Runs `f` on the app-server state with the core; `None` on an exec session.
    fn with_app<R>(&mut self, f: impl FnOnce(&mut AppServer, &mut CodexCore) -> R) -> Option<R> {
        let mut app = self.app.take()?;
        let result = f(&mut app, self);
        self.app = Some(app);
        Some(result)
    }

    /// One exec shaped event (`run_harness.handle`, Codex branch).
    fn handle(&mut self, event: Value) {
        let Some(map) = event.as_object() else { return };
        let kind = map.get("type").and_then(Value::as_str).unwrap_or("unknown").to_string();
        if self.stage == "evidence_answer"
            && matches!(kind.as_str(), "item.started" | "item.completed")
            && map
                .get("item")
                .and_then(|i| i.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| !matches!(t, "agent_message" | "reasoning"))
        {
            self.evidence_violation = true;
            self.failed = true;
            self.diagnostic = Some((
                "Context-only harness exposed or attempted a tool; answer rejected".into(),
                "isolation".into(),
            ));
            self.cancel.cancel();
            return;
        }
        self.events_seen += 1;
        if matches!(kind.as_str(), "thread.started" | "turn.started" | "turn.completed")
            && let Some(model) = map
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty() && m.chars().count() <= 200 && !m.chars().any(char::is_control))
        {
            self.start.model = Known::Value(model.to_string());
        }
        if kind == "thread.started"
            && let Some(id) = map
                .get("thread_id")
                .and_then(Value::as_str)
                .filter(|s| valid_session_id(s))
        {
            self.session_id = Some(id.to_string());
        }
        self.ensure_started();
        match kind.as_str() {
            "item.completed" => {
                if let Some(item) = map.get("item").and_then(Value::as_object)
                    && item.get("type").and_then(Value::as_str) == Some("agent_message")
                {
                    self.final_text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(FINAL_CHARS)
                        .collect();
                }
            }
            "turn.completed" => {
                self.finished = true;
                self.usage = usage_fields(map.get("usage").unwrap_or(&Value::Null), None);
                self.out.push(ExecEvent::Usage(UsageDelta {
                    fields: self.usage.clone(),
                }));
                if self.transport == Transport::Exec {
                    self.cancel.terminal();
                }
            }
            "turn.failed" | "error" => {
                self.failed = true;
                let error = map.get("error").unwrap_or(&event);
                let message = match error {
                    Value::Object(o) => o.get("message").and_then(Value::as_str),
                    _ => None,
                };
                if let Some(m) = message.filter(|m| !m.trim().is_empty()) {
                    self.diagnostic = Some((m.to_string(), kind.clone()));
                }
            }
            _ => {}
        }
        self.out.extend(super::map::session_screenshots(
            &event,
            &self.ts,
            self.now(),
            self.computer_use,
        ));
        let mapper = CodexMapper {
            unique_ids: self.transport == Transport::AppServer,
        };
        for entry in transcript_entries(&mapper, &event, &mut self.ts) {
            self.out.push(ExecEvent::Entry(entry));
        }
    }

    fn on_stdout(&mut self, line: &str) {
        let now = self.now();
        self.ts.set_time(now);
        let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if self.evidence_violation {
            return; // the answer is rejected; whatever the dying process still says is not read
        }
        if self.transport == Transport::AppServer {
            let events = self.with_app(|app, core| app.receive(core, value)).unwrap_or_default();
            for event in events {
                self.handle(event);
            }
        } else {
            self.handle(value);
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
    }

    /// Time passes: the startup limit and a waiting steer of an app-server session.
    fn tick(&mut self) {
        let _ = self.with_app(|app, core| app.tick(core));
    }

    /// A steer from the owner (`send`), or with `note` a note from Kordlet (`note`): the latter only into a live
    /// app-server session, where an interrupt does not end the process; on the per-turn exec transport it is refused
    /// and nothing is interrupted.
    fn offer(&mut self, input: TurnInput, note: bool) -> Result<DeliveryAck, FailureCode> {
        let refused = || code(FailureClass::Policy, "scope_denied");
        if note && (self.transport != Transport::AppServer || self.ended) {
            return Err(refused());
        }
        let steer = Steer {
            id: input.id.clone(),
            text: input.text.trim().chars().take(STEER_INPUT_CHARS).collect(),
            // A note keeps the mode it was sent with: the stall watchdog's interrupts the turn, another card agent's
            // message (AGENT-KORDLET-01) is steered into the running turn.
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
            Offer::Invalid => Err(refused()),
            Offer::Rejected(_) if note => Err(refused()),
            Offer::Rejected(reason) => {
                let now = self.now();
                let secrets = self.secrets.clone();
                let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
                let entry = steer_entry(&steer, self.steering.turns(), now, &refs, Some(&reason));
                self.out.push(ExecEvent::Entry(entry));
                Err(refused())
            }
            Offer::Queued if self.ended => {
                let now = self.now();
                let secrets = self.secrets.clone();
                let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
                for e in self.steering.close("the agent session already ended", now, &refs) {
                    self.out.push(ExecEvent::Entry(e));
                }
                Err(refused())
            }
            Offer::Queued => {
                let id = steer.id.clone();
                let interrupting = steer.mode == SteerMode::Interrupt;
                match self.transport {
                    Transport::AppServer => {
                        let _ = self.with_app(|app, core| app.try_steer(core));
                    }
                    Transport::Exec => {
                        // Interrupt only a live, resumable turn with time left for its successor.
                        let resumable = self.session_id.is_some() && self.running && !self.finished;
                        if interrupting && resumable && self.remaining_s() > MIN_TURN_SECONDS {
                            self.exec_interrupt = true;
                            self.cancel.cancel();
                        }
                    }
                }
                let turn = self.steering.turns();
                let delivery = match self.steering.state(&id) {
                    Some(SteerState::Applied) => Delivery::Live,
                    Some(SteerState::Rejected(_)) => return Err(refused()),
                    _ if interrupting => Delivery::Interrupted,
                    _ => Delivery::Queued,
                };
                Ok(ack(delivery, turn))
            }
        }
    }

    fn terminal(&mut self, run: &Result<RunResult, RunError>, map: &dyn FailureMap) -> (ExecEvent, Finished) {
        self.ensure_started();
        let (exit_ok, _) = exit_ok(run, self.cancel.is_terminal());
        let ok =
            exit_ok && self.finished && !self.failed && !self.final_text.trim().is_empty() && !self.owner_cancelled;
        let turns = self.steering.turns();
        let exit_code = run.as_ref().ok().and_then(|r| r.exit_code);
        if ok {
            let usage = sum_usage(&self.total_usage, &self.usage);
            let text = clip(&self.final_text, result_chars(&self.stage), &self.secrets_ref(), false);
            let event = ExecEvent::Result(TurnResult {
                text,
                session_id: self.session_id.clone(),
                is_error: false,
                turn: turns,
                usage: UsageDelta { fields: usage },
            });
            let finished = Finished {
                failure: None,
                exit_code,
                session_id: self.session_id.clone(),
                turns,
            };
            return (event, finished);
        }
        let secrets = self.secrets_ref();
        let failure = failure_for(
            &FailureFacts {
                secrets: &secrets,
                owner_cancelled: self.owner_cancelled,
                evidence_violation: self.evidence_violation,
                diagnostic: self.diagnostic.as_ref().or(self.stderr_diagnostic.as_ref()),
                failed: self.failed,
                finished: self.finished,
            },
            run,
            map,
        );
        let finished = Finished {
            failure: Some(failure.clone()),
            exit_code,
            session_id: self.session_id.clone(),
            turns,
        };
        (ExecEvent::Failure(failure), finished)
    }

    /// The state a new process of the session starts with.
    fn new_process(&mut self, transport: Transport) {
        self.cancel = CancelToken::new();
        self.running = true;
        self.transport = transport;
        if transport == Transport::Exec {
            self.app = None;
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
    /// The machine runs in bypass mode (`SessionSpec::machine_bypass`).
    machine_bypass: bool,
    /// The session was granted computer use and holds the screen lease (`SessionSpec::computer_use`).
    computer_use: bool,
    /// The screen features the installed CLI knows (`probe::screen_features`), switched off unless `computer_use`.
    screen_features: Vec<String>,
    /// COMPUTER-USE-REQUEST-01: the requested level's flags of a session granted computer use
    /// (`ComputerUseSpec::session_args`); empty otherwise.
    level_args: Vec<String>,
    /// IDEAS-01: the step may use Codex's own subagents (`SessionSpec::subagents_on`).
    subagents: bool,
    /// The multi-agent features the installed CLI lists (`probe::listed_features`).
    subagent_features: Vec<String>,
    /// AGENT-KORDLET-01: the session's relay URL to Kordlet's tools (`SessionSpec::kordlet_mcp_url`).
    kordlet_mcp: Option<String>,
    stage: String,
    prompt: String,
    model: Option<String>,
    effort: Option<String>,
    args: Vec<String>,
    transport: Transport,
    resume: Option<String>,
    cli: CliSpec,
    app: AppParams,
    /// Told the leader of each process the session starts (`ExecutorConfig::on_spawn`).
    on_spawn: crate::registry::SpawnObserver,
}

fn build_exec(ctx: &Ctx, resume: Option<&str>) -> Result<Vec<String>, FailureCode> {
    argv::exec(&ExecArgv {
        cli: &ctx.cli,
        stage: &ctx.stage,
        sandbox: ctx.mode,
        layer: ctx.layer,
        cwd: &ctx.cwd,
        model: ctx.model.as_deref(),
        effort: ctx.effort.as_deref(),
        resume,
        args: &ctx.args,
        machine_bypass: ctx.machine_bypass,
        computer_use: ctx.computer_use,
        screen_features: Some(&ctx.screen_features),
        level_args: &ctx.level_args,
        subagents: ctx.subagents,
        subagent_features: &ctx.subagent_features,
        kordlet_mcp: ctx.kordlet_mcp.as_deref(),
    })
    .map_err(|_| code(FailureClass::Env, "preflight_failed"))
}

/// A [`LineSink`] that also counts the lines the runner skipped as over the line cap into the core.
struct CountingSink<'a, S: OutputSink> {
    lines: S,
    core: &'a Arc<Mutex<CodexCore>>,
}

impl<S: OutputSink> OutputSink for CountingSink<'_, S> {
    fn stdout(&mut self, chunk: &[u8]) {
        self.lines.stdout(chunk);
    }
    fn stderr(&mut self, chunk: &[u8]) {
        self.lines.stderr(chunk);
    }
    fn skipped_line(&mut self, stream: Stream, bytes: u64) {
        lock(self.core).skipped_lines += 1;
        self.lines.skipped_line(stream, bytes);
    }
    fn spawned(&mut self, leader: kordlet_proc::tree::ProcIdentity) {
        self.lines.spawned(leader);
    }
}

/// Runs the turns of one session and returns how it ended; emits the one terminal event.
fn supervise(core: &Arc<Mutex<CodexCore>>, ctx: &Ctx, emit: &Emitter, map: &dyn FailureMap) -> Finished {
    let mut transport = ctx.transport;
    let mut resume = ctx.resume.clone();
    let mut prompt = ctx.prompt.clone();
    let result = loop {
        // The command of this turn.
        let built = {
            let mut c = lock(core);
            let flags = match transport {
                Transport::AppServer => {
                    let mut flags = argv::app_server(
                        &ctx.cli,
                        ctx.computer_use,
                        Some(&ctx.screen_features),
                        &ctx.level_args,
                        &argv::subagent_flags(ctx.subagents, &ctx.subagent_features, &[]),
                    );
                    flags.extend(argv::kordlet_mcp_flags(&ctx.stage, ctx.kordlet_mcp.as_deref()));
                    Ok(flags)
                }
                Transport::Exec => build_exec(ctx, resume.as_deref()),
            };
            let made = flags.and_then(|flags| {
                let mut argv = ctx.program.clone();
                argv.extend(flags.into_iter().map(OsString::from));
                let (stdin, app) = match transport {
                    Transport::AppServer => {
                        let mut params = ctx.app.clone();
                        params.prompt = prompt.clone();
                        let mut app = AppServer::new(params, c.clock.continuous_us());
                        let (spec, writer) = StdinSpec::feed(app.initial());
                        app.attach(writer);
                        (spec, Some(Box::new(app)))
                    }
                    Transport::Exec => (StdinSpec::Bytes(prompt.clone().into_bytes()), None),
                };
                let deadline = Duration::from_secs_f64(c.remaining_s().clamp(0.1, 1.0e9));
                let mut cmd = BoundedCommand::new(argv, ctx.cwd.clone(), deadline);
                cmd.env = ctx.child_env.clone();
                cmd.stdin = stdin;
                cmd.caps = StreamCaps::SESSION;
                if ctx.computer_use {
                    cmd.caps.line = crate::events::SESSION_SCREENSHOT_LINE_BYTES;
                }
                cmd.window = WindowMode::Hidden;
                wrap_sandbox(cmd, ctx.layer, ctx.mode, ctx.sandbox.as_ref()).map(|(cmd, file)| (cmd, app, file))
            });
            match made {
                Ok((cmd, app, file)) => {
                    c.new_process(transport);
                    c.app = app;
                    (cmd, c.cancel.clone(), file)
                }
                Err(failure) => {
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
            }
        };
        let (cmd, cancel, _profile) = built;
        let mut sink = CountingSink {
            lines: LineSink {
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
            },
            core,
        };
        let run = ctx.runner.run(&cmd, &mut sink, &cancel);
        // Decide what follows, under the lock, so a steer arriving now is either taken or rejected.
        let mut c = lock(core);
        c.running = false;
        let owner = c.owner_cancelled;
        let timed_out = matches!(&run, Ok(r) if r.timed_out);
        if transport == Transport::AppServer && !owner && !timed_out && !c.evidence_violation {
            let spawn_failed = matches!(&run, Err(RunError::Spawn(_)));
            let (started, reason) = match c.app.as_deref() {
                Some(app) => (app.started, app.fallback),
                None => (false, None),
            };
            // The exec fallback happens only before the first turn started.
            if (!started || reason.is_some()) && c.remaining_s() > MIN_TURN_SECONDS {
                let why = reason.unwrap_or(if spawn_failed {
                    "app_server_start_failed"
                } else {
                    "session_exited_before_start"
                });
                c.ensure_started();
                c.system_entry(
                    "transport-fallback",
                    EntryStatus::Error,
                    &format!("Codex app-server unavailable ({why}); using the per-turn CLI"),
                );
                c.ts.turn = 0;
                c.app = None;
                // The app-server's thread had no turn; the per-turn CLI names the session it runs.
                c.session_id = resume.clone();
                transport = Transport::Exec;
                let events = c.take_events();
                drop(c);
                emit.blocking(events);
                continue;
            }
        }
        let interrupted = c.exec_interrupt && matches!(&run, Err(RunError::Cancelled { .. })) && !owner;
        c.exec_interrupt = false;
        let (exit_ok, _) = exit_ok(&run, c.cancel.is_terminal());
        let turn_ok = run.is_ok() && exit_ok && c.finished && !c.failed;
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
        c.ack_batch(&batch);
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
            c.out.push(ExecEvent::Entry(e));
        }
        let (terminal, finished) = c.terminal(&result, map);
        let mut events = c.take_events();
        events.push(terminal);
        (events, finished)
    };
    emit.blocking(events);
    finished
}

/// The driver of the Codex CLI: [`CodexExec`] or [`super::appserver::CodexAppServer`].
pub struct CodexDriver<K: Kind> {
    spec: ProviderSpec,
    opts: CodexOptions,
    tx: Option<ExecEventSender>,
    rx: Option<ExecEventStream>,
    core: Option<Arc<Mutex<CodexCore>>>,
    emit: Option<Emitter>,
    done: Option<oneshot::Receiver<Finished>>,
    finished: Option<Finished>,
    stop: Arc<AtomicBool>,
    _kind: PhantomData<K>,
}

impl<K: Kind> CodexDriver<K> {
    /// A driver for one session.
    pub fn new(opts: CodexOptions) -> Self {
        let (tx, rx) = ExecEventStream::channel(256);
        CodexDriver {
            spec: codex(),
            opts,
            tx: Some(tx),
            rx: Some(rx),
            core: None,
            emit: None,
            done: None,
            finished: None,
            stop: Arc::new(AtomicBool::new(false)),
            _kind: PhantomData,
        }
    }

    fn cli(&self) -> &CliSpec {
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
            "implement" | "plan" | "review" | "answer" | "brainstorm" | "evidence_answer" | "model_call"
        ) {
            return Some(format!("the `{}` stage does not run an agent session", spec.stage));
        }
        if let Err(e) = check_enrollment_args(&cfg.args) {
            return Some(e.0);
        }
        if spec.stage == "evidence_answer" && (!cfg.context_only_enabled || !cfg.args.is_empty()) {
            return Some("Installed harness cannot safely answer from evidence without tools".into());
        }
        if matches!(spec.stage.as_str(), "brainstorm" | "model_call") && !cfg.args.is_empty() {
            return Some("Brainstorm isolation does not accept additional harness arguments".into());
        }
        if let Some(resume) = &spec.resume
            && (!STEERABLE_STAGES.contains(&spec.stage.as_str()) || !valid_session_id(resume))
        {
            return Some("Only a provider session of a steerable stage can be resumed".into());
        }
        let mode = argv::mode_on(&spec.stage, spec.sandbox, spec.machine_bypass);
        if !self.spec.supports_sandbox(mode) {
            return Some("the requested sandbox mode is not supported".into());
        }
        if self.opts.layer == SandboxLayer::KordletOs && mode != SandboxMode::Bypass && self.opts.sandbox.is_none() {
            return Some("the kordlet_os layer needs a sandbox profile and none was given".into());
        }
        None
    }
}

impl<K: Kind> FailureMap for CodexDriver<K> {
    fn map(&self, signal: &DriverSignal, secrets: &[&str]) -> FailureCode {
        V1FailureMap.map(signal, secrets)
    }
}

impl<K: Kind> Executor for CodexDriver<K> {
    fn manifest(&self) -> &ProviderSpec {
        &self.spec
    }

    fn validate(&self, cfg: &ExecutorConfig) -> Result<(), Refusal> {
        Registry::builtin().check_config(cfg)?;
        if cfg.provider != self.spec.id {
            return Err(Refusal {
                reason: format!("`{}` is not served by the Codex driver", cfg.provider),
            });
        }
        check_enrollment_args(&cfg.args).map_err(|e| Refusal { reason: e.0 })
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
            let mode = argv::mode_on(&stage, spec.sandbox, spec.machine_bypass);
            // The probes: a context-only answer and brainstorming fail closed before any model call.
            let runner = &*self.opts.probes;
            match stage.as_str() {
                "evidence_answer" if !probe::evidence_supported(&cli, &cfg, &self.opts.env, runner) => {
                    return Err(code(FailureClass::Env, "preflight_failed"));
                }
                "brainstorm" if probe::isolation(&cli, probe::Isolation::Brainstorm, &binary, runner).is_err() => {
                    return Err(code(FailureClass::Env, "preflight_failed"));
                }
                // A model call needs a context-only answer's flags (no saved session, no rules) and a brainstorm's
                // feature switches.
                "model_call" if probe::model_call_isolation(&cli, &binary, runner).is_err() => {
                    return Err(code(FailureClass::Env, "preflight_failed"));
                }
                _ => {}
            }
            // Screen control stays off unless the session was granted computer use and holds the screen lease; only
            // the screen features this CLI lists are named, since it refuses to start on one it does not know.
            // COMPUTER-USE-REQUEST-01: a session granted computer use for a request gets only the requested level's
            // flags, and the other level's off flags only for a feature this CLI lists.
            let level_args = spec
                .computer_use_level()
                .map(|level| self.spec.computer_use.session_args(level))
                .unwrap_or_default();
            let screen_features = if spec.computer_use && level_args.is_empty() {
                Vec::new()
            } else {
                probe::screen_features(&cli, &binary, runner)
            };
            // IDEAS-01: the step's subagents, through the multi-agent feature this CLI lists; a CLI that lists none
            // runs the step without them, and the transcript says so.
            let subagents = spec.subagents_on();
            let listed = probe::listed_features(&cli, &binary, runner, &argv::SUBAGENT_FEATURES);
            let subagents_note = (subagents && listed.as_ref().is_none_or(Vec::is_empty)).then(|| {
                crate::contract::subagents_note(if listed.is_none() {
                    "the Codex CLI's features listing could not be read"
                } else {
                    "the installed Codex CLI has no multi-agent feature"
                })
            });
            let subagent_features = listed.unwrap_or_default();
            let native = K::NATIVE
                && spec.resume.is_none()
                && probe::transport_for(&cli, &cfg, &stage, &self.opts.env, runner) == "app-server";
            let transport = if native { Transport::AppServer } else { Transport::Exec };
            let label = probe::session_label(&spec.title, &stage);
            let mut secrets = spec.secrets.clone();
            secrets.retain(|s| s.chars().count() >= 6);
            let deadline = spec.deadline.unwrap_or(DEFAULT_DEADLINE);
            let deadline_us = self
                .opts
                .clock
                .continuous_us()
                .saturating_add(deadline.as_micros().min(u64::MAX as u128) as u64);
            let cwd_text = spec.cwd.to_string_lossy().into_owned();
            let model = spec.model.clone().or(cfg.model.clone());
            let effort = spec.effort.clone().or(cfg.effort.clone());
            let schema = spec
                .schema
                .as_ref()
                .filter(|_| matches!(stage.as_str(), "plan" | "review"))
                .map(strict_schema);
            let app = AppParams {
                cwd: cwd_text.clone(),
                prompt: spec.prompt.clone(),
                sandbox: argv::app_server_sandbox(mode, self.opts.layer),
                model: model.clone(),
                effort: effort.clone(),
                schema,
                label,
                app_root: self.opts.app_root.clone(),
                envelope: crate::registry::session_envelope(
                    self.opts
                        .permission_envelope
                        .as_ref()
                        .or(cfg.permission_envelope.as_ref()),
                    &cwd_text,
                ),
                token_deltas: cfg.token_deltas,
            };
            let ctx = Ctx {
                runner: self.opts.runner.clone(),
                program,
                cwd: spec.cwd.clone(),
                child_env: self.opts.child_env.clone(),
                layer: self.opts.layer,
                sandbox: self.opts.sandbox.clone(),
                mode,
                machine_bypass: spec.machine_bypass,
                computer_use: spec.computer_use,
                screen_features,
                level_args,
                subagents,
                subagent_features,
                kordlet_mcp: spec.kordlet_mcp_url().map(str::to_string),
                stage: stage.clone(),
                prompt: spec.prompt.clone(),
                model: model.clone(),
                effort: effort.clone(),
                args: cfg.args.clone(),
                transport,
                resume: spec.resume.clone(),
                cli: cli.clone(),
                app,
                on_spawn: cfg.on_spawn.clone(),
            };
            let persistent = if transport == Transport::AppServer {
                true
            } else {
                let flags = build_exec(&ctx, spec.resume.as_deref())?;
                let mut full = vec!["codex".to_string()];
                full.extend(flags);
                command_persistent(&cli, &full).unwrap_or(false)
            };
            let mut start = spec.start.clone();
            start.provider = Known::Value(self.spec.id.clone());
            if !start.model.is_known() {
                start.model = model.into();
            }
            if !start.effort.is_known() {
                start.effort = effort.into();
            }
            if !start.sandbox_profile.is_known() {
                let layer = match self.opts.layer {
                    SandboxLayer::ProviderTool => "provider_tool",
                    SandboxLayer::KordletOs => "kordlet_os",
                    SandboxLayer::None => "none",
                };
                let mode_name = match mode {
                    SandboxMode::ReadOnly => "read_only",
                    SandboxMode::WorkspaceWrite => "workspace_write",
                    SandboxMode::Bypass => "bypass",
                };
                start.sandbox_profile = Known::Value(format!("{layer}:{mode_name}"));
            }
            let core = CodexCore {
                computer_use: spec.computer_use,
                stage: stage.clone(),
                secrets: secrets.clone(),
                clock: self.opts.clock.clone(),
                deadline_us,
                transport,
                steering: Steering::new(&stage, spec.steer_cap),
                ts: TranscriptState::new(&secrets, Some(&cwd_text), u32::from(spec.resume.is_some())),
                out: Vec::new(),
                cancel: CancelToken::new(),
                running: false,
                session_id: spec.resume.clone(),
                started_sent: false,
                start,
                app: None,
                ended: false,
                owner_cancelled: false,
                exec_interrupt: false,
                finished: false,
                failed: false,
                final_text: String::new(),
                usage: BTreeMap::new(),
                total_usage: BTreeMap::new(),
                diagnostic: None,
                stderr_diagnostic: None,
                events_seen: 0,
                evidence_violation: false,
                skipped_lines: 0,
                subagents_note,
            };
            let core = Arc::new(Mutex::new(core));
            let tx = self
                .tx
                .take()
                .ok_or_else(|| code(FailureClass::Internal, "invariant_violation"))?;
            let emit = Emitter::new(tx, handle);
            let (done_tx, done_rx) = oneshot::channel();
            let (sup_core, sup_emit, stop) = (core.clone(), emit.clone(), self.stop.clone());
            std::thread::Builder::new()
                .name("kordlet-codex".into())
                .spawn(move || {
                    let finished = supervise(&sup_core, &ctx, &sup_emit, &V1FailureMap);
                    stop.store(true, Ordering::SeqCst);
                    let _ = done_tx.send(finished);
                })
                .map_err(|_| code(FailureClass::Env, "process_start_failed"))?;
            if transport == Transport::AppServer {
                let (wd_core, wd_emit, stop) = (core.clone(), emit.clone(), self.stop.clone());
                let _ = std::thread::Builder::new()
                    .name("kordlet-codex-watch".into())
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
                session_id: spec.resume,
                transport: transport.name().to_string(),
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
            if c.ended || !c.running {
                return Err(code(FailureClass::Policy, "scope_denied"));
            }
            match c.transport {
                Transport::AppServer => {
                    let sent = c.with_app(|app, core| app.interrupt(core)).unwrap_or(false);
                    if sent {
                        Ok(())
                    } else {
                        Err(code(FailureClass::Policy, "scope_denied"))
                    }
                }
                Transport::Exec => {
                    c.exec_interrupt = true;
                    c.cancel.cancel();
                    Ok(())
                }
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
                    let _ = c.with_app(|app, core| app.close(core));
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
            self.stop.store(true, Ordering::SeqCst);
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

    fn skipped_lines(&self) -> u64 {
        self.core.as_ref().map_or(0, |core| lock(core).skipped_lines)
    }

    fn session_id(&self) -> Option<String> {
        self.core.as_ref().and_then(|core| lock(core).session_id.clone())
    }
}
