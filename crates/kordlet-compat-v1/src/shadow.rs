//! Shadow comparison: the Rust deciders run on what v1 saw, and the difference is classified (`ARCHITECTURE.md` 4.14,
//! 11.2).
//!
//! While v1 is the authority, the sidecar tails its database into a journal. [`Shadow`] follows that journal and, for
//! each v1 decision it finds in the tailed events, asks the Rust decider what it would have done on the state before
//! it:
//!
//! * a **claim grant** (`job.started`): `Cmd::Claim` for the same worker on the state before the pass, compared on the
//!   job it grants and on the fields of the granted job;
//! * a **recovery action** or **failure routing** (`job.failed` and the events that follow it in the same run):
//!   `recover_failure`, else `on_failure`, on the failed step as v1 completed it, compared on the outcome (the
//!   recovery action, the run's end, or the requeued stage).
//!
//! # The state before a decision
//!
//! The tailer journals the v1 events of a pass first and the changed rows after them, so when this follower reaches a
//! decision its documents are the state at the end of the previous pass. Decisions of one pass are evaluated in order
//! on that state, and each one's outcome as v1 recorded it (the step document after the pass) is applied before the
//! next. What cannot be reconstructed is skipped and counted with its reason, never guessed: a step that was queued
//! and claimed within one pass, a failure whose result v1 did not keep, two failures of one run in one pass.
//!
//! # Differences and their classes
//!
//! A disagreement is one of a closed list ([`DiffClass`]):
//!
//! * `heartbeat_timing`: v1 never recorded when workers last called in, so a claim where the Rust decider found no
//!   worker fresh enough. Proved by a counterfactual: with every worker fresh, Rust grants what v1 granted.
//! * `random_token`: the only differing fields are generated identifiers.
//! * `external_scorer`: the external router chose, and the Rust decider's deterministic fallback differs.
//! * `clock_tie`: moving the decision by two seconds either way makes Rust agree with v1, or a time field differs by
//!   a few seconds.
//! * `unexplained`: everything else. The M0 gate is zero of these over the window, and every other class under its
//!   threshold ([`ShadowConfig`], [`ShadowReport::gate`]).
//!
//! Lease tokens are random and v1's plaintext is not in the journal, so they are not compared. A record carries ids,
//! stages, labels and field names, never result text or prompts, and passes the secret redaction anyway.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kordlet_domain::command::worker::Cmd as WorkerCmd;
use kordlet_domain::config::Config;
use kordlet_domain::entities::step;
use kordlet_domain::view::{MemView, Overlay, fields_set};
use kordlet_domain::{Actor, Command, Ctx, PromptKey, PromptVars, Prompts, Rendered, Reply, Submission, View};
use kordlet_journal::{JournalError, ReadPool};
use kordlet_types::{
    EntityKind, Entropy, Envelope, Event, Flags, IndexArg, IndexSpec, LeaseState, NewEvent, TsUs, rfc3339,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A time field that differs by at most this much is the same instant (v1's clock and its event time are read
/// a few milliseconds apart).
const TIME_SAME_US: i64 = TsUs::SECOND;
/// A time field that differs by more than this is a real difference; between the two it is a clock tie.
const TIME_TIE_US: i64 = 5 * TsUs::SECOND;
/// How far a decision is moved to test for a clock tie.
const TIE_SHIFT_US: i64 = 2 * TsUs::SECOND;

/// The closed list of explained differences, plus the one that is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffClass {
    HeartbeatTiming,
    RandomToken,
    ExternalScorer,
    ClockTie,
    Unexplained,
}

impl DiffClass {
    /// Every class, in the order a report lists them.
    pub const ALL: [DiffClass; 5] = [
        DiffClass::HeartbeatTiming,
        DiffClass::RandomToken,
        DiffClass::ExternalScorer,
        DiffClass::ClockTie,
        DiffClass::Unexplained,
    ];

    /// The name in configuration and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            DiffClass::HeartbeatTiming => "heartbeat_timing",
            DiffClass::RandomToken => "random_token",
            DiffClass::ExternalScorer => "external_scorer",
            DiffClass::ClockTie => "clock_tie",
            DiffClass::Unexplained => "unexplained",
        }
    }

    /// The class of a name.
    pub fn parse(name: &str) -> Option<DiffClass> {
        DiffClass::ALL.into_iter().find(|c| c.as_str() == name)
    }
}

/// Which v1 decision was compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    ClaimGrant,
    RecoveryAction,
    FailureRouting,
}

/// One compared decision. `class` is `None` when the Rust decider agreed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffRecord {
    /// The journal sequence of the v1 event that is the decision.
    pub seq: i64,
    pub v1_cursor: Option<i64>,
    /// When v1 made it, as unix microseconds.
    pub at_us: i64,
    pub kind: DecisionKind,
    pub run_id: String,
    pub job_id: String,
    pub worker_id: Option<String>,
    /// What v1 did, as a label: `grant:<job>`, `recovery.retry`, `run.blocked`, `requeue:implement`.
    pub v1: String,
    /// What the Rust decider did, in the same labels.
    pub rust: String,
    pub class: Option<DiffClass>,
    /// Field names and counterfactuals that explain the class; never values from results or prompts.
    pub detail: String,
}

/// What one [`Shadow::step`] did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepOutcome {
    /// Every decision compared, agreed or not, in order.
    pub records: Vec<DiffRecord>,
    /// Decisions found but not compared, with the reason: `(time, reason)`.
    pub skipped: Vec<(TsUs, String)>,
    /// The highest journal sequence read.
    pub last_seq: i64,
}

