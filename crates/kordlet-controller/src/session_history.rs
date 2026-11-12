//! The session-history poller: how the catalog of past agent conversations reaches the controller
//! (`swarmhub/session_history.py`, `SessionHistory.refresh` and `poll`).
//!
//! The domain decides what an archive listing becomes (`kordlet_domain::session_history::import`: a read-only card in
//! `done`, a completed run of kind `session_history`, never a job, a message or a lease). This module is the I/O around
//! that decision, and nothing else:
//!
//! 1. It reads at most two pages of 100 rows from the private archive through [`ArchiveSource`] (the loopback reader
//!    of `private_history.rs`), starting at the stored cursor.
//! 2. It parses each row with `session_history::metadata` and submits it as `Cmd::ImportHistory` with the pairs of
//!    (harness, session) that Kordlet's own steps ran, so a session Kordlet ran itself is never imported twice.
//! 3. It stores the cursor and a status record with `Cmd::PollerSetting`. The status says `available` with the counts of
//!    the pass, or `unavailable` with a fixed reason; it never carries an answer of the archive, a path or a credential.
//!
//! **Schedule.** v1's clock thread called `poll` every tick, and `poll` ran at most one pass at a time: the first one
//! at once, the next one 3 s after a pass that left more to scan and 60 s after one that finished. The service ticks
//! every `tick_seconds` and asks [`HistoryPoller::poll`], which keeps that schedule on the controller's monotonic
//! clock. A pass never overlaps another.
//!
//! **What differs from v1, on purpose.** v1 committed a page's imports and its cursor in one transaction. Here every
//! import is one decision and the cursor follows the page, so a controller that stops in between replays the page; an
//! import of a row it already holds changes nothing (the domain compares the archive's timestamps), so the replay is
//! harmless. The cursor of a page is checked before anything of that page is submitted, which keeps v1's rule that a
//! malformed cursor leaves the page unimported. A stored cursor that is not text starts the scan over instead of failing
//! every pass until someone clears it. A refusal of one row (v1 skipped a row that raised) skips that row; a controller
//! that refuses commands altogether (a full disk, a stopped writer) ends the pass with the reason
//! `controller_unavailable`, since the archive is not at fault.
//!
//! Recording the paths a worker reports on register and heartbeat is part of those commands' decisions
//! (`kordlet_domain::session_history::record_paths_partial`), so it has no part here.

use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::entities::run::{V1Entity, truthy};
use kordlet_domain::entities::step::Step;
use kordlet_domain::projects::support::v1_timestamp;
use kordlet_domain::session_history::{known_execution_sessions, metadata};
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_net::LiveGrant;
use kordlet_types::{BoxFut, Clock, IndexArg};
use serde_json::{Value, json};

use crate::private_history::{ArchiveSource, Connector, ListQuery, default_connector};
use crate::startup::{Handle, ServiceDeps, ServiceHandle};
use crate::writer_loop::SubmitError;

pub use kordlet_domain::session_history::STATUS_KEY;

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = "session_history";
/// v1's `session_history:cursor`.
pub const CURSOR_KEY: &str = "session_history:cursor";
/// Rows per page (`refresh`).
pub const PAGE_LIMIT: usize = 100;
/// Pages per pass (`refresh`).
pub const MAX_PAGES: usize = 2;
/// The longest cursor a pass accepts back (`refresh`).
pub const MAX_CURSOR: usize = 4096;
/// Seconds before the next pass when the last one left more to scan.
pub const SCANNING_INTERVAL_S: u64 = 3;
/// Seconds before the next pass when the last one reached the end of the listing.
pub const IDLE_INTERVAL_S: u64 = 60;
/// The reason a pass records when the controller, and not the archive, did not take the rows.
pub const CONTROLLER_UNAVAILABLE: &str = "controller_unavailable";
/// The reason a pass records when the archive could not be read.
pub const ARCHIVE_UNAVAILABLE: &str = "private_archive_unavailable";

