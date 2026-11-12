//! The time ledger: where a card's wall-clock time went (`ARCHITECTURE.md` 4.13).
//!
//! Two parts live here.
//!
//! * [`spans_for`] is the one place the engine derives spans from state changes, after every `decide`. The span
//!   event family (`kordlet_types::events::span`) has no variants yet (P4-07 defines them), so it returns nothing and
//!   every decide still calls it exactly once.
//! * [`LedgerIndex`] folds the history of a v1 database, as the importer journals it, into a gapless ledger per card
//!   ([`LedgerIndex::card`]). It is what `GET /api/v2/time` serves in sidecar mode. It is pure: events arrive as
//!   arguments and the answer is a function of them.
//!
//! # What v1 history can say
//!
//! v1 records no `ready_at` and no spans, only events (`run.created`, `job.queued`, `job.started`, `job.succeeded`,
//! `recovery.<action>`, `publication.waiting`, `approval.requested`, `run.<status>`, ...). A card's timeline starts at
//! its creation and ends when the card is finished or deleted (or now, while it is open). At every instant exactly one
//! span is open, chosen by precedence from what the events say is going on:
//!
//! | Precedence | Span kind | When |
//! |---|---|---|
//! | 1 | `executing.agent` | a plan, implement, review or brainstorm step is running |
//! | 2 | `executing.command` | a test or deploy step is running |
//! | 3 | `recovering` | a `recovery.<action>` decision is open: from it until the next step starts |
//! | 4 | `landing` | a merge step is queued or running |
//! | 5 | `queued` | a step is queued, or the card has not had a run yet (see below) |
//! | 6 | `waiting.external` | a publication poll is waiting for the forge |
//! | 7 | `waiting.owner` | the run stopped (blocked, failed, cancelled), a deploy approval is pending, or a run that is open has had nothing to do for longer than the autopilot throttle |
//! | 8 | `controller` | a run is open and nothing runs, for at most the autopilot throttle |
//!
//! `unattributed` is never produced: the table is total, so a card's spans are gapless and sum to its wall-clock by
//! construction (a test checks it on arbitrary event sequences).
//!
//! **Queue from creation.** v1 has no `ready_at`, so until a card's first run is created its time is `queued` with the
//! cause `from_creation`: queue wait is measured from the card's creation, the only instant v1 recorded. The answer
//! says so (`queue_basis`). The v2 controller records the real instant (P4-07).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kordlet_types::events::span::SpanEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, NewEvent, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::Submission;
use crate::view::View;

/// Spans that opened or closed between two views. Deciders never write spans; `decide` calls this once.
///
/// Inert until P4-07 defines the span events: the family has no variants, so there is nothing to write. The
/// imported-history ledger ([`LedgerIndex`]) does not go through it.
pub fn spans_for(before: &dyn View, after: &dyn View, events: &[NewEvent], now: TsUs) -> Vec<NewEvent> {
    let _ = (before, after, events, now);
    Vec::new()
}

/// Registration point: folds one event of the `SpanEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SpanEvent) {
    let _ = doc;
    match *event {}
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// The longest an open run may have nothing queued or running and still be the controller's own overhead. v1's
/// autopilot looks at each card at most every 30 seconds (`swarmhub/board.py:779-808`); a longer idle stretch is a
/// gate waiting for the owner.
pub const IDLE_CONTROLLER_US: i64 = 30 * TsUs::SECOND;

/// The cause of the queue time before a card's first run.
pub const FROM_CREATION: &str = "from_creation";

/// The kind of a span (`ARCHITECTURE.md` 4.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpanKind {
    ExecutingAgent,
    ExecutingCommand,
    Setup,
    Queued,
    Landing,
    Recovering,
    WaitingExternal,
    WaitingOwner,
    Controller,
    Unattributed,
}

impl SpanKind {
    /// Every kind, in the order of the architecture's table.
    pub const ALL: [SpanKind; 10] = [
        SpanKind::ExecutingAgent,
        SpanKind::ExecutingCommand,
        SpanKind::Setup,
        SpanKind::Queued,
        SpanKind::Landing,
        SpanKind::Recovering,
        SpanKind::WaitingExternal,
        SpanKind::WaitingOwner,
        SpanKind::Controller,
        SpanKind::Unattributed,
    ];