impl StepOutcome {
    /// The records that disagree.
    pub fn differences(&self) -> impl Iterator<Item = &DiffRecord> {
        self.records.iter().filter(|r| r.class.is_some())
    }
}

/// Counts of one UTC day.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayCounts {
    pub evaluated: u64,
    pub agreed: u64,
    pub differences: BTreeMap<DiffClass, u64>,
    pub skipped: BTreeMap<String, u64>,
}

impl DayCounts {
    fn merge(&mut self, other: &DayCounts) {
        self.evaluated += other.evaluated;
        self.agreed += other.agreed;
        for (class, n) in &other.differences {
            *self.differences.entry(*class).or_insert(0) += n;
        }
        for (reason, n) in &other.skipped {
            *self.skipped.entry(reason.clone()).or_insert(0) += n;
        }
    }
}

/// The thresholds of the M0 gate and the window they apply to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowConfig {
    /// How many days the gate looks back: a week.
    pub window_days: u32,
    /// The most decisions per class the window may hold. `unexplained` is always zero. A class not named here has
    /// no limit.
    pub thresholds: BTreeMap<DiffClass, u64>,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        ShadowConfig {
            window_days: 7,
            thresholds: BTreeMap::from([
                (DiffClass::HeartbeatTiming, 500),
                (DiffClass::ExternalScorer, 2000),
                (DiffClass::ClockTie, 200),
            ]),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    window_days: Option<u32>,
    #[serde(default)]
    thresholds: BTreeMap<String, u64>,
}

/// Why a shadow configuration was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("the shadow configuration is not valid: {0}")]
    Parse(String),
    #[error("unknown difference class `{0}` (use heartbeat_timing, random_token, external_scorer or clock_tie)")]
    UnknownClass(String),
    #[error("`unexplained` has no threshold: the gate is zero")]
    UnexplainedThreshold,
    #[error("window_days must be between 1 and 90")]
    Window,
}

impl ShadowConfig {
    /// Reads the TOML form: `window_days = 7` and a `[thresholds]` table of class names to limits. Keys that are not
    /// known are refused.
    pub fn from_toml(text: &str) -> Result<ShadowConfig, ConfigError> {
        let file: ConfigFile = toml::from_str(text).map_err(|e| ConfigError::Parse(e.message().to_string()))?;
        let mut config = ShadowConfig::default();
        if let Some(days) = file.window_days {
            if !(1..=90).contains(&days) {
                return Err(ConfigError::Window);
            }
            config.window_days = days;
        }
        for (name, limit) in file.thresholds {
            let class = DiffClass::parse(&name).ok_or_else(|| ConfigError::UnknownClass(name.clone()))?;
            if class == DiffClass::Unexplained {
                return Err(ConfigError::UnexplainedThreshold);
            }
            config.thresholds.insert(class, limit);
        }
        Ok(config)
    }
}

/// The verdict of the M0 gate over a window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GateVerdict {
    pub passed: bool,
    /// The window's counts.
    pub counts: DayCounts,
    /// Classes over their threshold: `(class, count, limit)`; `unexplained` appears with limit 0.
    pub over: Vec<(DiffClass, u64, u64)>,
    /// Days with any data in the window.
    pub days_covered: usize,
}

/// Counts per day, kept by the sidecar between runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowReport {
    pub days: BTreeMap<String, DayCounts>,
}

fn day_of(ts: TsUs) -> String {
    rfc3339(ts).chars().take(10).collect()
}

impl ShadowReport {
    /// Adds a step's decisions and skips to the days they happened on.
    pub fn add(&mut self, outcome: &StepOutcome) {
        for record in &outcome.records {
            let day = self.days.entry(day_of(TsUs(record.at_us))).or_default();
            day.evaluated += 1;
            match record.class {
                None => day.agreed += 1,
                Some(class) => *day.differences.entry(class).or_insert(0) += 1,
            }
        }
        for (ts, reason) in &outcome.skipped {
            *self
                .days
                .entry(day_of(*ts))
                .or_default()
                .skipped
                .entry(reason.clone())
                .or_insert(0) += 1;
        }
    }

    /// The counts of the `days` days that end with the day of `now`.
    pub fn window(&self, now: TsUs, days: u32) -> DayCounts {
        let first = day_of(TsUs(now.0 - (i64::from(days) - 1) * 86_400 * TsUs::SECOND));
        let last = day_of(now);
        let mut total = DayCounts::default();
        for (_, counts) in self.days.range(first..=last) {
            total.merge(counts);
        }
        total
    }

    /// The gate: no `unexplained`, and every other class at or under its threshold.
    pub fn gate(&self, config: &ShadowConfig, now: TsUs) -> GateVerdict {
        let counts = self.window(now, config.window_days);
        let first = day_of(TsUs(
            now.0 - (i64::from(config.window_days) - 1) * 86_400 * TsUs::SECOND,
        ));
        let last = day_of(now);
        let days_covered = self
            .days
            .range(first..=last)
            .filter(|(_, c)| c.evaluated + c.skipped.values().sum::<u64>() > 0)
            .count();
        let mut over = Vec::new();
        for class in DiffClass::ALL {
            let n = counts.differences.get(&class).copied().unwrap_or(0);
            let limit = if class == DiffClass::Unexplained {
                Some(0)
            } else {
                config.thresholds.get(&class).copied()
            };
            if let Some(limit) = limit
                && n > limit
            {
                over.push((class, n, limit));
            }
        }
        GateVerdict {
            passed: over.is_empty(),
            counts,
            over,
            days_covered,
        }
    }
}

