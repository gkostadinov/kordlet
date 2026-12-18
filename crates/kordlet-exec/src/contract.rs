//! The executor contract: one trait that every provider driver implements (`ARCHITECTURE.md` 5.2).
//!
//! The pure calls (`manifest`, `validate`, `readiness`, `refusal`) do no I/O. The live calls take a [`LiveGrant`]
//! (`attest`, `start`) or act on a session that was started with one. Every driver maps what its provider says into
//! the one vocabulary of [`crate::events`], and every failure into a [`FailureCode`]. [`conformance`] is the suite a
//! driver passes before it is pooled.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_net::LiveGrant;
use kordlet_types::{BoxFut, FailureCode, Known, SessionStart};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::attest::{AttestProbe, Attestation};
use crate::events::{EntryKind, EntryStatus, ExecEvent, ExecEventStream, TranscriptEntry};
use crate::registry::{ExecutorConfig, ProviderSpec, validate_spec};
use crate::steer::{MAX_STEERING_TURNS, SteerMode};
use crate::usage::UsageReport;

/// A refusal to run, with the reason in words.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub reason: String,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

/// How much of the machine a session may change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    Bypass,
}

/// What is known about one executor instance (an enrollment's harness on one node).
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceView {
    pub provider: String,
    pub enabled: bool,
    /// Whether the binary was found.
    pub installed: bool,
    /// The result of the last real attestation; `None` before there was one.
    pub attested: Option<bool>,
    pub active_sessions: u32,
    pub max_sessions: u32,
}

/// Whether an instance can take a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    NotReady(String),
}

/// The readiness every driver starts from: enabled, installed, attested (a login that "looks fine" is not
/// readiness), with a free slot. A driver may add reasons of its own.
pub fn default_readiness(view: &InstanceView) -> Readiness {
    let why = if !view.enabled {
        "the executor is disabled"
    } else if !view.installed {
        "the executable is not installed"
    } else if view.attested != Some(true) {
        "the route has not been attested"
    } else if view.active_sessions >= view.max_sessions {
        "no free session slot"
    } else {
        return Readiness::Ready;
    };
    Readiness::NotReady(why.to_string())
}

/// COMPUTER-USE-REQUEST-01: the tool of an approval request (`crate::events::PermissionRequest`) a driver emits when it
/// declined, in a session granted computer use, a site the card's request does not list; its input is the site.
pub const SITE_NOTE_TOOL: &str = "computer_use.site";
/// COMPUTER-USE-REQUEST-01: the same for an app the request does not list; its input is the app.
pub const APP_NOTE_TOOL: &str = "computer_use.app";