    /// The name on the wire, for example `executing.agent`.
    pub const fn as_str(self) -> &'static str {
        match self {
            SpanKind::ExecutingAgent => "executing.agent",
            SpanKind::ExecutingCommand => "executing.command",
            SpanKind::Setup => "setup",
            SpanKind::Queued => "queued",
            SpanKind::Landing => "landing",
            SpanKind::Recovering => "recovering",
            SpanKind::WaitingExternal => "waiting.external",
            SpanKind::WaitingOwner => "waiting.owner",
            SpanKind::Controller => "controller",
            SpanKind::Unattributed => "unattributed",
        }
    }
}

/// One interval of a card's time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub kind: SpanKind,
    /// Why: a stage and machine, a recovery action, a stop reason; short and without free text.
    pub cause: String,
    pub start: TsUs,
    pub end: TsUs,
}

impl Span {
    /// Length in microseconds.
    pub fn micros(&self) -> i64 {
        self.end.since(self.start)
    }
}

/// What the ledger needs to know about a card that its events do not say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardFacts {
    pub card_id: String,
    /// The card's runs, the current one and `run_history`.
    pub run_ids: Vec<String>,
    /// When the card was created.
    pub created: TsUs,
    /// When the card finished or was deleted, if it did.
    pub ended: Option<TsUs>,
}

/// A card's ledger: gapless spans from `start` to `end`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardLedger {
    pub card_id: String,
    pub start: TsUs,
    pub end: TsUs,
    /// Whether the card is still open (`end` is then the time of the question).
    pub open: bool,
    pub spans: Vec<Span>,
}

impl CardLedger {
    /// Wall-clock microseconds from `start` to `end`.
    pub fn wall_us(&self) -> i64 {
        self.end.since(self.start)
    }

    /// Microseconds per span kind; kinds with no time are absent.
    pub fn totals(&self) -> BTreeMap<SpanKind, i64> {
        let mut totals = BTreeMap::new();
        for span in &self.spans {
            *totals.entry(span.kind).or_insert(0) += span.micros();
        }
        totals
    }

    /// The spans cut to `[from, to)`; spans outside it are dropped.
    pub fn clipped(&self, from: TsUs, to: TsUs) -> Vec<Span> {
        self.spans
            .iter()
            .filter_map(|s| {
                let start = s.start.max(from);
                let end = s.end.min(to);
                (end > start).then(|| Span {
                    kind: s.kind,
                    cause: s.cause.clone(),
                    start,
                    end,
                })
            })
            .collect()
    }
}

/// What one v1 event says about a card's progress, reduced to what the ledger reads.
#[derive(Debug, Clone, PartialEq)]
enum Fact {
    RunOpened,
    RunEnded(String),
    RunReopened,
    JobQueued {
        job: String,
        stage: String,
    },
    JobStarted {
        job: String,
        stage: String,
        machine: String,
    },
    JobEnded {
        job: String,
    },
    JobRequeued {
        job: String,
    },
    RecoveryOpened(String),
    ExternalWait(String),
    ExternalWaitOver,
    OwnerWait(String),
    OwnerWaitOver,
    CardEnded,
}

#[derive(Debug, Clone, PartialEq)]
struct Rec {
    ts: TsUs,
    seq: i64,
    run: String,
    fact: Fact,
}

/// Median and 90th percentile of how long a stage's succeeded steps ran.
#[derive(Debug, Clone, PartialEq)]
pub struct StageEstimate {
    pub count: usize,
    pub median_s: f64,
    pub p90_s: f64,
}

/// How many durations per stage the index keeps for estimates.
const KEEP_DURATIONS: usize = 200;

/// The facts of every run and card, folded from v1 events in sequence order.
#[derive(Debug, Default, Clone)]
pub struct LedgerIndex {
    by_run: HashMap<String, Vec<Rec>>,
    by_card: HashMap<String, Vec<Rec>>,
    /// The highest journal sequence ingested.
    pub last_seq: i64,
    started: HashMap<String, (TsUs, String)>,
    durations: HashMap<String, Vec<i64>>,
}

fn text<'v>(data: &'v Map<String, Value>, key: &str) -> Option<&'v str> {
    data.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

impl LedgerIndex {
    /// An empty index.
    pub fn new() -> LedgerIndex {
        LedgerIndex::default()
    }

    /// Reads one journal envelope. Envelopes that are not v1-visible events, and v1 kinds the ledger does not read,
    /// only move [`LedgerIndex::last_seq`]. A redacted payload carries no facts.
    pub fn ingest_envelope(&mut self, e: &Envelope) {
        if e.seq <= self.last_seq {
            return;
        }
        self.last_seq = e.seq;
        let Some(object) = e.payload.as_object() else { return };
        if e.v1_cursor.is_none() {
            return;
        }
        let run = object.get("run_id").and_then(Value::as_str);
        let empty = Map::new();
        let data = object.get("data").and_then(Value::as_object).unwrap_or(&empty);
        self.ingest(e.ts, e.seq, &e.kind, run, data);
    }