/// What a poller needs of the controller: to submit a command, to read a setting and to list the sessions Kordlet's
/// own steps ran. [`HandlePort`] is the real one; a test plants another.
pub trait ControllerPort: Send + Sync {
    /// Submits a command as the controller itself.
    fn submit_command(&self, command: Command) -> BoxFut<'_, Result<Reply, SubmitError>>;
    /// Submits a command of the `system` family as the controller itself.
    fn submit(&self, cmd: SystemCmd) -> BoxFut<'_, Result<Reply, SubmitError>> {
        self.submit_command(Command::System(cmd))
    }
    /// A journaled setting, as the poller last saw it.
    fn setting(&self, key: &str) -> Option<Value>;
    /// The (harness, session) pairs Kordlet's own steps ran, as `[provider, id]` pairs.
    fn known_sessions(&self) -> Vec<Value>;
}

/// The controller behind a [`Handle`].
#[derive(Clone)]
pub struct HandlePort(pub Handle);

/// The statuses a step can have (the domain's slow path reads the same list).
const STEP_STATUSES: [&str; 9] = [
    "queued",
    "running",
    "succeeded",
    "failed",
    "blocked",
    "cancelled",
    "lost",
    "parked",
    "superseded",
];

impl ControllerPort for HandlePort {
    fn submit_command(&self, command: Command) -> BoxFut<'_, Result<Reply, SubmitError>> {
        self.0.submit_detailed(Submission::new(command, Actor::system()))
    }

    fn setting(&self, key: &str) -> Option<Value> {
        self.0.live().setting(key)
    }

    fn known_sessions(&self) -> Vec<Value> {
        let live = self.0.live();
        let mut steps: Vec<Step> = Vec::new();
        for status in STEP_STATUSES {
            for doc in live.query("step_status", &[IndexArg::from(status)]) {
                if let Some(step) = Step::from_doc(&doc) {
                    steps.push(step);
                }
            }
        }
        known_execution_sessions(steps.iter())
            .into_iter()
            .map(|(provider, id)| json!([provider, id]))
            .collect()
    }
}

/// How one call of [`HistoryPoller::poll`] ended.
#[derive(Debug, Clone, PartialEq)]
pub enum PollOutcome {
    /// History is not enabled: nothing was read or written.
    Disabled,
    /// The next pass is not due yet.
    NotDue,
    /// A pass ran; this is the status it recorded.
    Ran(Value),
}

/// Why a pass could not finish.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The archive could not be read, or answered something unusable.
    Archive,
    /// The controller did not take a command.
    Controller,
}

/// The poller.
pub struct HistoryPoller {
    port: Arc<dyn ControllerPort>,
    clock: Arc<dyn Clock>,
    grant: LiveGrant,
    section: Value,
    connector: Connector,
    source: Mutex<Option<Arc<dyn ArchiveSource>>>,
    /// The monotonic time, in microseconds, before which no pass starts.
    next_poll_us: AtomicU64,
}

impl HistoryPoller {
    /// A poller of the configuration's `session_history` section, reading the real archive.
    pub fn new(port: Arc<dyn ControllerPort>, clock: Arc<dyn Clock>, grant: LiveGrant, section: Value) -> Self {
        HistoryPoller {
            port,
            clock,
            grant,
            section,
            connector: default_connector(),
            source: Mutex::new(None),
            next_poll_us: AtomicU64::new(0),
        }
    }

    /// A poller that reads from `source`, for a test.
    pub fn with_source(mut self, source: Arc<dyn ArchiveSource>) -> Self {
        self.source = Mutex::new(Some(source));
        self
    }

    /// A poller that builds its source with `connector`, for a test.
    pub fn with_connector(mut self, connector: Connector) -> Self {
        self.connector = connector;
        self
    }

    /// Whether the section turns history on (`enabled is True`).
    pub fn enabled(&self) -> bool {
        self.section.get("enabled") == Some(&Value::Bool(true))
    }

    /// Lets the next pass start now (v1's `importer.next_poll = 0` after a catalog import or a directory mapping).
    pub fn wake(&self) {
        self.next_poll_us.store(0, Ordering::SeqCst);
    }

    /// The monotonic time before which no pass starts, in microseconds.
    pub fn next_poll_us(&self) -> u64 {
        self.next_poll_us.load(Ordering::SeqCst)
    }

