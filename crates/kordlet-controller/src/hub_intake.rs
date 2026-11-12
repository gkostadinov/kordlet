//! The hub-intake poller: existing agent-hub work, observed and never executed (`swarmhub/hub_intake.py`,
//! `HubIntake.refresh` and `poll`).
//!
//! The agent hub stays authoritative. This service only reads the hub's task list through a launcher the owner named,
//! hands what it read to the domain (`Cmd::ImportHub`, decided by `kordlet_domain::hub_intake::import` into read-only,
//! externally managed cards), and records a status. It never starts a run, a job, a model call, a merge or a
//! deployment, and it never writes to the hub.
//!
//! **The launcher.** The owner's `hub_intake.command` is a fixed argv prefix (checked by
//! `kordlet_domain::hub_intake::settings`: it may name no hub action that writes). This service appends exactly
//! `tasks` or `agents` and runs it through `kordlet_proc::run` with no shell, in the controller's data directory, under
//! the configured timeout (1 to 25 s) and a 4 MiB cap on what it prints (1 MiB per line). Its standard error is read
//! and thrown away: a status or a log never carries a line the launcher printed. A nonzero exit, a timeout or an
//! overflow is `hub_unavailable`; text that is not JSON is `hub_unavailable`; JSON that is not a list of at most 10,000
//! rows is `invalid_response`.
//!
//! **One try per interval.** A read that fails is not retried, and the interval does not grow: the next pass starts one
//! `interval_s` (30 s unless configured, clamped to 15 to 3600) after the last one started, as v1 did, whatever
//! happened. (The indexer of the hub crate is the part of v2 that backs off; parity mode keeps v1's rhythm.) Passes
//! never overlap: the poller is awaited by the one task that drives it.
//!
//! **Status.** Every pass records `hub_intake:status` with `Cmd::PollerSetting`: `{enabled, availability, observed_at,
//! ...fields}`, where `available` carries the counts of the import and `last_success_at`, and `unavailable` carries a
//! fixed `reason` and the previous `last_success_at`. An invalid configuration is recorded at most once a minute, not on
//! every tick (v1 rewrote the same row each tick; here every write is a journal event).
//!
//! v1 also appended `hub_intake.<availability>` to the event log when the availability or the reason changed. That
//! event cannot be written from here: no command of the domain appends one, and `Cmd::Record` accepts only the families
//! without a fold. It needs `Cmd::PollerSetting` for `hub_intake:status` to do it in the same decision.

use std::any::Any;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::config::Config as DomainConfig;
use kordlet_domain::entities::run::truthy;
use kordlet_domain::hub_intake::{IntakeError, IntakeSettings, settings};
use kordlet_domain::projects::support::v1_timestamp;
use kordlet_domain::{Rejection, Reply};
use kordlet_proc::env::EnvSpec;
use kordlet_proc::run::{
    BoundedCommand, CancelToken, LongLines, OutputSink, Runner, StdinSpec, StreamCaps, SystemRunner, WindowMode,
};
use kordlet_types::Clock;
use serde_json::{Map, Value, json};

use crate::session_history::{ControllerPort, HandlePort};
use crate::startup::{ServiceDeps, ServiceHandle};
use crate::writer_loop::SubmitError;

pub use kordlet_domain::hub_intake::STATUS_KEY;

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = "hub_intake";
/// The most bytes the launcher may print in one read (`MAX_BYTES`).
pub const MAX_BYTES: usize = 4 * 1024 * 1024;
/// The longest line it may print (v1's `MAX_LINE_BYTES`).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// The most rows a read may hold (`MAX_ROWS`).
pub const MAX_ROWS: usize = 10_000;
/// The fewest seconds between two recordings of an invalid configuration.
pub const INVALID_RECORD_INTERVAL_S: u64 = 60;

/// The two reads the hub allows. Nothing else is ever appended to the launcher's argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubRead {
    Tasks,
    Agents,
}