/// What to start.
#[derive(Debug, Clone)]
pub struct SessionSpec {
    /// A v1 stage name: `plan`, `implement`, `review`, `answer`, `brainstorm`, `evidence_answer`, ...
    pub stage: String,
    /// The session's working directory.
    pub cwd: PathBuf,
    pub prompt: String,
    /// A short title; drivers label the provider's session list with it.
    pub title: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub sandbox: SandboxMode,
    /// A provider session to resume.
    pub resume: Option<String>,
    /// A JSON schema the final answer must satisfy, for a provider that validates one.
    pub schema: Option<Value>,
    /// Explicit secret values to redact besides the patterns.
    pub secrets: Vec<String>,
    /// Steering turns this session takes at most.
    pub steer_cap: u32,
    pub deadline: Option<Duration>,
    /// The phase's own check commands, each an argv (an implementation's: the project's enrolled test commands). A
    /// driver that checks a session's evidence itself (the API loop) demands that the session ran one of them; the CLI
    /// drivers leave it to the stages after the session. Empty when the phase has none.
    pub checks: Vec<Vec<String>>,
    /// The machine runs in bypass mode (RUN-MODE-01): a session asked to run unconfined does, a read-only stage included
    /// (`crate::claude::argv::session_mode`). Off, every driver keeps its read-only stages read-only.
    pub machine_bypass: bool,
    /// The session was granted computer use and holds the machine's screen lease. Only then may a driver leave the
    /// provider's screen and browser control on; otherwise every driver starts the session with it off, through
    /// flags of this session only, or refuses the session where it cannot (`crate::registry::CliSpec::screen_features`).
    pub computer_use: bool,
    /// COMPUTER-USE-REQUEST-01: what the step asked for (its level, apps and sites), present for a session granted
    /// computer use. A driver turns on only that level's flags and passes every other level's off flags
    /// (`crate::registry::ComputerUseSpec::session_args`), and answers the session's in-session approval prompts for
    /// apps and sites against its lists. `None` with `computer_use` (the owner's live check) leaves the provider's
    /// screen control as its own configuration has it; ignored without `computer_use`.
    pub computer_use_request: Option<kordlet_types::link::ComputerUseRequest>,
    /// The step may use the provider's own subagents (the job's `subagents`, default on; `docs/v2/ideas.md`). A
    /// driver turns them on or off through the CLI's own tool, feature or setting, and leaves a note in the
    /// transcript where its CLI has none for the stage ([`subagents_note`]). A brainstorm and a context-only answer
    /// never get them, whatever this says.
    pub subagents: bool,
    /// AGENT-KORDLET-01: the URL of the session's own loopback relay to Kordlet's tools (`kordlet_net::mcp_relay`),
    /// for a card's plan, implementation or review whose project gives its agents Kordlet access. The driver gives the
    /// CLI one MCP server named [`KORDLET_MCP_SERVER`] at this URL, whose credential the CLI reads from
    /// [`KORDLET_MCP_TOKEN_ENV`] (never in the argv). `None`, and always for a context-only answer, a brainstorm or a
    /// follow-up answer: the argv is unchanged.
    pub kordlet_mcp: Option<String>,
    /// The learning fields of the session (rule R9), filled by the caller with everything it knows and `Unknown`
    /// elsewhere. A driver emits it as `ExecEvent::SessionStarted` after filling what only it knows.
    pub start: SessionStart,
}

impl SessionSpec {
    /// A spec with `Unknown` for every learning field.
    pub fn new(stage: &str, cwd: impl Into<PathBuf>, prompt: &str) -> Self {
        SessionSpec {
            stage: stage.to_string(),
            cwd: cwd.into(),
            prompt: prompt.to_string(),
            title: stage.to_string(),
            model: None,
            effort: None,
            sandbox: SandboxMode::ReadOnly,
            resume: None,
            schema: None,
            secrets: Vec::new(),
            steer_cap: MAX_STEERING_TURNS,
            deadline: None,
            checks: Vec::new(),
            machine_bypass: false,
            computer_use: false,
            computer_use_request: None,
            subagents: true,
            kordlet_mcp: None,
            start: unknown_start(),
        }
    }

    /// COMPUTER-USE-REQUEST-01: the level a session holding the screen lease was granted for its step's request;
    /// `None` without the lease, without a request, or for a request of level none.
    pub fn computer_use_level(&self) -> Option<kordlet_types::link::ComputerUseLevel> {
        if !self.computer_use {
            return None;
        }
        self.computer_use_request
            .as_ref()
            .filter(|r| !r.is_none())
            .map(|r| r.level)
    }

    /// COMPUTER-USE-REQUEST-01: the policy a driver answers in-session app and site prompts with: the request of a
    /// session granted computer use, else `None`.
    pub fn computer_use_policy(&self) -> Option<&kordlet_types::link::ComputerUseRequest> {
        self.computer_use_level().and(self.computer_use_request.as_ref())
    }

    /// Whether this session gets the provider's own subagents: [`SessionSpec::subagents`], never in a brainstorm or
    /// a context-only answer, which stay isolated.
    pub fn subagents_on(&self) -> bool {
        self.subagents && !matches!(self.stage.as_str(), "brainstorm" | "evidence_answer")
    }
}