    /// v1's `SessionHistory.poll`: runs a pass when one is due. The caller awaits it, so two passes never overlap.
    pub async fn poll(&self) -> PollOutcome {
        if !self.enabled() {
            return PollOutcome::Disabled;
        }
        let now = self.clock.monotonic_us();
        if now < self.next_poll_us() {
            return PollOutcome::NotDue;
        }
        let status = self.refresh().await;
        let wait = if status.get("scanning") == Some(&Value::Bool(true)) {
            SCANNING_INTERVAL_S
        } else {
            IDLE_INTERVAL_S
        };
        self.next_poll_us
            .store(self.clock.monotonic_us() + wait * 1_000_000, Ordering::SeqCst);
        PollOutcome::Ran(status)
    }

    fn source(&self) -> Result<Arc<dyn ArchiveSource>, Failure> {
        let mut slot = self.source.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(source) = slot.as_ref() {
            return Ok(source.clone());
        }
        // The credential file may not exist yet; the next pass asks again.
        let source = (self.connector)(&self.grant, &self.section).map_err(|_| Failure::Archive)?;
        *slot = Some(source.clone());
        Ok(source)
    }

    /// v1's `SessionHistory.refresh`: one pass, and the status it recorded.
    pub async fn refresh(&self) -> Value {
        if !self.enabled() {
            return json!({"availability": "disabled"});
        }
        let mut status = match self.scan().await {
            Ok(status) => status,
            Err(failure) => {
                let reason = match failure {
                    Failure::Archive => ARCHIVE_UNAVAILABLE,
                    Failure::Controller => CONTROLLER_UNAVAILABLE,
                };
                json!({"availability": "unavailable", "reason": reason,
                    "observed_at": v1_timestamp(self.clock.now())})
            }
        };
        let previous = self.port.setting(STATUS_KEY).unwrap_or_else(|| json!({}));
        if status.get("last_success_at").is_none()
            && let Some(last) = previous.get("last_success_at").filter(|v| truthy(v))
        {
            status["last_success_at"] = last.clone();
        }
        if let Err(error) = self
            .port
            .submit(SystemCmd::PollerSetting {
                key: STATUS_KEY.to_string(),
                data: status.clone(),
            })
            .await
        {
            tracing::warn!(%error, "the session-history status could not be recorded");
        }
        status
    }

    async fn scan(&self) -> Result<Value, Failure> {
        let source = self.source()?;
        let stored = self.port.setting(CURSOR_KEY);
        let mut cursor = stored.as_ref().and_then(Value::as_str).map(str::to_string);
        let (mut imported, mut observed, mut unmatched) = (0_i64, 0_i64, 0_i64);
        let mut more = false;
        for _ in 0..MAX_PAGES {
            let query = ListQuery {
                cursor: cursor.clone(),
                limit: PAGE_LIMIT,
                ..ListQuery::default()
            };
            let page = source.list_page(&self.grant, query).await.map_err(|error| {
                tracing::debug!(reason = error.reason, "the private archive could not be listed");
                Failure::Archive
            })?;
            if page.items.len() > PAGE_LIMIT
                || page
                    .next_cursor
                    .as_ref()
                    .is_some_and(|c| !(1..=MAX_CURSOR).contains(&c.chars().count()))
            {
                return Err(Failure::Archive);
            }
            let known = self.port.known_sessions();
            for item in &page.items {
                let Some(meta) = metadata(item) else { continue };
                let Ok(meta) = serde_json::to_value(&meta) else {
                    continue;
                };
                let body = json!({"meta": meta, "known_sessions": known});
                let Some(body) = body.as_object().cloned() else {
                    continue;
                };
                match self.port.submit(SystemCmd::ImportHistory { body }).await {
                    Ok(Reply::V1(answer)) => {
                        if answer.get("matched") == Some(&Value::Bool(true)) {
                            observed += 1;
                            imported += i64::from(answer.get("imported") == Some(&Value::Bool(true)));
                        } else {
                            unmatched += 1;
                        }
                    }
                    Ok(_) => {}
                    Err(SubmitError::Rejected(_)) => continue,
                    Err(error) => {
                        tracing::warn!(%error, "the controller did not take a history row");
                        return Err(Failure::Controller);
                    }
                }
            }
            let next = page.next_cursor;
            if next != cursor {
                let data = next.as_ref().map_or(Value::Null, |c| Value::String(c.clone()));
                if let Err(error) = self
                    .port
                    .submit(SystemCmd::PollerSetting {
                        key: CURSOR_KEY.to_string(),
                        data,
                    })
                    .await
                {
                    tracing::warn!(%error, "the session-history cursor could not be recorded");
                    return Err(Failure::Controller);
                }
            }
            cursor = next;
            more = cursor.is_some();
            if !more {
                break;
            }
        }
        Ok(
            json!({"availability": "available", "last_success_at": v1_timestamp(self.clock.now()),
            "imported": imported, "observed": observed, "unmatched": unmatched, "scanning": more}),
        )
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
/// It runs when the configuration's `session_history` section says `enabled: true`. The poller is the service's shared
/// state (`Handle::service_state(SERVICE)`).
pub fn service(deps: &ServiceDeps) -> Option<ServiceHandle> {
    let section = deps
        .config
        .domain
        .get("session_history")
        .cloned()
        .unwrap_or(Value::Null);
    let poller = Arc::new(HistoryPoller::new(
        Arc::new(HandlePort(deps.handle.clone())),
        deps.clock.clone(),
        deps.grant.clone(),
        section,
    ));
    if !poller.enabled() {
        return None;
    }
    let tick = Duration::from_secs(deps.config.domain.tick_seconds.max(1) as u64);
    let running = poller.clone();
    let task = tokio::spawn(async move {
        loop {
            running.poll().await;
            tokio::time::sleep(tick).await;
        }
    });
    let state: Arc<dyn Any + Send + Sync> = poller;
    Some(ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
    })
}

#[cfg(test)]
pub(crate) mod fakes {
    //! A controller that records what a poller submits and answers from a script.

    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Mutex;