impl HubRead {
    /// The argument the launcher takes.
    pub fn arg(self) -> &'static str {
        match self {
            HubRead::Tasks => "tasks",
            HubRead::Agents => "agents",
        }
    }

    /// `HubIntake._read`'s guard: any other action is refused before anything runs.
    pub fn parse(action: &str) -> Result<HubRead, IntakeError> {
        match action {
            "tasks" => Ok(HubRead::Tasks),
            "agents" => Ok(HubRead::Agents),
            _ => Err(IntakeError("forbidden_read")),
        }
    }
}

/// How one call of [`HubIntake::poll`] ended (v1 answered the same three shapes).
#[derive(Debug, Clone, PartialEq)]
pub enum PollOutcome {
    /// Intake is off: nothing was read or written.
    Disabled,
    /// A pass is not due, or an invalid configuration was recorded a moment ago.
    Pending,
    /// A pass ran; this is the status it recorded.
    Ran(Value),
}

/// Keeps what the launcher prints on standard output and drops its standard error.
#[derive(Default)]
struct StdoutOnly(Vec<u8>);

impl OutputSink for StdoutOnly {
    fn stdout(&mut self, chunk: &[u8]) {
        self.0.extend_from_slice(chunk);
    }
    fn stderr(&mut self, _chunk: &[u8]) {}
}

/// The poller.
pub struct HubIntake {
    port: Arc<dyn ControllerPort>,
    clock: Arc<dyn Clock>,
    config: DomainConfig,
    runner: Arc<dyn Runner>,
    cwd: PathBuf,
    cancel: CancelToken,
    /// The monotonic time, in microseconds, before which no pass starts.
    next_poll_us: AtomicU64,
    /// The monotonic time before which an invalid configuration is not recorded again.
    invalid_until_us: AtomicU64,
}

impl HubIntake {
    /// A poller of the configuration's `hub_intake` section. `cwd` is where the launcher runs (the data directory).
    pub fn new(
        port: Arc<dyn ControllerPort>,
        clock: Arc<dyn Clock>,
        config: DomainConfig,
        runner: Arc<dyn Runner>,
        cwd: PathBuf,
    ) -> HubIntake {
        HubIntake {
            port,
            clock,
            config,
            runner,
            cwd,
            cancel: CancelToken::new(),
            next_poll_us: AtomicU64::new(0),
            invalid_until_us: AtomicU64::new(0),
        }
    }

    /// Stops a launcher that is running and refuses to start another.
    pub fn stop(&self) {
        self.cancel.cancel();
    }

    /// The monotonic time before which no pass starts, in microseconds.
    pub fn next_poll_us(&self) -> u64 {
        self.next_poll_us.load(Ordering::SeqCst)
    }

    /// v1's `HubIntake.poll`: validates the configuration, and runs a pass when one is due.
    pub async fn poll(&self) -> PollOutcome {
        let settings = match settings(&self.config) {
            Err(IntakeError(reason)) => return self.record_invalid(reason).await,
            Ok(None) => return PollOutcome::Disabled,
            Ok(Some(settings)) => settings,
        };
        let now = self.clock.monotonic_us();
        if now < self.next_poll_us() {
            return PollOutcome::Pending;
        }
        // v1 set the next time before it started the read, so the interval runs from the start of a pass.
        self.next_poll_us
            .store(now + (settings.interval_s * 1_000_000.0) as u64, Ordering::SeqCst);
        PollOutcome::Ran(self.pass(&settings).await)
    }

    async fn record_invalid(&self, reason: &str) -> PollOutcome {
        let now = self.clock.monotonic_us();
        if now < self.invalid_until_us.load(Ordering::SeqCst) {
            return PollOutcome::Pending;
        }
        self.invalid_until_us
            .store(now + INVALID_RECORD_INTERVAL_S * 1_000_000, Ordering::SeqCst);
        PollOutcome::Ran(self.record_status("unavailable", json!({"reason": reason})).await)
    }

    /// v1's `HubIntake.refresh`: one bounded read and import, and the status it recorded.
    pub async fn refresh(&self) -> Value {
        match settings(&self.config) {
            Ok(None) => json!({"enabled": false, "availability": "disabled"}),
            Ok(Some(settings)) => self.pass(&settings).await,
            Err(IntakeError(reason)) => self.record_status("unavailable", json!({"reason": reason})).await,
        }
    }