/// AGENT-KORDLET-01: the name of the MCP server a card session gets for Kordlet's tools.
pub const KORDLET_MCP_SERVER: &str = "kordlet";
/// AGENT-KORDLET-01: the variable the session's CLI reads its relay credential from ([`kordlet_proc::env::MCP_TOKEN_NAME`]).
pub const KORDLET_MCP_TOKEN_ENV: &str = kordlet_proc::env::MCP_TOKEN_NAME;
/// AGENT-KORDLET-01: the stages whose session may get Kordlet's tools.
pub const KORDLET_MCP_STAGES: [&str; 3] = ["plan", "implement", "review"];

impl SessionSpec {
    /// AGENT-KORDLET-01: the relay URL of a session that gets Kordlet's tools: only a plan, implementation or review
    /// with [`SessionSpec::kordlet_mcp`] set to a plain loopback HTTP URL.
    pub fn kordlet_mcp_url(&self) -> Option<&str> {
        self.kordlet_mcp
            .as_deref()
            .filter(|_| KORDLET_MCP_STAGES.contains(&self.stage.as_str()))
            .filter(|url| loopback_url(url))
    }
}

/// Whether `url` is `http://127.0.0.1:<port>/<path>` with a plain path: what a relay URL is, and nothing a CLI would
/// read another way.
pub fn loopback_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let (port, path) = rest.split_once('/').unwrap_or((rest, ""));
    port.parse::<u16>().is_ok_and(|p| p > 0)
        && path.len() <= 64
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_'))
}

/// The transcript note of a session that runs without subagents although its step allows them, because the CLI has
/// none for the stage: `why` names what is missing. The card shows it with the session's transcript.
pub fn subagents_note(why: &str) -> String {
    format!("This step runs without subagents: {why}.")
}

/// A [`SessionStart`] whose every field is `Unknown` (rule R9: written explicitly, never defaulted silently).
pub fn unknown_start() -> SessionStart {
    SessionStart {
        executor: Known::Unknown,
        provider: Known::Unknown,
        model: Known::Unknown,
        effort: Known::Unknown,
        account: Known::Unknown,
        kit_hash: Known::Unknown,
        kit_layers: Vec::new(),
        retrieval_id: Known::Unknown,
        route: Known::Unknown,
        sandbox_profile: Known::Unknown,
        role: Known::Unknown,
        parent_session: None,
    }
}

/// A started session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionHandle {
    /// The provider's session id, once it is known.
    pub session_id: Option<String>,
    /// `exec`, or the CLI's native transport.
    pub transport: String,
    /// Whether the provider keeps the session so it can be resumed.
    pub persistent: bool,
    /// Whether [`Executor::send`] can reach the running turn.
    pub steerable: bool,
}

/// One turn of input: a steer from the owner ([`Executor::send`]) or a note from Kordlet ([`Executor::note`]). The id
/// fences duplicates: a driver delivers an id once.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnInput {
    pub id: String,
    pub text: String,
    pub mode: SteerMode,
}

/// How an input reached the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Into the running turn.
    Live,
    /// The running turn was interrupted first.
    Interrupted,
    /// Queued for the next turn.
    Queued,
    /// The id was delivered before; nothing was sent.
    Duplicate,
}

/// Proof that the input was delivered (or was already).
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryAck {
    pub id: String,
    pub delivery: Delivery,
    /// The steering turn it belongs to.
    pub turn: u32,
}

/// How to interrupt a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptMode {
    Interrupt,
    Redirect,
}

/// How to close a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    Graceful,
    Kill,
}

/// The record of a closed session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRecord {
    pub session_id: Option<String>,
    pub exit_code: Option<i32>,
    pub turns: u32,
    pub closed: Close,
    /// Set when the session ended in a failure.
    pub failure: Option<FailureCode>,
}