    /// Reads one v1 event: its time, sequence, kind, run and data.
    pub fn ingest(&mut self, ts: TsUs, seq: i64, kind: &str, run: Option<&str>, data: &Map<String, Value>) {
        self.last_seq = self.last_seq.max(seq);
        let job = text(data, "job_id").map(str::to_string);
        let stage = text(data, "stage").map(str::to_string);
        let in_run = |fact: Fact| run.map(|r| (r.to_string(), fact));
        // Answer jobs (a follow-up question on a finished task) are not card work.
        if stage.as_deref() == Some("answer") {
            return;
        }
        let pair = match kind {
            "run.created" => in_run(Fact::RunOpened),
            "run.completed" | "run.failed" | "run.blocked" | "run.cancelled" => {
                in_run(Fact::RunEnded(kind.trim_start_matches("run.").to_string()))
            }
            "run.retry_requested" | "run.repair_requested" => in_run(Fact::RunReopened),
            "job.queued" => job.zip(run).map(|(job, run)| {
                (
                    run.to_string(),
                    Fact::JobQueued {
                        job,
                        stage: stage.clone().unwrap_or_default(),
                    },
                )
            }),
            "job.started" => job.zip(run).map(|(job, run)| {
                let machine = text(data, "machine").unwrap_or_default().to_string();
                self.started
                    .insert(job.clone(), (ts, stage.clone().unwrap_or_default()));
                (
                    run.to_string(),
                    Fact::JobStarted {
                        job,
                        stage: stage.clone().unwrap_or_default(),
                        machine,
                    },
                )
            }),
            "job.succeeded" | "job.failed" | "job.blocked" | "job.dispatch_blocked" | "job.cancel_acknowledged" => {
                if let Some(job) = &job
                    && kind == "job.succeeded"
                    && let Some((begin, stage)) = self.started.get(job)
                {
                    let seconds = ts.since(*begin);
                    let list = self.durations.entry(stage.clone()).or_default();
                    list.push(seconds);
                    if list.len() > KEEP_DURATIONS {
                        list.remove(0);
                    }
                }
                job.zip(run).map(|(job, run)| (run.to_string(), Fact::JobEnded { job }))
            }
            "job.publication_pending" => {
                if let (Some(job), Some(run)) = (job, run) {
                    self.push_run(run, ts, seq, Fact::JobEnded { job });
                    self.push_run(run, ts, seq, Fact::ExternalWait("pr_checks".into()));
                }
                None
            }
            "job.lease_expired" => {
                if let (Some(job), Some(run)) = (job, run) {
                    self.push_run(run, ts, seq, Fact::JobEnded { job });
                    self.push_run(run, ts, seq, Fact::RecoveryOpened("lease_expired".into()));
                }
                None
            }
            "job.failover_queued" => job
                .zip(run)
                .map(|(job, run)| (run.to_string(), Fact::JobRequeued { job })),
            "publication.waiting" => in_run(Fact::ExternalWait("pr_checks".into())),
            "publication.wait_stopped" | "publication.reconciled" | "publication.reconciliation_required" => {
                in_run(Fact::ExternalWaitOver)
            }
            "approval.requested" => in_run(Fact::OwnerWait("approval".into())),
            "approval.approved" | "approval.rejected" => in_run(Fact::OwnerWaitOver),
            "card.completed" => {
                if let Some(card) = text(data, "card_id") {
                    self.by_card.entry(card.to_string()).or_default().push(Rec {
                        ts,
                        seq,
                        run: String::new(),
                        fact: Fact::CardEnded,
                    });
                }
                None
            }
            "card.deleted" => {
                if let Some(card) = text(data, "card_id") {
                    self.by_card.entry(card.to_string()).or_default().push(Rec {
                        ts,
                        seq,
                        run: String::new(),
                        fact: Fact::CardEnded,
                    });
                }
                None
            }
            other => match other.strip_prefix("recovery.") {
                Some(action @ ("wait" | "retry" | "failover" | "repair" | "replan")) => {
                    in_run(Fact::RecoveryOpened(action.to_string()))
                }
                _ => None,
            },
        };
        if let Some((run, fact)) = pair {
            self.push_run(&run, ts, seq, fact);
        }
    }

    fn push_run(&mut self, run: &str, ts: TsUs, seq: i64, fact: Fact) {
        self.by_run.entry(run.to_string()).or_default().push(Rec {
            ts,
            seq,
            run: run.to_string(),
            fact,
        });
    }