    async fn pass(&self, settings: &IntakeSettings) -> Value {
        // The only reads the hub allows, with no controller lock and no writer transaction held.
        let tasks = match self.read(settings, HubRead::Tasks).await {
            Ok(rows) => rows,
            Err(IntakeError(reason)) => return self.record_status("unavailable", json!({"reason": reason})).await,
        };
        let agents = match self.read(settings, HubRead::Agents).await {
            Ok(rows) => rows,
            Err(IntakeError(reason)) => return self.record_status("unavailable", json!({"reason": reason})).await,
        };
        let mut body = Map::new();
        body.insert("tasks".into(), Value::Array(tasks));
        body.insert("agents".into(), Value::Array(agents));
        match self.port.submit(SystemCmd::ImportHub { body }).await {
            Ok(Reply::V1(counts)) => self.record_status("available", counts).await,
            Ok(_) => {
                self.record_status("unavailable", json!({"reason": "intake_failed"}))
                    .await
            }
            Err(SubmitError::Rejected(Rejection::BadRequest(reason)))
                if matches!(reason.as_str(), "invalid_configuration" | "invalid_response") =>
            {
                let reason = if reason == "invalid_response" {
                    "invalid_response"
                } else {
                    "invalid_configuration"
                };
                self.record_status("unavailable", json!({"reason": reason})).await
            }
            Err(error) => {
                // Operational metadata never contains raw launcher output, paths or tokens.
                tracing::warn!(%error, "the hub snapshot was not imported");
                self.record_status("unavailable", json!({"reason": "intake_failed"}))
                    .await
            }
        }
    }

    /// `HubIntake._read`: runs the launcher with one fixed argument and parses its output as a list of rows.
    pub async fn read(&self, settings: &IntakeSettings, action: HubRead) -> Result<Vec<Value>, IntakeError> {
        let unavailable = IntakeError("hub_unavailable");
        let mut argv: Vec<OsString> = settings.command.iter().map(OsString::from).collect();
        argv.push(OsString::from(action.arg()));
        let command = BoundedCommand {
            argv,
            cwd: self.cwd.clone(),
            env: EnvSpec::InheritStripped,
            stdin: StdinSpec::Null,
            caps: StreamCaps {
                line: MAX_LINE_BYTES,
                general: MAX_BYTES,
                session: MAX_BYTES,
                long_lines: LongLines::Kill,
            },
            deadline: Duration::try_from_secs_f64(settings.timeout_s).map_err(|_| unavailable.clone())?,
            window: WindowMode::Hidden,
        };
        let runner = self.runner.clone();
        let cancel = self.cancel.clone();
        let ran = tokio::task::spawn_blocking(move || {
            let mut sink = StdoutOnly::default();
            let result = runner.run(&command, &mut sink, &cancel);
            (result, sink.0)
        })
        .await;
        let Ok((result, stdout)) = ran else {
            return Err(unavailable);
        };
        match result {
            Ok(result) if result.success() => {}
            _ => return Err(unavailable),
        }
        let value: Value = serde_json::from_str(&String::from_utf8_lossy(&stdout)).map_err(|_| unavailable)?;
        match value {
            Value::Array(rows) if rows.len() <= MAX_ROWS => Ok(rows),
            _ => Err(IntakeError("invalid_response")),
        }
    }