/// One provider driver. The pure methods do no I/O.
pub trait Executor: Send {
    fn manifest(&self) -> &ProviderSpec;
    fn validate(&self, cfg: &ExecutorConfig) -> Result<(), Refusal>;
    fn readiness(&self, view: &InstanceView) -> Readiness;
    fn refusal(&self, spec: &SessionSpec) -> Option<Refusal>;
    fn attest<'a>(&'a mut self, g: &'a LiveGrant, probe: AttestProbe) -> BoxFut<'a, Result<Attestation, FailureCode>>;
    fn start<'a>(&'a mut self, g: &'a LiveGrant, spec: SessionSpec) -> BoxFut<'a, Result<SessionHandle, FailureCode>>;
    fn send<'a>(&'a mut self, input: TurnInput) -> BoxFut<'a, Result<DeliveryAck, FailureCode>>;
    fn interrupt<'a>(&'a mut self, mode: InterruptMode) -> BoxFut<'a, Result<(), FailureCode>>;
    /// A note from Kordlet itself into the running session (the stall watchdog's "continue", or another card agent's
    /// message, AGENT-KORDLET-01). Sent as an interrupt it interrupts the running turn and is delivered after it in the
    /// same process; sent to queue it is delivered as a queued steer is. Either way it is Kordlet's
    /// ([`crate::steer::Steering::offer_note`]): never the owner's words, never counted against the owner's steering
    /// turns. Refused, with nothing interrupted, where it cannot reach the live session without ending its process
    /// (a per-turn transport, where an interrupt cancels the process), on a stage that cannot be steered, after the
    /// session ended, and by a driver without such a path (this default).
    fn note<'a>(&'a mut self, input: TurnInput) -> BoxFut<'a, Result<DeliveryAck, FailureCode>> {
        let _ = input;
        Box::pin(async {
            Err(FailureCode::new(kordlet_types::FailureClass::Policy, "scope_denied")
                .unwrap_or_else(|_| FailureCode::unclassified()))
        })
    }
    /// The canonical event vocabulary.
    fn events(&mut self) -> ExecEventStream;
    fn usage<'a>(&'a mut self) -> BoxFut<'a, UsageReport>;
    fn close<'a>(&'a mut self, how: Close) -> BoxFut<'a, SessionRecord>;
    /// How many lines of the provider's output the session skipped because each was over the line cap (v1
    /// `skipped_lines`, published as `skipped_stream_lines`). Read after [`Executor::close`]; 0 for a driver that
    /// does not count them (this default).
    fn skipped_lines(&self) -> u64 {
        0
    }
    /// The provider session the stream has named so far, for a driver that learns it from the stream (Codex names
    /// its thread in `thread.started`) instead of choosing it before the session starts
    /// ([`SessionHandle::session_id`]); `None` before the stream names it and for a driver that
    /// learns it no other way (this default).
    fn session_id(&self) -> Option<String> {
        None
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The driver conformance suite.

/// One case of the suite, read from `<fixtures_dir>/<name>.case.json`. A driver's fixtures dress it with the
/// recorded wire transcript the factory replays; the suite itself only reads these fields.
#[derive(Debug, Clone, Deserialize)]
pub struct Case {
    pub name: String,
    #[serde(default = "implement")]
    pub stage: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Strings planted in the provider's output; none may appear in any event, record or usage.
    #[serde(default)]
    pub canaries: Vec<String>,
    /// Steers sent twice each after the start: the first is delivered, the second is a duplicate.
    #[serde(default)]
    pub steers: Vec<CaseSteer>,
    #[serde(default)]
    pub expect: Expect,
}

fn implement() -> String {
    "implement".to_string()
}

/// A steer of a case.
#[derive(Debug, Clone, Deserialize)]
pub struct CaseSteer {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub mode: Option<String>,
}

/// What a case expects.
#[derive(Debug, Clone, Deserialize)]
pub struct Expect {
    /// `class.code` of the failure the session ends in; absent for a session that ends in a result.
    #[serde(default)]
    pub failure: Option<String>,
    /// Entries that must be present at the end, by id, with their last kind and status.
    #[serde(default)]
    pub entries: Vec<ExpectEntry>,
    /// The final text of the result.
    #[serde(default)]
    pub result_text: Option<String>,
    /// The most events the stream may produce.
    #[serde(default = "max_events")]
    pub max_events: usize,
    /// The longest the session may take, in milliseconds.
    #[serde(default = "deadline_ms")]
    pub deadline_ms: u64,
}

impl Default for Expect {
    fn default() -> Self {
        Expect {
            failure: None,
            entries: Vec::new(),
            result_text: None,
            max_events: max_events(),
            deadline_ms: deadline_ms(),
        }
    }
}

fn max_events() -> usize {
    100_000
}

fn deadline_ms() -> u64 {
    30_000
}

/// An entry a case expects.
#[derive(Debug, Clone, Deserialize)]
pub struct ExpectEntry {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub status: Option<String>,
}

/// What the suite found.
#[derive(Debug, Clone, Default)]
pub struct ConformanceReport {
    /// Cases that ran.
    pub cases: usize,
    /// One line per violated check, naming the case.
    pub violations: Vec<String>,
}

impl ConformanceReport {
    /// Whether every check of every case held and at least one case ran.
    pub fn passed(&self) -> bool {
        self.cases > 0 && self.violations.is_empty()
    }
}

impl fmt::Display for ConformanceReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} case(s)", self.cases)?;
        for v in &self.violations {
            write!(f, "\n  - {v}")?;
        }
        Ok(())
    }
}