/// Deterministic bytes for the ids a shadow decision generates.
struct SeqEntropy(u64);

impl Entropy for SeqEntropy {
    fn fill(&mut self, buf: &mut [u8]) {
        for byte in buf {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *byte = (self.0 >> 33) as u8;
        }
    }
}

/// How a [`Fresh`] view answers when a worker was last heard of.
enum Heard {
    /// Every worker was heard of at this time.
    All(TsUs),
    /// Only this worker was heard of, at this time; no other has been.
    Only(String, TsUs),
}

/// A view that answers every question like its base, except for when workers were last heard of.
struct Fresh<'a> {
    base: &'a dyn View,
    heard: Heard,
}

impl View for Fresh<'_> {
    fn run(&self, id: &str) -> Option<kordlet_domain::entities::run::Run> {
        self.base.run(id)
    }
    fn step(&self, id: &str) -> Option<kordlet_domain::entities::step::Step> {
        self.base.step(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<kordlet_domain::entities::step::Step> {
        self.base.steps_of_run(run_id)
    }
    fn card(&self, id: &str) -> Option<kordlet_domain::entities::card::Card> {
        self.base.card(id)
    }
    fn worker(&self, id: &str) -> Option<kordlet_domain::entities::worker::Worker> {
        self.base.worker(id)
    }
    fn workers(&self) -> Vec<kordlet_domain::entities::worker::Worker> {
        self.base.workers()
    }
    fn node(&self, id: &str) -> Option<kordlet_domain::entities::node::Node> {
        self.base.node(id)
    }
    fn project(&self, id: &str) -> Option<kordlet_domain::entities::project::Project> {
        self.base.project(id)
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.base.setting(key)
    }
    fn queued_steps(&self) -> Vec<kordlet_domain::entities::step::Step> {
        self.base.queued_steps()
    }
    fn running_steps(&self) -> Vec<kordlet_domain::entities::step::Step> {
        self.base.running_steps()
    }
    fn nonterminal_runs(&self) -> Vec<kordlet_domain::entities::run::Run> {
        self.base.nonterminal_runs()
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<kordlet_domain::entities::message::Message> {
        self.base.messages_of_run(run_id)
    }
    fn idem(&self, scope: &str, key: &str) -> Option<kordlet_types::IdemReceipt> {
        self.base.idem(scope, key)
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        self.base.entity(kind, id)
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<kordlet_types::EntityDoc> {
        self.base.query(index, args)
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        self.base.lease(step_id)
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        match &self.heard {
            Heard::All(at) => Some(*at),
            Heard::Only(only, at) => (only == worker_id).then_some(*at),
        }
    }
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
        self.base.volatile(kind, id, key)
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.base.ordinal(kind, id)
    }
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        self.base.index_spec(name)
    }
}

/// What a decision looks like in labels, for both sides.
fn label_of(events: &[(String, Map<String, Value>)]) -> String {
    let mut run_end = None;
    let mut requeue = None;
    for (kind, data) in events {
        if let Some(action) = kind.strip_prefix("recovery.") {
            if matches!(
                action,
                "wait" | "retry" | "failover" | "repair" | "replan" | "stop" | "none"
            ) {
                return kind.clone();
            }
        } else if matches!(
            kind.as_str(),
            "run.completed" | "run.failed" | "run.blocked" | "run.cancelled"
        ) {
            run_end.get_or_insert_with(|| kind.clone());
        } else if kind == "job.failover_queued" {
            requeue.get_or_insert_with(|| "requeue:same".to_string());
        } else if kind == "job.queued" {
            let stage = data.get("stage").and_then(Value::as_str).unwrap_or_default();
            requeue.get_or_insert_with(|| format!("requeue:{stage}"));
        }
    }
    run_end.or(requeue).unwrap_or_else(|| "none".to_string())
}

fn v1_events_of(events: &[NewEvent]) -> Vec<(String, Map<String, Value>)> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::V1(v) => Some((v.v1_kind().as_str().to_string(), v.body().data.clone())),
            _ => None,
        })
        .collect()
}

fn text<'v>(doc: &'v Value, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A time field as microseconds: ISO text or epoch seconds.
fn time_us(value: &Value) -> Option<i64> {
    match value {
        Value::String(s) => kordlet_types::parse_rfc3339(s).map(|t| t.0),
        Value::Number(n) => n.as_f64().map(|s| (s * TsUs::SECOND as f64).round() as i64),
        _ => None,
    }
}

/// Fields of a claimed job that are random or incomparable by construction.
const IGNORED_FIELDS: [&str; 7] = [
    "lease_token",
    "lease_token_sha256",
    "workspace",
    "project_config",
    "context",
    "claimed",
    "harness_profile",
];
/// Fields that hold a moment.
const TIME_FIELDS: [&str; 5] = ["started_at", "lease_until", "completed_at", "created_at", "updated_at"];
/// Fields that record the external router's choice.
const ROUTER_FIELDS: [&str; 3] = ["routing", "routing_pending", "route"];

/// A found v1 decision.
#[derive(Debug, Clone)]
struct Found {
    seq: i64,
    v1_cursor: Option<i64>,
    ts: TsUs,
    kind: DecisionKind,
    run_id: String,
    job_id: String,
    worker_id: Option<String>,
    /// The v1 outcome events that follow a failure, in order.
    outcome: Vec<(String, Map<String, Value>)>,
    /// Whether the router's choice is in the pass (`route.selected` for the job).
    routed: bool,
}