    /// `HubIntake._record_status`.
    async fn record_status(&self, availability: &str, fields: Value) -> Value {
        let previous = self.port.setting(STATUS_KEY).unwrap_or_else(|| json!({}));
        let observed = v1_timestamp(self.clock.now());
        let mut status = Map::new();
        status.insert("enabled".into(), Value::Bool(true));
        status.insert("availability".into(), Value::String(availability.to_string()));
        status.insert("observed_at".into(), Value::String(observed.clone()));
        if let Value::Object(fields) = fields {
            status.extend(fields);
        }
        if availability == "available" {
            status.insert("last_success_at".into(), Value::String(observed));
        } else if let Some(last) = previous.get("last_success_at").filter(|v| truthy(v)) {
            status.insert("last_success_at".into(), last.clone());
        }
        let status = Value::Object(status);
        if let Err(error) = self
            .port
            .submit(SystemCmd::PollerSetting {
                key: STATUS_KEY.to_string(),
                data: status.clone(),
            })
            .await
        {
            tracing::warn!(%error, "the hub-intake status could not be recorded");
        }
        status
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

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
///
/// It runs when the configuration's `hub_intake` section is on, valid or not (an invalid section is recorded as
/// `invalid_configuration`, as v1 did, so the owner sees why nothing arrives). The poller is the service's shared state.
pub fn service(deps: &ServiceDeps) -> Option<ServiceHandle> {
    if matches!(settings(&deps.config.domain), Ok(None)) {
        return None;
    }
    let intake = Arc::new(HubIntake::new(
        Arc::new(HandlePort(deps.handle.clone())),
        deps.clock.clone(),
        deps.config.domain.clone(),
        Arc::new(SystemRunner),
        deps.handle.journal().dir().to_path_buf(),
    ));
    let stopping = intake.clone();
    deps.handle.on_shutdown(Box::new(move || stopping.stop()));
    let tick = Duration::from_secs(deps.config.domain.tick_seconds.max(1) as u64);
    let running = intake.clone();
    let task = tokio::spawn(async move {
        loop {
            running.poll().await;
            tokio::time::sleep(tick).await;
        }
    });
    let state: Arc<dyn Any + Send + Sync> = intake;
    Some(ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
    })
}

#[cfg(test)]
mod tests {
    use kordlet_proc::run::{RunResult, Scripted, ScriptedRunner};

    use super::*;
    use crate::session_history::fakes::{FakePort, StepClock, T0};

    const SINCE: &str = "2026-01-01T00:00:00Z";

    fn config(hub: Value) -> DomainConfig {
        DomainConfig::from_v1(&json!({"projects": {"approved": {"managed": true}}, "hub_intake": hub}))
    }

    fn on() -> Value {
        json!({"enabled": true, "command": ["hub-launcher", "--read-only"], "since": SINCE,
            "project_map": {"/original/source": "approved"}, "interval_s": 30, "timeout_s": 3})
    }