/// Runs every `*.case.json` of `fixtures_dir` against a driver made by `factory` (one fresh driver per case) and
/// reports what is wrong. The checks: the manifest is valid and the pure calls agree with it; the session starts or
/// fails with a known code; exactly one `SessionStarted` with every learning field comes before any entry; entries
/// have valid ids, kinds and statuses and stay within their bounds; exactly one terminal event ends the stream
/// within the case's event and time bounds; a steer sent twice is delivered once; and a planted canary appears in
/// no event, record or usage. A directory without cases is a violation: a suite that checks nothing never passes.
///
/// `grant` comes from the caller because only a role entry point or the test kit may issue one.
pub fn conformance<F>(grant: &LiveGrant, mut factory: F, fixtures_dir: &Path) -> ConformanceReport
where
    F: FnMut(&Case) -> Box<dyn Executor>,
{
    let mut report = ConformanceReport::default();
    let cases = match load_cases(fixtures_dir) {
        Ok(cases) => cases,
        Err(why) => {
            report.violations.push(why);
            return report;
        }
    };
    if cases.is_empty() {
        report
            .violations
            .push(format!("no case files in {}", fixtures_dir.display()));
        return report;
    }
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            report.violations.push(format!("cannot build a runtime: {e}"));
            return report;
        }
    };
    for case in cases {
        report.cases += 1;
        let mut exec = factory(&case);
        let mut found = Vec::new();
        rt.block_on(run_case(grant, &case, exec.as_mut(), &mut found));
        report
            .violations
            .extend(found.into_iter().map(|v| format!("{}: {v}", case.name)));
    }
    report
}

fn load_cases(dir: &Path) -> Result<Vec<Case>, String> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".case.json"))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|p| {
            let text = std::fs::read_to_string(p).map_err(|e| format!("cannot read {}: {e}", p.display()))?;
            serde_json::from_str::<Case>(&text).map_err(|e| format!("{}: {e}", p.display()))
        })
        .collect()
}

fn leaks(canaries: &[String], what: &str, text: &str, out: &mut Vec<String>) {
    for (i, canary) in canaries.iter().enumerate() {
        if !canary.is_empty() && text.contains(canary.as_str()) {
            out.push(format!("canary {i} reached {what}"));
        }
    }
}