    use super::*;

    /// A scripted controller port.
    #[derive(Default)]
    pub struct FakePort {
        pub settings: Mutex<BTreeMap<String, Value>>,
        pub submitted: Mutex<Vec<SystemCmd>>,
        /// Every command of another family, in order.
        pub others: Mutex<Vec<Command>>,
        /// The answers of `ImportHistory` and `ImportHub`, in order; `Reply::Empty` once it runs out.
        pub answers: Mutex<VecDeque<Result<Reply, SubmitError>>>,
        pub known: Mutex<Vec<Value>>,
    }

    impl FakePort {
        pub fn answer(&self, answer: Result<Reply, SubmitError>) {
            self.answers.lock().unwrap().push_back(answer);
        }

        pub fn commands(&self) -> Vec<SystemCmd> {
            self.submitted.lock().unwrap().clone()
        }

        pub fn setting_now(&self, key: &str) -> Option<Value> {
            self.settings.lock().unwrap().get(key).cloned()
        }
    }

    impl ControllerPort for FakePort {
        fn submit_command(&self, command: Command) -> BoxFut<'_, Result<Reply, SubmitError>> {
            let answer = match command {
                Command::System(cmd) => {
                    self.submitted.lock().unwrap().push(cmd.clone());
                    match &cmd {
                        SystemCmd::PollerSetting { key, data } => {
                            self.settings.lock().unwrap().insert(key.clone(), data.clone());
                            Ok(Reply::Empty)
                        }
                        _ => self.answers.lock().unwrap().pop_front().unwrap_or(Ok(Reply::Empty)),
                    }
                }
                other => {
                    self.others.lock().unwrap().push(other);
                    self.answers.lock().unwrap().pop_front().unwrap_or(Ok(Reply::Empty))
                }
            };
            Box::pin(async move { answer })
        }

        fn setting(&self, key: &str) -> Option<Value> {
            self.setting_now(key)
        }

        fn known_sessions(&self) -> Vec<Value> {
            self.known.lock().unwrap().clone()
        }
    }

    /// A clock that moves only when told.
    pub struct StepClock(pub std::sync::atomic::AtomicI64);

    impl StepClock {
        pub fn at(us: i64) -> Arc<StepClock> {
            Arc::new(StepClock(std::sync::atomic::AtomicI64::new(us)))
        }
        pub fn advance_s(&self, seconds: i64) {
            self.0.fetch_add(seconds * 1_000_000, Ordering::SeqCst);
        }
    }

    impl Clock for StepClock {
        fn now(&self) -> kordlet_types::TsUs {
            kordlet_types::TsUs(self.0.load(Ordering::SeqCst))
        }
        fn monotonic_us(&self) -> u64 {
            (self.0.load(Ordering::SeqCst) - T0).max(0) as u64
        }
        fn continuous_us(&self) -> u64 {
            self.monotonic_us()
        }
    }