    /// The facts of a card's runs and its own card-level facts, in time order.
    fn facts(&self, card: &CardFacts) -> Vec<&Rec> {
        let mut out: Vec<&Rec> = Vec::new();
        for run in &card.run_ids {
            if let Some(list) = self.by_run.get(run) {
                out.extend(list.iter());
            }
        }
        if let Some(list) = self.by_card.get(&card.card_id) {
            out.extend(list.iter());
        }
        out.sort_by_key(|r| (r.ts, r.seq));
        out
    }

    /// When a card's own events say it finished or was deleted (the first such event), if any.
    pub fn card_ended(&self, card_id: &str) -> Option<TsUs> {
        self.by_card
            .get(card_id)
            .and_then(|list| list.iter().map(|r| r.ts).min())
    }

    /// The card's ledger: gapless spans from its creation to its end, or to `now` while it is open.
    pub fn card(&self, card: &CardFacts, now: TsUs) -> CardLedger {
        let start = card.created;
        let ended = card.ended.or_else(|| self.card_ended(&card.card_id));
        let (end, open) = match ended {
            Some(end) => (end.max(start), false),
            None => (now.max(start), true),
        };
        let facts = self.facts(card);
        let mut state = State::default();
        let mut raw: Vec<Span> = Vec::new();
        let mut cursor = start;
        let push = |raw: &mut Vec<Span>, from: TsUs, to: TsUs, class: Class| {
            if to <= from {
                return;
            }
            let (kind, cause) = class.resolve(to.since(from));
            if let Some(last) = raw.last_mut()
                && last.kind == kind
                && last.cause == cause
                && last.end == from
            {
                last.end = to;
                return;
            }
            raw.push(Span {
                kind,
                cause,
                start: from,
                end: to,
            });
        };
        for rec in facts {
            if rec.ts > end {
                break;
            }
            if rec.ts > cursor {
                push(&mut raw, cursor, rec.ts, state.class());
                cursor = rec.ts;
            }
            state.apply(rec);
        }
        push(&mut raw, cursor, end, state.class());
        CardLedger {
            card_id: card.card_id.clone(),
            start,
            end,
            open,
            spans: raw,
        }
    }