fn data_of(e: &Envelope) -> (Option<String>, Map<String, Value>) {
    let object = e.payload.as_object();
    let run = object
        .and_then(|o| o.get("run_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let data = object
        .and_then(|o| o.get("data"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    (run, data)
}

/// Kinds that belong to a failure's outcome, or that v1 writes between its parts.
fn outcome_kind(kind: &str) -> bool {
    kind.starts_with("recovery.")
        || kind.starts_with("run.")
        || matches!(
            kind,
            "job.queued"
                | "job.failover_queued"
                | "repair.queued"
                | "job.harness_fallback"
                | "route.selected"
                | "job.dispatch_blocked"
        )
}

/// The decisions in a pass's events, in order. Failures of one run that share a pass are reported as skipped.
fn find_decisions(events: &[Envelope]) -> (Vec<Found>, Vec<(TsUs, String)>) {
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    for (i, e) in events.iter().enumerate() {
        if e.v1_cursor.is_none() {
            continue;
        }
        let (run, data) = data_of(e);
        let (Some(run), Some(job)) = (run, data.get("job_id").and_then(Value::as_str).map(str::to_string)) else {
            continue;
        };
        match e.kind.as_str() {
            "job.started" => {
                let Some(worker) = data.get("worker_id").and_then(Value::as_str) else {
                    continue;
                };
                let routed = events.iter().any(|o| {
                    o.kind == "route.selected"
                        && data_of(o).1.get("job_id").and_then(Value::as_str) == Some(job.as_str())
                });
                found.push(Found {
                    seq: e.seq,
                    v1_cursor: e.v1_cursor,
                    ts: e.ts,
                    kind: DecisionKind::ClaimGrant,
                    run_id: run,
                    job_id: job,
                    worker_id: Some(worker.to_string()),
                    outcome: Vec::new(),
                    routed,
                });
            }
            "job.failed" => {
                let mut outcome = Vec::new();
                for next in &events[i + 1..] {
                    if next.v1_cursor.is_none() {
                        continue;
                    }
                    let (next_run, next_data) = data_of(next);
                    if next_run.as_deref() != Some(run.as_str()) || !outcome_kind(&next.kind) {
                        break;
                    }
                    outcome.push((next.kind.clone(), next_data));
                }
                let kind = if label_of(&outcome).starts_with("recovery.") {
                    DecisionKind::RecoveryAction
                } else {
                    DecisionKind::FailureRouting
                };
                found.push(Found {
                    seq: e.seq,
                    v1_cursor: e.v1_cursor,
                    ts: e.ts,
                    kind,
                    run_id: run,
                    job_id: job,
                    worker_id: None,
                    outcome,
                    routed: false,
                });
            }
            _ => {}
        }
    }
    // Two failures of one run in one pass share a state that cannot be pulled apart.
    let mut failures: BTreeMap<&str, usize> = BTreeMap::new();
    for f in found.iter().filter(|f| f.kind != DecisionKind::ClaimGrant) {
        *failures.entry(f.run_id.as_str()).or_insert(0) += 1;
    }
    let crowded: BTreeSet<String> = failures
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(r, _)| r.to_string())
        .collect();
    found.retain(|f| {
        let drop = f.kind != DecisionKind::ClaimGrant && crowded.contains(&f.run_id);
        if drop {
            skipped.push((f.ts, "concurrent_failures_in_run".to_string()));
        }
        !drop
    });
    (found, skipped)
}

/// The Rust deciders, following the journal.
pub struct Shadow {
    decider: Decider,
    before: MemView,
    last_seq: i64,
}

/// Why a Rust decision gave no answer.
enum Failed {
    /// The decider refused the command.
    Rejected,
    /// The decider panicked.
    Panicked,
}

/// What a decision needs besides a view of the state.
struct Decider {
    config: Arc<Config>,
    prompts: Arc<dyn Prompts + Send + Sync>,
    flags: Flags,
    entropy: SeqEntropy,
}

/// A prompt source for decisions that never read the kit: every prompt renders empty.
pub struct NoPrompts;

impl Prompts for NoPrompts {
    fn render(&self, _key: PromptKey, _vars: &PromptVars) -> Rendered {
        Rendered {
            text: String::new(),
            kit_hash: String::new(),
        }
    }
    fn data(&self, _path: &str) -> Option<&str> {
        None
    }
    fn data_paths(&self, _prefix: &str) -> Vec<&str> {
        Vec::new()
    }
}

/// Reads every document of the journal, kind by kind in table order, with the leases and last contacts.
fn load(readers: &ReadPool) -> Result<(MemView, i64), JournalError> {
    let mut view = MemView::new();
    let all = readers.all_entities()?;
    let mut kinds: Vec<EntityKind> = Vec::new();
    for doc in &all {
        if !kinds.contains(&doc.kind) {
            kinds.push(doc.kind.clone());
        }
    }
    for kind in kinds {
        for doc in readers.entities_of(kind)? {
            view.put_doc(doc);
        }
    }
    let head = readers.head()?.map_or(0, |c| c.seq);
    Ok((view, head))
}

fn refresh_non_journaled(view: &mut MemView, readers: &ReadPool) -> Result<(), JournalError> {
    view.leases.clear();
    for lease in readers.leases()? {
        view.leases.insert(lease.step.clone(), lease);
    }
    for worker in view.workers() {
        if let Some((seen, _)) = readers.worker_seen(worker.id())? {
            view.seen.insert(worker.id().to_string(), seen);
        }
    }
    Ok(())
}

impl Shadow {
    /// A follower that starts at the journal's head: decisions already in the journal are history and are not
    /// compared.
    pub fn new(
        config: Config,
        prompts: Arc<dyn Prompts + Send + Sync>,
        readers: &ReadPool,
    ) -> Result<Shadow, JournalError> {
        let (mut before, last_seq) = load(readers)?;
        refresh_non_journaled(&mut before, readers)?;
        Ok(Shadow {
            decider: Decider {
                config: Arc::new(config),
                prompts,
                flags: Flags::default(),
                entropy: SeqEntropy(0x006b_6f72_646c_6574),
            },
            before,
            last_seq,
        })
    }

    /// The journal sequence this follower has read up to.
    pub fn last_seq(&self) -> i64 {
        self.last_seq
    }

    /// Reads the events committed since the last step, compares every v1 decision among them, and advances the state.
    pub fn step(&mut self, readers: &ReadPool) -> Result<StepOutcome, JournalError> {
        let mut events = Vec::new();
        let mut cursor = self.last_seq;
        loop {
            let batch = readers.events_after(cursor, 2000)?;
            let Some(last) = batch.last() else { break };
            cursor = last.seq;
            let full = batch.len() == 2000;
            events.extend(batch);
            if !full {
                break;
            }
        }
        let mut outcome = StepOutcome {
            last_seq: cursor,
            ..StepOutcome::default()
        };
        if events.is_empty() {
            return Ok(outcome);
        }
        refresh_non_journaled(&mut self.before, readers)?;
        let fields: Vec<NewEvent> = events
            .iter()
            .filter_map(|e| {
                let event = e.event().ok()?;
                matches!(event, Event::Fields(_)).then(|| NewEvent {
                    stream: e.stream.clone(),
                    event,
                    actor: e.actor.clone(),
                    cause: e.cause.clone(),
                    corr: e.corr.clone(),
                })
            })
            .collect();
        let (found, skipped) = find_decisions(&events);
        outcome.skipped.extend(skipped);
        {
            let mut after = Overlay::new(&self.before);
            after.apply_events(&fields);
            let mut scratch = Overlay::new(&self.before);
            for decision in &found {
                match self.decider.evaluate(&scratch, &after, decision) {
                    Ok(record) => outcome.records.push(record),
                    Err(reason) => outcome.skipped.push((decision.ts, reason.to_string())),
                }
                // The next decision of the pass starts from what v1 left, as the pass recorded it.
                let mut patch = Vec::new();
                if let Some(doc) = after
                    .step(&decision.job_id)
                    .map(|s| s.to_v1())
                    .and_then(|v| v.as_object().cloned())
                {
                    patch.push(fields_set(step::KIND, &decision.job_id, doc, Vec::new()));
                }
                scratch.apply_events(&patch);
            }
        }
        self.before.apply_events(&fields);
        self.last_seq = cursor;
        Ok(outcome)
    }
}

impl Decider {
    /// One decision of the Rust decider on a view. A decider that panics (a seam its package has not wired yet, or a
    /// bug) is contained: the sidecar goes on, and the decision is skipped.
    fn decide_on(
        &mut self,
        view: &dyn View,
        command: Command,
        actor: Actor,
        now: TsUs,
    ) -> Result<kordlet_domain::Decision, Failed> {
        let mut ctx = Ctx {
            view,
            now,
            config: &self.config,
            flags: &self.flags,
            prompts: &*self.prompts,
            entropy: &mut self.entropy,
        };
        let decided = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            kordlet_domain::decide(&mut ctx, Submission::new(command, actor))
        }));
        match decided {
            Ok(Ok(decision)) => Ok(decision),
            Ok(Err(_)) => Err(Failed::Rejected),
            Err(_) => Err(Failed::Panicked),
        }
    }

    /// What the Rust decider answers a worker's claim: the label, and the granted job.
    ///
    /// An agent stage is routed by the external service, which answers with its deterministic fallback when it is
    /// off; the shadow plays that service, so the claim runs in v1's three steps: ask, answer, claim again.
    fn rust_claim(
        &mut self,
        view: &dyn View,
        worker: &str,
        interactive: bool,
        now: TsUs,
    ) -> Result<(String, Option<Value>), Failed> {
        let actor = Actor::new(&format!("node:{worker}"));
        let claim = |ticket: Option<String>| {
            Command::Worker(WorkerCmd::Claim {
                worker_id: worker.to_string(),
                interactive,
                ticket,
            })
        };
        let label = |reply: Reply| match reply {
            Reply::Claim { job: Some(job) } => (format!("grant:{}", text(&job, "id")), Some(job)),
            Reply::Claim { job: None } => ("none".to_string(), None),
            Reply::ClaimPending { .. } => ("pending".to_string(), None),
            _ => ("other".to_string(), None),
        };
        let rejected = || Ok(("rejected".to_string(), None));
        let first = match self.decide_on(view, claim(None), actor.clone(), now) {
            Ok(first) => first,
            Err(Failed::Rejected) => return rejected(),
            Err(Failed::Panicked) => return Err(Failed::Panicked),
        };
        let Reply::ClaimPending { ticket } = first.reply.clone() else {
            return Ok(label(first.reply));
        };
        let mut asked = Overlay::new(view);
        asked.apply_events(&first.events);
        let answer = Command::Worker(WorkerCmd::RouteAnswered {
            ticket: ticket.clone(),
            answer: Value::Null,
        });
        let answered = match self.decide_on(&asked, answer, Actor::system(), now) {
            Ok(answered) => answered,
            Err(Failed::Rejected) => return rejected(),
            Err(Failed::Panicked) => return Err(Failed::Panicked),
        };
        let mut routed = Overlay::new(&asked);
        routed.apply_events(&answered.events);
        match self.decide_on(&routed, claim(Some(ticket)), actor, now) {
            Ok(second) => Ok(label(second.reply)),
            Err(Failed::Rejected) => rejected(),
            Err(Failed::Panicked) => Err(Failed::Panicked),
        }
    }

    /// The label of a claim, or `None` when the decider panicked.
    fn claim_label(&mut self, view: &dyn View, worker: &str, interactive: bool, now: TsUs) -> Option<String> {
        self.rust_claim(view, worker, interactive, now)
            .ok()
            .map(|(label, _)| label)
    }

    fn evaluate(&mut self, scratch: &Overlay<'_>, after: &Overlay<'_>, d: &Found) -> Result<DiffRecord, &'static str> {
        match d.kind {
            DecisionKind::ClaimGrant => self.evaluate_claim(scratch, after, d),
            DecisionKind::RecoveryAction | DecisionKind::FailureRouting => self.evaluate_failure(scratch, after, d),
        }
    }

    fn evaluate_claim(
        &mut self,
        scratch: &Overlay<'_>,
        after: &Overlay<'_>,
        d: &Found,
    ) -> Result<DiffRecord, &'static str> {
        let worker = d.worker_id.clone().unwrap_or_default();
        let before_job = scratch.step(&d.job_id).ok_or("step_not_known_before")?.to_v1();
        if text(&before_job, "status") != "queued" {
            return Err("step_not_queued_before");
        }
        if scratch.worker(&worker).is_none() {
            return Err("worker_not_known_before");
        }
        let interactive = text(&before_job, "stage") == "answer";
        let v1_label = format!("grant:{}", d.job_id);
        let (rust_label, rust_job) = self
            .rust_claim(scratch, &worker, interactive, d.ts)
            .map_err(|_| "decider_panicked")?;
        let mut record = DiffRecord {
            seq: d.seq,
            v1_cursor: d.v1_cursor,
            at_us: d.ts.0,
            kind: d.kind,
            run_id: d.run_id.clone(),
            job_id: d.job_id.clone(),
            worker_id: d.worker_id.clone(),
            v1: v1_label.clone(),
            rust: rust_label.clone(),
            class: None,
            detail: String::new(),
        };
        if rust_label == v1_label {
            let after_job = after.step(&d.job_id).map(|s| s.to_v1()).unwrap_or(Value::Null);
            let (class, detail) = compare_jobs(rust_job.as_ref().unwrap_or(&Value::Null), &after_job);
            record.class = class;
            record.detail = detail;
            return Ok(record);
        }
        // They disagree. The scorer chose, or heartbeats were not recorded, or the clock tied, or none of those.
        let (class, detail) = if d.routed {
            (
                DiffClass::ExternalScorer,
                "the external router chose the worker".to_string(),
            )
        } else {
            let everyone = Fresh {
                base: scratch,
                heard: Heard::All(d.ts),
            };
            let only_claimant = Fresh {
                base: scratch,
                heard: Heard::Only(worker.clone(), d.ts),
            };
            let agrees = |label: Option<String>| label.as_deref() == Some(v1_label.as_str());
            if agrees(self.claim_label(&everyone, &worker, interactive, d.ts)) {
                (
                    DiffClass::HeartbeatTiming,
                    "agreed once every worker counts as fresh".to_string(),
                )
            } else if agrees(self.claim_label(&only_claimant, &worker, interactive, d.ts)) {
                (
                    DiffClass::HeartbeatTiming,
                    "agreed once only the claiming worker counts as fresh".to_string(),
                )
            } else if [-TIE_SHIFT_US, TIE_SHIFT_US]
                .into_iter()
                .any(|shift| agrees(self.claim_label(scratch, &worker, interactive, d.ts.add_us(shift))))
            {
                (
                    DiffClass::ClockTie,
                    "agreed when the decision moved by two seconds".to_string(),
                )
            } else {
                (DiffClass::Unexplained, "no counterfactual explains it".to_string())
            }
        };
        record.class = Some(class);
        record.detail = detail;
        Ok(record)
    }

    fn evaluate_failure(
        &mut self,
        scratch: &Overlay<'_>,
        after: &Overlay<'_>,
        d: &Found,
    ) -> Result<DiffRecord, &'static str> {
        let before_job = scratch.step(&d.job_id).ok_or("step_not_known_before")?.to_v1();
        if !matches!(text(&before_job, "status"), "running" | "queued") {
            return Err("step_not_running_before");
        }
        let after_job = after.step(&d.job_id).map(|s| s.to_v1()).ok_or("step_not_known_after")?;
        let result = after_job
            .get("result")
            .filter(|r| r.as_object().is_some_and(|m| !m.is_empty()))
            .cloned()
            .ok_or("result_not_recorded")?;
        let mut set = Map::new();
        set.insert("status".into(), Value::String("failed".into()));
        set.insert("result".into(), result);
        for key in ["completed_at", "result_hash"] {
            if let Some(value) = after_job.get(key) {
                set.insert(key.to_string(), value.clone());
            }
        }
        let mut failed = Overlay::new(scratch);
        failed.apply_events(&[fields_set(step::KIND, &d.job_id, set, vec!["lease_until".to_string()])]);
        let v1_label = label_of(&d.outcome);
        let rust_at = |decider: &mut Decider, now: TsUs| decider.rust_failure(&failed, &d.run_id, &d.job_id, now);
        let rust_label = rust_at(self, d.ts)?;
        let mut record = DiffRecord {
            seq: d.seq,
            v1_cursor: d.v1_cursor,
            at_us: d.ts.0,
            kind: d.kind,
            run_id: d.run_id.clone(),
            job_id: d.job_id.clone(),
            worker_id: None,
            v1: v1_label.clone(),
            rust: rust_label.clone(),
            class: None,
            detail: String::new(),
        };
        if rust_label != v1_label {
            let tied = [-TIE_SHIFT_US, TIE_SHIFT_US]
                .into_iter()
                .any(|shift| rust_at(self, d.ts.add_us(shift)).as_deref() == Ok(v1_label.as_str()));
            let (class, detail) = if tied {
                (DiffClass::ClockTie, "agreed when the decision moved by two seconds")
            } else {
                (DiffClass::Unexplained, "no counterfactual explains it")
            };
            record.class = Some(class);
            record.detail = detail.to_string();
        }
        Ok(record)
    }

    /// The label of what the Rust deciders do with a failed step: recovery first, else v1's failure routing.
    fn rust_failure(&mut self, view: &dyn View, run_id: &str, job_id: &str, now: TsUs) -> Result<String, &'static str> {
        let run = view.run(run_id).ok_or("run_or_step_missing")?;
        let step = view.step(job_id).ok_or("run_or_step_missing")?;
        let mut ctx = Ctx {
            view,
            now,
            config: &self.config,
            flags: &self.flags,
            prompts: &*self.prompts,
            entropy: &mut self.entropy,
        };
        let events = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match kordlet_domain::recovery::wrapper::recover_failure(&mut ctx, &run, &step) {
                Some(events) => events,
                None => kordlet_domain::failure_routing::on_failure(&mut ctx, &run, &step),
            }
        }))
        .map_err(|_| "decider_panicked")?;
        Ok(label_of(&v1_events_of(&events)))
    }
}