async fn run_case(grant: &LiveGrant, case: &Case, exec: &mut dyn Executor, out: &mut Vec<String>) {
    let manifest = exec.manifest().clone();
    if let Err(e) = validate_spec(&manifest) {
        out.push(format!("the manifest is not valid: {e}"));
    }
    if let Err(e) = exec.validate(&ExecutorConfig::new(&manifest.id)) {
        out.push(format!("the default configuration of {} is refused: {e}", manifest.id));
    }
    let cwd = case.cwd.clone().unwrap_or_else(std::env::temp_dir);
    let mut spec = SessionSpec::new(&case.stage, cwd, &case.prompt);
    spec.secrets = case.canaries.clone();
    if let Some(refusal) = exec.refusal(&spec) {
        out.push(format!("the case's own spec is refused: {refusal}"));
        return;
    }
    let mut stream = exec.events();
    let started = exec.start(grant, spec).await;
    let mut terminal_failure: Option<FailureCode> = None;
    if let Err(failure) = started {
        check_failure(&failure, out);
        terminal_failure = Some(failure);
    } else {
        for steer in &case.steers {
            let mode = if steer.mode.as_deref() == Some("interrupt") {
                SteerMode::Interrupt
            } else {
                SteerMode::Queue
            };
            let input = TurnInput {
                id: steer.id.clone(),
                text: steer.text.clone(),
                mode,
            };
            match exec.send(input.clone()).await {
                Ok(ack) if ack.delivery == Delivery::Duplicate => {
                    out.push(format!(
                        "steer `{}` was reported a duplicate on its first send",
                        steer.id
                    ));
                }
                Ok(_) => {}
                Err(f) => out.push(format!("steer `{}` was not delivered: {}", steer.id, f.full_code())),
            }
            match exec.send(input).await {
                Ok(ack) if ack.delivery == Delivery::Duplicate => {}
                Ok(_) => out.push(format!("steer `{}` was delivered twice", steer.id)),
                Err(f) => out.push(format!(
                    "steer `{}` failed on its second send: {}",
                    steer.id,
                    f.full_code()
                )),
            }
        }
    }
    let mut seen = Scan::default();
    let deadline = Duration::from_millis(case.expect.deadline_ms);
    let drained = tokio::time::timeout(deadline, async {
        while let Some(event) = stream.recv().await {
            let terminal = event.is_terminal();
            scan_event(&event, case, &mut seen, out);
            if terminal {
                break;
            }
            if seen.events > case.expect.max_events {
                out.push(format!("the stream passed {} events", case.expect.max_events));
                break;
            }
        }
    })
    .await;
    if drained.is_err() {
        out.push(format!("no terminal event within {} ms", case.expect.deadline_ms));
    }
    if terminal_failure.is_some() && seen.terminals == 0 {
        // A start that failed may report only through its return value; that counts as the one terminal.
        seen.terminals = 1;
        seen.failure = terminal_failure;
    }
    if seen.terminals != 1 {
        out.push(format!("{} terminal events, expected exactly one", seen.terminals));
    }
    if seen.started == 0 && seen.failure.is_none() {
        out.push("no session.started event".to_string());
    }
    check_expectations(case, &seen, out);
    let record = exec.close(Close::Graceful).await;
    leaks(&case.canaries, "the session record", &format!("{record:?}"), out);
    let usage = exec.usage().await;
    leaks(&case.canaries, "the usage report", &format!("{usage:?}"), out);
}

#[derive(Default)]
struct Scan {
    events: usize,
    started: usize,
    terminals: usize,
    entries: BTreeMap<String, (EntryKind, Option<EntryStatus>)>,
    entry_seen: bool,
    failure: Option<FailureCode>,
    result_text: Option<String>,
}

fn check_failure(failure: &FailureCode, out: &mut Vec<String>) {
    if !failure.is_known() {
        out.push(format!(
            "failure `{}` is not in the closed code table",
            failure.full_code()
        ));
    }
}

fn scan_event(event: &ExecEvent, case: &Case, seen: &mut Scan, out: &mut Vec<String>) {
    seen.events += 1;
    let json = serde_json::to_string(event).unwrap_or_default();
    leaks(&case.canaries, "an event", &json, out);
    match event {
        ExecEvent::SessionStarted(start) => {
            seen.started += 1;
            if seen.started > 1 {
                out.push("more than one session.started".into());
            }
            if seen.entry_seen {
                out.push("session.started came after an entry".into());
            }
            let value = serde_json::to_value(start).unwrap_or(Value::Null);
            for field in SessionStart::FIELDS {
                if value.get(field).is_none() {
                    out.push(format!("session.started lacks `{field}`"));
                }
            }
        }
        ExecEvent::Entry(entry) => {
            seen.entry_seen = true;
            check_entry(entry, out);
            seen.entries.insert(entry.id.clone(), (entry.kind, entry.status));
        }
        ExecEvent::Result(result) => {
            seen.terminals += 1;
            seen.result_text = Some(result.text.clone());
            if result.text.chars().count() > crate::events::result_chars(&case.stage) {
                out.push("the result text is over its bound".into());
            }
        }
        ExecEvent::Failure(failure) => {
            seen.terminals += 1;
            check_failure(failure, out);
            seen.failure = Some(failure.clone());
        }
        ExecEvent::Delta(d) if !crate::events::valid_entry_id(&d.entry_id) => {
            out.push(format!("a delta has an invalid entry id `{}`", d.entry_id));
        }
        _ => {}
    }
}