    /// Median and 90th percentile run time of succeeded steps per stage, from the history folded so far.
    pub fn estimates(&self) -> BTreeMap<String, StageEstimate> {
        let mut out = BTreeMap::new();
        for (stage, list) in &self.durations {
            if stage.is_empty() || list.is_empty() {
                continue;
            }
            let mut sorted = list.clone();
            sorted.sort_unstable();
            let at = |q: f64| {
                let index = ((sorted.len() as f64 - 1.0) * q).round() as usize;
                sorted[index.min(sorted.len() - 1)] as f64 / TsUs::SECOND as f64
            };
            out.insert(
                stage.clone(),
                StageEstimate {
                    count: sorted.len(),
                    median_s: at(0.5),
                    p90_s: at(0.9),
                },
            );
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
struct JobState {
    stage: String,
    machine: String,
    running: bool,
}

#[derive(Debug, Default)]
struct State {
    jobs: BTreeMap<String, JobState>,
    open_runs: BTreeSet<String>,
    ever_run: bool,
    last_status: Option<String>,
    recovering: Option<String>,
    external: Option<String>,
    owner: Option<String>,
}

/// What the state means, before the length of the interval is known.
enum Class {
    Span(SpanKind, String),
    /// A run is open and nothing queued or running: the controller's overhead if short, a gate if long.
    Idle,
}

impl Class {
    fn resolve(self, length_us: i64) -> (SpanKind, String) {
        match self {
            Class::Span(kind, cause) => (kind, cause),
            Class::Idle if length_us <= IDLE_CONTROLLER_US => (SpanKind::Controller, "dispatch".to_string()),
            Class::Idle => (SpanKind::WaitingOwner, "lane_gate".to_string()),
        }
    }
}

fn is_command_stage(stage: &str) -> bool {
    matches!(stage, "test" | "deploy")
}

impl State {
    fn apply(&mut self, rec: &Rec) {
        match &rec.fact {
            Fact::RunOpened => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.last_status = None;
            }
            Fact::RunReopened => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.last_status = None;
                self.owner = None;
            }
            Fact::RunEnded(status) => {
                self.open_runs.remove(&rec.run);
                self.ever_run = true;
                self.last_status = Some(status.clone());
                self.recovering = None;
                self.external = None;
                // v1 cancels what is still queued when a run ends; a running step reports its own end.
                self.jobs.retain(|_, job| job.running);
            }
            Fact::JobQueued { job, stage } => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.jobs.insert(
                    job.clone(),
                    JobState {
                        stage: stage.clone(),
                        machine: String::new(),
                        running: false,
                    },
                );
            }
            Fact::JobStarted { job, stage, machine } => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.recovering = None;
                self.external = None;
                self.jobs.insert(
                    job.clone(),
                    JobState {
                        stage: stage.clone(),
                        machine: machine.clone(),
                        running: true,
                    },
                );
            }
            Fact::JobEnded { job } => {
                self.jobs.remove(job);
            }
            Fact::JobRequeued { job } => {
                if let Some(state) = self.jobs.get_mut(job) {
                    state.running = false;
                } else {
                    self.jobs.insert(
                        job.clone(),
                        JobState {
                            stage: String::new(),
                            machine: String::new(),
                            running: false,
                        },
                    );
                }
            }
            Fact::RecoveryOpened(action) => self.recovering = Some(action.clone()),
            Fact::ExternalWait(cause) => self.external = Some(cause.clone()),
            Fact::ExternalWaitOver => self.external = None,
            Fact::OwnerWait(cause) => self.owner = Some(cause.clone()),
            Fact::OwnerWaitOver => self.owner = None,
            Fact::CardEnded => {}
        }
    }

    fn class(&self) -> Class {
        let running = |agent: bool| {
            self.jobs
                .values()
                .find(|j| j.running && j.stage != "merge" && is_command_stage(&j.stage) != agent)
        };
        if let Some(job) = running(true) {
            return Class::Span(SpanKind::ExecutingAgent, stage_at(job));
        }
        if let Some(job) = running(false) {
            return Class::Span(SpanKind::ExecutingCommand, stage_at(job));
        }
        if let Some(action) = &self.recovering {
            return Class::Span(SpanKind::Recovering, action.clone());
        }
        if let Some(job) = self.jobs.values().find(|j| j.stage == "merge") {
            let cause = if job.running { "integrating" } else { "waiting_turn" };
            return Class::Span(SpanKind::Landing, cause.to_string());
        }
        if !self.jobs.is_empty() {
            return Class::Span(SpanKind::Queued, "no_slot".to_string());
        }
        if !self.ever_run {
            return Class::Span(SpanKind::Queued, FROM_CREATION.to_string());
        }
        if let Some(cause) = &self.external {
            return Class::Span(SpanKind::WaitingExternal, cause.clone());
        }
        if let Some(cause) = &self.owner {
            return Class::Span(SpanKind::WaitingOwner, cause.clone());
        }
        if self.open_runs.is_empty() {
            let cause = match self.last_status.as_deref() {
                Some("completed") => "review",
                Some("blocked") => "blocked",
                Some("failed") => "failed",
                Some("cancelled") => "backlog",
                _ => "backlog",
            };
            return Class::Span(SpanKind::WaitingOwner, cause.to_string());
        }
        Class::Idle
    }
}