    /// 2026-01-01T00:00:00Z.
    pub const T0: i64 = 1_767_225_600_000_000;
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use kordlet_domain::Rejection;
    use kordlet_net::LiveGrant;

    use super::fakes::{FakePort, StepClock, T0};
    use super::*;
    use crate::private_history::{HistoryError, Page};

    /// An archive that answers pages from a script and records the queries.
    struct Archive {
        pages: Mutex<VecDeque<Result<Page, HistoryError>>>,
        queries: Mutex<Vec<ListQuery>>,
    }

    impl Archive {
        fn new(pages: Vec<Result<Page, HistoryError>>) -> Arc<Archive> {
            Arc::new(Archive {
                pages: Mutex::new(pages.into()),
                queries: Mutex::new(Vec::new()),
            })
        }
    }

    impl ArchiveSource for Archive {
        fn list_page<'a>(&'a self, _g: &'a LiveGrant, query: ListQuery) -> BoxFut<'a, Result<Page, HistoryError>> {
            self.queries.lock().unwrap().push(query);
            let next = self.pages.lock().unwrap().pop_front();
            Box::pin(async move { next.unwrap_or(Err(HistoryError::unavailable())) })
        }
    }

    fn row(n: usize) -> Value {
        json!({"session_key": format!("{n:064x}"), "machine": "host-a", "provider": "codex",
            "source_session_id": format!("session-{n}"), "project": "/home/user/project",
            "updated_at": "2026-01-02T00:01:00Z", "message_count": 8, "title": "Prior discussion",
            "first_message_at": "2026-01-01T00:00:00Z", "last_message_at": "2026-01-02T00:00:00Z"})
    }

    fn page(items: Vec<Value>, next: Option<&str>) -> Page {
        Page {
            items,
            next_cursor: next.map(str::to_string),
            has_more: next.is_some(),
            total: Value::Null,
            limit: PAGE_LIMIT,
        }
    }

    fn matched(imported: bool) -> Result<Reply, SubmitError> {
        Ok(Reply::V1(json!({"matched": true, "imported": imported})))
    }

    struct Rig {
        port: Arc<FakePort>,
        clock: Arc<StepClock>,
        archive: Arc<Archive>,
        poller: HistoryPoller,
    }

    fn rig(pages: Vec<Result<Page, HistoryError>>) -> Rig {
        let port = Arc::new(FakePort::default());
        let clock = StepClock::at(T0);
        let archive = Archive::new(pages);
        let poller = HistoryPoller::new(
            port.clone(),
            clock.clone(),
            kordlet_testkit::sut::test_grant(),
            json!({"enabled": true, "token_file": "/private/reader.key"}),
        )
        .with_source(archive.clone());
        Rig {
            port,
            clock,
            archive,
            poller,
        }
    }