    fn exit(code: i32) -> RunResult {
        RunResult {
            exit_code: Some(code),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    fn printed(value: &Value) -> Scripted {
        Scripted {
            stdout: format!("{value}\n").into_bytes(),
            stderr: Vec::new(),
            result: exit(0),
        }
    }

    fn failed(code: i32) -> Scripted {
        Scripted {
            stdout: Vec::new(),
            stderr: b"Bearer fixture-private-diagnostic password=hunter2-canary".to_vec(),
            result: exit(code),
        }
    }

    struct Rig {
        port: Arc<FakePort>,
        clock: Arc<StepClock>,
        runner: Arc<ScriptedRunner>,
        intake: HubIntake,
    }

    fn rig(hub: Value, script: Vec<Scripted>) -> Rig {
        let port = Arc::new(FakePort::default());
        let clock = StepClock::at(T0);
        let runner = Arc::new(ScriptedRunner::new(script));
        let intake = HubIntake::new(
            port.clone(),
            clock.clone(),
            config(hub),
            runner.clone(),
            std::env::temp_dir(),
        );
        Rig {
            port,
            clock,
            runner,
            intake,
        }
    }

    fn argv(call: &[OsString]) -> Vec<String> {
        call.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn task() -> Value {
        json!({"id": "task-1", "project": "/original/source", "status": "active", "title": "External work"})
    }

    fn counts() -> Result<Reply, SubmitError> {
        Ok(Reply::V1(
            json!({"imported": 1, "updated": 0, "skipped": 0, "unmatched": 0, "ambiguous": 0}),
        ))
    }

    fn imports(port: &FakePort) -> Vec<Map<String, Value>> {
        port.commands()
            .into_iter()
            .filter_map(|c| match c {
                SystemCmd::ImportHub { body } => Some(body),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn the_launcher_is_run_with_its_fixed_argv_and_one_allowed_argument_at_a_time() {
        let rig = rig(
            on(),
            vec![printed(&json!([task()])), printed(&json!([{"id": "agent-1"}]))],
        );
        rig.port.answer(counts());
        let status = rig.intake.refresh().await;
        let calls: Vec<Vec<String>> = rig.runner.calls().iter().map(|c| argv(c)).collect();
        assert_eq!(
            calls,
            vec![
                vec!["hub-launcher", "--read-only", "tasks"],
                vec!["hub-launcher", "--read-only", "agents"]
            ]
        );
        let sent = imports(&rig.port);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["tasks"], json!([task()]));
        assert_eq!(sent[0]["agents"], json!([{"id": "agent-1"}]));
        assert_eq!(status["availability"], json!("available"));
        assert_eq!(status["imported"], json!(1));
        assert_eq!(status["enabled"], json!(true));
        assert_eq!(status["last_success_at"], status["observed_at"]);
        assert_eq!(rig.port.setting_now(STATUS_KEY), Some(status));
    }

    #[test]
    fn only_tasks_and_agents_can_be_read() {
        assert_eq!(HubRead::parse("tasks"), Ok(HubRead::Tasks));
        assert_eq!(HubRead::parse("agents"), Ok(HubRead::Agents));
        for other in [
            "transcripts",
            "send",
            "claim",
            "complete",
            "release",
            "task-create",
            "task-update",
            "resource-acquire",
            "resource-release",
            "heartbeat",
            "register",
            "ack",
            "",
            "tasks ",
            "TASKS",
        ] {
            assert_eq!(HubRead::parse(other), Err(IntakeError("forbidden_read")), "{other:?}");
        }
    }

    #[tokio::test]
    async fn a_launcher_prefix_that_names_a_hub_action_never_runs() {
        for forbidden in [
            "transcripts",
            "send",
            "claim",
            "complete",
            "release",
            "heartbeat",
            "register",
            "ack",
        ] {
            let mut hub = on();
            hub["command"] = json!(["hub-launcher", forbidden]);
            let rig = rig(hub, vec![]);
            let status = rig.intake.refresh().await;
            assert_eq!(status["availability"], json!("unavailable"), "{forbidden}");
            assert_eq!(status["reason"], json!("invalid_configuration"));
            assert!(rig.runner.calls().is_empty(), "{forbidden}");
        }
    }

    #[tokio::test]
    async fn disabled_or_invalid_intake_does_not_start_a_read() {
        for hub in [
            json!({"enabled": false}),
            json!({}),
            json!({"enabled": true}),
            json!({"enabled": "yes", "command": ["x"]}),
            json!({"enabled": true, "command": ["x"], "since": SINCE}),
            json!({"enabled": true, "command": [], "since": SINCE, "project_map": {"/a": "approved"}}),
            json!({"enabled": true, "command": ["x"], "since": "yesterday", "project_map": {"/a": "approved"}}),
        ] {
            let rig = rig(hub.clone(), vec![]);
            let outcome = rig.intake.poll().await;
            assert!(
                matches!(&outcome, PollOutcome::Disabled)
                    || matches!(&outcome, PollOutcome::Ran(s) if s["reason"] == json!("invalid_configuration")),
                "{hub}: {outcome:?}"
            );
            assert!(rig.runner.calls().is_empty(), "{hub}");
            assert!(imports(&rig.port).is_empty());
        }
    }

    #[tokio::test]
    async fn an_invalid_configuration_is_recorded_once_a_minute_not_on_every_tick() {
        let mut hub = on();
        hub["command"] = json!([]);
        let rig = rig(hub, vec![]);
        assert!(matches!(rig.intake.poll().await, PollOutcome::Ran(_)));
        for _ in 0..29 {
            rig.clock.advance_s(2);
            assert_eq!(rig.intake.poll().await, PollOutcome::Pending);
        }
        rig.clock.advance_s(2);
        assert!(matches!(rig.intake.poll().await, PollOutcome::Ran(_)));
        let writes = rig.port.commands().len();
        assert_eq!(writes, 2);
    }

    #[tokio::test]
    async fn an_unavailable_hub_records_a_fixed_reason_keeps_the_last_success_and_never_leaks_diagnostics() {
        let rig = rig(on(), vec![printed(&json!([task()])), printed(&json!([])), failed(3)]);
        rig.port.answer(counts());
        let first = rig.intake.refresh().await;
        rig.clock.advance_s(30);
        let status = rig.intake.refresh().await;
        assert_eq!(status["availability"], json!("unavailable"));
        assert_eq!(status["reason"], json!("hub_unavailable"));
        assert_eq!(status["last_success_at"], first["last_success_at"]);
        let everything = format!("{status} {:?}", rig.port.commands());
        assert!(!everything.contains("fixture-private"), "{everything}");
        assert!(!everything.contains("hunter2"), "{everything}");
        assert_eq!(
            imports(&rig.port).len(),
            1,
            "a failed read imports nothing and cards stay as they were"
        );
        assert_eq!(
            rig.runner.calls().len(),
            3,
            "the failed tasks read is not retried and agents is not asked for"
        );
    }

    #[tokio::test]
    async fn a_timeout_a_flood_and_text_that_is_not_json_are_all_hub_unavailable() {
        let timed_out = Scripted {
            stdout: Vec::new(),
            stderr: Vec::new(),
            result: RunResult {
                exit_code: None,
                signal: Some(9),
                timed_out: true,
                stdout_truncated: false,
                stderr_truncated: false,
            },
        };
        let flood = Scripted {
            stdout: b"[".to_vec(),
            stderr: Vec::new(),
            result: RunResult {
                stdout_truncated: true,
                ..exit(0)
            },
        };
        let garbage = Scripted {
            stdout: b"Bearer not-json\n".to_vec(),
            stderr: Vec::new(),
            result: exit(0),
        };
        for script in [timed_out, flood, garbage] {
            let rig = rig(on(), vec![script]);
            let status = rig.intake.refresh().await;
            assert_eq!(status["reason"], json!("hub_unavailable"));
            assert!(!status.to_string().contains("not-json"));
            assert_eq!(rig.runner.calls().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_launcher_that_cannot_start_is_hub_unavailable() {
        let rig = rig(on(), vec![]);
        // The script has no answer left, which the scripted runner reports as a refusal to run.
        let status = rig.intake.refresh().await;
        assert_eq!(status["reason"], json!("hub_unavailable"));
    }

    #[tokio::test]
    async fn the_row_limit_and_the_shape_of_the_answer_are_checked() {
        let rows = |n: usize| printed(&Value::Array(vec![json!({"id": "x"}); n]));
        let rig_at_limit = rig(on(), vec![rows(MAX_ROWS), rows(0)]);
        rig_at_limit.port.answer(counts());
        assert_eq!(rig_at_limit.intake.refresh().await["availability"], json!("available"));
        let over = rig(on(), vec![rows(MAX_ROWS + 1)]);
        assert_eq!(over.intake.refresh().await["reason"], json!("invalid_response"));
        for not_a_list in [json!({"tasks": []}), json!("text"), json!(null), json!(3)] {
            let rig = rig(on(), vec![printed(&not_a_list)]);
            assert_eq!(
                rig.intake.refresh().await["reason"],
                json!("invalid_response"),
                "{not_a_list}"
            );
        }
        let second = rig(on(), vec![printed(&json!([])), printed(&json!({"agents": []}))]);
        assert_eq!(second.intake.refresh().await["reason"], json!("invalid_response"));
        assert!(imports(&second.port).is_empty());
    }

    #[tokio::test]
    async fn the_interval_is_v1s_fixed_one_whatever_happens() {
        // Clamped from below to 15 s; the pass that fails does not change it.
        let mut hub = on();
        hub["interval_s"] = json!(1);
        let rig = rig(hub, vec![failed(1), failed(1), failed(1)]);
        assert!(matches!(rig.intake.poll().await, PollOutcome::Ran(_)));
        assert_eq!(
            rig.intake.next_poll_us(),
            15_000_000,
            "the interval runs from the start of the pass"
        );
        rig.clock.advance_s(14);
        assert_eq!(rig.intake.poll().await, PollOutcome::Pending);
        rig.clock.advance_s(1);
        assert!(matches!(rig.intake.poll().await, PollOutcome::Ran(_)));
        rig.clock.advance_s(14);
        assert_eq!(
            rig.intake.poll().await,
            PollOutcome::Pending,
            "a second failure does not stretch the wait"
        );
        rig.clock.advance_s(1);
        assert!(matches!(rig.intake.poll().await, PollOutcome::Ran(_)));
        assert_eq!(rig.runner.calls().len(), 3, "one attempt per pass and never a retry");
    }

    #[tokio::test]
    async fn the_default_interval_is_thirty_seconds_and_the_ceiling_an_hour() {
        let mut hub = on();
        hub.as_object_mut().unwrap().remove("interval_s");
        let fast = rig(hub, vec![failed(1)]);
        fast.intake.poll().await;
        assert_eq!(fast.intake.next_poll_us(), 30_000_000);
        let mut hub = on();
        hub["interval_s"] = json!(86_400);
        let slow = rig(hub, vec![failed(1)]);
        slow.intake.poll().await;
        assert_eq!(slow.intake.next_poll_us(), 3_600_000_000);
    }

    #[tokio::test]
    async fn passes_never_overlap_even_when_two_callers_poll_at_once() {
        let rig = rig(on(), vec![printed(&json!([])), printed(&json!([]))]);
        rig.port.answer(counts());
        let (a, b) = tokio::join!(rig.intake.poll(), rig.intake.poll());
        let ran = [a, b].iter().filter(|o| matches!(o, PollOutcome::Ran(_))).count();
        assert_eq!(ran, 1, "the second caller finds the pass already started");
        assert_eq!(rig.runner.calls().len(), 2, "tasks and agents once each");
    }

    #[tokio::test]
    async fn a_refusal_of_the_import_is_a_status_and_never_a_crash() {
        for (rejection, reason) in [
            (Rejection::BadRequest("invalid_response".into()), "invalid_response"),
            (
                Rejection::BadRequest("invalid_configuration".into()),
                "invalid_configuration",
            ),
            (Rejection::BadRequest("disabled".into()), "intake_failed"),
            (Rejection::Conflict("x".into()), "intake_failed"),
        ] {
            let rig = rig(on(), vec![printed(&json!([])), printed(&json!([]))]);
            rig.port.answer(Err(SubmitError::Rejected(rejection)));
            assert_eq!(rig.intake.refresh().await["reason"], json!(reason));
        }
        let rig = rig(on(), vec![printed(&json!([])), printed(&json!([]))]);
        rig.port.answer(Err(SubmitError::Unavailable));
        assert_eq!(rig.intake.refresh().await["reason"], json!("intake_failed"));
    }

    #[tokio::test]
    async fn a_stopped_poller_starts_no_more_launchers() {
        let rig = rig(on(), vec![printed(&json!([])), printed(&json!([]))]);
        rig.intake.stop();
        // The scripted runner honours the cancel token as the real one does.
        let status = rig.intake.refresh().await;
        assert_eq!(status["reason"], json!("hub_unavailable"));
        assert!(imports(&rig.port).is_empty());
    }

    #[tokio::test]
    async fn the_only_commands_a_pass_submits_are_the_import_and_its_own_status() {
        let rig = rig(on(), vec![printed(&json!([task()])), printed(&json!([]))]);
        rig.port.answer(counts());
        rig.intake.refresh().await;
        for command in rig.port.commands() {
            assert!(
                matches!(command, SystemCmd::ImportHub { .. } | SystemCmd::PollerSetting { .. }),
                "{command:?}"
            );
        }
    }
}