fn stage_at(job: &JobState) -> String {
    if job.machine.is_empty() {
        job.stage.clone()
    } else {
        format!("{}@{}", job.stage, job.machine)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    const T0: i64 = 1_800_000_000 * TsUs::SECOND;

    fn at(seconds: i64) -> TsUs {
        TsUs(T0 + seconds * TsUs::SECOND)
    }

    fn data(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    struct Feed {
        index: LedgerIndex,
        seq: i64,
    }

    impl Feed {
        fn new() -> Feed {
            Feed {
                index: LedgerIndex::new(),
                seq: 0,
            }
        }

        fn event(&mut self, seconds: i64, kind: &str, run: Option<&str>, body: Value) {
            self.seq += 1;
            self.index.ingest(at(seconds), self.seq, kind, run, &data(body));
        }
    }

    fn facts(created: i64, runs: &[&str]) -> CardFacts {
        CardFacts {
            card_id: "card-1".into(),
            run_ids: runs.iter().map(|r| r.to_string()).collect(),
            created: at(created),
            ended: None,
        }
    }

    fn kinds(ledger: &CardLedger) -> Vec<(&'static str, String, i64)> {
        ledger
            .spans
            .iter()
            .map(|s| (s.kind.as_str(), s.cause.clone(), s.micros() / TsUs::SECOND))
            .collect()
    }

    fn pipeline() -> Feed {
        let mut feed = Feed::new();
        feed.event(100, "run.created", Some("run-1"), json!({}));
        feed.event(
            100,
            "job.queued",
            Some("run-1"),
            json!({"job_id": "j1", "stage": "plan"}),
        );
        feed.event(
            110,
            "job.started",
            Some("run-1"),
            json!({"job_id": "j1", "stage": "plan", "machine": "host-a"}),
        );
        feed.event(
            200,
            "job.succeeded",
            Some("run-1"),
            json!({"job_id": "j1", "stage": "plan"}),
        );
        feed.event(
            201,
            "job.queued",
            Some("run-1"),
            json!({"job_id": "j2", "stage": "implement"}),
        );
        feed.event(
            260,
            "job.started",
            Some("run-1"),
            json!({"job_id": "j2", "stage": "implement", "machine": "host-a"}),
        );
        feed.event(
            1000,
            "job.succeeded",
            Some("run-1"),
            json!({"job_id": "j2", "stage": "implement"}),
        );
        feed.event(1010, "run.completed", Some("run-1"), json!({}));
        feed
    }

    #[test]
    fn a_card_that_never_ran_is_queued_from_its_creation() {
        let feed = Feed::new();
        let ledger = feed.index.card(&facts(0, &[]), at(500));
        assert_eq!(kinds(&ledger), [("queued", FROM_CREATION.to_string(), 500)]);
        assert!(ledger.open);
        assert_eq!(ledger.wall_us(), 500 * TsUs::SECOND);
    }

    #[test]
    fn a_pipeline_is_split_by_what_ran_and_sums_to_the_wall_clock() {
        let feed = pipeline();
        let ledger = feed.index.card(&facts(0, &["run-1"]), at(1100));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", FROM_CREATION.to_string(), 100),
                ("queued", "no_slot".to_string(), 10),
                ("executing.agent", "plan@host-a".to_string(), 90),
                ("controller", "dispatch".to_string(), 1),
                ("queued", "no_slot".to_string(), 59),
                ("executing.agent", "implement@host-a".to_string(), 740),
                ("controller", "dispatch".to_string(), 10),
                ("waiting.owner", "review".to_string(), 90),
            ]
        );
        let sum: i64 = ledger.spans.iter().map(Span::micros).sum();
        assert_eq!(sum, ledger.wall_us());
        assert_eq!(ledger.totals()[&SpanKind::ExecutingAgent], 830 * TsUs::SECOND);
    }

    #[test]
    fn a_finished_card_ends_where_its_events_say() {
        let mut feed = pipeline();
        feed.event(1020, "card.completed", Some("run-1"), json!({"card_id": "card-1"}));
        let ledger = feed.index.card(&facts(0, &["run-1"]), at(9999));
        assert!(!ledger.open);
        assert_eq!(ledger.end, at(1020));
        assert_eq!(ledger.wall_us(), 1020 * TsUs::SECOND);
        // The card document can state the end too, and it wins.
        let mut with_doc = facts(0, &["run-1"]);
        with_doc.ended = Some(at(1015));
        assert_eq!(feed.index.card(&with_doc, at(9999)).end, at(1015));
    }

    #[test]
    fn command_stages_and_the_merge_have_their_own_kinds() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(0, "job.queued", Some("r"), json!({"job_id": "t", "stage": "test"}));
        feed.event(
            5,
            "job.started",
            Some("r"),
            json!({"job_id": "t", "stage": "test", "machine": "host-a"}),
        );
        feed.event(65, "job.succeeded", Some("r"), json!({"job_id": "t", "stage": "test"}));
        feed.event(65, "job.queued", Some("r"), json!({"job_id": "m", "stage": "merge"}));
        feed.event(
            70,
            "job.started",
            Some("r"),
            json!({"job_id": "m", "stage": "merge", "machine": "host-a"}),
        );
        feed.event(
            80,
            "job.publication_pending",
            Some("r"),
            json!({"job_id": "m", "stage": "merge"}),
        );
        feed.event(200, "run.completed", Some("r"), json!({}));
        let mut card = facts(0, &["r"]);
        card.ended = Some(at(210));
        let ledger = feed.index.card(&card, at(300));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", "no_slot".to_string(), 5),
                ("executing.command", "test@host-a".to_string(), 60),
                ("landing", "waiting_turn".to_string(), 5),
                ("landing", "integrating".to_string(), 10),
                ("waiting.external", "pr_checks".to_string(), 120),
                ("waiting.owner", "review".to_string(), 10),
            ]
        );
    }

    #[test]
    fn recovery_outranks_queueing_until_the_next_step_starts() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(0, "job.queued", Some("r"), json!({"job_id": "a", "stage": "implement"}));
        feed.event(
            1,
            "job.started",
            Some("r"),
            json!({"job_id": "a", "stage": "implement", "machine": "host-a"}),
        );
        feed.event(
            50,
            "job.failed",
            Some("r"),
            json!({"job_id": "a", "stage": "implement"}),
        );
        feed.event(50, "recovery.retry", Some("r"), json!({"job_id": "a"}));
        feed.event(
            50,
            "job.queued",
            Some("r"),
            json!({"job_id": "b", "stage": "implement"}),
        );
        feed.event(
            80,
            "job.started",
            Some("r"),
            json!({"job_id": "b", "stage": "implement", "machine": "host-b"}),
        );
        let ledger = feed.index.card(&facts(0, &["r"]), at(100));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", "no_slot".to_string(), 1),
                ("executing.agent", "implement@host-a".to_string(), 49),
                ("recovering", "retry".to_string(), 30),
                ("executing.agent", "implement@host-b".to_string(), 20),
            ]
        );
    }

    #[test]
    fn a_blocked_run_waits_for_the_owner_until_it_is_retried() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(0, "job.queued", Some("r"), json!({"job_id": "a", "stage": "implement"}));
        feed.event(
            1,
            "job.started",
            Some("r"),
            json!({"job_id": "a", "stage": "implement", "machine": "m"}),
        );
        feed.event(
            10,
            "job.failed",
            Some("r"),
            json!({"job_id": "a", "stage": "implement"}),
        );
        feed.event(10, "run.blocked", Some("r"), json!({}));
        feed.event(4000, "run.retry_requested", Some("r"), json!({"job_id": "a"}));
        feed.event(
            4000,
            "job.queued",
            Some("r"),
            json!({"job_id": "b", "stage": "implement"}),
        );
        let ledger = feed.index.card(&facts(0, &["r"]), at(4100));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", "no_slot".to_string(), 1),
                ("executing.agent", "implement@m".to_string(), 9),
                ("waiting.owner", "blocked".to_string(), 3990),
                ("queued", "no_slot".to_string(), 100),
            ]
        );
    }

    #[test]
    fn a_pending_deploy_approval_is_an_owner_wait() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(10, "approval.requested", Some("r"), json!({"approval_id": "x"}));
        feed.event(70, "approval.approved", Some("r"), json!({"approval_id": "x"}));
        let ledger = feed.index.card(&facts(0, &["r"]), at(75));
        assert_eq!(
            kinds(&ledger),
            [
                ("controller", "dispatch".to_string(), 10),
                ("waiting.owner", "approval".to_string(), 60),
                ("controller", "dispatch".to_string(), 5),
            ]
        );
    }

    #[test]
    fn a_long_idle_stretch_of_an_open_run_is_a_gate_not_the_controller() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        let ledger = feed.index.card(&facts(0, &["r"]), at(3600));
        assert_eq!(kinds(&ledger), [("waiting.owner", "lane_gate".to_string(), 3600)]);
    }

    #[test]
    fn answer_jobs_are_not_card_work() {
        let mut feed = pipeline();
        feed.event(
            1050,
            "job.queued",
            Some("run-1"),
            json!({"job_id": "q", "stage": "answer"}),
        );
        feed.event(
            1060,
            "job.started",
            Some("run-1"),
            json!({"job_id": "q", "stage": "answer", "machine": "host-a"}),
        );
        let with = feed.index.card(&facts(0, &["run-1"]), at(1100));
        let without = pipeline().index.card(&facts(0, &["run-1"]), at(1100));
        assert_eq!(with.spans, without.spans);
    }

    #[test]
    fn two_runs_of_one_card_share_one_timeline() {
        let mut feed = Feed::new();
        feed.event(10, "run.created", Some("r1"), json!({}));
        feed.event(20, "run.cancelled", Some("r1"), json!({}));
        feed.event(500, "run.created", Some("r2"), json!({}));
        feed.event(500, "job.queued", Some("r2"), json!({"job_id": "a", "stage": "plan"}));
        let ledger = feed.index.card(&facts(0, &["r1", "r2"]), at(520));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", FROM_CREATION.to_string(), 10),
                ("controller", "dispatch".to_string(), 10),
                ("waiting.owner", "backlog".to_string(), 480),
                ("queued", "no_slot".to_string(), 20),
            ]
        );
    }

    #[test]
    fn clipping_keeps_only_the_window() {
        let feed = pipeline();
        let ledger = feed.index.card(&facts(0, &["run-1"]), at(1100));
        let window = ledger.clipped(at(150), at(300));
        let total: i64 = window.iter().map(Span::micros).sum();
        assert_eq!(total, 150 * TsUs::SECOND);
        assert_eq!(window.first().map(|s| s.start), Some(at(150)));
        assert_eq!(window.last().map(|s| s.end), Some(at(300)));
    }

    #[test]
    fn envelopes_that_are_not_v1_events_move_only_the_sequence() {
        let mut index = LedgerIndex::new();
        let mut e = Envelope {
            seq: 7,
            v1_cursor: None,
            id: "evt-1".into(),
            ts: at(5),
            stream: "run:r".into(),
            stream_rev: 1,
            kind: "job.queued".into(),
            ver: 1,
            actor: "system".into(),
            cause: None,
            corr: None,
            epoch: 0,
            payload: json!({"run_id": "r", "data": {"job_id": "a", "stage": "plan"}}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        };
        index.ingest_envelope(&e);
        assert_eq!(index.last_seq, 7);
        assert!(index.by_run.is_empty());
        e.seq = 8;
        e.v1_cursor = Some(3);
        index.ingest_envelope(&e);
        assert_eq!(index.by_run["r"].len(), 1);
        // An envelope already folded is skipped.
        index.ingest_envelope(&e);
        assert_eq!(index.by_run["r"].len(), 1);
    }

    #[test]
    fn estimates_use_succeeded_steps_only() {
        let mut feed = Feed::new();
        for (i, seconds) in [60, 120, 180].into_iter().enumerate() {
            let job = format!("j{i}");
            let base = (i as i64) * 1000;
            feed.event(base, "run.created", Some("r"), json!({}));
            feed.event(
                base,
                "job.started",
                Some("r"),
                json!({"job_id": job, "stage": "implement", "machine": "m"}),
            );
            feed.event(
                base + seconds,
                "job.succeeded",
                Some("r"),
                json!({"job_id": job, "stage": "implement"}),
            );
        }
        feed.event(
            9000,
            "job.started",
            Some("r"),
            json!({"job_id": "bad", "stage": "implement", "machine": "m"}),
        );
        feed.event(
            9500,
            "job.failed",
            Some("r"),
            json!({"job_id": "bad", "stage": "implement"}),
        );
        let estimates = feed.index.estimates();
        let implement = &estimates["implement"];
        assert_eq!(implement.count, 3);
        assert_eq!(implement.median_s, 120.0);
        assert_eq!(implement.p90_s, 180.0);
    }

    #[test]
    fn spans_for_is_inert_until_the_span_events_exist() {
        let view = crate::view::MemView::new();
        assert!(spans_for(&view, &view, &[], at(0)).is_empty());
    }

    const KINDS: [&str; 14] = [
        "run.created",
        "run.completed",
        "run.blocked",
        "run.retry_requested",
        "job.queued",
        "job.started",
        "job.succeeded",
        "job.failed",
        "job.lease_expired",
        "job.failover_queued",
        "job.publication_pending",
        "recovery.retry",
        "publication.waiting",
        "approval.requested",
    ];

    proptest! {
        /// However the events arrive, a card's spans are gapless and sum to its wall-clock, with nothing
        /// unattributed.
        #[test]
        fn spans_are_gapless_and_sum_to_the_wall_clock(
            events in proptest::collection::vec((0i64..4000, 0usize..KINDS.len(), 0usize..4, 0usize..4), 0..60),
            created in 0i64..500,
            span in 1i64..6000,
            ended in proptest::option::of(0i64..6000),
        ) {
            let stages = ["plan", "implement", "test", "merge"];
            let mut feed = Feed::new();
            for (seconds, kind, job, stage) in events {
                feed.event(
                    seconds,
                    KINDS[kind],
                    Some("r"),
                    json!({"job_id": format!("j{job}"), "stage": stages[stage], "machine": "m"}),
                );
            }
            let mut card = facts(created, &["r"]);
            card.ended = ended.map(at);
            let ledger = feed.index.card(&card, at(created + span));
            let sum: i64 = ledger.spans.iter().map(Span::micros).sum();
            prop_assert_eq!(sum, ledger.wall_us());
            let mut cursor = ledger.start;
            for s in &ledger.spans {
                prop_assert_eq!(s.start, cursor);
                prop_assert!(s.end > s.start);
                prop_assert!(s.kind != SpanKind::Unattributed);
                cursor = s.end;
            }
            if !ledger.spans.is_empty() {
                prop_assert_eq!(cursor, ledger.end);
            }
        }
    }
}