    fn imports(port: &FakePort) -> Vec<serde_json::Map<String, Value>> {
        port.commands()
            .into_iter()
            .filter_map(|c| match c {
                SystemCmd::ImportHistory { body } => Some(body),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_pass_submits_every_parsed_row_with_the_sessions_kordlet_ran_and_records_its_counts() {
        let rig = rig(vec![Ok(page(vec![row(1), row(2), row(3)], None))]);
        rig.port.known.lock().unwrap().push(json!(["codex", "ran-by-kordlet"]));
        rig.port.answer(matched(true));
        rig.port.answer(matched(false));
        rig.port
            .answer(Ok(Reply::V1(json!({"matched": false, "imported": false}))));
        let status = rig.poller.refresh().await;
        let sent = imports(&rig.port);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["meta"]["source_session_id"], json!("session-1"));
        assert_eq!(sent[0]["known_sessions"], json!([["codex", "ran-by-kordlet"]]));
        assert_eq!(status["availability"], json!("available"));
        assert_eq!(
            (
                status["imported"].as_i64(),
                status["observed"].as_i64(),
                status["unmatched"].as_i64()
            ),
            (Some(1), Some(2), Some(1))
        );
        assert_eq!(status["scanning"], json!(false));
        assert_eq!(status["last_success_at"], json!("2026-01-01T00:00:00+00:00"));
        assert_eq!(rig.port.setting_now(STATUS_KEY), Some(status));
    }

    #[tokio::test]
    async fn rows_that_are_not_importable_are_left_out_before_the_controller_sees_them() {
        let mut running = row(1);
        running["last_observed_turn_state"] = json!("started");
        let mut subagent = row(2);
        subagent["source_session_id"] = json!("parent:subagent:child");
        let mut own = row(3);
        own["project"] = json!("/srv/worker-state/job");
        let mut empty = row(4);
        empty["message_count"] = json!(0);
        let rig = rig(vec![Ok(page(vec![running, subagent, own, empty, row(5)], None))]);
        rig.port.answer(matched(true));
        let status = rig.poller.refresh().await;
        let sent = imports(&rig.port);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["meta"]["source_session_id"], json!("session-5"));
        assert_eq!(status["imported"], json!(1));
    }

    #[tokio::test]
    async fn the_scan_follows_the_cursor_for_two_pages_and_stores_it() {
        let rig = rig(vec![
            Ok(page(vec![row(1)], Some("page-2"))),
            Ok(page(vec![row(2)], Some("page-3"))),
            Ok(page(vec![row(3)], None)),
        ]);
        let status = rig.poller.refresh().await;
        let queries = rig.archive.queries.lock().unwrap().clone();
        assert_eq!(queries.len(), MAX_PAGES, "a pass reads two pages at most");
        assert_eq!(queries[0].cursor, None);
        assert_eq!(queries[1].cursor.as_deref(), Some("page-2"));
        assert!(queries.iter().all(|q| q.limit == PAGE_LIMIT));
        assert_eq!(status["scanning"], json!(true));
        assert_eq!(rig.port.setting_now(CURSOR_KEY), Some(json!("page-3")));
        // The next pass starts where this one stopped, and clearing the cursor at the end starts over.
        let again = rig.poller.refresh().await;
        assert_eq!(
            rig.archive.queries.lock().unwrap().last().unwrap().cursor.as_deref(),
            Some("page-3")
        );
        assert_eq!(again["scanning"], json!(false));
        assert_eq!(rig.port.setting_now(CURSOR_KEY), Some(Value::Null));
    }

    #[tokio::test]
    async fn an_unchanged_cursor_is_not_written_again() {
        let rig = rig(vec![Ok(page(vec![], None)), Ok(page(vec![], None))]);
        rig.poller.refresh().await;
        rig.poller.refresh().await;
        let cursor_writes = rig
            .port
            .commands()
            .iter()
            .filter(|c| matches!(c, SystemCmd::PollerSetting { key, .. } if key == CURSOR_KEY))
            .count();
        assert_eq!(cursor_writes, 0, "no cursor, none stored, nothing to write");
    }

    #[tokio::test]
    async fn a_cursor_that_is_not_text_starts_the_scan_over() {
        let rig = rig(vec![Ok(page(vec![], None))]);
        rig.port.settings.lock().unwrap().insert(CURSOR_KEY.into(), json!(17));
        rig.poller.refresh().await;
        assert_eq!(rig.archive.queries.lock().unwrap()[0].cursor, None);
    }

    #[tokio::test]
    async fn a_page_with_an_unusable_cursor_imports_nothing() {
        let rig = rig(vec![Ok(page(vec![row(1)], Some(&"c".repeat(MAX_CURSOR + 1))))]);
        let status = rig.poller.refresh().await;
        assert_eq!(status["availability"], json!("unavailable"));
        assert!(
            imports(&rig.port).is_empty(),
            "v1 left the page unimported with its cursor"
        );
        assert_eq!(rig.port.setting_now(CURSOR_KEY), None);
    }

    #[tokio::test]
    async fn an_archive_outage_records_a_fixed_reason_and_keeps_the_last_success() {
        let rig = rig(vec![Ok(page(vec![], None))]);
        let first = rig.poller.refresh().await;
        assert_eq!(first["availability"], json!("available"));
        rig.clock.advance_s(60);
        let failed = rig.poller.refresh().await;
        assert_eq!(failed["availability"], json!("unavailable"));
        assert_eq!(failed["reason"], json!("private_archive_unavailable"));
        assert_eq!(failed["observed_at"], json!("2026-01-01T00:01:00+00:00"));
        assert_eq!(failed["last_success_at"], first["last_success_at"]);
        assert_eq!(rig.port.setting_now(STATUS_KEY), Some(failed.clone()));
        assert!(!failed.to_string().contains("sentinel"));
    }

    #[tokio::test]
    async fn a_row_the_controller_refuses_is_skipped_and_the_rest_go_on() {
        let rig = rig(vec![Ok(page(vec![row(1), row(2)], None))]);
        rig.port.answer(Err(SubmitError::Rejected(Rejection::BadRequest(
            "Invalid history session".into(),
        ))));
        rig.port.answer(matched(true));
        let status = rig.poller.refresh().await;
        assert_eq!(imports(&rig.port).len(), 2);
        assert_eq!(status["imported"], json!(1));
        assert_eq!(status["availability"], json!("available"));
    }

    #[tokio::test]
    async fn a_controller_that_takes_no_commands_ends_the_pass_without_blaming_the_archive() {
        let rig = rig(vec![Ok(page(vec![row(1), row(2)], Some("next")))]);
        rig.port.answer(Err(SubmitError::ReadOnly {
            free: Some(0),
            floor: 1 << 30,
        }));
        let status = rig.poller.refresh().await;
        assert_eq!(
            imports(&rig.port).len(),
            1,
            "the pass stops at the first refusal of the controller"
        );
        assert_eq!(status["reason"], json!(CONTROLLER_UNAVAILABLE));
        assert_eq!(
            rig.port.setting_now(CURSOR_KEY),
            None,
            "the page was not finished, so its cursor is not stored"
        );
    }

    #[tokio::test]
    async fn the_poll_schedule_is_v1s_first_at_once_then_three_seconds_while_scanning_then_sixty() {
        let rig = rig(vec![
            Ok(page(vec![], Some("more"))),
            Ok(page(vec![], Some("more-2"))),
            Ok(page(vec![], None)),
            Ok(page(vec![], None)),
        ]);
        assert!(
            matches!(rig.poller.poll().await, PollOutcome::Ran(_)),
            "the first pass runs at once"
        );
        assert_eq!(rig.poller.poll().await, PollOutcome::NotDue);
        rig.clock.advance_s(2);
        assert_eq!(
            rig.poller.poll().await,
            PollOutcome::NotDue,
            "a pass that left more waits 3 s"
        );
        rig.clock.advance_s(1);
        assert!(matches!(rig.poller.poll().await, PollOutcome::Ran(_)));
        rig.clock.advance_s(59);
        assert_eq!(
            rig.poller.poll().await,
            PollOutcome::NotDue,
            "a finished scan waits 60 s"
        );
        rig.clock.advance_s(1);
        assert!(matches!(rig.poller.poll().await, PollOutcome::Ran(_)));
    }

    #[tokio::test]
    async fn a_disabled_poller_reads_and_writes_nothing() {
        let port = Arc::new(FakePort::default());
        let archive = Archive::new(vec![]);
        for section in [
            json!({}),
            json!({"enabled": false}),
            json!({"enabled": "true"}),
            Value::Null,
        ] {
            let poller = HistoryPoller::new(
                port.clone(),
                StepClock::at(T0),
                kordlet_testkit::sut::test_grant(),
                section,
            )
            .with_source(archive.clone());
            assert_eq!(poller.poll().await, PollOutcome::Disabled);
            assert_eq!(poller.refresh().await, json!({"availability": "disabled"}));
        }
        assert!(port.commands().is_empty());
        assert!(archive.queries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_credential_file_that_is_not_there_yet_is_asked_for_again_on_the_next_pass() {
        let port = Arc::new(FakePort::default());
        let archive = Archive::new(vec![Ok(page(vec![], None)), Ok(page(vec![], None))]);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let served = archive.clone();
        let connector: Connector = Arc::new(move |_, _| {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(HistoryError::invalid(
                    "Private history reader credential is unavailable",
                ))
            } else {
                Ok(served.clone() as Arc<dyn ArchiveSource>)
            }
        });
        let poller = HistoryPoller::new(
            port.clone(),
            StepClock::at(T0),
            kordlet_testkit::sut::test_grant(),
            json!({"enabled": true}),
        )
        .with_connector(connector);
        assert_eq!(poller.refresh().await["availability"], json!("unavailable"));
        assert_eq!(poller.refresh().await["availability"], json!("available"));
        assert_eq!(poller.refresh().await["availability"], json!("available"));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a reader that was built is kept");
    }
}