fn check_entry(entry: &TranscriptEntry, out: &mut Vec<String>) {
    if !entry.is_valid() {
        out.push(format!("entry `{}` has an invalid id or is over a bound", entry.id));
    }
    if !entry.ts.is_finite() {
        out.push(format!("entry `{}` has no finite time", entry.id));
    }
}

fn check_expectations(case: &Case, seen: &Scan, out: &mut Vec<String>) {
    let got = seen.failure.as_ref().map(FailureCode::full_code);
    if got != case.expect.failure {
        out.push(format!("ended in {got:?}, expected {:?}", case.expect.failure));
    }
    if let Some(text) = &case.expect.result_text
        && seen.result_text.as_ref() != Some(text)
    {
        out.push(format!("result text {:?}, expected {text:?}", seen.result_text));
    }
    for want in &case.expect.entries {
        match seen.entries.get(&want.id) {
            None => out.push(format!("entry `{}` never appeared", want.id)),
            Some((kind, status)) => {
                if kind.as_str() != want.kind {
                    out.push(format!(
                        "entry `{}` is a {}, expected {}",
                        want.id,
                        kind.as_str(),
                        want.kind
                    ));
                }
                if let Some(s) = &want.status
                    && status.map(EntryStatus::as_str) != Some(s.as_str())
                {
                    out.push(format!(
                        "entry `{}` ended {:?}, expected {s}",
                        want.id,
                        status.map(EntryStatus::as_str)
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{ExecEventSender, TurnResult, UsageDelta};
    use crate::registry::{Registry, claude_code};
    use kordlet_testkit::sut::test_grant;
    use std::collections::HashSet;

    /// A driver that replays a fixed event list and can be told to leak a canary into one entry.
    struct Stub {
        spec: ProviderSpec,
        tx: Option<ExecEventSender>,
        rx: Option<ExecEventStream>,
        leak: Option<String>,
        delivered: HashSet<String>,
    }

    impl Stub {
        fn new(leak: Option<String>) -> Self {
            let (tx, rx) = ExecEventStream::channel(64);
            Stub {
                spec: claude_code(),
                tx: Some(tx),
                rx: Some(rx),
                leak,
                delivered: HashSet::new(),
            }
        }
    }

    impl Executor for Stub {
        fn manifest(&self) -> &ProviderSpec {
            &self.spec
        }
        fn validate(&self, cfg: &ExecutorConfig) -> Result<(), Refusal> {
            Registry::builtin().check_config(cfg).map(|_| ())
        }
        fn readiness(&self, view: &InstanceView) -> Readiness {
            default_readiness(view)
        }
        fn refusal(&self, _: &SessionSpec) -> Option<Refusal> {
            None
        }
        fn attest<'a>(&'a mut self, _: &'a LiveGrant, _: AttestProbe) -> BoxFut<'a, Result<Attestation, FailureCode>> {
            Box::pin(async { Err(FailureCode::unclassified()) })
        }
        fn start<'a>(
            &'a mut self,
            _: &'a LiveGrant,
            spec: SessionSpec,
        ) -> BoxFut<'a, Result<SessionHandle, FailureCode>> {
            Box::pin(async move {
                let tx = self.tx.take().expect("started once");
                let mut start = spec.start.clone();
                start.executor = Known::Value("stub".into());
                tx.send(ExecEvent::SessionStarted(start)).await;
                let mut entry = TranscriptEntry::new(EntryKind::Message, "m1", 1.0, 0);
                entry.text = Some(format!("hello {}", self.leak.clone().unwrap_or_default()));
                tx.send(ExecEvent::Entry(entry)).await;
                let mut tool = TranscriptEntry::new(EntryKind::Tool, "t1", 1.0, 0);
                tool.status = Some(EntryStatus::Ok);
                tx.send(ExecEvent::Entry(tool)).await;
                tx.send(ExecEvent::Result(TurnResult {
                    text: "done".into(),
                    session_id: None,
                    is_error: false,
                    turn: 0,
                    usage: UsageDelta::default(),
                }))
                .await;
                Ok(SessionHandle {
                    session_id: None,
                    transport: "exec".into(),
                    persistent: false,
                    steerable: true,
                })
            })
        }
        fn send<'a>(&'a mut self, input: TurnInput) -> BoxFut<'a, Result<DeliveryAck, FailureCode>> {
            Box::pin(async move {
                let delivery = if self.delivered.insert(input.id.clone()) {
                    Delivery::Queued
                } else {
                    Delivery::Duplicate
                };
                Ok(DeliveryAck {
                    id: input.id,
                    delivery,
                    turn: 0,
                })
            })
        }
        fn interrupt<'a>(&'a mut self, _: InterruptMode) -> BoxFut<'a, Result<(), FailureCode>> {
            Box::pin(async { Ok(()) })
        }
        fn events(&mut self) -> ExecEventStream {
            self.rx.take().expect("events taken once")
        }
        fn usage<'a>(&'a mut self) -> BoxFut<'a, UsageReport> {
            Box::pin(async { UsageReport })
        }
        fn close<'a>(&'a mut self, how: Close) -> BoxFut<'a, SessionRecord> {
            Box::pin(async move {
                SessionRecord {
                    session_id: None,
                    exit_code: Some(0),
                    turns: 0,
                    closed: how,
                    failure: None,
                }
            })
        }
    }

    fn fixtures(canary: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let case = serde_json::json!({
            "name": "plain",
            "canaries": [canary],
            "steers": [{"id": "s1", "text": "go"}],
            "expect": {"result_text": "done", "entries": [
                {"id": "m1", "kind": "message"}, {"id": "t1", "kind": "tool", "status": "ok"}]}
        });
        std::fs::write(dir.path().join("plain.case.json"), case.to_string()).unwrap();
        dir
    }

    #[test]
    fn a_clean_driver_passes() {
        let dir = fixtures("kordlet-canary-0123456789abcdef");
        let report = conformance(&test_grant(), |_| Box::new(Stub::new(None)), dir.path());
        assert!(report.passed(), "{report}");
    }

    #[test]
    fn a_driver_that_leaks_a_canary_fails() {
        let canary = "kordlet-canary-0123456789abcdef";
        let dir = fixtures(canary);
        let report = conformance(&test_grant(), |_| Box::new(Stub::new(Some(canary.into()))), dir.path());
        assert!(!report.passed());
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("canary 0 reached an event")),
            "{report}"
        );
        assert!(
            !report.to_string().contains(canary),
            "the report never repeats the canary"
        );
    }

    #[test]
    fn an_empty_fixture_directory_never_passes() {
        let dir = tempfile::tempdir().unwrap();
        let report = conformance(&test_grant(), |_| Box::new(Stub::new(None)), dir.path());
        assert!(!report.passed());
    }

    #[test]
    fn readiness_names_the_first_missing_thing() {
        let mut view = InstanceView {
            provider: "codex".into(),
            enabled: true,
            installed: true,
            attested: Some(true),
            active_sessions: 0,
            max_sessions: 1,
        };
        assert_eq!(default_readiness(&view), Readiness::Ready);
        view.attested = None;
        assert!(matches!(default_readiness(&view), Readiness::NotReady(w) if w.contains("attested")));
        view.installed = false;
        assert!(matches!(default_readiness(&view), Readiness::NotReady(w) if w.contains("installed")));
    }
}