/// Compares the granted job of the Rust decider with the job document v1 left. Tokens, workspace facts and the
/// claim-only additions are not compared. Times within a second are the same instant; within five seconds a tie.
fn compare_jobs(rust: &Value, v1: &Value) -> (Option<DiffClass>, String) {
    let (Some(rust), Some(v1)) = (rust.as_object(), v1.as_object()) else {
        return (None, String::new());
    };
    let mut worst: Option<DiffClass> = None;
    let mut fields: Vec<String> = Vec::new();
    for (key, v1_value) in v1 {
        if IGNORED_FIELDS.contains(&key.as_str()) {
            continue;
        }
        let rust_value = rust.get(key).unwrap_or(&Value::Null);
        if rust_value == v1_value {
            continue;
        }
        let class = if TIME_FIELDS.contains(&key.as_str()) {
            match (time_us(rust_value), time_us(v1_value)) {
                (Some(a), Some(b)) if (a - b).abs() <= TIME_SAME_US => continue,
                (Some(a), Some(b)) if (a - b).abs() <= TIME_TIE_US => DiffClass::ClockTie,
                _ => DiffClass::Unexplained,
            }
        } else if ROUTER_FIELDS.contains(&key.as_str()) {
            DiffClass::ExternalScorer
        } else {
            DiffClass::Unexplained
        };
        fields.push(key.clone());
        worst = Some(worst.map_or(class, |w| w.max(class)));
    }
    let detail = if fields.is_empty() {
        String::new()
    } else {
        format!("differing fields: {}", fields.join(", "))
    };
    (worst, detail)
}

/// Redacts a record's free text. Records carry ids and labels only, so this changes nothing in practice; it keeps a
/// future field from leaking.
pub fn redacted(mut record: DiffRecord) -> DiffRecord {
    record.detail = kordlet_secrets::redact(&record.detail).into_owned();
    record
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run. The sidecar drives
/// [`Shadow`] itself, after each tail pass, because only it knows when a pass ended.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn ev(kind: &str, data: Value) -> (String, Map<String, Value>) {
        (kind.to_string(), data.as_object().cloned().unwrap_or_default())
    }

    #[test]
    fn classes_have_stable_names() {
        for class in DiffClass::ALL {
            assert_eq!(DiffClass::parse(class.as_str()), Some(class));
        }
        assert_eq!(DiffClass::parse("other"), None);
        assert_eq!(
            serde_json::to_string(&DiffClass::HeartbeatTiming).unwrap(),
            "\"heartbeat_timing\""
        );
    }

    #[test]
    fn labels_prefer_recovery_then_the_runs_end_then_a_requeue() {
        assert_eq!(label_of(&[]), "none");
        assert_eq!(
            label_of(&[ev("job.queued", json!({"stage": "implement"}))]),
            "requeue:implement"
        );
        assert_eq!(label_of(&[ev("job.failover_queued", json!({}))]), "requeue:same");
        assert_eq!(
            label_of(&[
                ev("job.queued", json!({"stage": "implement"})),
                ev("run.failed", json!({}))
            ]),
            "run.failed"
        );
        assert_eq!(
            label_of(&[ev("run.blocked", json!({})), ev("recovery.stop", json!({}))]),
            "recovery.stop"
        );
        assert_eq!(label_of(&[ev("recovery.unknown", json!({}))]), "none");
    }

    #[test]
    fn job_documents_compare_without_tokens_and_within_a_second() {
        let v1 = json!({"id": "j", "status": "running", "worker_id": "w", "attempt": 1, "lease_token": "a",
            "lease_until": 1_800_000_090.4, "started_at": "2026-01-01T00:00:00.400000+00:00"});
        let same = json!({"id": "j", "status": "running", "worker_id": "w", "attempt": 1, "lease_token": "b",
            "lease_until": 1_800_000_090.0, "started_at": "2026-01-01T00:00:00+00:00", "workspace": {"x": 1}});
        assert_eq!(compare_jobs(&same, &v1), (None, String::new()));
        let tied = json!({"id": "j", "status": "running", "worker_id": "w", "attempt": 1,
            "lease_until": 1_800_000_094.0, "started_at": "2026-01-01T00:00:00+00:00"});
        assert_eq!(compare_jobs(&tied, &v1).0, Some(DiffClass::ClockTie));
        let moved = json!({"id": "j", "status": "running", "worker_id": "w", "attempt": 1,
            "lease_until": 1_800_000_200.0});
        assert_eq!(compare_jobs(&moved, &v1).0, Some(DiffClass::Unexplained));
        let other = json!({"id": "j", "status": "running", "worker_id": "other", "attempt": 1});
        let (class, detail) = compare_jobs(&other, &v1);
        assert_eq!(class, Some(DiffClass::Unexplained));
        assert!(detail.contains("worker_id"), "{detail}");
        let routed = json!({"id": "j", "status": "running", "worker_id": "w", "attempt": 1, "routing": {"a": 1}});
        let v1_routed = json!({"id": "j", "status": "running", "worker_id": "w", "attempt": 1, "routing": {"a": 2}});
        assert_eq!(compare_jobs(&routed, &v1_routed).0, Some(DiffClass::ExternalScorer));
    }

    #[test]
    fn configuration_is_strict() {
        let config =
            ShadowConfig::from_toml("window_days = 3\n[thresholds]\nclock_tie = 5\nrandom_token = 9\n").unwrap();
        assert_eq!(config.window_days, 3);
        assert_eq!(config.thresholds[&DiffClass::ClockTie], 5);
        assert_eq!(config.thresholds[&DiffClass::RandomToken], 9);
        assert_eq!(config.thresholds[&DiffClass::HeartbeatTiming], 500);
        for (text, error) in [
            ("[thresholds]\nunexplained = 3\n", ConfigError::UnexplainedThreshold),
            ("[thresholds]\nnope = 3\n", ConfigError::UnknownClass("nope".into())),
            ("window_days = 0\n", ConfigError::Window),
            ("window_days = 91\n", ConfigError::Window),
        ] {
            assert_eq!(ShadowConfig::from_toml(text).unwrap_err(), error, "{text}");
        }
        assert!(matches!(
            ShadowConfig::from_toml("windows = 3\n"),
            Err(ConfigError::Parse(_))
        ));
        assert_eq!(ShadowConfig::from_toml("").unwrap(), ShadowConfig::default());
    }

    fn record(at_days: i64, class: Option<DiffClass>) -> DiffRecord {
        DiffRecord {
            seq: 1,
            v1_cursor: Some(1),
            at_us: 1_800_000_000 * TsUs::SECOND + at_days * 86_400 * TsUs::SECOND,
            kind: DecisionKind::ClaimGrant,
            run_id: "run-1".into(),
            job_id: "job-1".into(),
            worker_id: Some("worker-1".into()),
            v1: "grant:job-1".into(),
            rust: "grant:job-1".into(),
            class,
            detail: String::new(),
        }
    }

    #[test]
    fn the_gate_wants_no_unexplained_and_every_class_under_its_threshold() {
        let now = TsUs(1_800_000_000 * TsUs::SECOND);
        let mut report = ShadowReport::default();
        report.add(&StepOutcome {
            records: vec![
                record(0, None),
                record(0, Some(DiffClass::HeartbeatTiming)),
                record(-2, Some(DiffClass::ClockTie)),
                // Outside the seven-day window.
                record(-9, Some(DiffClass::Unexplained)),
            ],
            skipped: vec![(now, "step_not_queued_before".into())],
            last_seq: 4,
        });
        let config = ShadowConfig::default();
        let verdict = report.gate(&config, now);
        assert!(verdict.passed, "{verdict:?}");
        assert_eq!(verdict.counts.evaluated, 3);
        assert_eq!(verdict.counts.agreed, 1);
        assert_eq!(verdict.counts.skipped["step_not_queued_before"], 1);
        assert_eq!(verdict.days_covered, 2);
        // One unexplained decision inside the window fails it, whatever the other counts are.
        report.add(&StepOutcome {
            records: vec![record(-1, Some(DiffClass::Unexplained))],
            ..StepOutcome::default()
        });
        let failed = report.gate(&config, now);
        assert!(!failed.passed);
        assert_eq!(failed.over, [(DiffClass::Unexplained, 1, 0)]);
        // A class over its threshold fails it too.
        let mut tight = config.clone();
        tight.thresholds.insert(DiffClass::ClockTie, 0);
        let mut calm = ShadowReport::default();
        calm.add(&StepOutcome {
            records: vec![record(0, Some(DiffClass::ClockTie))],
            ..StepOutcome::default()
        });
        assert_eq!(calm.gate(&tight, now).over, [(DiffClass::ClockTie, 1, 0)]);
    }

    #[test]
    fn a_record_is_redacted_and_round_trips() {
        let mut r = record(0, Some(DiffClass::Unexplained));
        r.detail = "differing fields: worker_id".into();
        let kept = redacted(r.clone());
        assert_eq!(kept, r);
        let text = serde_json::to_string(&kept).unwrap();
        assert_eq!(serde_json::from_str::<DiffRecord>(&text).unwrap(), kept);
    }
}
