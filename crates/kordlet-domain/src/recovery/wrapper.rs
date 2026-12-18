//! The controller side of recovery: v1's `_recovery_enabled`, `_recover_failure`, `_refresh_recovery_queue` and
//! `_recovery_succeeded` (`controller.py:1542-1549, 1707-2031`), as pure deciders over the view.
//!
//! v1 mutates its rows in place and stores them as it goes; here every write is an event, and a later part of the
//! same decision reads the documents with the earlier events folded in (an [`Overlay`]), exactly as v1's next
//! statement reads the row its previous statement stored. The functions other packages own (retry a step, queue a
//! step, finish a run, post an answer, eligibility, the dispatch workspace, the work-block reason, artifact
//! metadata) are reached through [`Seams`], so the recovery logic is testable on its own and the composition stays
//! in one place.

use kordlet_types::{EntityKind, IndexArg, IndexSpec, LeaseState, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use super::budget::{default_policy, observed_cost, project_policy};
use super::candidates::{Fleet, recovery_candidates};
use super::checkpoint::{ARTIFACT_KIND, recovery_points, verify_bundle};
use super::classify::classify_failure;
use super::classify::py::{PyError, PyErrorClass, PyNum, eq_opt, identity, is_hex, truthy};
use super::decide::{Behaviour, decide_recovery_with};
use super::ladders;
use super::state::{RecoveryLedger, ledger_key};
use crate::config::{Config, effective_project, effective_projects};
use crate::engine::{Ctx, Rejection, on_top};
use crate::entities::card::Card;
use crate::entities::message::Message;
use crate::entities::node::Node;
use crate::entities::project::Project;
use crate::entities::run::{BlockCause, Run, RunStatus, V1Entity};
use crate::entities::settings;
use crate::entities::step::{self, Step};
use crate::entities::worker::Worker;
use crate::pipeline::StepOptions;
use crate::prompts::{CombineParallelVars, PromptKey, PromptVars, RepairPrefixVars};
use crate::sched::eligible::Eligibility;
use crate::sched::workspace::WorkspaceDecision;
use crate::view::{self, Overlay, View};

/// The prompt clip of a repaired task (`controller.py:1873`): a repair prefix longer than this stops recovery.
pub const REPAIR_PREFIX_LIMIT: usize = 29_000;
/// The prompt clip of every recovery step (`controller.py:1939, 1953, 1967`).
pub const PROMPT_LIMIT: usize = 29_500;

/// v1 `_job(run, stage, prompt, ...)`: the queued step and its events.
pub type QueueStep = fn(&mut Ctx<'_>, &Run, &str, &str, StepOptions) -> Result<(Step, Vec<NewEvent>), Rejection>;

/// The functions of other packages that recovery calls. [`Seams::DEFAULT`] wires the real ones.
#[derive(Clone, Copy)]
pub struct Seams {
    /// v1 `_work_block_reason(run)`: why the run's work may not proceed, if it may not.
    pub block_reason: fn(&dyn View, &Config, &Run, TsUs) -> Option<String>,
    /// v1 `_eligible(step, run, workers, jobs)`: the eligible workers, preferred ones first-only as v1; with
    /// `count_running` false, as v1's call with no jobs (capacity and parallel caps ignored).
    pub eligible: fn(&dyn View, &Config, &Step, bool, TsUs) -> Vec<Worker>,
    /// v1 `_workspace(step, run)`; `Err` is its `ValueError` text.
    pub workspace: fn(&dyn View, &Config, &Step) -> Result<Value, String>,
    /// v1 `_artifact_meta(id)`: an artifact's metadata document.
    pub artifact: fn(&dyn View, &str) -> Option<Value>,
    /// v1 `_retry(run, step, reason)`.
    pub retry_step: fn(&mut Ctx<'_>, &Run, &Step, &str) -> Vec<NewEvent>,
    /// v1 `_job(run, stage, prompt, ...)`.
    pub queue_step: QueueStep,
    /// v1 `_finish_run(run, status, summary)`.
    pub finish_run: fn(&mut Ctx<'_>, &Run, RunStatus, &str, Option<BlockCause>) -> Vec<NewEvent>,
    /// v1 `_answer_message(run, step, text, status, source)`.
    pub answer_message: fn(&mut Ctx<'_>, &Run, &Step, &str, &str, &str) -> Vec<NewEvent>,
}

impl Seams {
    /// The real seams.
    pub const DEFAULT: Seams = Seams {
        block_reason: no_block_reason,
        eligible: eligible_workers,
        workspace: dispatch_workspace,
        artifact: artifact_metadata,
        retry_step: crate::operator::retry_step,
        queue_step: crate::pipeline::queue_step,
        finish_run: crate::pipeline::finish_run,
        answer_message: crate::answers::answer_message,
    };
}

/// The work-block reason. No package exposes v1's `run_block_reason` (`swarmhub/ci_recovery.py:162-182` with
/// `task_management.run_block_reason`) as a domain seam yet; until one does, recovery sees no block here and the
/// failure routing and the eligibility seam, which v1 also guards with it, carry the check.
fn no_block_reason(_: &dyn View, _: &Config, _: &Run, _: TsUs) -> Option<String> {
    None
}

/// Artifact metadata documents are entities of kind `artifact`, one per v1 `artifacts/<id>.json`.
fn artifact_metadata(view: &dyn View, id: &str) -> Option<Value> {
    view.entity(ARTIFACT_KIND, id)
}

/// v1's `_workspace` does not depend on a worker, so the seam takes none.
fn dispatch_workspace(view: &dyn View, config: &Config, step: &Step) -> Result<Value, String> {
    match crate::sched::workspace::workspace_of(view, config, step) {
        WorkspaceDecision::Ready(value) => Ok(value),
        WorkspaceDecision::Refused(text) => Err(text),
    }
}

/// v1 `_eligible` over every worker through the per-worker seam: the eligible workers that did not fail this step
/// before, or every eligible worker when all did (`controller.py:548-549`).
fn eligible_workers(view: &dyn View, config: &Config, step: &Step, count_running: bool, now: TsUs) -> Vec<Worker> {
    let idle = IdleView(view);
    let view: &dyn View = if count_running { view } else { &idle };
    let mut preferred = Vec::new();
    let mut fallback = Vec::new();
    for worker in view.workers() {
        match crate::sched::eligible::eligible(view, step, &worker, config, now) {
            Eligibility::Eligible { preferred: true } => preferred.push(worker),
            Eligibility::Eligible { preferred: false } => fallback.push(worker),
            Eligibility::Ineligible { .. } => {}
        }
    }
    if preferred.is_empty() { fallback } else { preferred }
}

/// A view in which no step is running: v1's `_eligible(..., jobs=[])`, which counts no capacity.
struct IdleView<'a>(&'a dyn View);

fn running(doc: &Value) -> bool {
    doc.get("status").and_then(Value::as_str) == Some("running")
}

impl View for IdleView<'_> {
    fn run(&self, id: &str) -> Option<Run> {
        self.0.run(id)
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.0.step(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        let mut steps = self.0.steps_of_run(run_id);
        steps.retain(|s| s.status() != Some(step::StepStatus::Running));
        steps
    }
    fn card(&self, id: &str) -> Option<Card> {
        self.0.card(id)
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        self.0.worker(id)
    }
    fn workers(&self) -> Vec<Worker> {
        self.0.workers()
    }
    fn node(&self, id: &str) -> Option<Node> {
        self.0.node(id)
    }
    fn project(&self, id: &str) -> Option<Project> {
        self.0.project(id)
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.0.setting(key)
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.0.queued_steps()
    }
    fn running_steps(&self) -> Vec<Step> {
        Vec::new()
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.0.nonterminal_runs()
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
        self.0.messages_of_run(run_id)
    }
    fn idem(&self, scope: &str, key: &str) -> Option<kordlet_types::IdemReceipt> {
        self.0.idem(scope, key)
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        self.0.entity(kind, id)
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<kordlet_types::EntityDoc> {
        let mut docs = self.0.query(index, args);
        docs.retain(|d| d.kind != step::KIND || !running(&d.doc));
        docs
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        self.0.lease(step_id)
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        self.0.worker_seen(worker_id)
    }
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
        self.0.volatile(kind, id, key)
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.0.ordinal(kind, id)
    }
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        self.0.index_spec(name)
    }
}

/// `time.time()`: epoch seconds as a float.
fn secs(now: TsUs) -> f64 {
    now.0 as f64 / 1_000_000.0
}

fn float(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
}

/// v1 `now()`: `datetime.now(timezone.utc).isoformat()`.
pub fn v1_now(now: TsUs) -> String {
    let text = kordlet_types::rfc3339(now);
    let text = text.strip_suffix('Z').unwrap_or(&text).to_string();
    let text = text.strip_suffix(".000000").map(str::to_string).unwrap_or(text);
    format!("{text}+00:00")
}

/// Python's `str.capitalize`.
fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect(),
        None => String::new(),
    }
}

/// Python's `text[:n]`.
fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Python's `text[-n:]`.
fn tail(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

fn text_of<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The decision's events so far, and reads of the documents with them folded in.
struct Tx {
    events: Vec<NewEvent>,
}

impl Tx {
    fn overlay<'v>(&self, base: &'v dyn View) -> Overlay<'v> {
        let mut overlay = Overlay::new(base);
        overlay.apply_events(&self.events);
        overlay
    }

    fn run(&self, base: &dyn View, id: &str) -> Option<Run> {
        self.overlay(base).run(id)
    }

    fn step(&self, base: &dyn View, id: &str) -> Option<Step> {
        self.overlay(base).step(id)
    }

    /// Runs another package's decider on the documents as they are now.
    fn call(&mut self, ctx: &mut Ctx<'_>, f: impl FnOnce(&mut Ctx<'_>) -> Vec<NewEvent>) {
        let more = on_top(ctx, &self.events, f);
        self.events.extend(more);
    }

    /// v1's `store.put(table, row)` of a whole document: every change from the current document to `after`.
    fn put<T: V1Entity>(&mut self, base: &dyn View, after: &T) {
        let Some(id) = after.doc_id() else {
            return;
        };
        let overlay = self.overlay(base);
        let before = view::doc_from_view(&overlay, &T::KIND, &id).and_then(|d| T::from_v1(&d.doc).ok());
        if let Some(event) = view::put(before.as_ref(), after) {
            self.events.push(event);
        }
    }

    fn put_value<T: V1Entity>(&mut self, base: &dyn View, doc: &Value) {
        if let Ok(entity) = T::from_v1(doc) {
            self.put(base, &entity);
        }
    }

    fn event(&mut self, kind: &str, data: Value, run_id: &str) {
        let data = data.as_object().cloned().unwrap_or_default();
        if let Some(event) = view::v1_event(kind, data, Some(run_id)) {
            self.events.push(event);
        }
    }
}

/// v1 `_recovery_enabled(run)`: not for brainstorms; on for a managed project unless its enrollment turns it off,
/// and for any project whose enrollment turns it on.
pub fn enabled(view: &dyn View, config: &Config, run: &Run) -> bool {
    if run.kind.as_deref() == Some("brainstorm") {
        return false;
    }
    let projects = effective_projects(view, config);
    let project = projects.get(run.project()).cloned().unwrap_or(json!({}));
    let settings = project.get("recovery").cloned().unwrap_or(json!({}));
    if settings.is_object() && settings.get("enabled") == Some(&Value::Bool(false)) {
        return false;
    }
    truthy(project.get("managed")) || (settings.is_object() && settings.get("enabled") == Some(&Value::Bool(true)))
}

/// An exception inside `_recover_failure`'s guarded block, as v1 reports it: a `ValueError`'s text, else the class.
struct Fault(String);

impl From<PyError> for Fault {
    fn from(e: PyError) -> Fault {
        match e.class {
            PyErrorClass::ValueError => Fault(clip(&e.message, 200)),
            _ => Fault(e.class_name().to_string()),
        }
    }
}

impl From<String> for Fault {
    fn from(text: String) -> Fault {
        Fault(clip(&text, 200))
    }
}

impl From<Rejection> for Fault {
    fn from(r: Rejection) -> Fault {
        match r {
            Rejection::BadRequest(text) | Rejection::Forbidden(text) | Rejection::Conflict(text) => {
                Fault(clip(&text, 200))
            }
            Rejection::NotFound => Fault("KeyError".to_string()),
            Rejection::RateLimited => Fault("RateLimited".to_string()),
        }
    }
}

/// The plan-stage part of v1 `_validate_git` (`controller.py:1273-1293`) that the replan base pin runs on a failed
/// plan's unchanged read-only receipt.
fn validate_plan_receipt(run: &Value, git: &Map<String, Value>) -> Result<(), String> {
    for key in ["base_commit", "head"] {
        let value = git.get(key).and_then(Value::as_str).unwrap_or_default();
        if value.is_empty() {
            return Err("Successful stages require source revision evidence".to_string());
        }
        if !is_hex(value, 40) {
            return Err("Invalid Git revision evidence".to_string());
        }
    }
    let continuation = run.get("continuation").cloned().unwrap_or(json!({}));
    if continuation.get("seed_mode").and_then(Value::as_str) == Some("snapshot")
        && !eq_opt(git.get("head"), continuation.get("source_head"))
    {
        return Err("Follow-up planner must use its exact verified source".to_string());
    }
    Ok(())
}

/// The executor whose kit a failed step's recovery ladder comes from: the one whose kit rendered its prompt (its
/// [`crate::prompts::KIT_EXECUTOR`] marker), else the executor it ran on, so the ladder is the kit its attempt ran on.
fn ladder_executor(job: &Value) -> &str {
    job.as_object()
        .and_then(crate::prompts::marker)
        .unwrap_or_else(|| text_of(job, "harness"))
}

/// The seconds until the reset a failed step's result reports (a quota window's `reset_at`, as epoch seconds or an
/// RFC 3339 time, or a `retry_after_s` / `retry_after` duration), looked up where workers report it: the failure, the
/// result data, the result. `None` when none is reported. Worker data, not authority: the ladder refuses a reset that
/// is not in the future and caps the rest ([`ladders::ParkHints`]).
fn reported_reset_in(job: &Value, now: f64) -> Option<f64> {
    let result = job.get("result")?;
    let data = result.get("data").unwrap_or(&Value::Null);
    let failure = data
        .get("failure")
        .or_else(|| result.get("failure"))
        .unwrap_or(&Value::Null);
    let places = [failure, data, result];
    let at = places.iter().find_map(|p| match p.get("reset_at") {
        // A value past 1e11 is epoch milliseconds (seconds that large are thousands of years away).
        Some(Value::Number(n)) => n.as_f64().map(|v| if v > 1e11 { v / 1000.0 } else { v }),
        Some(Value::String(t)) => kordlet_types::parse_rfc3339(&t.replace('Z', "+00:00")).map(|ts| ts.0 as f64 / 1e6),
        _ => None,
    });
    let after = || {
        places.iter().find_map(|p| {
            ["retry_after_s", "retry_after"]
                .iter()
                .find_map(|k| p.get(*k).and_then(Value::as_f64))
        })
    };
    at.map(|at| at - now).or_else(after).filter(|s| s.is_finite())
}

/// Drops the kit a ladder decision recorded when a wrapper rule replaces that decision, so a recorded decision names
/// a kit only when the kit's ladder made it.
fn unset_kit(decision: &mut Value) {
    if let Some(map) = decision.as_object_mut() {
        map.remove("kit_hash");
        map.remove("kit_layers");
    }
}

struct Facts {
    decision: Value,
    classification: Value,
    policy: Value,
    /// `RecoveryLadders`: the history entry of the one policy renewal this decision took ([`ladders::renewal`]).
    renewal: Option<Value>,
}

/// v1 `_recover_failure(run, job)` with the real seams: `None` when recovery does not handle this failure (v1
/// returns `False`), else the events of the one deterministic recovery transition.
pub fn recover_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Vec<NewEvent>> {
    recover_failure_with(ctx, run, step, &Seams::DEFAULT)
}

/// [`recover_failure`] through the given seams.
pub fn recover_failure_with(ctx: &mut Ctx<'_>, run: &Run, step: &Step, seams: &Seams) -> Option<Vec<NewEvent>> {
    recover(ctx, run, step, seams, None).map(|(events, _)| events)
}

/// What taking a stop's default did ([`take_default`]).
#[derive(Debug, Clone, PartialEq)]
pub struct DefaultTaken {
    pub events: Vec<NewEvent>,
    /// Whether the decision was the default; otherwise what v1 or the ladder decides now (a stop for a spent budget,
    /// a wait) was done instead.
    pub taken: bool,
}

/// With `RecoveryLadders`: takes the default `remedy` of the owner decision a recovery ladder stopped `step` on
/// ([`ladders::default_for`]), as the recovery transition of the same failure decided again
/// ([`ladders::take_default`]): the default runs through the same machinery as any automatic recovery (the target and
/// checkpoint v1 prepares, v1's budget label, the history entry), so it resets no budget and is counted like any
/// applied attempt. `None` when recovery does not handle the failure now (the work is blocked, recovery is off).
pub fn take_default(ctx: &mut Ctx<'_>, run: &Run, step: &Step, remedy: ladders::Remedy) -> Option<DefaultTaken> {
    take_default_with(ctx, run, step, &Seams::DEFAULT, remedy)
}

/// [`take_default`] through the given seams.
pub fn take_default_with(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    seams: &Seams,
    remedy: ladders::Remedy,
) -> Option<DefaultTaken> {
    if !ctx.flags.on(kordlet_types::Flag::RecoveryLadders) {
        return None;
    }
    let (events, decision) = recover(ctx, run, step, seams, Some(remedy))?;
    let taken = text_of(&decision, "reason").ends_with(&format!(":{}", ladders::DEFAULT_RUNG))
        && ["retry", "failover", "repair", "replan"].contains(&text_of(&decision, "action"));
    Some(DefaultTaken { events, taken })
}

/// The recovery transition, with a stop's default to take (`forced`): its events and the decision it applied.
fn recover(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    seams: &Seams,
    forced: Option<ladders::Remedy>,
) -> Option<(Vec<NewEvent>, Value)> {
    if (seams.block_reason)(ctx.view, ctx.config, run, ctx.now).is_some() || !enabled(ctx.view, ctx.config, run) {
        return None;
    }
    let now = secs(ctx.now);
    let run_id = run.id().to_string();
    let job_id = step.id().to_string();
    let mut tx = Tx { events: Vec::new() };
    let key = ledger_key(&run_id);
    let mut state = RecoveryLedger::from_v1(ctx.view.setting(&key).as_ref());
    let jobs: Vec<Value> = ctx.view.steps_of_run(&run_id).iter().map(Step::to_v1).collect();
    let job = step.to_v1();
    let attempt = step.attempt();
    let mut run_doc = run.to_v1();
    let stage = step.stage().to_string();
    let facts = gather(ctx, seams, &mut tx, &mut run_doc, &job, &jobs, &state, now, forced);
    let Facts {
        mut decision,
        classification,
        policy,
        renewal,
    } = facts.unwrap_or_else(|Fault(detail)| {
        let failure_id = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            format!("{job_id}:{attempt}").as_bytes(),
        ));
        Facts {
            decision: json!({"action": "stop", "reason": "recovery_configuration_or_checkpoint_invalid",
                "category": "integrity", "budget": null, "failure_id": failure_id, "detail": detail}),
            classification: json!({"category": "integrity", "failure_kind": "unknown"}),
            policy: json!({}),
            renewal: None,
        }
    });
    if let Some(entry) = renewal {
        state.history.push(entry);
    }
    let pnum =
        |key: &str, default: i64| -> PyNum { policy.get(key).and_then(PyNum::of).unwrap_or(PyNum::Int(default)) };
    let mut action = text_of(&decision, "action").to_string();
    if action == "none" {
        if state.waiting.remove(&job_id).is_some() {
            tx.events.push(settings::put(&key, state.to_v1()));
        }
        return Some((tx.events, decision));
    }
    let failure_id = text_of(&decision, "failure_id").to_string();
    let applied_actions = ["retry", "failover", "repair", "replan"];
    // Steps that would race a repair or replan: running work, and queued work that is ready to run.
    let mut descendants = vec![job_id.clone()];
    let implement_repair = action == "repair" && stage == "implement";
    if implement_repair {
        for _ in 0..24 {
            let children: Vec<String> = jobs
                .iter()
                .filter(|item| {
                    item.get("depends_on").and_then(Value::as_array).is_some_and(|deps| {
                        deps.iter()
                            .any(|d| d.as_str().is_some_and(|d| descendants.iter().any(|x| x == d)))
                    })
                })
                .map(|item| text_of(item, "id").to_string())
                .collect();
            if children.iter().all(|c| descendants.contains(c)) {
                break;
            }
            for child in children {
                if !descendants.contains(&child) {
                    descendants.push(child);
                }
            }
        }
    }
    let status_of = |item: &Value| text_of(item, "status").to_string();
    let conflicts = jobs.iter().any(|item| {
        let id = text_of(item, "id");
        let item_stage = text_of(item, "stage");
        if item_stage == "answer" {
            return false;
        }
        if implement_repair {
            status_of(item) == "running" && (descendants.iter().any(|d| d == id) || item_stage != "implement")
        } else {
            status_of(item) == "running"
                || (status_of(item) == "queued"
                    && !descendants.iter().any(|d| d == id)
                    && item
                        .get("depends_on")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .all(|dep| {
                            jobs.iter()
                                .find(|j| eq_opt(j.get("id"), Some(dep)))
                                .is_some_and(|j| status_of(j) == "succeeded")
                        }))
        }
    });
    if (action == "repair" || action == "replan") && conflicts {
        let mut first = PyNum::Float(now);
        for item in &state.history {
            if text_of(item, "failure_id") == failure_id
                && text_of(item, "action") == "wait"
                && let Some(at) = item.get("at").and_then(PyNum::of)
            {
                first = PyNum::min(first, at);
            }
        }
        let exhausted = PyNum::Float(now).minus(first).ge(pnum("max_wait_s", 300));
        let (next, reason) = if exhausted {
            ("stop", "workflow_jobs_wait_budget_exhausted")
        } else {
            ("wait", "workflow_jobs_active")
        };
        unset_kit(&mut decision);
        set(&mut decision, "action", json!(next));
        set(&mut decision, "reason", json!(reason));
        set(&mut decision, "budget", Value::Null);
        set(&mut decision, "retry_after_s", json!(5));
        action = next.to_string();
    }
    let idea = text_of(&run_doc, "idea").to_string();
    let mut task_repair_prefix = None;
    // (the original task's kit marker, the repair text's kit marker) of an implement repair.
    let mut repair_markers: Option<(Option<String>, Option<String>)> = None;
    if action == "repair" && stage == "implement" {
        let original = job
            .get("recovery_original_prompt")
            .or_else(|| job.get("prompt"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let vars = PromptVars::RepairPrefix(RepairPrefixVars {
            idea: idea.clone(),
            original_task: original,
        });
        // The repair text quotes the original task. When a kit's layers rendered that original, the prefix is
        // rendered by the same executor's kit, so one kit made every kit-rendered part of the text; otherwise (the
        // original came from the builtin kit) by the executor the repair is re-queued on, the decision's target.
        // The marker the render answers is what the claim records ([`crate::prompts::step_kit`]).
        let original_marker = repair_original_marker(job.as_object());
        let target_harness = decision.get("target").and_then(|t| t.get("harness"));
        let harness = original_marker
            .clone()
            .unwrap_or_else(|| target_harness.and_then(Value::as_str).unwrap_or_default().to_string());
        let (prefix, marker) = match run_doc.as_object() {
            Some(run) => {
                let (rendered, marker) = crate::prompts::render_step_marked(ctx, run, &harness, &vars);
                (rendered.text, marker)
            }
            None => (ctx.prompts.render(PromptKey::RepairPrefix, &vars).text, None),
        };
        repair_markers = Some((original_marker, marker));
        if prefix.chars().count() > REPAIR_PREFIX_LIMIT {
            unset_kit(&mut decision);
            set(&mut decision, "action", json!("stop"));
            set(&mut decision, "reason", json!("repair_scope_budget_exhausted"));
            set(&mut decision, "category", json!("authority"));
            set(&mut decision, "budget", Value::Null);
            action = "stop".to_string();
        }
        task_repair_prefix = Some(prefix);
    }
    if truthy(ctx.view.setting("paused").as_ref()) && applied_actions.contains(&action.as_str()) {
        unset_kit(&mut decision);
        set(&mut decision, "action", json!("wait"));
        set(&mut decision, "reason", json!("controller_paused"));
        set(&mut decision, "budget", Value::Null);
        set(&mut decision, "retry_after_s", json!(15));
        action = "wait".to_string();
    }
    let applied = applied_actions.contains(&action.as_str());
    if !state
        .history
        .iter()
        .any(|item| text_of(item, "failure_id") == failure_id && text_of(item, "action") == action)
    {
        let mut entry = decision.clone();
        set(&mut entry, "applied", json!(applied));
        state.history.push(entry);
    }
    state.waiting.remove(&job_id);
    let counts = decision
        .get("evidence")
        .and_then(|e| e.get("counts"))
        .cloned()
        .unwrap_or(json!({}));
    let budget = decision
        .get("budget")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty())
        .unwrap_or("infrastructure")
        .to_string();
    let limit_key = match budget.as_str() {
        "code" => "max_code_repairs",
        "replan" => "max_replans",
        _ => "max_infrastructure_retries",
    };
    let reason = text_of(&decision, "reason").to_string();
    let count = counts.get(&budget).and_then(PyNum::of).map_or(0, |n| match n {
        PyNum::Int(i) => i,
        PyNum::Float(f) => f.trunc() as i64,
    });
    let limit = policy
        .get(limit_key)
        .cloned()
        .unwrap_or_else(|| default_policy()[limit_key].clone());
    let mut public = json!({
        "status": if action == "stop" { "needs_owner" } else if action == "wait" { "waiting" } else { "queued" },
        "reason_code": reason, "summary": format!("Automatic recovery: {}", reason.replace('_', " ")),
        "job_id": job_id, "stage": stage, "attempt": count + i64::from(applied), "limit": limit,
        "requires_owner": action == "stop", "updated_at": v1_now(ctx.now), "next_action": null,
    });
    if reason == "cost_budget_exhausted" {
        let cost = decision["evidence"]["observed_cost_usd"].clone();
        let rounded = match PyNum::of(&cost) {
            Some(PyNum::Float(f)) => format!("{f:.2}").parse::<f64>().map_or(Value::Null, float),
            _ => cost,
        };
        set(&mut public, "observed_cost_usd", rounded);
        let limit = policy.get("max_cost_usd").cloned().unwrap_or(json!(25));
        set(&mut public, "cost_limit_usd", limit);
    }
    let category = text_of(&classification, "category").to_string();
    let kind = classification
        .get("failure_kind")
        .and_then(Value::as_str)
        .unwrap_or(&category)
        .to_string();
    let mut cause = match kind.as_str() {
        "quota" => "Quota unavailable",
        "authentication" => "Account sign-in unavailable",
        "runtime" => "Runtime unavailable",
        "dependency" => "Dependency setup unavailable",
        "model" => "Model unavailable",
        "network" => "Connection unavailable",
        "evidence" => "Review evidence transport unavailable",
        "context" => "Archived context unavailable",
        "plan" => "Plan needs correction",
        "review" => "Review found source issues",
        "test" => "Tests found source issues",
        _ if category == "code" => "Checks found source issues",
        _ => "Stage could not finish",
    }
    .to_string();
    let combine = classification.get("reason").and_then(Value::as_str) == Some("dependency_merge_conflict");
    if combine {
        cause = "Parallel steps changed the same lines".to_string();
    }
    let target = decision.get("target").cloned().unwrap_or(json!({}));
    let target_harness = target.get("harness").cloned().unwrap_or(Value::Null);
    let executor = match &target_harness {
        Value::String(h) if h == "codex" => "Codex",
        Value::String(h) if h == "claude" => "Claude",
        Value::Null => "trusted commands",
        _ => "agent",
    };
    let stage_title = capitalize(&stage);
    let summary = if applied {
        let verb = if combine {
            "combining them".to_string()
        } else if action == "retry" || action == "failover" {
            format!("resuming {stage_title}")
        } else if action == "repair" {
            "repairing the exact tested source".to_string()
        } else {
            "replanning".to_string()
        };
        format!("{cause}; {verb} with {executor} on {}.", text_of(&target, "worker_id"))
    } else if action == "wait" {
        if reason == "workflow_jobs_active" {
            "Waiting for current workflow jobs before automatic recovery.".to_string()
        } else if reason.contains("reconciliation") {
            format!("Waiting to reconcile the previous {stage_title} outcome before retrying.")
        } else if let Some((code, _)) = reason.strip_prefix("ladder:").and_then(|r| r.rsplit_once(':')) {
            // A recovery ladder's wait names the failure it waits out, not a missing worker.
            format!(
                "Waiting out {} before retrying {stage_title}.",
                code.replace(['.', '_'], " ")
            )
        } else {
            format!("Waiting for an eligible worker for {stage_title}.")
        }
    } else if reason == "manual_lane_code_action_required" {
        format!("Manual {stage_title} found source changes to make; choose Repair in Implement.")
    } else {
        format!(
            "Automatic recovery stopped: {}. Existing checks and source evidence remain required.",
            reason.replace('_', " ")
        )
    };
    set(&mut public, "summary", json!(summary));
    set(&mut public, "last_failure_category", json!(kind));
    if let Some(detail) = decision.get("detail").filter(|d| truthy(Some(d))) {
        set(&mut public, "detail", detail.clone());
    }
    let retry_after = pnum("retry_after_s", 15);
    let lane = run_doc.get("execution_mode").and_then(Value::as_str) == Some("lane");
    let mut run_status: Option<&str> = None;
    let mut run_extra: Option<(Value, Value)> = None; // (status, summary) of a lane state change
    if action == "wait" {
        let retry = decision
            .get("retry_after_s")
            .and_then(PyNum::of)
            .unwrap_or(PyNum::Int(15));
        let not_before = now + PyNum::max(PyNum::Int(1), retry).as_f64();
        set(&mut public, "not_before", float(not_before));
        state.waiting.insert(
            job_id.clone(),
            json!({"failure_id": failure_id, "not_before": float(not_before)}),
        );
        if stage != "answer" {
            run_status = Some(match stage.as_str() {
                "plan" => "planning",
                "implement" => "implementing",
                "test" => "testing",
                "review" => "reviewing",
                _ => "blocked",
            });
        }
    } else if action == "retry" || action == "failover" {
        let current_run = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone());
        let current = tx.step(ctx.view, &job_id).unwrap_or_else(|| step.clone());
        tx.call(ctx, |c| {
            (seams.retry_step)(c, &current_run, &current, "automatic_infrastructure_recovery")
        });
        let mut updated = tx.step(ctx.view, &job_id).unwrap_or_else(|| step.clone()).to_v1();
        let not_before = now + retry_after.as_f64();
        // The prompt stays as rendered, and so does its kit marker: the claim records the kit that rendered it.
        set(&mut updated, "harness", target_harness.clone());
        set(&mut updated, "recovery_target", target.clone());
        set(&mut updated, "recovery_failure_id", json!(failure_id));
        set(&mut updated, "recovery_not_before", float(not_before));
        set(&mut public, "not_before", float(not_before));
        tx.put_value::<Step>(ctx.view, &updated);
        if stage != "answer" {
            run_status = Some(if stage == "plan" { "planning" } else { "running" });
        }
    } else if action == "repair" && stage == "implement" {
        let original = job
            .get("recovery_original_prompt")
            .or_else(|| job.get("prompt"))
            .cloned()
            .unwrap_or(Value::Null);
        let prefix = task_repair_prefix.unwrap_or_default();
        let current_run = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone());
        let current = tx.step(ctx.view, &job_id).unwrap_or_else(|| step.clone());
        tx.call(ctx, |c| {
            (seams.retry_step)(c, &current_run, &current, "automatic_task_code_repair")
        });
        let mut updated = tx.step(ctx.view, &job_id).unwrap_or_else(|| step.clone()).to_v1();
        let point = decision.get("checkpoint").cloned().unwrap_or(json!({}));
        let failure_summary = updated
            .get("result")
            .and_then(|r| r.get("summary"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let room = PROMPT_LIMIT.saturating_sub(prefix.chars().count());
        let not_before = now + retry_after.as_f64();
        set(
            &mut updated,
            "prompt",
            json!(format!("{prefix}{}", clip(&failure_summary, room))),
        );
        set(&mut updated, "recovery_original_prompt", original);
        set(&mut updated, "recovery_action", json!("repair"));
        set(&mut updated, "recovery_failure_id", json!(failure_id));
        set(&mut updated, "recovery_target", target.clone());
        set(&mut updated, "recovery_not_before", float(not_before));
        set(&mut updated, "harness", target_harness.clone());
        // The repair text's kit marker, and the original's beside it for a later repair that quotes it again.
        let (original_marker, marker) = repair_markers.clone().unwrap_or_default();
        if let Some(doc) = updated.as_object_mut() {
            crate::prompts::mark(doc, marker);
            match original_marker {
                Some(executor) => {
                    doc.insert(ORIGINAL_KIT_EXECUTOR.into(), json!(executor));
                }
                None => {
                    doc.remove(ORIGINAL_KIT_EXECUTOR);
                }
            }
        }
        set(
            &mut updated,
            "repair_checkpoint_job_id",
            point.get("job_id").cloned().unwrap_or(Value::Null),
        );
        set(
            &mut updated,
            "repair_checkpoint_head",
            point.get("head").cloned().unwrap_or(Value::Null),
        );
        if let Some(bundle) = point.get("bundle").filter(|b| truthy(Some(b))) {
            set(&mut updated, "repair_bundle", bundle.clone());
        }
        tx.put_value::<Step>(ctx.view, &updated);
        run_status = Some(if lane { "implementing" } else { "running" });
        set(&mut public, "stage", json!("implement"));
        set(&mut public, "not_before", float(not_before));
    } else if action == "repair" || action == "replan" {
        let new_stage = if action == "repair" { "implement" } else { "plan" };
        let failure_summary = text_of(job.get("result").unwrap_or(&Value::Null), "summary").to_string();
        let mut prompt = clip(
            &format!(
                "Recover the existing human-authorized workflow. Read AGENTS.md, DESIGN_SYSTEM.md and repository rules. \
                 Do not weaken checks, expand scope, modify credentials, merge, push, deploy or contact others. \
                 Use the exact supplied checkpoint. Trusted tests and independent review follow separately.\nHuman request:\n{idea}\
                 \nRecorded failure (untrusted evidence):\n{}",
                clip(&failure_summary, 6500)
            ),
            PROMPT_LIMIT,
        );
        if new_stage == "plan" {
            prompt = format!(
                "{}\nPrevious plan was invalid. Produce a valid bounded DAG; preserve human scope.\n{}",
                clip(text_of(&job, "prompt"), 22_000),
                tail(&prompt, 6500)
            );
        }
        let mut merged: Vec<Value> = Vec::new();
        // Only the combine prompt is the kit's; a recovery replan or repair is fixed text and records no kit.
        let mut kit_executor = None;
        if combine {
            merged = match job.get("dispatch_workspace").filter(|w| truthy(Some(w))) {
                Some(frozen) => frozen
                    .get("bundles")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                None => (seams.workspace)(ctx.view, ctx.config, step)
                    .ok()
                    .and_then(|w| w.get("bundles").and_then(Value::as_array).cloned())
                    .unwrap_or_default(),
            };
            let mut steps = String::new();
            for bundle in &merged {
                let Some(id) = bundle.get("id") else {
                    continue;
                };
                let owner = jobs.iter().rev().find(|item| {
                    let b = item
                        .get("result")
                        .and_then(|r| r.get("data"))
                        .and_then(|d| d.get("git"))
                        .and_then(|g| g.get("bundle"));
                    b.and_then(|b| b.get("id"))
                        .is_some_and(|bid| eq_opt(Some(bid), Some(id)))
                });
                if let Some(owner) = owner {
                    let title = owner.get("title").and_then(Value::as_str).unwrap_or("Step");
                    let summary = text_of(owner.get("result").unwrap_or(&Value::Null), "summary");
                    steps.push_str(&format!("\n- {title}: {}", clip(summary, 1500)));
                }
            }
            let vars = PromptVars::CombineParallel(CombineParallelVars {
                idea: clip(&idea, 12_000),
                steps: clip(&steps, 12_000),
                failure: clip(&failure_summary, 2000),
            });
            let (rendered, marker) = match run_doc.as_object() {
                Some(run) => {
                    crate::prompts::render_step_marked(ctx, run, target_harness.as_str().unwrap_or_default(), &vars)
                }
                None => (ctx.prompts.render(PromptKey::CombineParallel, &vars), None),
            };
            prompt = clip(&rendered.text, PROMPT_LIMIT);
            kit_executor = marker;
        }
        if action == "repair" {
            let mut current = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone());
            let cycle = current.cycle.value_or(0) + 1;
            current.cycle.set(cycle);
            tx.put(ctx.view, &current);
        }
        let current_run = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone());
        let opts = StepOptions {
            title: Some(if combine {
                "Combine parallel changes".to_string()
            } else {
                format!("Automatic {action}")
            }),
            harness: target_harness.as_str().map(str::to_string),
            kit_executor,
            ..StepOptions::default()
        };
        let queued = on_top(ctx, &tx.events, |c| {
            (seams.queue_step)(c, &current_run, new_stage, &prompt, opts)
        });
        match queued {
            Ok((new_step, events)) => {
                tx.events.extend(events);
                let new_id = new_step.id().to_string();
                let mut new_job = tx.step(ctx.view, &new_id).unwrap_or(new_step).to_v1();
                let not_before = now + retry_after.as_f64();
                let mut target = target.clone();
                if new_stage == "implement" {
                    // An implementation the plan pinned to machines (or to capabilities such as a desktop) is repaired
                    // there too: a repair elsewhere cannot do what the step needs (a Windows desktop validation on a
                    // Mac). A recovery target on another machine is dropped, keeping only its agent.
                    // DESKTOP-AGENTS-01: so does its need for an agent with computer use.
                    let meant = new_job
                        .get("harness")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(pin) = crate::sched::fallback::implementation_pin(ctx.view, &run_id, &meant) {
                        if let Some(agents) = pin.desktop {
                            set(&mut new_job, crate::sched::fallback::STEP_DESKTOP_AGENTS, agents);
                        }
                        if let Some(agent) = pin.harness {
                            set(&mut new_job, "harness", json!(agent));
                            if let Some(map) = target.as_object_mut() {
                                map.insert("harness".to_string(), json!(agent));
                            }
                        }
                        let mut requirements = new_job
                            .get("requirements")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        requirements.extend(pin.requirements);
                        let machines = requirements.get("machines").cloned().unwrap_or(Value::Null);
                        set(&mut new_job, "requirements", Value::Object(requirements));
                        let elsewhere = target
                            .get("worker_id")
                            .and_then(Value::as_str)
                            .and_then(|w| ctx.view.worker(w))
                            .map(|w| w.to_v1())
                            .is_some_and(|w| {
                                let machine = w.get("machine").cloned().unwrap_or(Value::Null);
                                !machines.as_array().is_some_and(|list| list.contains(&machine))
                            });
                        if elsewhere && let Some(map) = target.as_object_mut() {
                            map.remove("worker_id");
                        }
                    }
                }
                set(&mut new_job, "recovery_target", target.clone());
                set(&mut new_job, "recovery_failure_id", json!(failure_id));
                set(&mut new_job, "recovery_not_before", float(not_before));
                set(&mut new_job, "recovery_action", json!(action));
                if combine {
                    set(&mut new_job, "repair_from_job_id", json!(job_id));
                    set(&mut new_job, "merge_bundles", Value::Array(merged));
                } else if action == "repair" {
                    let point = decision.get("checkpoint").cloned().unwrap_or(json!({}));
                    set(&mut new_job, "repair_from_job_id", json!(job_id));
                    set(
                        &mut new_job,
                        "repair_checkpoint_job_id",
                        point.get("job_id").cloned().unwrap_or(Value::Null),
                    );
                    set(
                        &mut new_job,
                        "repair_checkpoint_head",
                        point.get("head").cloned().unwrap_or(Value::Null),
                    );
                    if let Some(bundle) = point.get("bundle").filter(|b| truthy(Some(b))) {
                        set(&mut new_job, "repair_bundle", bundle.clone());
                    }
                }
                if lane {
                    // board `_assign`: the card's worker pins the new step.
                    let card = ctx.view.card(text_of(&run_doc, "card_id")).map(|c| c.to_v1());
                    if let Some(worker) = card
                        .as_ref()
                        .and_then(|c| c.get("assignee"))
                        .and_then(|a| a.get("worker_id"))
                        .filter(|w| truthy(Some(w)))
                    {
                        let mut requirements = new_job
                            .get("requirements")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        requirements.insert("worker_id".to_string(), worker.clone());
                        set(&mut new_job, "requirements", Value::Object(requirements));
                    }
                    let lane_summary = if combine {
                        "Combining parallel changes".to_string()
                    } else {
                        format!("Automatic {action} queued")
                    };
                    let status = if new_stage == "implement" {
                        "implementing"
                    } else {
                        "planning"
                    };
                    run_extra = Some((json!(status), json!(clip(&lane_summary, 12_000))));
                    if let Some(mut card) = card {
                        set(&mut card, "lane", json!(new_stage));
                        set(&mut card, "requested_lane", json!(new_stage));
                        set(&mut card, "updated_at", json!(v1_now(ctx.now)));
                        tx.put_value::<Card>(ctx.view, &card);
                    }
                } else {
                    run_status = Some(if new_stage == "implement" {
                        "running"
                    } else {
                        "planning"
                    });
                }
                tx.put_value::<Step>(ctx.view, &new_job);
                if action == "replan" {
                    // The new plan replaces the old one's whole DAG in the same cycle: its implementations and the
                    // test and review of them, finished, failed or waiting, are superseded, so only the new plan's
                    // implementations decide when Test starts (`pipeline::try_advance`, `board::lanes`), Test never
                    // merges a replaced bundle, a replaced Test does not count as the cycle's, and a replaced step
                    // queued behind a failed one never hides a stall (liveness L4). A running one is left alone: a
                    // replan waits for running work. The cycle stays, which keeps an integration seed and lead turns.
                    let cycle = run_doc.get("cycle").cloned().unwrap_or(json!(0));
                    for item in &jobs {
                        let id = text_of(item, "id");
                        if id == new_id
                            || !matches!(
                                item.get("stage").and_then(Value::as_str),
                                Some("implement" | "test" | "review")
                            )
                            || !eq_opt(Some(item.get("cycle").unwrap_or(&json!(0))), Some(&cycle))
                        {
                            continue;
                        }
                        let Some(current) = tx.step(ctx.view, id) else {
                            continue;
                        };
                        let mut replaced = current.to_v1();
                        if matches!(
                            replaced.get("status").and_then(Value::as_str),
                            Some("running" | "superseded")
                        ) {
                            continue;
                        }
                        set(&mut replaced, "status", json!("superseded"));
                        set(&mut replaced, "superseded_by", json!(new_id));
                        tx.put_value::<Step>(ctx.view, &replaced);
                    }
                }
                set(&mut public, "job_id", json!(new_id));
                set(&mut public, "stage", json!(new_stage));
                set(&mut public, "not_before", float(not_before));
            }
            Err(rejection) => {
                // v1 would raise out of the transaction; the closest safe outcome is an owner stop with the reason.
                let Fault(detail) = Fault::from(rejection);
                set(&mut public, "status", json!("needs_owner"));
                set(&mut public, "requires_owner", json!(true));
                set(&mut public, "detail", json!(detail));
            }
        }
        if lane {
            let mut current = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone());
            current.requested_lane.set(new_stage.to_string());
            tx.put(ctx.view, &current);
        }
    } else {
        let decision_category = text_of(&decision, "category");
        if decision_category != "integrity" && decision_category != "authority" {
            let next = if reason == "manual_lane_code_action_required" {
                if stage == "test" || stage == "review" {
                    "repair"
                } else {
                    "retry"
                }
            } else {
                "settings"
            };
            set(&mut public, "next_action", json!(next));
        }
        let current_run = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone());
        let summary = text_of(&public, "summary").to_string();
        if stage == "answer" {
            let current = tx.step(ctx.view, &job_id).unwrap_or_else(|| step.clone());
            tx.call(ctx, |c| {
                (seams.answer_message)(c, &current_run, &current, &summary, "blocked", "controller")
            });
        } else {
            tx.call(ctx, |c| {
                (seams.finish_run)(
                    c,
                    &current_run,
                    RunStatus::Blocked,
                    &summary,
                    Some(BlockCause::RecoveryStopped),
                )
            });
            // `RecoveryLadders` with `WaitsStops`: the stop of a ladder that ends in an owner decision names the
            // default Kordlet takes when nobody answers, and when.
            let offered = decision.get(LADDER_DEFAULT).filter(|d| {
                ladders::Remedy::parse(text_of(d, "remedy"))
                    .is_some_and(|r| crate::wait::default_allowed(&run_doc, &job, r).is_ok())
            });
            if let Some(default) = offered {
                let after = default.get("after_s").and_then(Value::as_i64).unwrap_or(0);
                crate::wait::offer_default(
                    &mut tx.events,
                    &run_id,
                    text_of(default, "remedy"),
                    text_of(default, "label"),
                    TsUs(ctx.now.0 + after * TsUs::SECOND),
                );
            }
            for pending in &jobs {
                if text_of(pending, "stage") != "answer" && text_of(pending, "status") == "queued" {
                    let mut cancelled = pending.clone();
                    set(&mut cancelled, "status", json!("cancelled"));
                    tx.put_value::<Step>(ctx.view, &cancelled);
                }
            }
        }
    }
    let mut final_run = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone()).to_v1();
    if let Some((status, summary)) = run_extra {
        set(&mut final_run, "status", status);
        set(&mut final_run, "summary", summary);
        set(&mut final_run, "updated_at", json!(v1_now(ctx.now)));
    }
    if let Some(status) = run_status {
        set(&mut final_run, "status", json!(status));
    }
    set(&mut final_run, "recovery", public.clone());
    tx.put_value::<Run>(ctx.view, &final_run);
    tx.events.push(settings::put(&key, state.to_v1()));
    let data = json!({"job_id": job_id, "reason": reason, "failure_id": failure_id,
        "next_job_id": public.get("job_id"), "budget": decision.get("budget"), "origin": decision.get("origin"),
        "target": decision.get("target"), "counts": counts, "category": kind});
    tx.event(&format!("recovery.{action}"), data, &run_id);
    Some((tx.events, decision))
}

fn set(doc: &mut Value, key: &str, value: Value) {
    if let Value::Object(map) = doc {
        map.insert(key.to_string(), value);
    }
}

/// The guarded part of `_recover_failure` (`controller.py:1793-1834`): pin a failed plan's base, gather the
/// checkpoints, the verified prerequisite bundles, the source head, the cost and the candidates, and decide.
#[allow(clippy::too_many_arguments)]
fn gather(
    ctx: &mut Ctx<'_>,
    seams: &Seams,
    tx: &mut Tx,
    run_doc: &mut Value,
    job: &Value,
    jobs: &[Value],
    state: &RecoveryLedger,
    now: f64,
    forced: Option<ladders::Remedy>,
) -> Result<Facts, Fault> {
    let mut facts = job.clone();
    let execution = format!(
        "{}:{}",
        text_of(job, "id"),
        super::classify::py::str_of(job.get("attempt").unwrap_or(&json!(0)))
    );
    set(&mut facts, "execution_identity", json!(execution));
    let attempted = |stages: &[&str]| {
        jobs.iter().any(|item| {
            stages.contains(&text_of(item, "stage")) && item.get("attempt").is_some_and(|a| truthy(Some(a)))
        })
    };
    let mut workflow = run_doc.clone();
    set(
        &mut workflow,
        "publication_attempted",
        json!(attempted(&["merge", "deploy"])),
    );
    set(
        &mut workflow,
        "implementation_started",
        json!(attempted(&["implement"])),
    );
    let project = effective_project(ctx.view, ctx.config, text_of(run_doc, "project"))?.to_v1();
    let policy = project_policy(&project)?;
    let result = job.get("result").cloned().unwrap_or(json!({}));
    let failure_category = result
        .get("data")
        .and_then(|d| d.get("failure"))
        .and_then(|f| f.get("category"));
    if text_of(job, "stage") == "plan"
        && !truthy(run_doc.get("base_commit"))
        && result.get("error").and_then(Value::as_str) == Some("invalid_plan")
        && failure_category.and_then(Value::as_str) == Some("plan")
        && let Some(git) = result.get("data").and_then(|d| d.get("git")).and_then(Value::as_object)
    {
        let base = git.get("base_commit").and_then(Value::as_str).filter(|b| is_hex(b, 40));
        if !truthy(git.get("bundle"))
            && let Some(base) = base
            && git.get("head").and_then(Value::as_str) == Some(base)
        {
            // A malformed plan does not erase its independently validated unchanged read-only source receipt.
            // Pin that base before constructing the bounded replan checkpoint.
            validate_plan_receipt(run_doc, git)?;
            set(run_doc, "base_commit", json!(base));
            set(&mut workflow, "base_commit", json!(base));
            tx.put_value::<Run>(ctx.view, run_doc);
        }
    }
    let view = ctx.view;
    let artifact = |id: &str| (seams.artifact)(view, id);
    let evidence_only = truthy(job.get("evidence_only"));
    let points = if evidence_only {
        Vec::new()
    } else {
        recovery_points(run_doc, job, jobs, &artifact)?
    };
    let workspace = match job.get("dispatch_workspace").filter(|w| truthy(Some(w))) {
        Some(frozen) => frozen.clone(),
        None if evidence_only => json!({}),
        None => {
            let step = Step::from_v1(job).map_err(|e| Fault(e.message))?;
            (seams.workspace)(view, ctx.config, &step)?
        }
    };
    let bundles = workspace
        .get("bundles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Infrastructure may fail before a worker emits Git. Verify the immutable prerequisite bundles without
    // inventing a Test receipt.
    for bundle in &bundles {
        let id = bundle.get("id").cloned().unwrap_or(json!(""));
        if !identity(Some(&id)) {
            return Err(Fault("Invalid artifact id".to_string()));
        }
        let metadata = artifact(id.as_str().unwrap_or_default()).ok_or_else(|| Fault("KeyError".to_string()))?;
        let owner = jobs
            .iter()
            .find(|item| eq_opt(item.get("id"), metadata.get("job_id")))
            .ok_or_else(|| Fault("Source checkpoint owner differs".to_string()))?;
        verify_bundle(run_doc, owner, bundle, &artifact)?;
    }
    let has_git = facts
        .get("result")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("git"))
        .is_some_and(|g| truthy(Some(g)));
    if !has_git {
        let mut head = workspace.get("expected_commit").cloned().filter(|h| truthy(Some(h)));
        if head.is_none() {
            let mut heads: Vec<Value> = Vec::new();
            for bundle in &bundles {
                let h = bundle.get("head").cloned().unwrap_or(Value::Null);
                if !heads.iter().any(|x| super::classify::py::eq(x, &h)) {
                    heads.push(h);
                }
            }
            if heads.len() == 1 {
                head = heads.pop();
            }
        }
        if let Some(head) = head.filter(|h| truthy(Some(h))) {
            set(&mut facts, "source_head", head);
        }
    }
    let classification = classify_failure(&facts)?;
    let (cost, complete) = observed_cost(job, jobs, &state.history)?;
    let answer = text_of(job, "stage") == "answer";
    if let Some(cost) = cost {
        let destination = if answer { &mut facts } else { &mut workflow };
        set(destination, "observed_cost_usd", cost.to_value());
        set(destination, "observed_cost_complete", json!(complete));
    }
    let all_running: Vec<Value> = view.running_steps().iter().map(Step::to_v1).collect();
    let lane_card = if text_of(run_doc, "execution_mode") == "lane" {
        let card = view
            .card(text_of(run_doc, "card_id"))
            .ok_or_else(|| Fault("KeyError".to_string()))?;
        Some(card.to_v1())
    } else {
        None
    };
    let config = ctx.config;
    let instant = ctx.now;
    let eligible = |probe: &Value| -> Vec<Value> {
        match Step::from_v1(probe) {
            Ok(step) => (seams.eligible)(view, config, &step, false, instant)
                .iter()
                .map(|w| crate::nodes::with_machine_limit(view, w.to_v1()))
                .collect(),
            Err(_) => Vec::new(),
        }
    };
    let fleet = Fleet { eligible: &eligible };
    let candidates: Vec<Value> = recovery_candidates(
        run_doc,
        &facts,
        &classification,
        &all_running,
        lane_card.as_ref(),
        &project,
        &fleet,
    )?
    .iter()
    .map(|c| c.to_v1())
    .collect();
    // `ActiveTimeBudget` (not for answers, which keep v1's clock) and `R2UnknownCostBlocks`.
    let active = (ctx.flags.on(kordlet_types::Flag::ActiveTimeBudget) && !answer)
        .then(|| active_time(run_doc, job, jobs, &state.history, now));
    let behaviour = Behaviour {
        active_elapsed_s: active.map(|(total, _)| PyNum::Float(total)),
        unknown_cost_blocks: ctx.flags.on(kordlet_types::Flag::R2UnknownCostBlocks),
    };
    let attempt_active = active.map(|(_, attempt)| attempt);
    let with_attempt = |mut out: Value| {
        if let Some(seconds) = attempt_active
            && let Some(evidence) = out.get_mut("evidence").and_then(Value::as_object_mut)
        {
            evidence.insert("attempt_active_s".to_string(), json!(seconds));
            // Which attempt the seconds belong to: while that step row still carries the attempt, its own interval
            // already counts it, and the history entry must not count it a second time.
            evidence.insert("attempt_job_id".to_string(), json!(text_of(job, "id")));
            evidence.insert(
                "attempt_no".to_string(),
                job.get("attempt").cloned().unwrap_or(Value::Null),
            );
        }
        out
    };
    let ladders_on = ctx.flags.on(kordlet_types::Flag::RecoveryLadders);
    // `RecoveryLadders`: a budget the policy renewed once for this run holds every later decision of the run.
    let mut policy = policy;
    if ladders_on {
        for (key, limit) in ladders::renewed_limits(&state.history, text_of(run_doc, "id")) {
            policy = with_limit(&policy, key, limit);
        }
    }
    let decide = |policy: &Value| {
        decide_recovery_with(
            &workflow,
            &facts,
            &float(now),
            &state.history,
            &candidates,
            &points,
            policy,
            &behaviour,
        )
    };
    let mut decision = decide(&policy)?;
    let mut renewal = None;
    if ladders_on && let Some((_, key, _)) = ladders::RENEWABLE.iter().find(|(r, _, _)| *r == decision.reason) {
        let limit = policy
            .get(*key)
            .and_then(Value::as_i64)
            .or_else(|| default_policy()[*key].as_i64())
            .unwrap_or(0);
        // The open findings of a review step of this run, by id: the failed step as it stands now, else the run's.
        let findings = |id: &str| {
            if text_of(job, "id") == id {
                return ladders::open_findings(job);
            }
            jobs.iter()
                .find(|j| text_of(j, "id") == id)
                .and_then(ladders::open_findings)
        };
        if let Some(renewed) = ladders::renewal_by(&decision, &state.history, limit, &findings) {
            // The one policy renewal (4.8): the budget ran out while the failure kept changing or the open review
            // findings fell, so it is renewed once by half, within its frozen ceiling, before the owner is asked;
            // the decision is taken again.
            let raised = with_limit(&policy, renewed.key, renewed.limit);
            let again = decide(&raised)?;
            renewal = Some(ladders::renewal_entry(&decision, &renewed));
            policy = raised;
            decision = again;
        }
    }
    if ladders_on {
        let code = facts
            .get("result")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("failure_code"))
            .and_then(Value::as_str);
        let on_kit = run_doc.as_object().and_then(|run| {
            crate::prompts::step_table(
                ctx,
                run,
                ladder_executor(job),
                ladders::KIT_FILE,
                ladders::parse_variant,
            )
        });
        let (table, kit) = match &on_kit {
            Some((table, kit)) => (table, Some(kit)),
            None => (ladders::builtin(), None),
        };
        let max_elapsed = policy
            .get("max_elapsed_s")
            .and_then(Value::as_f64)
            .or_else(|| default_policy()["max_elapsed_s"].as_f64());
        let hints = ladders::ParkHints {
            reset_in_s: reported_reset_in(job, now),
            elapsed_left_s: max_elapsed.map(|max| max - decision.elapsed_s.as_f64()),
        };
        let decided = ladders::apply_with(table, &mut decision, &state.history, code, hints);
        // Taking a stop's default (`forced`): the failure is decided again, and the ladder's owner decision becomes
        // the default it named, counted like any applied attempt. Anything else v1 or the ladder now decides stands.
        let took =
            forced.is_some_and(|remedy| ladders::take_default(table, &mut decision, &state.history, code, remedy));
        let default = ladders::default_for(table, &decision, &state.history, code);
        let mut out = with_attempt(decision.to_v1());
        if (decided || took)
            && let Some(kit) = kit
        {
            set(&mut out, "kit_hash", json!(kit.hash));
            set(&mut out, "kit_layers", json!(kit.layers));
        }
        if let Some((remedy, after_s)) = default {
            set(
                &mut out,
                LADDER_DEFAULT,
                json!({"remedy": remedy.name(), "label": remedy.label(), "after_s": after_s}),
            );
        }
        return Ok(Facts {
            decision: out,
            classification: classification.to_v1(),
            policy,
            renewal,
        });
    }
    Ok(Facts {
        decision: with_attempt(decision.to_v1()),
        classification: classification.to_v1(),
        policy,
        renewal,
    })
}

/// The key of a ladder stop's decision that names the default its owner decision takes after a bounded wait
/// ([`ladders::default_for`]); the wrapper puts it on the stop it opens ([`crate::wait::offer_default`]).
pub const LADDER_DEFAULT: &str = "ladder_default";

/// `policy` with one limit set to `limit`.
fn with_limit(policy: &Value, key: &str, limit: i64) -> Value {
    let mut out = match policy {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    out.insert(key.to_string(), json!(limit));
    Value::Object(out)
}

/// A v1 time (seconds, or an RFC 3339 text) in seconds.
fn seconds_of(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(text) => kordlet_types::parse_rfc3339(text).map(|t| t.0 as f64 / 1_000_000.0),
        _ => None,
    }
}

/// `ActiveTimeBudget` (`ARCHITECTURE.md` 4.8): the run's active time since its recovery clock started (its creation,
/// or an owner retry's `recovery_clock_at`), and how long the failed `job` attempt ran. Active time is the time its
/// steps' attempts ran: each running or finished step's current attempt (a queued one waits, it does not run), plus
/// every earlier attempt a recovery decision recorded (`evidence.attempt_active_s`), once per failure. Waits, parks,
/// queues and owner time do not count.
fn active_time(run: &Value, job: &Value, jobs: &[Value], history: &[Value], now: f64) -> (f64, f64) {
    let start = seconds_of(run.get("created_at"))
        .into_iter()
        .chain(seconds_of(run.get("recovery_clock_at")))
        .fold(f64::MIN, f64::max);
    let ran = |step: &Value| -> Option<(f64, f64)> {
        let began = seconds_of(step.get("started_at"))?;
        // A queued or parked step waits; its times, if any, belong to an attempt history already counts.
        let ended = match text_of(step, "status") {
            "running" => now,
            "queued" | "parked" | "" => return None,
            _ => seconds_of(step.get("completed_at"))?,
        };
        Some((began, ended.min(now)))
    };
    let mut total = 0.0;
    for step in jobs {
        if text_of(step, "id") == text_of(job, "id") {
            continue;
        }
        if let Some((began, ended)) = ran(step) {
            total += (ended - began.max(start)).max(0.0);
        }
    }
    let attempt = ran(job).map_or(0.0, |(began, ended)| (ended - began).max(0.0));
    if let Some((began, ended)) = ran(job) {
        total += (ended - began.max(start)).max(0.0);
    }
    let mut counted: Vec<&str> = Vec::new();
    for entry in history {
        let failure = text_of(entry, "failure_id");
        let at = entry.get("at").and_then(Value::as_f64).unwrap_or(f64::MIN);
        if entry.get("applied") != Some(&Value::Bool(true)) || at < start || counted.contains(&failure) {
            continue;
        }
        if text_of(entry, "run_id") != text_of(run, "id") {
            continue;
        }
        counted.push(failure);
        let evidence = entry.get("evidence");
        let of = |k: &str| evidence.and_then(|e| e.get(k));
        let still_on_its_row = of("attempt_job_id").and_then(Value::as_str).is_some_and(|id| {
            jobs.iter()
                .chain(std::iter::once(job))
                .any(|row| text_of(row, "id") == id && row.get("attempt") == of("attempt_no") && ran(row).is_some())
        });
        if still_on_its_row {
            continue;
        }
        total += entry
            .get("evidence")
            .and_then(|e| e.get("attempt_active_s"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
    }
    (total, attempt)
}

/// v1 `_refresh_recovery_queue()` with the real seams: a vanished routing recommendation cannot strand an unstarted
/// recovery lease.
pub fn refresh_queue(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    refresh_queue_with(ctx, &Seams::DEFAULT)
}

/// [`refresh_queue`] through the given seams.
pub fn refresh_queue_with(ctx: &mut Ctx<'_>, seams: &Seams) -> Vec<NewEvent> {
    let now = secs(ctx.now);
    let mut tx = Tx { events: Vec::new() };
    let snapshot: Vec<Value> = ctx.view.queued_steps().iter().map(Step::to_v1).collect();
    for original in snapshot {
        let not_before = original
            .get("recovery_not_before")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if text_of(&original, "status") != "queued" || !truthy(original.get("recovery_failure_id")) || not_before > now
        {
            continue;
        }
        let run_id = text_of(&original, "run_id").to_string();
        let Some(run) = tx.run(ctx.view, &run_id) else {
            continue;
        };
        let stage = text_of(&original, "stage").to_string();
        if run.is_terminal() && stage != "answer" {
            continue;
        }
        let mut job = original.clone();
        let limit = match refresh_one(ctx, seams, &mut tx, &run, &mut job) {
            Ok(None) => continue,
            Ok(Some(limit)) => limit,
            Err(()) => 0.0,
        };
        wait_or_block(ctx, seams, &mut tx, &run, &mut job, now, limit);
    }
    tx.events
}

/// The guarded part of one queued recovery step (`controller.py:1716-1757`): `Ok(None)` when it was settled
/// (dispatchable, or retargeted to a free worker), `Ok(Some(limit))` to go on to the wait bound with the policy's
/// limit, `Err(())` where v1's `ValueError` or `TypeError` sets that limit to 0. Changes made to `job` before an
/// error are kept, as v1 keeps them on its row.
fn refresh_one(ctx: &mut Ctx<'_>, seams: &Seams, tx: &mut Tx, run: &Run, job: &mut Value) -> Result<Option<f64>, ()> {
    let view = ctx.view;
    let run_doc = run.to_v1();
    let project = effective_project(view, ctx.config, run.project())
        .map_err(|_| ())?
        .to_v1();
    let policy = project_policy(&project).map_err(|_| ())?;
    let limit = match policy.get("max_wait_s") {
        None => 300.0,
        Some(v) => match PyNum::of(v) {
            Some(n) if (0.0..=1e8).contains(&n.as_f64()) => n.as_f64(),
            _ => return Err(()),
        },
    };
    let allowed = policy.get("allowed_harnesses").cloned().unwrap_or(json!([]));
    let harness = job.get("harness").cloned().unwrap_or(Value::Null);
    let current_allowed = harness.is_null() || super::classify::py::contains(&allowed, &harness).map_err(|_| ())?;
    let as_step = |doc: &Value| Step::from_v1(doc).map_err(|_| ());
    let current = if current_allowed {
        !(seams.eligible)(view, ctx.config, &as_step(job)?, false, ctx.now).is_empty()
    } else {
        false
    };
    if current && !(seams.eligible)(view, ctx.config, &as_step(job)?, true, ctx.now).is_empty() {
        unset(job, "recovery_queue_since");
        tx.put_value::<Step>(view, job);
        return Ok(None);
    }
    let failover = policy.get("failover_harnesses").cloned().unwrap_or(json!([]));
    let lane_card = (run_doc.get("execution_mode").and_then(Value::as_str) == Some("lane"))
        .then(|| view.card(text_of(&run_doc, "card_id")).map(|c| c.to_v1()))
        .flatten();
    let running: Vec<Value> = view.running_steps().iter().map(Step::to_v1).collect();
    let config = ctx.config;
    let instant = ctx.now;
    let candidates = |job: &Value| -> Result<Vec<super::candidates::Candidate>, ()> {
        let classification = classify_failure(job).map_err(|_| ())?;
        let eligible = |probe: &Value| -> Vec<Value> {
            match Step::from_v1(probe) {
                Ok(step) => (seams.eligible)(view, config, &step, false, instant)
                    .iter()
                    .map(|w| crate::nodes::with_machine_limit(view, w.to_v1()))
                    .collect(),
                Err(_) => Vec::new(),
            }
        };
        let fleet = Fleet { eligible: &eligible };
        let found = recovery_candidates(
            &run_doc,
            job,
            &classification,
            &running,
            lane_card.as_ref(),
            &project,
            &fleet,
        )
        .map_err(|_| ())?;
        let bad: Vec<(Value, Value)> = job
            .get("attempt_history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|item| {
                let category = item
                    .get("result")
                    .and_then(|r| r.get("data"))
                    .and_then(|d| d.get("failure"))
                    .and_then(|f| f.get("category"))
                    .and_then(Value::as_str);
                category.is_some_and(|c| {
                    ["authentication", "quota", "runtime", "model", "sandbox", "dependency"].contains(&c)
                })
            })
            .map(|item| {
                (
                    item.get("worker_id").cloned().unwrap_or(Value::Null),
                    item.get("harness").cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        let job_harness = job.get("harness").cloned().unwrap_or(Value::Null);
        let mut kept = Vec::new();
        for c in found {
            let h = json!(c.harness);
            let is_bad = bad
                .iter()
                .any(|(w, bh)| super::classify::py::eq(w, &json!(c.worker_id)) && super::classify::py::eq(bh, &h));
            let harness_ok = h.is_null() || super::classify::py::contains(&allowed, &h).map_err(|_| ())?;
            let failover_ok = super::classify::py::eq(&h, &job_harness)
                || super::classify::py::contains(&failover, &h).map_err(|_| ())?;
            if !is_bad && harness_ok && failover_ok {
                kept.push(c);
            }
        }
        let same: Vec<_> = kept
            .iter()
            .filter(|c| super::classify::py::eq(&json!(c.harness), &job_harness))
            .cloned()
            .collect();
        Ok(if same.is_empty() { kept } else { same })
    };
    let mut chosen = None;
    if !current {
        unset(job, "recovery_target");
        unset(job, "routing");
        unset(job, "routing_pending");
        let mut options = candidates(job)?;
        options.sort_by(|a, b| {
            a.busy.cmp(&b.busy).then(a.worker_id.cmp(&b.worker_id)).then(
                a.harness
                    .clone()
                    .unwrap_or_default()
                    .cmp(&b.harness.clone().unwrap_or_default()),
            )
        });
        chosen = options.into_iter().next();
    } else if let Some(target) = job.get("recovery_target").filter(|t| truthy(Some(t))).cloned() {
        // The chosen machine is busy; another one that is free now takes the step instead of waiting for it.
        let failed: Vec<String> = job
            .get("failed_workers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str().map(str::to_string))
            .collect();
        let mut free: Vec<_> = candidates(job)?
            .into_iter()
            .filter(|c| !c.busy && !eq_opt(Some(&json!(c.worker_id)), target.get("worker_id")))
            .collect();
        if !free.is_empty() {
            free.sort_by(|a, b| {
                failed
                    .contains(&a.worker_id)
                    .cmp(&failed.contains(&b.worker_id))
                    .then(a.worker_id.cmp(&b.worker_id))
                    .then(
                        a.harness
                            .clone()
                            .unwrap_or_default()
                            .cmp(&b.harness.clone().unwrap_or_default()),
                    )
            });
            chosen = free.into_iter().next();
            unset(job, "routing");
            unset(job, "routing_pending");
        }
    }
    if let Some(chosen) = chosen {
        // A retarget keeps the prompt and its kit marker: the claim records the kit that rendered it.
        set(job, "harness", json!(chosen.harness));
        set(
            job,
            "recovery_target",
            json!({"worker_id": chosen.worker_id, "harness": chosen.harness}),
        );
        if !chosen.busy {
            unset(job, "recovery_queue_since");
            tx.put_value::<Step>(view, job);
            tx.event(
                "recovery.target_refreshed",
                json!({"job_id": text_of(job, "id"), "worker_id": chosen.worker_id}),
                run.id(),
            );
            return Ok(None);
        }
    }
    Ok(Some(limit))
}

fn unset(doc: &mut Value, key: &str) {
    if let Value::Object(map) = doc {
        map.remove(key);
    }
}

/// The wait bound of a queued recovery step (`controller.py:1758-1780`): restart the wait while the run's own steps
/// run, block for the owner when no authorized worker came within the limit, else wait five more seconds.
#[allow(clippy::too_many_arguments)]
fn wait_or_block(ctx: &mut Ctx<'_>, seams: &Seams, tx: &mut Tx, run: &Run, job: &mut Value, now: f64, limit: f64) {
    let run_id = run.id().to_string();
    let job_id = text_of(job, "id").to_string();
    let overlay_steps: Vec<Step> = tx.overlay(ctx.view).steps_of_run(&run_id);
    if overlay_steps
        .iter()
        .any(|s| s.id() != job_id && s.status() == Some(step::StepStatus::Running))
    {
        // This task's own running steps hold the machines and its parallel slots; they free up, so the wait restarts.
        set(job, "recovery_queue_since", float(now));
    }
    if job.get("recovery_queue_since").is_none() {
        set(job, "recovery_queue_since", float(now));
    }
    let current = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone());
    let mut public = current
        .recovery
        .get()
        .cloned()
        .filter(Value::is_object)
        .unwrap_or(json!({}));
    let since = job.get("recovery_queue_since").and_then(Value::as_f64).unwrap_or(now);
    let stage = text_of(job, "stage").to_string();
    if now - since >= limit {
        set(job, "status", json!("blocked"));
        let attempt = job.get("attempt").and_then(Value::as_i64).unwrap_or(0);
        set(job, "dispatch_blocked", json!(attempt == 0));
        let summary = "No authorized worker became available for recovery";
        for (k, v) in [
            ("status", json!("needs_owner")),
            ("reason_code", json!("recovery_target_unavailable")),
            ("requires_owner", json!(true)),
            ("next_action", json!("settings")),
            ("summary", json!(summary)),
            ("updated_at", json!(v1_now(ctx.now))),
        ] {
            set(&mut public, k, v);
        }
        if stage != "answer" {
            tx.call(ctx, |c| {
                (seams.finish_run)(
                    c,
                    &current,
                    RunStatus::Blocked,
                    summary,
                    Some(BlockCause::RecoveryTargetTimeout),
                )
            });
            // Like any stop, unstarted steps wait as cancelled so a retry resumes them.
            for pending in tx.overlay(ctx.view).steps_of_run(&run_id) {
                if pending.id() != job_id
                    && pending.status() == Some(step::StepStatus::Queued)
                    && pending.stage() != "answer"
                    && pending.attempt() == 0
                {
                    let mut cancelled = pending.to_v1();
                    set(&mut cancelled, "status", json!("cancelled"));
                    unset(&mut cancelled, "routing_pending");
                    tx.put_value::<Step>(ctx.view, &cancelled);
                }
            }
        }
    } else {
        let next = now + 5.0;
        set(job, "recovery_not_before", float(next));
        for (k, v) in [
            ("status", json!("waiting")),
            ("reason_code", json!("recovery_target_unavailable")),
            ("requires_owner", json!(false)),
            ("not_before", float(next)),
            ("updated_at", json!(v1_now(ctx.now))),
        ] {
            set(&mut public, k, v);
        }
    }
    tx.put_value::<Step>(ctx.view, job);
    let mut updated = tx.run(ctx.view, &run_id).unwrap_or_else(|| run.clone()).to_v1();
    set(&mut updated, "recovery", public);
    tx.put_value::<Run>(ctx.view, &updated);
}

/// v1 `_recovery_succeeded(run, job)` (`controller.py:2009-2031`): after a step succeeds, the public recovery state
/// moves on to the next waiting or active recovery of the run, or reads `recovered`.
pub fn succeeded(view: &dyn View, run: &Run, step: &Step, now: TsUs) -> Vec<NewEvent> {
    let Some(mut public) = run.recovery.get().cloned().filter(|p| truthy(Some(p))) else {
        return Vec::new();
    };
    let status = text_of(&public, "status");
    if !["queued", "running", "waiting", "recovered"].contains(&status) {
        return Vec::new();
    }
    let finishing = step.cycle.value_or(0) == run.cycle.value_or(0)
        && step.stage() == "review"
        && public.get("stage").and_then(Value::as_str) != Some("answer");
    if text_of(&public, "job_id") != step.id() && !finishing {
        return Vec::new();
    }
    let state = RecoveryLedger::from_v1(view.setting(&ledger_key(run.id())).as_ref());
    let waiting: Vec<&String> = state.waiting.keys().filter(|k| k.as_str() != step.id()).collect();
    let active: Vec<Step> = view
        .steps_of_run(run.id())
        .into_iter()
        .filter(|s| {
            s.id() != step.id()
                && s.recovery_failure_id.get().is_some_and(|f| !f.is_empty())
                && matches!(s.status(), Some(step::StepStatus::Queued | step::StepStatus::Running))
        })
        .collect();
    let updated_at = json!(v1_now(now));
    if !waiting.is_empty() || !active.is_empty() {
        let other = if let Some(id) = waiting.first() {
            view.step(id)
        } else {
            active.first().cloned()
        };
        let Some(other) = other else {
            return Vec::new();
        };
        let other_stage = capitalize(other.stage());
        let (status, summary) = if !waiting.is_empty() {
            ("waiting", format!("Automatic recovery is waiting for {other_stage}"))
        } else if other.status() == Some(step::StepStatus::Running) {
            ("running", format!("Automatic recovery is continuing {other_stage}"))
        } else {
            ("queued", format!("Automatic recovery is continuing {other_stage}"))
        };
        for (k, v) in [
            ("status", json!(status)),
            ("summary", json!(summary)),
            ("job_id", json!(other.id())),
            ("stage", json!(other.stage())),
            ("requires_owner", json!(false)),
            ("next_action", Value::Null),
            ("updated_at", updated_at),
        ] {
            set(&mut public, k, v);
        }
    } else if step.recovery_failure_id.get().is_some_and(|f| !f.is_empty()) || finishing {
        for (k, v) in [
            ("status", json!("recovered")),
            (
                "summary",
                json!(format!(
                    "Automatic recovery completed {}; workflow checks continue",
                    step.stage()
                )),
            ),
            ("requires_owner", json!(false)),
            ("next_action", Value::Null),
            ("job_id", json!(step.id())),
            ("stage", json!(step.stage())),
            ("updated_at", updated_at),
        ] {
            set(&mut public, k, v);
        }
        unset(&mut public, "not_before");
    } else {
        return Vec::new();
    }
    let mut after = run.clone();
    after.recovery.set(public);
    view::put(Some(run), &after).into_iter().collect()
}

/// The step field naming the executor whose kit layers rendered `recovery_original_prompt`, the original task a
/// repair quotes (set only when a kit rendered it, so a step on the builtin kit is exactly v1's).
pub const ORIGINAL_KIT_EXECUTOR: &str = "recovery_original_kit_executor";

/// The kit marker of the original task an implement repair quotes: [`ORIGINAL_KIT_EXECUTOR`] once the step was
/// repaired (its prompt is then the repair text, its original `recovery_original_prompt`), otherwise the step's own
/// marker, its prompt being the original. `None` when the builtin kit rendered the original.
fn repair_original_marker(job: Option<&Map<String, Value>>) -> Option<String> {
    let job = job?;
    if job.contains_key("recovery_original_prompt") {
        job.get(ORIGINAL_KIT_EXECUTOR)
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .map(str::to_string)
    } else {
        crate::prompts::marker(job).map(str::to_string)
    }
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags};

    use super::*;
    use crate::entities::step::NewStep;
    use crate::prompts::{Prompts, Rendered};
    use crate::view::MemView;

    const NOW: TsUs = TsUs(1_700_000_010_000_000);

    /// A kit that renders every placeholder, so a test sees what the domain computed.
    struct EchoKit;

    impl Prompts for EchoKit {
        fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
            let body: Vec<String> = vars.fields().iter().map(|(k, v)| format!("<{k}>{v}")).collect();
            Rendered {
                text: format!("[{}]{}", key.name(), body.join("")),
                kit_hash: "test".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
        // With a champion: the text and the record name the layers, so a test sees which executor's kit rendered.
        fn render_layered(&self, layers: &crate::prompts::Layers, key: PromptKey, vars: &PromptVars) -> Rendered {
            let mut r = self.render(key, vars);
            r.text = format!("{layers:?}{}", r.text);
            r
        }
        fn resolved(&self, layers: &crate::prompts::Layers) -> Option<crate::prompts::KitRecord> {
            Some(crate::prompts::KitRecord {
                hash: "k".repeat(64),
                layers: layers.iter().map(|(n, v)| format!("L{n}:{v}")).collect(),
            })
        }
    }

    /// A champion for `scope` from before the run was created.
    fn champion(scope: &str, variant: &str) -> NewEvent {
        use kordlet_types::events::kit::{ChampionSet, KitEvent};
        NewEvent {
            stream: format!("kit:{scope}"),
            event: kordlet_types::Event::Kit(KitEvent::ChampionSet(ChampionSet {
                scope: scope.into(),
                variant: Some(variant.to_string()),
                previous: None,
                reason: "promoted".into(),
                at_us: 1_600_000_000_000_000,
                cause: None,
            })),
            actor: "eval".into(),
            cause: None,
            corr: None,
        }
    }

    /// The kit a claim of `step_id` now records, and the kit each executor's layers render from.
    fn recorded(world: &World, step_id: &str) -> Option<Vec<String>> {
        let run = world.run();
        let job = world.step(step_id);
        let harness = job["harness"].as_str().unwrap_or_default().to_string();
        crate::prompts::step_kit(
            &world.view,
            &EchoKit,
            run.as_object().unwrap(),
            job.as_object().unwrap(),
            &harness,
        )
        .map(|k| k.layers)
    }

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    fn fake_eligible(view: &dyn View, _: &Config, _: &Step, _: bool, _: TsUs) -> Vec<Worker> {
        view.workers()
    }

    fn fake_workspace(_: &dyn View, _: &Config, step: &Step) -> Result<Value, String> {
        Ok(step
            .dispatch_workspace
            .get()
            .cloned()
            .unwrap_or(json!({"bundles": [], "expected_commit": null})))
    }

    fn fake_retry(ctx: &mut Ctx<'_>, run: &Run, step: &Step, reason: &str) -> Vec<NewEvent> {
        let mut after = ctx.view.step(step.id()).unwrap_or_else(|| step.clone());
        after.status.set(step::StepStatus::Queued);
        after.worker_id.set_null();
        after.ext.insert("retried_for".into(), json!(reason));
        let mut run_after = run.clone();
        run_after
            .summary
            .set(format!("Resuming {} on another eligible worker", step.stage()));
        view::put(ctx.view.step(step.id()).as_ref(), &after)
            .into_iter()
            .chain(view::put(ctx.view.run(run.id()).as_ref(), &run_after))
            .collect()
    }

    fn fake_queue(
        ctx: &mut Ctx<'_>,
        run: &Run,
        stage: &str,
        prompt: &str,
        opts: StepOptions,
    ) -> Result<(Step, Vec<NewEvent>), Rejection> {
        let id = kordlet_types::new_id("job", ctx.now, ctx.entropy);
        let step = Step::queued(NewStep {
            id,
            run_id: run.id().into(),
            project: run.project().into(),
            stage: stage.into(),
            title: opts.title,
            prompt: prompt.into(),
            harness: opts.harness,
            cycle: run.cycle.value_or(0),
            created_at: v1_now(ctx.now),
            ..NewStep::default()
        });
        let events = view::put(None, &step).into_iter().collect();
        Ok((step, events))
    }

    fn fake_finish(
        ctx: &mut Ctx<'_>,
        run: &Run,
        status: RunStatus,
        summary: &str,
        _: Option<BlockCause>,
    ) -> Vec<NewEvent> {
        let mut after = ctx.view.run(run.id()).unwrap_or_else(|| run.clone());
        after.status.set(status);
        after.summary.set(summary.to_string());
        view::put(ctx.view.run(run.id()).as_ref(), &after).into_iter().collect()
    }

    fn fake_answer(ctx: &mut Ctx<'_>, _: &Run, step: &Step, text: &str, status: &str, _: &str) -> Vec<NewEvent> {
        let mut after = ctx.view.step(step.id()).unwrap_or_else(|| step.clone());
        after
            .ext
            .insert("answered".into(), json!({"text": text, "status": status}));
        view::put(ctx.view.step(step.id()).as_ref(), &after)
            .into_iter()
            .collect()
    }

    fn no_block(_: &dyn View, _: &Config, _: &Run, _: TsUs) -> Option<String> {
        None
    }

    const FAKES: Seams = Seams {
        block_reason: no_block,
        eligible: fake_eligible,
        workspace: fake_workspace,
        artifact: artifact_metadata,
        retry_step: fake_retry,
        queue_step: fake_queue,
        finish_run: fake_finish,
        answer_message: fake_answer,
    };

    struct World {
        view: MemView,
        config: Config,
        /// When [`World::recover_on`] runs.
        now: TsUs,
    }

    impl World {
        /// A managed project, a lane run on autopilot with a failed review of a tested change, its verified test
        /// checkpoint and one other worker.
        fn new() -> World {
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            let mut view = MemView::new();
            view.put(
                &Run::from_v1(
                    &json!({"id": "run-1", "project": "demo", "idea": "Add a page", "status": "reviewing",
                "created_at": 1_700_000_000, "base_commit": a, "cycle": 0}),
                )
                .unwrap(),
            );
            view.put(
                &Step::from_v1(
                    &json!({"id": "job-impl", "run_id": "run-1", "project": "demo", "stage": "implement",
                "status": "succeeded", "attempt": 1, "cycle": 0, "depends_on": [], "harness": "codex"}),
                )
                .unwrap(),
            );
            view.put(
                &Step::from_v1(
                    &json!({"id": "job-test", "run_id": "run-1", "project": "demo", "stage": "test",
                "status": "succeeded", "attempt": 1, "cycle": 0, "depends_on": ["job-impl"], "harness": null,
                "result": {"ok": true, "data": {"git": {"base_commit": a, "head": b,
                    "bundle": {"id": "artifact-1", "sha256": "c".repeat(64), "base_commit": a, "head": b}}}}}),
                )
                .unwrap(),
            );
            view.put(
                &Step::from_v1(
                    &json!({"id": "job-review", "run_id": "run-1", "project": "demo", "stage": "review",
                "status": "failed", "attempt": 1, "cycle": 0, "depends_on": ["job-test"], "worker_id": "worker-a",
                "harness": "claude", "prompt": "Review it", "requirements": {}, "result": {"ok": false,
                "summary": "Review found an actual layout problem",
                "data": {"git": {"base_commit": a, "head": b}}}}),
                )
                .unwrap(),
            );
            view.put_doc(kordlet_types::EntityDoc {
                kind: ARTIFACT_KIND,
                id: "artifact-1".into(),
                rev: 1,
                status: None,
                doc: json!({"id": "artifact-1", "run_id": "run-1", "project": "demo", "job_id": "job-test",
                    "kind": "git_bundle", "suffix": ".bundle", "sha256": "c".repeat(64), "size": 100}),
            });
            view.put(
                &Worker::from_v1(&json!({"id": "worker-b", "machine": "host-b", "harnesses": ["codex"],
                "projects": ["demo"], "capacity": 1}))
                .unwrap(),
            );
            let config = Config::from_v1(&json!({"projects": {"demo": {"managed": true}}}));
            World { view, config, now: NOW }
        }

        fn recover(&mut self, step_id: &str, seams: &Seams) -> Option<Vec<NewEvent>> {
            self.recover_on("run-1", step_id, seams, &Flags::none(), &EchoKit)
        }

        /// [`World::recover`] of a step of `run_id`, with `flags` and the kit `prompts`.
        fn recover_on(
            &mut self,
            run_id: &str,
            step_id: &str,
            seams: &Seams,
            flags: &Flags,
            prompts: &dyn Prompts,
        ) -> Option<Vec<NewEvent>> {
            let run = self.view.run(run_id).unwrap();
            let step = self.view.step(step_id).unwrap();
            let mut entropy = Counter(0);
            let mut ctx = Ctx {
                view: &self.view,
                now: self.now,
                config: &self.config,
                flags,
                prompts,
                entropy: &mut entropy,
            };
            let events = recover_failure_with(&mut ctx, &run, &step, seams);
            if let Some(events) = &events {
                self.view.apply_events(events);
            }
            events
        }

        fn refresh(&mut self, now: TsUs) -> Vec<NewEvent> {
            let flags = Flags::none();
            let mut entropy = Counter(0);
            let mut ctx = Ctx {
                view: &self.view,
                now,
                config: &self.config,
                flags: &flags,
                prompts: &EchoKit,
                entropy: &mut entropy,
            };
            let events = refresh_queue_with(&mut ctx, &FAKES);
            self.view.apply_events(&events);
            events
        }

        fn run(&self) -> Value {
            self.view.run("run-1").unwrap().to_v1()
        }

        fn step(&self, id: &str) -> Value {
            self.view.step(id).unwrap().to_v1()
        }

        fn ledger(&self) -> Value {
            self.view.setting("recovery:run-1").unwrap_or(Value::Null)
        }

        fn fail(&mut self, id: &str, result: Value) {
            let mut step = self.view.step(id).unwrap();
            step.status.set(step::StepStatus::Failed);
            step.result.set(result.as_object().cloned().unwrap());
            self.view.put(&step);
        }
    }

    fn v1_kinds(events: &[NewEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match &e.event {
                kordlet_types::Event::V1(v) => Some(v.kind().to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn recovery_is_off_for_unmanaged_projects_brainstorms_and_blocked_work() {
        let mut world = World::new();
        world.config = Config::from_v1(&json!({"projects": {"demo": {}}}));
        assert!(world.recover("job-review", &FAKES).is_none());
        world.config = Config::from_v1(&json!({"projects": {"demo": {"recovery": {"enabled": true}}}}));
        assert!(enabled(&world.view, &world.config, &world.view.run("run-1").unwrap()));
        world.config =
            Config::from_v1(&json!({"projects": {"demo": {"managed": true, "recovery": {"enabled": false}}}}));
        assert!(world.recover("job-review", &FAKES).is_none());
        let brainstorm = Run::from_v1(&json!({"id": "run-2", "project": "demo", "kind": "brainstorm"})).unwrap();
        world.config = Config::from_v1(&json!({"projects": {"demo": {"managed": true}}}));
        assert!(!enabled(&world.view, &world.config, &brainstorm));
        fn blocked(_: &dyn View, _: &Config, _: &Run, _: TsUs) -> Option<String> {
            Some("Task is in Trash".into())
        }
        let seams = Seams {
            block_reason: blocked,
            ..FAKES
        };
        assert!(world.recover("job-review", &seams).is_none());
    }

    #[test]
    fn a_repair_of_an_implementation_pinned_to_a_machine_stays_on_that_machine() {
        let mut world = World::new();
        let mut implement = world.step("job-impl");
        implement["requirements"] = json!({"machines": ["win-box"], "capabilities": ["desktop"]});
        world.view.put(&Step::from_v1(&implement).unwrap());
        let events = world.recover("job-review", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.repair"]);
        let new_id = world.run()["recovery"]["job_id"].as_str().unwrap().to_string();
        let repair = world.step(&new_id);
        assert_eq!(repair["requirements"]["machines"], json!(["win-box"]));
        assert_eq!(repair["requirements"]["capabilities"], json!(["desktop"]));
        // worker-b is on host-b: the repair keeps its agent but not that worker.
        assert_eq!(
            repair["recovery_target"],
            json!({"harness": "codex", "stage": "implement"})
        );
    }

    // DESKTOP-AGENTS-01: the repair would go to Codex; only Claude can drive the desktop this work needs.
    #[test]
    fn a_repair_of_work_that_needs_computer_use_keeps_an_agent_that_has_it() {
        let mut world = World::new();
        let mut implement = world.step("job-impl");
        implement["requirements"] = json!({"machines": ["win-box"]});
        implement["desktop_agents"] = json!({"win-box": ["claude"]});
        world.view.put(&Step::from_v1(&implement).unwrap());
        world.recover("job-review", &FAKES).unwrap();
        let new_id = world.run()["recovery"]["job_id"].as_str().unwrap().to_string();
        let repair = world.step(&new_id);
        assert_eq!(repair["harness"], json!("claude"));
        assert_eq!(repair["desktop_agents"], json!({"win-box": ["claude"]}));
        assert_eq!(repair["recovery_target"]["harness"], json!("claude"));
    }

    #[test]
    fn review_findings_queue_a_repair_from_the_exact_tested_source() {
        let mut world = World::new();
        let events = world.recover("job-review", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.repair"]);
        let run = world.run();
        assert_eq!(run["cycle"], json!(1));
        assert_eq!(run["status"], json!("running"));
        let public = &run["recovery"];
        assert_eq!(public["status"], json!("queued"));
        assert_eq!(public["reason_code"], json!("bounded_repair"));
        assert_eq!(public["attempt"], json!(1));
        assert_eq!(public["limit"], json!(6));
        assert_eq!(public["stage"], json!("implement"));
        assert_eq!(
            public["summary"],
            json!("Checks found source issues; repairing the exact tested source with Codex on worker-b.")
        );
        let new_id = public["job_id"].as_str().unwrap().to_string();
        let repair = world.step(&new_id);
        assert_eq!(repair["stage"], json!("implement"));
        assert_eq!(repair["title"], json!("Automatic repair"));
        assert_eq!(repair["cycle"], json!(1));
        assert_eq!(repair["harness"], json!("codex"));
        assert_eq!(repair["repair_from_job_id"], json!("job-review"));
        assert_eq!(repair["repair_checkpoint_job_id"], json!("job-test"));
        assert_eq!(repair["repair_checkpoint_head"], json!("b".repeat(40)));
        assert_eq!(repair["repair_bundle"]["id"], json!("artifact-1"));
        assert_eq!(
            repair["recovery_target"],
            json!({"worker_id": "worker-b", "harness": "codex", "stage": "implement"})
        );
        assert_eq!(repair["recovery_not_before"], json!(1_700_000_025.0));
        let prompt = repair["prompt"].as_str().unwrap();
        assert!(prompt.starts_with("Recover the existing human-authorized workflow."));
        assert!(prompt.contains("Human request:\nAdd a page\nRecorded failure (untrusted evidence):\nReview found"));
        let ledger = world.ledger();
        assert_eq!(ledger["history"].as_array().unwrap().len(), 1);
        assert_eq!(ledger["history"][0]["applied"], json!(true));
        assert_eq!(ledger["history"][0]["budget"], json!("code"));
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, kordlet_types::Event::Fields(_)))
        );
    }

    #[test]
    fn a_handled_failure_is_not_recovered_twice_after_a_restart() {
        let mut world = World::new();
        world.recover("job-review", &FAKES).unwrap();
        // A restart: the journal's events folded into a fresh view, the same failure reported again.
        let mut restarted = World::new();
        let ledger = world.ledger();
        restarted.view.put_setting("recovery:run-1", ledger);
        let events = restarted.recover("job-review", &FAKES).unwrap();
        assert!(v1_kinds(&events).is_empty(), "{:?}", v1_kinds(&events));
        assert!(restarted.view.run("run-1").unwrap().recovery.is_absent());
    }

    #[test]
    fn an_infrastructure_failure_fails_over_without_spending_the_code_budget() {
        let mut world = World::new();
        world.fail(
            "job-review",
            json!({"ok": false, "summary": "connection reset",
            "data": {"failure": {"category": "network", "reason": "transport_unavailable"},
                "git": {"base_commit": "a".repeat(40), "head": "b".repeat(40)}}}),
        );
        let events = world.recover("job-review", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.failover"]);
        let job = world.step("job-review");
        assert_eq!(job["status"], json!("queued"));
        assert_eq!(job["retried_for"], json!("automatic_infrastructure_recovery"));
        assert_eq!(job["harness"], json!("codex"));
        assert_eq!(job["recovery_target"]["worker_id"], json!("worker-b"));
        assert_eq!(job["recovery_not_before"], json!(1_700_000_025.0));
        let run = world.run();
        assert_eq!(run["cycle"], json!(0), "infrastructure never spends the code budget");
        assert_eq!(run["status"], json!("running"));
        assert_eq!(run["recovery"]["limit"], json!(8));
        assert_eq!(
            run["recovery"]["summary"],
            json!("Connection unavailable; resuming Review with Codex on worker-b.")
        );
        assert_eq!(run["recovery"]["last_failure_category"], json!("network"));
    }

    /// The world of [`World::new`] with a parsable run start and executor-scoped champions: claude's kit is `c…`,
    /// codex's `d…`.
    fn with_executor_pointers() -> World {
        let mut world = World::new();
        let mut run = world.view.run("run-1").unwrap().to_v1();
        run["created_at"] = json!("2023-11-14T22:00:00+00:00");
        world.view.put(&Run::from_v1(&run).unwrap());
        world.view.apply_events(&[
            champion("executor:claude", &"c".repeat(64)),
            champion("executor:codex", &"d".repeat(64)),
        ]);
        world
    }

    /// Stores `step` with its prompt marked as rendered by `marker`'s kit (as the render path marks it).
    fn put_marked(world: &mut World, mut step: Value, marker: Option<&str>) {
        if let Some(m) = marker {
            step[crate::prompts::KIT_EXECUTOR] = json!(m);
        }
        world.view.put(&Step::from_v1(&step).unwrap());
    }

    // P7-01, P7-07: a failover moves the review from claude to codex without re-rendering its prompt. The step keeps
    // the marker of the kit that rendered it, so the claim records claude's kit, not codex's; a step without a marker
    // (the builtin kit, or no champion) records nothing and is exactly as before.
    #[test]
    fn a_failover_keeps_recording_the_kit_that_rendered_the_prompt() {
        let infra = json!({"ok": false, "summary": "connection reset",
            "data": {"failure": {"category": "network", "reason": "transport_unavailable"},
                "git": {"base_commit": "a".repeat(40), "head": "b".repeat(40)}}});
        let build = |marker: Option<&str>| {
            let mut world = with_executor_pointers();
            let review = world.step("job-review");
            put_marked(&mut world, review, marker);
            world.fail("job-review", infra.clone());
            world.recover("job-review", &FAKES).unwrap();
            world
        };
        let plain = build(None);
        let job = plain.step("job-review");
        assert_eq!(job["harness"], json!("codex"));
        assert!(job.get(crate::prompts::KIT_EXECUTOR).is_none());
        assert_eq!(recorded(&plain, "job-review"), None);
        let world = build(Some("claude"));
        let job = world.step("job-review");
        assert_eq!(job["harness"], json!("codex"));
        assert_eq!(job[crate::prompts::KIT_EXECUTOR], json!("claude"));
        assert_eq!(
            recorded(&world, "job-review"),
            Some(vec![format!("L2:{}", "c".repeat(64))])
        );
    }

    /// A failed claude implementation, its prompt marked with `marker`, with a checkpoint to repair from.
    fn failed_claude_implementation(marker: Option<&str>) -> World {
        let mut world = with_executor_pointers();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        put_marked(
            &mut world,
            json!({"id": "job-impl", "run_id": "run-1", "project": "demo",
            "stage": "implement", "status": "failed", "attempt": 1, "cycle": 0, "depends_on": [], "harness": "claude",
            "worker_id": "worker-a", "prompt": "Build the page",
            "result": {"ok": false, "summary": "tests failed in a.rs",
                "data": {"failure": {"category": "test"}, "git": {"base_commit": a, "head": b,
                    "bundle": {"id": "artifact-2", "sha256": "d".repeat(64), "base_commit": a, "head": b}}}}}),
            marker,
        );
        world.view.put_doc(kordlet_types::EntityDoc {
            kind: ARTIFACT_KIND,
            id: "artifact-2".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "artifact-2", "run_id": "run-1", "project": "demo", "job_id": "job-impl",
                "kind": "git_bundle", "suffix": ".bundle", "sha256": "d".repeat(64), "size": 100}),
        });
        world
    }

    // A code repair moved from claude to codex quotes the original task. When claude's kit rendered that original,
    // the prefix is rendered by claude's kit too, so the whole text is one kit's and the claim records it; when the
    // builtin kit rendered the original, the prefix is the target's (codex's) kit and the claim records that. A second
    // repair still knows which kit rendered the original.
    #[test]
    fn a_repair_records_the_one_kit_that_rendered_its_text() {
        let (c, d) = ("c".repeat(64), "d".repeat(64));
        let mut world = failed_claude_implementation(Some("claude"));
        world.recover("job-impl", &FAKES).unwrap();
        let job = world.step("job-impl");
        assert_eq!(job["harness"], json!("codex"), "{}", world.run()["recovery"]);
        let prompt = job["prompt"].as_str().unwrap();
        assert!(prompt.starts_with(&format!("[(2, \"{c}\")][repair]")), "{prompt}");
        assert_eq!(job[crate::prompts::KIT_EXECUTOR], json!("claude"));
        assert_eq!(job[ORIGINAL_KIT_EXECUTOR], json!("claude"));
        assert_eq!(recorded(&world, "job-impl"), Some(vec![format!("L2:{c}")]));
        // A later repair of an already repaired step quotes the same original, which claude's kit rendered: its text
        // and record are still claude's, although the step's prompt is now the earlier repair text.
        let mut world = failed_claude_implementation(Some("claude"));
        let mut doc = world.step("job-impl");
        doc["prompt"] = json!("an earlier repair text");
        doc["recovery_original_prompt"] = json!("Build the page");
        doc[ORIGINAL_KIT_EXECUTOR] = json!("claude");
        world.view.put(&Step::from_v1(&doc).unwrap());
        world.recover("job-impl", &FAKES).unwrap();
        let again = world.step("job-impl");
        let prompt = again["prompt"].as_str().unwrap();
        assert!(
            prompt.starts_with(&format!(
                "[(2, \"{c}\")][repair]<idea>Add a page<original_task>Build the page"
            )),
            "{prompt}"
        );
        assert_eq!(again[crate::prompts::KIT_EXECUTOR], json!("claude"));
        assert_eq!(recorded(&world, "job-impl"), Some(vec![format!("L2:{c}")]));
        // The original from the builtin kit: the prefix is codex's, and so is the record.
        let mut world = failed_claude_implementation(None);
        world.recover("job-impl", &FAKES).unwrap();
        let job = world.step("job-impl");
        assert_eq!(job["harness"], json!("codex"));
        let prompt = job["prompt"].as_str().unwrap();
        assert!(prompt.starts_with(&format!("[(2, \"{d}\")][repair]")), "{prompt}");
        assert_eq!(job[crate::prompts::KIT_EXECUTOR], json!("codex"));
        assert!(job.get(ORIGINAL_KIT_EXECUTOR).is_none());
        assert_eq!(recorded(&world, "job-impl"), Some(vec![format!("L2:{d}")]));
    }

    // Without a champion a repair is exactly v1's: no marker on the step and nothing recorded.
    #[test]
    fn without_a_champion_a_repair_adds_no_kit_fields() {
        let mut world = World::new();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let mut run = world.view.run("run-1").unwrap().to_v1();
        run["created_at"] = json!("2023-11-14T22:00:00+00:00");
        world.view.put(&Run::from_v1(&run).unwrap());
        put_marked(
            &mut world,
            json!({"id": "job-impl", "run_id": "run-1", "project": "demo",
            "stage": "implement", "status": "failed", "attempt": 1, "cycle": 0, "depends_on": [], "harness": "codex",
            "worker_id": "worker-a", "prompt": "Build the page",
            "result": {"ok": false, "summary": "tests failed in a.rs",
                "data": {"failure": {"category": "test"}, "git": {"base_commit": a, "head": b,
                    "bundle": {"id": "artifact-2", "sha256": "d".repeat(64), "base_commit": a, "head": b}}}}}),
            None,
        );
        world.view.put_doc(kordlet_types::EntityDoc {
            kind: ARTIFACT_KIND,
            id: "artifact-2".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "artifact-2", "run_id": "run-1", "project": "demo", "job_id": "job-impl",
                "kind": "git_bundle", "suffix": ".bundle", "sha256": "d".repeat(64), "size": 100}),
        });
        world.recover("job-impl", &FAKES).unwrap();
        let job = world.step("job-impl");
        assert_eq!(
            job["prompt"],
            json!("[repair]<idea>Add a page<original_task>Build the pagetests failed in a.rs")
        );
        assert!(job.get(crate::prompts::KIT_EXECUTOR).is_none());
        assert!(job.get(ORIGINAL_KIT_EXECUTOR).is_none());
        assert_eq!(recorded(&world, "job-impl"), None);
    }

    /// A kit whose variants each carry their own `recovery.toml` (`None`: the variant leaves it to the builtin's).
    /// A variant it does not know does not resolve, as one missing from the store.
    struct LadderKit(Vec<(String, Option<&'static str>)>);

    const BUILTIN_LADDERS: &str = include_str!("../../../../kits/builtin/recovery.toml");

    impl LadderKit {
        fn variant(&self, layers: &crate::prompts::Layers) -> Option<&(String, Option<&'static str>)> {
            let (_, v) = layers.last()?;
            self.0.iter().find(|(name, _)| name == v)
        }
    }

    impl Prompts for LadderKit {
        fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
            EchoKit.render(key, vars)
        }
        fn data(&self, path: &str) -> Option<&str> {
            (path == ladders::KIT_FILE).then_some(BUILTIN_LADDERS)
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
        fn render_layered(&self, layers: &crate::prompts::Layers, key: PromptKey, vars: &PromptVars) -> Rendered {
            EchoKit.render_layered(layers, key, vars)
        }
        fn resolved(&self, layers: &crate::prompts::Layers) -> Option<crate::prompts::KitRecord> {
            let (name, _) = self.variant(layers)?;
            Some(crate::prompts::KitRecord {
                hash: format!("kit-{}", &name[..1]),
                layers: std::iter::once("L0".to_string())
                    .chain(layers.iter().map(|(n, v)| format!("L{n}:{v}")))
                    .collect(),
            })
        }
        fn data_layered(&self, layers: &crate::prompts::Layers, path: &str) -> Option<std::borrow::Cow<'_, str>> {
            match self.variant(layers) {
                Some((_, table)) if path == ladders::KIT_FILE => {
                    Some(std::borrow::Cow::Borrowed(table.unwrap_or(BUILTIN_LADDERS)))
                }
                Some(_) => None,
                None => self.data(path).map(std::borrow::Cow::Borrowed),
            }
        }
    }

    /// A champion for `scope` moved at `at_us`.
    fn champion_at(scope: &str, variant: &str, at_us: i64) -> NewEvent {
        let mut event = champion(scope, variant);
        if let kordlet_types::Event::Kit(kordlet_types::events::kit::KitEvent::ChampionSet(set)) = &mut event.event {
            set.at_us = at_us;
        }
        event
    }

    /// A narrower ladder: an unknown command failure stops for the owner at once instead of rerunning twice.
    const NARROW: &str = "[budgets]\nunclassified = 1\n[[ladder]]\ncode = \"code.command_failed\"\nremedies = \
        [\"owner_item:owner.human_action\"]\nbudget = \"unclassified\"\n";
    /// A ladder table that does not parse as one (an unknown remedy).
    const BROKEN: &str = "[budgets]\n[[ladder]]\ncode = \"code.command_failed\"\nremedies = [\"reboot_the_world\"]\n\
        budget = \"unclassified\"\n";

    /// Adds `run_id` (its own card, created at `created`) with a failed review a Rust worker reported as an unknown
    /// command failure; for run-1, sets its start and fails its review the same way.
    fn add_command_failure(world: &mut World, run_id: &str, created: &str) {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let failure = json!({"ok": false, "summary": "the command exited 3",
            "data": {"failure_code": "code.command_failed", "git": {"base_commit": a, "head": b}}});
        if run_id == "run-1" {
            let mut run = world.view.run("run-1").unwrap().to_v1();
            run["created_at"] = json!(created);
            world.view.put(&Run::from_v1(&run).unwrap());
            world.fail("job-review", failure);
            return;
        }
        world.view.put(
            &Run::from_v1(
                &json!({"id": run_id, "project": "demo", "idea": "Add a page", "status": "reviewing",
                "created_at": created, "base_commit": a, "cycle": 0}),
            )
            .unwrap(),
        );
        // Its own implementation and verified test checkpoint, as run-1's.
        let (impl_id, test_id, artifact_id) = (
            format!("{run_id}-impl"),
            format!("{run_id}-test"),
            format!("{run_id}-artifact"),
        );
        let mut implementation = world.step("job-impl");
        implementation["id"] = json!(impl_id);
        implementation["run_id"] = json!(run_id);
        world.view.put(&Step::from_v1(&implementation).unwrap());
        let mut test = world.step("job-test");
        test["id"] = json!(test_id);
        test["run_id"] = json!(run_id);
        test["depends_on"] = json!([impl_id]);
        test["result"]["data"]["git"]["bundle"]["id"] = json!(artifact_id);
        world.view.put(&Step::from_v1(&test).unwrap());
        world.view.put_doc(kordlet_types::EntityDoc {
            kind: ARTIFACT_KIND,
            id: artifact_id.clone(),
            rev: 1,
            status: None,
            doc: json!({"id": artifact_id, "run_id": run_id, "project": "demo", "job_id": test_id,
                "kind": "git_bundle", "suffix": ".bundle", "sha256": "c".repeat(64), "size": 100}),
        });
        let mut review = world.step("job-review");
        review["id"] = json!(format!("{run_id}-review"));
        review["run_id"] = json!(run_id);
        review["depends_on"] = json!([test_id]);
        review["status"] = json!("failed");
        review["result"] = failure;
        world.view.put(&Step::from_v1(&review).unwrap());
    }

    fn ladders_on() -> Flags {
        [kordlet_types::Flag::RecoveryLadders].into_iter().collect()
    }

    /// The last recovery decision recorded for `run_id`.
    fn last_decision(world: &World, run_id: &str) -> Value {
        let ledger = world.view.setting(&format!("recovery:{run_id}")).unwrap_or(Value::Null);
        ledger["history"]
            .as_array()
            .and_then(|h| h.last())
            .cloned()
            .unwrap_or(Value::Null)
    }

    // P7-01: the recovery ladders come from the card's kit, fixed at the card's start. A card whose kit narrows the
    // unknown-command ladder stops for the owner at once and its decision names that kit; another card of the same
    // scope that started after the pointer moved keeps its own kit's table (here the builtin ladders, carried by its
    // kit), which reruns, and names its own kit.
    #[test]
    fn a_cards_kit_ladder_decides_its_recovery_and_another_card_keeps_its_own() {
        let (narrow, plain) = ("n".repeat(64), "p".repeat(64));
        let kit = LadderKit(vec![(narrow.clone(), Some(NARROW)), (plain.clone(), None)]);
        let mut world = World::new();
        world.view.apply_events(&[
            champion_at("project:demo", &narrow, 1_600_000_000_000_000),
            champion_at("project:demo", &plain, 1_699_999_500_000_000),
        ]);
        add_command_failure(&mut world, "run-1", "2023-11-14T22:00:00+00:00");
        add_command_failure(&mut world, "run-2", "2023-11-14T22:10:00+00:00");
        world
            .recover_on("run-1", "job-review", &FAKES, &ladders_on(), &kit)
            .unwrap();
        let first = last_decision(&world, "run-1");
        assert_eq!(first["action"], json!("stop"), "{first}");
        assert_eq!(first["reason"], json!("ladder:code.command_failed:0"));
        assert_eq!(first["budget"], json!("code"), "v1's label, so v1's total counts it");
        assert_eq!(first["kit_hash"], json!("kit-n"));
        // The variant's one ladder replaces only its own code's: every other code keeps the builtin ladder.
        let table = ladders::parse_variant(NARROW).unwrap();
        let tests_failed =
            |t: &ladders::Table| t.ladder_for(kordlet_types::FailureClass::Code, "tests_failed").cloned();
        assert_eq!(tests_failed(&table), tests_failed(ladders::builtin()));
        assert_eq!(first["kit_layers"], json!(["L0", format!("L3:{narrow}")]));
        assert_eq!(world.run()["recovery"]["status"], json!("needs_owner"));
        world
            .recover_on("run-2", "run-2-review", &FAKES, &ladders_on(), &kit)
            .unwrap();
        let second = last_decision(&world, "run-2");
        assert_eq!(second["action"], json!("retry"), "{second}");
        assert_eq!(second["reason"], json!("ladder:code.command_failed:0"));
        assert_eq!(second["kit_hash"], json!("kit-p"));
        assert_eq!(second["kit_layers"], json!(["L0", format!("L3:{plain}")]));
    }

    // A kit whose ladder table does not parse, or a variant that does not resolve, decides by the builtin ladders and
    // records no kit; so does a decision the ladder did not make (no reported failure code), and with the flag off the
    // kit is never read.
    #[test]
    fn a_broken_or_unused_kit_ladder_falls_back_to_the_builtin_and_records_nothing() {
        let broken = "x".repeat(64);
        let kit = LadderKit(vec![(broken.clone(), Some(BROKEN))]);
        let build = |pointer: Option<&str>| {
            let mut world = World::new();
            if let Some(v) = pointer {
                world
                    .view
                    .apply_events(&[champion_at("project:demo", v, 1_600_000_000_000_000)]);
            }
            add_command_failure(&mut world, "run-1", "2023-11-14T22:00:00+00:00");
            world
        };
        let mut builtin = build(None);
        let expected = builtin
            .recover_on("run-1", "job-review", &FAKES, &ladders_on(), &kit)
            .unwrap();
        let decision = last_decision(&builtin, "run-1");
        assert_eq!(decision["action"], json!("retry"), "{decision}");
        assert_eq!(decision["reason"], json!("ladder:code.command_failed:0"));
        assert!(decision.get("kit_hash").is_none() && decision.get("kit_layers").is_none());
        for pointer in [broken.clone(), "m".repeat(64)] {
            let mut world = build(Some(&pointer));
            let events = world
                .recover_on("run-1", "job-review", &FAKES, &ladders_on(), &kit)
                .unwrap();
            assert_eq!(events, expected, "{pointer}");
            assert_eq!(last_decision(&world, "run-1"), decision);
        }
        // A narrowing kit leaves alone a decision its ladder did not make: a Python worker's failure carries no code,
        // and with the flag off no ladder decides at all.
        let narrow = "n".repeat(64);
        let kit = LadderKit(vec![(narrow.clone(), Some(NARROW))]);
        for (flags, coded) in [(ladders_on(), false), (Flags::none(), true)] {
            let mut world = build(Some(&narrow));
            if !coded {
                let mut review = world.step("job-review");
                review["result"]["data"].as_object_mut().unwrap().remove("failure_code");
                world.view.put(&Step::from_v1(&review).unwrap());
            }
            world.recover_on("run-1", "job-review", &FAKES, &flags, &kit).unwrap();
            let d = last_decision(&world, "run-1");
            assert_ne!(d["action"], json!("stop"), "{d}");
            assert!(!d["reason"].as_str().unwrap_or_default().starts_with("ladder:"), "{d}");
            assert!(d.get("kit_hash").is_none(), "{d}");
        }
    }

    // F4 (4.8): with the ladders on, a code-repair budget that ran out while the failures kept changing is renewed once
    // by half (6 to 9) before the owner is asked, and the repair goes ahead; the renewal is recorded unapplied and the
    // public state shows the new limit. With the flag off v1 stops for the owner.
    #[test]
    fn a_spent_repair_budget_is_renewed_once_while_the_failures_change() {
        let seeded = || {
            let mut world = World::new();
            let history: Vec<Value> = (0..6)
                .map(|n| {
                    json!({"run_id": "run-1", "job_id": format!("job-{n}"), "failure_id": format!("f-{n}"),
                        "fingerprint": format!("older-{n}"), "action": "repair", "budget": "code", "applied": true,
                        "at": 1_700_000_000})
                })
                .collect();
            world.view.apply_events(&[settings::put(
                "recovery:run-1",
                json!({"history": history, "waiting": {}}),
            )]);
            world
        };
        let mut off = seeded();
        off.recover_on("run-1", "job-review", &FAKES, &Flags::none(), &EchoKit)
            .unwrap();
        assert_eq!(
            last_decision(&off, "run-1")["reason"],
            json!("code_repair_budget_exhausted")
        );
        let mut on = seeded();
        on.recover_on("run-1", "job-review", &FAKES, &ladders_on(), &EchoKit)
            .unwrap();
        let history = on.ledger()["history"].as_array().cloned().unwrap();
        let renewed: Vec<&Value> = history.iter().filter(|e| e["action"] == json!("renewed")).collect();
        assert_eq!(renewed.len(), 1, "{history:?}");
        assert_eq!(renewed[0]["limit"], json!(9));
        assert_eq!(renewed[0]["applied"], json!(false));
        let decision = last_decision(&on, "run-1");
        assert_eq!(decision["action"], json!("repair"), "{decision}");
        assert_eq!(decision["applied"], json!(true));
        assert_eq!(on.run()["recovery"]["limit"], json!(9));
        assert_eq!(on.run()["recovery"]["attempt"], json!(7));
    }

    // STOP-DEFAULT-UI-01 (F4): the same review failure again (the same fingerprint) is still progress when the review
    // lists fewer open findings than the review the last counted repair answered, so the spent code budget is renewed
    // once; as many findings as before is not, and v1 stops for the owner.
    #[test]
    fn a_spent_repair_budget_is_renewed_once_while_the_open_review_findings_fall() {
        let findings = |n: usize| json!(vec![json!({"file": "src/page.rs", "line": 3, "severity": "high"}); n]);
        // The fingerprint of the failed review, as v1 decides it.
        let mut probe = World::new();
        probe
            .recover_on("run-1", "job-review", &FAKES, &Flags::none(), &EchoKit)
            .unwrap();
        let fingerprint = last_decision(&probe, "run-1")["fingerprint"].clone();
        assert!(fingerprint.is_string(), "{fingerprint}");
        let seeded = |now: usize| {
            let mut world = World::new();
            // The earlier review the last counted repair answered, with three open findings.
            let mut earlier = world.step("job-review");
            earlier["id"] = json!("job-review-0");
            earlier["status"] = json!("succeeded");
            earlier["result"]["data"]["findings"] = findings(3);
            world.view.put(&Step::from_v1(&earlier).unwrap());
            let mut review = world.step("job-review");
            review["result"]["data"]["findings"] = findings(now);
            world.view.put(&Step::from_v1(&review).unwrap());
            let history: Vec<Value> = (0..6)
                .map(|n| {
                    json!({"run_id": "run-1", "job_id": if n == 5 { "job-review-0".to_string() } else { format!("job-{n}") },
                        "failure_id": format!("f-{n}"), "fingerprint": fingerprint, "action": "repair",
                        "budget": "code", "applied": true, "at": 1_700_000_000})
                })
                .collect();
            world.view.apply_events(&[settings::put(
                "recovery:run-1",
                json!({"history": history, "waiting": {}}),
            )]);
            world
        };
        let renewed = |world: &World| {
            world.ledger()["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["action"] == json!("renewed"))
                .count()
        };
        // One finding left of three: renewed, and the repair goes ahead.
        let mut fell = seeded(1);
        fell.recover_on("run-1", "job-review", &FAKES, &ladders_on(), &EchoKit)
            .unwrap();
        assert_eq!(renewed(&fell), 1);
        let decision = last_decision(&fell, "run-1");
        assert_eq!(decision["action"], json!("repair"));
        assert_eq!(
            decision["fingerprint"], fingerprint,
            "the same failure: only the findings fell"
        );
        // As many as before: v1's stop stands.
        let mut same = seeded(3);
        same.recover_on("run-1", "job-review", &FAKES, &ladders_on(), &EchoKit)
            .unwrap();
        assert_eq!(renewed(&same), 0);
        assert_ne!(last_decision(&same, "run-1")["action"], json!("repair"));
        // With the flag off nothing is renewed.
        let mut off = seeded(1);
        off.recover_on("run-1", "job-review", &FAKES, &Flags::none(), &EchoKit)
            .unwrap();
        assert_eq!(renewed(&off), 0);
        assert_eq!(
            last_decision(&off, "run-1")["reason"],
            json!("code_repair_budget_exhausted")
        );
    }

    // Quota has no retry budget (4.8): with the ladders on, a card that hits quota window after window never spends v1's
    // infrastructure total, so a later provider stall still gets its retry, and a repeated quota hit parks for the
    // reset instead of stopping.
    #[test]
    fn quota_never_spends_v1s_infrastructure_total() {
        let mut world = World::new();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let fail = |world: &mut World, attempt: i64, code: &str, category: &str| {
            let mut review = world.step("job-review");
            review["attempt"] = json!(attempt);
            review["status"] = json!("failed");
            review["worker_id"] = json!("worker-a");
            review["result"] = json!({"ok": false, "summary": "the provider refused",
                "data": {"failure_code": code, "failure": {"category": category},
                    "git": {"base_commit": a, "head": b}}});
            world.view.put(&Step::from_v1(&review).unwrap());
            world
                .recover_on("run-1", "job-review", &FAKES, &ladders_on(), &EchoKit)
                .unwrap();
            last_decision(world, "run-1")
        };
        // Five quota windows: an account switch, a provider switch, then parks for the reset; none carries v1's label.
        let mut actions = Vec::new();
        for attempt in 1..=5 {
            let d = fail(&mut world, attempt, "quota.window_exhausted", "quota");
            assert!(d["budget"].is_null(), "{d}");
            assert!(
                d["reason"]
                    .as_str()
                    .unwrap()
                    .starts_with("ladder:quota.window_exhausted:"),
                "{d}"
            );
            actions.push(d["action"].as_str().unwrap().to_string());
        }
        assert!(["retry", "failover"].contains(&actions[0].as_str()), "{actions:?}");
        assert!(["retry", "failover"].contains(&actions[1].as_str()), "{actions:?}");
        assert_eq!(
            world.run()["recovery"]["summary"],
            json!("Waiting out quota window exhausted before retrying Review."),
            "the wait names the ladder's reason, not a missing worker"
        );
        assert_eq!(
            actions.last().map(String::as_str),
            Some("wait"),
            "the fifth window parks: {actions:?}"
        );
        assert!(actions.iter().all(|a| a != "stop"), "{actions:?}");
        // A later provider stall still gets its infrastructure retry: v1's total is untouched.
        let stall = fail(&mut world, 6, "transient.provider_stream_stalled", "network");
        assert!(
            ["retry", "failover"].contains(&stall["action"].as_str().unwrap()),
            "{stall}"
        );
        assert_eq!(stall["budget"], json!("infrastructure"));
        assert_eq!(stall["evidence"]["counts"]["infrastructure"], json!(0), "{stall}");
    }

    /// Fails run-1's review as attempt `attempt` on `worker` with `failure_code`, v1 category `category` and the
    /// extra failure fields `extra`, recovers it with the ladders on, and answers the decision recorded last.
    fn fail_coded(world: &mut World, attempt: i64, worker: &str, code: &str, category: &str, extra: Value) -> Value {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let mut failure = json!({"category": category});
        if let (Some(f), Some(e)) = (failure.as_object_mut(), extra.as_object()) {
            f.extend(e.clone());
        }
        let mut review = world.step("job-review");
        review["attempt"] = json!(attempt);
        review["status"] = json!("failed");
        review["worker_id"] = json!(worker);
        review["result"] = json!({"ok": false, "summary": "the step could not run",
            "data": {"failure_code": code, "failure": failure, "git": {"base_commit": a, "head": b}}});
        world.view.put(&Step::from_v1(&review).unwrap());
        world
            .recover_on("run-1", "job-review", &FAKES, &ladders_on(), &EchoKit)
            .unwrap();
        last_decision(world, "run-1")
    }

    // Capacity is never a failure of the work (4.8): a file lock held on every node, met ten times on different
    // nodes, never stops the card for budget and spends none of v1's infrastructure total, so an unrelated provider
    // stall afterwards (a failure with its own fingerprint) still gets its retry.
    #[test]
    fn a_lock_on_every_node_never_spends_v1s_infrastructure_total() {
        let mut world = World::new();
        // A fleet with a node for every attempt, so v1 always has an untried one to move to.
        for n in 1..=30 {
            world.view.put(
                &Worker::from_v1(&json!({"id": format!("worker-{n}"), "machine": format!("host-{n}"),
                    "harnesses": ["codex"], "projects": ["demo"], "capacity": 1}))
                .unwrap(),
            );
        }
        let mut actions = Vec::new();
        for attempt in 1..=10 {
            let worker = format!("worker-{attempt}");
            let d = fail_coded(&mut world, attempt, &worker, "workspace.locked", "runtime", json!({}));
            assert!(d["budget"].is_null(), "{d}");
            assert!(
                d["reason"].as_str().unwrap().starts_with("ladder:workspace.locked:"),
                "{d}"
            );
            actions.push(d["action"].as_str().unwrap().to_string());
        }
        assert!(actions.iter().all(|a| a != "stop"), "{actions:?}");
        assert!(actions.iter().any(|a| a == "retry" || a == "failover"), "{actions:?}");
        let world_fingerprint = last_decision(&world, "run-1")["fingerprint"].clone();
        let stall = fail_coded(
            &mut world,
            11,
            "worker-b",
            "transient.provider_stream_stalled",
            "network",
            json!({}),
        );
        assert_ne!(stall["fingerprint"], world_fingerprint, "a failure of its own");
        assert!(
            ["retry", "failover"].contains(&stall["action"].as_str().unwrap()),
            "{stall}"
        );
        assert_eq!(stall["evidence"]["counts"]["infrastructure"], json!(0), "{stall}");
    }

    // A quota park lasts until the reported reset: asked again before it, the ladder keeps parking for the time left;
    // after it, the step is retried, and its success settles the recovery. Without a reported reset the park lasts the
    // default, then the step is retried.
    #[test]
    fn a_quota_park_ends_at_the_reset_and_the_step_is_retried() {
        let start = NOW.0 as f64 / 1e6;
        let at = |s: f64| TsUs(((start + s) * 1e6) as i64);
        for (reset, park) in [(Some(start + 3_600.0), 3_600.0), (None, ladders::QUOTA_PARK_DEFAULT_S)] {
            let mut world = World::new();
            let extra = reset.map_or(json!({}), |r| json!({"reset_at": r}));
            // An account switch, a provider switch, then the park.
            for attempt in 1..=2 {
                let d = fail_coded(
                    &mut world,
                    attempt,
                    "worker-a",
                    "quota.window_exhausted",
                    "quota",
                    extra.clone(),
                );
                assert!(["retry", "failover"].contains(&d["action"].as_str().unwrap()), "{d}");
            }
            let parked = fail_coded(
                &mut world,
                3,
                "worker-a",
                "quota.window_exhausted",
                "quota",
                extra.clone(),
            );
            assert_eq!(parked["action"], json!("wait"), "{parked}");
            assert_eq!(parked["retry_after_s"], json!(park), "{parked}");
            assert_eq!(world.run()["recovery"]["not_before"], json!(start + park));
            // Asked again halfway (a restart, say), the park holds for the time left.
            world.now = at(park / 2.0);
            world
                .recover_on("run-1", "job-review", &FAKES, &ladders_on(), &EchoKit)
                .unwrap();
            assert_eq!(world.step("job-review")["status"], json!("failed"));
            assert_eq!(world.run()["recovery"]["status"], json!("waiting"));
            assert_eq!(world.run()["recovery"]["not_before"], json!(start + park));
            // After the reset the step is retried.
            world.now = at(park + 1.0);
            world
                .recover_on("run-1", "job-review", &FAKES, &ladders_on(), &EchoKit)
                .unwrap();
            let retried = last_decision(&world, "run-1");
            assert_eq!(retried["action"], json!("retry"), "{retried}");
            assert!(retried["budget"].is_null(), "{retried}");
            let job = world.step("job-review");
            assert_eq!(job["status"], json!("queued"), "{job}");
            // It succeeds, and the recovery is settled.
            let mut done = world.view.step("job-review").unwrap();
            done.status.set(step::StepStatus::Succeeded);
            world.view.put(&done);
            let events = succeeded(&world.view, &world.view.run("run-1").unwrap(), &done, world.now);
            world.view.apply_events(&events);
            assert_eq!(
                world.run()["recovery"]["status"],
                json!("recovered"),
                "{}",
                world.run()["recovery"]
            );
        }
    }

    // A worker's reset time is data, not authority: a forged reset a month away parks only until the run's elapsed
    // limit would be reached (so the step is checked again before it), a reset in epoch milliseconds is read as such,
    // and a reset already past parks for the default.
    #[test]
    fn a_reported_reset_never_parks_past_the_elapsed_limit() {
        let start = NOW.0 as f64 / 1e6;
        let elapsed = 10.0; // the run was created ten seconds before NOW
        for (reset, park) in [
            (json!(start + 30.0 * 86_400.0), 72.0 * 3600.0 - elapsed),
            (json!((start + 3_600.0) * 1000.0), 3_600.0),
            (json!(start - 60.0), ladders::QUOTA_PARK_DEFAULT_S),
        ] {
            let mut world = World::new();
            let extra = json!({ "reset_at": reset });
            for attempt in 1..=2 {
                fail_coded(
                    &mut world,
                    attempt,
                    "worker-a",
                    "quota.window_exhausted",
                    "quota",
                    extra.clone(),
                );
            }
            let parked = fail_coded(&mut world, 3, "worker-a", "quota.window_exhausted", "quota", extra);
            assert_eq!(parked["action"], json!("wait"), "{parked}");
            assert_eq!(parked["evidence"]["elapsed_s"], json!(elapsed));
            assert_eq!(parked["retry_after_s"], json!(park), "{reset}: {parked}");
        }
    }

    // Without a champion pointer every recovery decision, step document and claim is byte-identical whatever the kit
    // would answer through layers: the ladders are the builtin's and nothing records a kit.
    #[test]
    fn without_a_champion_the_ladder_decision_is_byte_identical() {
        let kit = LadderKit(vec![("n".repeat(64), Some(NARROW))]);
        let run = |prompts: &dyn Prompts| {
            let mut world = World::new();
            add_command_failure(&mut world, "run-1", "2023-11-14T22:00:00+00:00");
            let events = world
                .recover_on("run-1", "job-review", &FAKES, &ladders_on(), prompts)
                .unwrap();
            (events, world)
        };
        let (expected, plain) = run(&EchoKit);
        let (events, world) = run(&kit);
        assert_eq!(events, expected);
        assert_eq!(world.ledger(), plain.ledger());
        assert_eq!(world.step("job-review"), plain.step("job-review"));
        let decision = last_decision(&world, "run-1");
        assert_eq!(decision["reason"], json!("ladder:code.command_failed:0"));
        assert!(decision.get("kit_hash").is_none() && decision.get("kit_layers").is_none());
        assert_eq!(recorded(&world, "job-review"), None);
    }

    #[test]
    fn no_eligible_worker_waits_and_the_wait_is_recorded() {
        let mut world = World::new();
        world.view = {
            let mut view = MemView::new();
            for doc in world
                .view
                .docs_of(&step::KIND)
                .chain(world.view.docs_of(&crate::entities::run::KIND))
                .chain(world.view.docs_of(&ARTIFACT_KIND))
            {
                view.put_doc(doc.clone());
            }
            view
        };
        world.fail(
            "job-review",
            json!({"ok": false, "summary": "s",
            "data": {"failure": {"category": "network", "reason": "transport_unavailable"}}}),
        );
        let events = world.recover("job-review", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.wait"]);
        let run = world.run();
        assert_eq!(run["status"], json!("reviewing"));
        assert_eq!(run["recovery"]["status"], json!("waiting"));
        assert_eq!(run["recovery"]["not_before"], json!(1_700_000_025.0));
        assert_eq!(
            run["recovery"]["summary"],
            json!("Waiting for an eligible worker for Review.")
        );
        let ledger = world.ledger();
        assert_eq!(ledger["waiting"]["job-review"]["not_before"], json!(1_700_000_025.0));
        assert_eq!(ledger["history"][0]["applied"], json!(false));
    }

    #[test]
    fn a_paused_controller_turns_recovery_into_a_wait() {
        let mut world = World::new();
        world.view.put_setting("paused", json!(true));
        let events = world.recover("job-review", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.wait"]);
        let run = world.run();
        assert_eq!(run["recovery"]["reason_code"], json!("controller_paused"));
        assert_eq!(run["cycle"], json!(0));
        assert_eq!(
            world.ledger()["waiting"]["job-review"]["not_before"],
            json!(1_700_000_025.0)
        );
    }

    #[test]
    fn running_workflow_steps_hold_a_repair_until_the_wait_bound() {
        let mut world = World::new();
        world.view.put(
            &Step::from_v1(&json!({"id": "job-other", "run_id": "run-1", "project": "demo",
            "stage": "implement", "status": "running", "attempt": 1, "cycle": 0}))
            .unwrap(),
        );
        world.recover("job-review", &FAKES).unwrap();
        let run = world.run();
        assert_eq!(run["recovery"]["reason_code"], json!("workflow_jobs_active"));
        assert_eq!(
            run["recovery"]["summary"],
            json!("Waiting for current workflow jobs before automatic recovery.")
        );
        assert_eq!(run["recovery"]["not_before"], json!(1_700_000_015.0));
    }

    #[test]
    fn authority_failures_stop_for_the_owner_and_cancel_unstarted_steps() {
        let mut world = World::new();
        world.view.put(
            &Step::from_v1(&json!({"id": "job-merge", "run_id": "run-1", "project": "demo",
            "stage": "merge", "status": "queued", "attempt": 0, "cycle": 0}))
            .unwrap(),
        );
        world.fail(
            "job-review",
            json!({"ok": false, "summary": "s",
            "data": {"failure": {"category": "dependency", "reason": "dependency_not_authorized"}}}),
        );
        let events = world.recover("job-review", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.stop"]);
        let run = world.run();
        assert_eq!(run["status"], json!("blocked"));
        assert_eq!(run["recovery"]["status"], json!("needs_owner"));
        assert_eq!(run["recovery"]["requires_owner"], json!(true));
        assert_eq!(
            run["recovery"]["next_action"],
            Value::Null,
            "authority stops name no action"
        );
        assert_eq!(
            run["summary"],
            json!(
                "Automatic recovery stopped: dependency not authorized. Existing checks and source evidence remain required."
            )
        );
        assert_eq!(world.step("job-merge")["status"], json!("cancelled"));
    }

    #[test]
    fn an_invalid_enrollment_stops_with_the_configuration_reason() {
        let mut world = World::new();
        world.config = Config::from_v1(&json!({"projects": {"demo": {"managed": true, "recovery": {"bogus": 1}}}}));
        world.recover("job-review", &FAKES).unwrap();
        let run = world.run();
        assert_eq!(
            run["recovery"]["reason_code"],
            json!("recovery_configuration_or_checkpoint_invalid")
        );
        assert_eq!(run["recovery"]["detail"], json!("Invalid recovery enrollment"));
        assert_eq!(run["recovery"]["next_action"], Value::Null);
        assert_eq!(run["recovery"]["last_failure_category"], json!("unknown"));
        // A bundle whose metadata is unknown is v1's `KeyError`.
        let mut world = World::new();
        world.view.put_doc(kordlet_types::EntityDoc {
            kind: ARTIFACT_KIND,
            id: "artifact-1".into(),
            rev: 2,
            status: None,
            doc: json!({"id": "artifact-1", "run_id": "run-other"}),
        });
        world.recover("job-review", &FAKES).unwrap();
        assert_eq!(
            world.run()["recovery"]["detail"],
            json!("Source checkpoint integrity differs")
        );
    }

    #[test]
    fn manual_lanes_stop_with_the_repair_action() {
        let mut world = World::new();
        let mut run = world.view.run("run-1").unwrap();
        run.execution_mode.set("lane".into());
        run.card_id.set("card-1".into());
        run.autopilot.set(false);
        world.view.put(&run);
        world.view.put(
            &Card::from_v1(&json!({"id": "card-1", "run_id": "run-1", "assignee": {"harness": "codex"}})).unwrap(),
        );
        world.recover("job-review", &FAKES).unwrap();
        let public = world.run()["recovery"].clone();
        assert_eq!(public["reason_code"], json!("manual_lane_code_action_required"));
        assert_eq!(public["next_action"], json!("repair"));
        assert_eq!(
            public["summary"],
            json!("Manual Review found source changes to make; choose Repair in Implement.")
        );
    }

    #[test]
    fn a_lane_repair_moves_the_card_and_pins_the_assigned_worker() {
        let mut world = World::new();
        let mut run = world.view.run("run-1").unwrap();
        run.execution_mode.set("lane".into());
        run.card_id.set("card-1".into());
        run.autopilot.set(true);
        world.view.put(&run);
        world.view.put(
            &Card::from_v1(&json!({"id": "card-1", "run_id": "run-1", "lane": "review",
            "assignee": {"harness": "codex", "worker_id": "worker-b"}}))
            .unwrap(),
        );
        world.recover("job-review", &FAKES).unwrap();
        let run = world.run();
        assert_eq!(run["status"], json!("implementing"));
        assert_eq!(run["summary"], json!("Automatic repair queued"));
        assert_eq!(run["requested_lane"], json!("implement"));
        let card = world.view.card("card-1").unwrap().to_v1();
        assert_eq!(card["lane"], json!("implement"));
        let repair = world.step(run["recovery"]["job_id"].as_str().unwrap());
        assert_eq!(repair["requirements"]["worker_id"], json!("worker-b"));
    }

    #[test]
    fn an_implementation_repair_reuses_the_step_with_the_repair_prefix() {
        let mut world = World::new();
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        world.view.put(
            &Step::from_v1(&json!({"id": "job-impl", "run_id": "run-1", "project": "demo",
            "stage": "implement", "status": "failed", "attempt": 1, "cycle": 0, "depends_on": [], "harness": "codex",
            "worker_id": "worker-a", "prompt": "Build the page",
            "result": {"ok": false, "summary": "tests failed in a.rs",
                "data": {"failure": {"category": "test"}, "git": {"base_commit": a, "head": b,
                    "bundle": {"id": "artifact-2", "sha256": "d".repeat(64), "base_commit": a, "head": b}}}}}))
            .unwrap(),
        );
        world.view.put_doc(kordlet_types::EntityDoc {
            kind: ARTIFACT_KIND,
            id: "artifact-2".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "artifact-2", "run_id": "run-1", "project": "demo", "job_id": "job-impl",
                "kind": "git_bundle", "suffix": ".bundle", "sha256": "d".repeat(64), "size": 100}),
        });
        world.view.put(
            &Step::from_v1(&json!({"id": "job-test", "run_id": "run-1", "project": "demo",
            "stage": "test", "status": "queued", "attempt": 0, "cycle": 0, "depends_on": ["job-impl"]}))
            .unwrap(),
        );
        world.view.put(
            &Step::from_v1(&json!({"id": "job-review", "run_id": "run-1", "project": "demo",
            "stage": "review", "status": "queued", "attempt": 0, "cycle": 0, "depends_on": ["job-test"]}))
            .unwrap(),
        );
        let events = world.recover("job-impl", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.repair"]);
        let job = world.step("job-impl");
        assert_eq!(job["retried_for"], json!("automatic_task_code_repair"));
        assert_eq!(job["recovery_original_prompt"], json!("Build the page"));
        assert_eq!(
            job["prompt"],
            json!("[repair]<idea>Add a page<original_task>Build the pagetests failed in a.rs")
        );
        assert_eq!(job["repair_checkpoint_job_id"], json!("job-impl"));
        assert_eq!(job["repair_bundle"]["id"], json!("artifact-2"));
        assert_eq!(world.run()["cycle"], json!(0), "a task repair reuses the step");
        // A prefix past the 29,000-character budget stops for the owner instead.
        let mut world2 = World::new();
        let mut run = world2.view.run("run-1").unwrap();
        run.idea.set("x".repeat(29_000));
        world2.view.put(&run);
        for doc in world.view.docs_of(&step::KIND) {
            if doc.id == "job-impl" || doc.id == "job-test" || doc.id == "job-review" {
                let mut doc = doc.clone();
                if doc.id == "job-impl" {
                    doc.doc["status"] = json!("failed");
                    doc.doc.as_object_mut().unwrap().remove("recovery_failure_id");
                }
                world2.view.put_doc(doc);
            }
        }
        world2
            .view
            .put_doc(world.view.get_doc(&ARTIFACT_KIND, "artifact-2").unwrap().clone());
        world2.recover("job-impl", &FAKES).unwrap();
        let public = world2.run()["recovery"].clone();
        assert_eq!(public["reason_code"], json!("repair_scope_budget_exhausted"));
        assert_eq!(public["next_action"], Value::Null);
    }

    #[test]
    fn conflicting_parallel_steps_get_a_combining_step() {
        let mut world = World::new();
        let a = "a".repeat(40);
        let bundle = |id: &str, head: &str| json!({"id": id, "sha256": "e".repeat(64), "base_commit": a, "head": head});
        for (id, head) in [("job-p1", "1"), ("job-p2", "2")] {
            let head = head.repeat(40);
            world.view.put(
                &Step::from_v1(
                    &json!({"id": id, "run_id": "run-1", "project": "demo", "title": format!("Part {id}"),
                "stage": "implement", "status": "succeeded", "attempt": 1, "cycle": 0, "depends_on": [],
                "result": {"ok": true, "summary": format!("did {id}"),
                    "data": {"git": {"base_commit": a, "head": head, "bundle": bundle(&format!("art-{id}"), &head)}}}}),
                )
                .unwrap(),
            );
            world.view.put_doc(kordlet_types::EntityDoc {
                kind: ARTIFACT_KIND,
                id: format!("art-{id}"),
                rev: 1,
                status: None,
                doc: json!({"id": format!("art-{id}"), "run_id": "run-1", "project": "demo", "job_id": id,
                    "kind": "git_bundle", "suffix": ".bundle", "sha256": "e".repeat(64), "size": 10}),
            });
        }
        let workspace =
            json!({"bundles": [bundle("art-job-p1", &"1".repeat(40)), bundle("art-job-p2", &"2".repeat(40))]});
        world.view.put(&Step::from_v1(&json!({"id": "job-test", "run_id": "run-1", "project": "demo", "stage": "test",
            "status": "failed", "attempt": 1, "cycle": 0, "depends_on": ["job-p1", "job-p2"], "harness": null,
            "dispatch_workspace": workspace,
            "result": {"ok": false, "error": "dependency_merge_conflict", "summary": "Dependency merge conflict; requires repair: a.txt",
                "data": {"failure": {"category": "code", "reason": "dependency_merge_conflict"}}}})).unwrap());
        world.view.put(
            &Step::from_v1(&json!({"id": "job-review", "run_id": "run-1", "project": "demo",
            "stage": "review", "status": "queued", "attempt": 0, "cycle": 0, "depends_on": ["job-test"]}))
            .unwrap(),
        );
        let events = world.recover("job-test", &FAKES).unwrap();
        assert_eq!(v1_kinds(&events), ["recovery.repair"]);
        let run = world.run();
        assert_eq!(
            run["recovery"]["summary"],
            json!("Parallel steps changed the same lines; combining them with Codex on worker-b.")
        );
        let combine = world.step(run["recovery"]["job_id"].as_str().unwrap());
        assert_eq!(combine["title"], json!("Combine parallel changes"));
        assert_eq!(combine["repair_from_job_id"], json!("job-test"));
        assert_eq!(combine["merge_bundles"].as_array().unwrap().len(), 2);
        assert!(combine.get("repair_checkpoint_job_id").is_none());
        assert_eq!(
            combine["prompt"],
            json!(
                "[combine]<idea>Add a page<steps>\n- Part job-p1: did job-p1\n- Part job-p2: did job-p2\
                <failure>Dependency merge conflict; requires repair: a.txt"
            )
        );
    }

    #[test]
    fn a_failed_answer_stop_posts_the_answer_instead_of_blocking_the_run() {
        let mut world = World::new();
        world.view.put(
            &Step::from_v1(&json!({"id": "job-answer", "run_id": "run-1", "project": "demo",
            "stage": "answer", "status": "failed", "attempt": 1, "cycle": 0, "evidence_only": true,
            "result": {"ok": false, "summary": "s", "data": {"failure": {"category": "integrity",
                "reason": "source_mismatch"}}}}))
            .unwrap(),
        );
        world.recover("job-answer", &FAKES).unwrap();
        assert_eq!(world.step("job-answer")["answered"]["status"], json!("blocked"));
        assert_eq!(world.run()["status"], json!("reviewing"), "the run is not finished");
    }

    #[test]
    fn the_queue_refresh_retargets_a_stranded_step_or_blocks_after_the_wait_bound() {
        let mut world = World::new();
        world.view.put(
            &Step::from_v1(&json!({"id": "job-review", "run_id": "run-1", "project": "demo",
            "stage": "review", "status": "queued", "attempt": 1, "cycle": 0, "harness": "claude",
            "recovery_failure_id": "f-1", "recovery_not_before": 1_700_000_000.0,
            "recovery_target": {"worker_id": "worker-gone", "harness": "claude"},
            "result": {"ok": false, "data": {"failure": {"category": "network"}}}}))
            .unwrap(),
        );
        fn none_eligible(_: &dyn View, _: &Config, step: &Step, _: bool, _: TsUs) -> Vec<Worker> {
            // The current target is gone; the fleet offers worker-b for a probe with no harness.
            if step.harness.is_null() {
                vec![
                    Worker::from_v1(
                        &json!({"id": "worker-b", "machine": "host-b", "harnesses": ["codex"], "capacity": 1}),
                    )
                    .unwrap(),
                ]
            } else {
                Vec::new()
            }
        }
        let flags = Flags::none();
        let mut entropy = Counter(0);
        let seams = Seams {
            eligible: none_eligible,
            ..FAKES
        };
        let events = {
            let mut ctx = Ctx {
                view: &world.view,
                now: NOW,
                config: &world.config,
                flags: &flags,
                prompts: &EchoKit,
                entropy: &mut entropy,
            };
            refresh_queue_with(&mut ctx, &seams)
        };
        world.view.apply_events(&events);
        assert_eq!(v1_kinds(&events), ["recovery.target_refreshed"]);
        let job = world.step("job-review");
        assert_eq!(job["harness"], json!("codex"));
        assert_eq!(
            job["recovery_target"],
            json!({"worker_id": "worker-b", "harness": "codex"})
        );
        // With no worker at all, the step waits five seconds at a time, then blocks for the owner.
        let mut world = World::new();
        world.view.put(
            &Step::from_v1(&json!({"id": "job-review", "run_id": "run-1", "project": "demo",
            "stage": "review", "status": "queued", "attempt": 1, "cycle": 0, "harness": "claude",
            "recovery_failure_id": "f-1", "recovery_not_before": 1_700_000_000.0,
            "result": {"ok": false, "data": {"failure": {"category": "network"}}}}))
            .unwrap(),
        );
        world.view.put(
            &Step::from_v1(&json!({"id": "job-later", "run_id": "run-1", "project": "demo",
            "stage": "merge", "status": "queued", "attempt": 0, "cycle": 0}))
            .unwrap(),
        );
        world.config =
            Config::from_v1(&json!({"projects": {"demo": {"managed": true, "allowed_harnesses": ["codex"]}}}));
        world.view = {
            let mut view = MemView::new();
            for doc in world
                .view
                .docs_of(&step::KIND)
                .chain(world.view.docs_of(&crate::entities::run::KIND))
                .chain(world.view.docs_of(&ARTIFACT_KIND))
            {
                view.put_doc(doc.clone());
            }
            view
        };
        world.refresh(NOW);
        let job = world.step("job-review");
        assert_eq!(job["recovery_queue_since"], json!(1_700_000_010.0));
        assert_eq!(job["recovery_not_before"], json!(1_700_000_015.0));
        assert_eq!(world.run()["recovery"]["status"], json!("waiting"));
        world.refresh(TsUs(NOW.0 + 400_000_000));
        let job = world.step("job-review");
        assert_eq!(job["status"], json!("blocked"));
        assert_eq!(job["dispatch_blocked"], json!(false));
        let run = world.run();
        assert_eq!(run["status"], json!("blocked"));
        assert_eq!(run["recovery"]["reason_code"], json!("recovery_target_unavailable"));
        assert_eq!(run["recovery"]["next_action"], json!("settings"));
        assert_eq!(world.step("job-later")["status"], json!("cancelled"));
    }

    #[test]
    fn a_recovered_step_marks_the_recovery_recovered() {
        let mut world = World::new();
        world.recover("job-review", &FAKES).unwrap();
        let run = world.view.run("run-1").unwrap();
        let new_id = run.recovery.get().unwrap()["job_id"].as_str().unwrap().to_string();
        let mut done = world.view.step(&new_id).unwrap();
        done.status.set(step::StepStatus::Succeeded);
        world.view.put(&done);
        let events = succeeded(&world.view, &run, &done, NOW);
        world.view.apply_events(&events);
        let public = world.run()["recovery"].clone();
        assert_eq!(public["status"], json!("recovered"));
        assert_eq!(
            public["summary"],
            json!("Automatic recovery completed implement; workflow checks continue")
        );
        assert!(public.get("not_before").is_none());
        // Another step's success leaves it alone.
        let other = world.view.step("job-test").unwrap();
        assert!(succeeded(&world.view, &world.view.run("run-1").unwrap(), &other, NOW).is_empty());
    }

    #[test]
    fn helpers_match_python() {
        assert_eq!(v1_now(TsUs(1_794_472_200_000_000)), "2026-11-12T08:30:00+00:00");
        assert_eq!(v1_now(TsUs(1_794_472_200_123_456)), "2026-11-12T08:30:00.123456+00:00");
        assert_eq!(capitalize("rEVIEW"), "Review");
        assert_eq!(tail("abcdef", 2), "ef");
        assert_eq!(clip("abcdef", 2), "ab");
        let run = json!({"continuation": {"seed_mode": "snapshot", "source_head": "b".repeat(40)}});
        let git = json!({"base_commit": "a".repeat(40), "head": "a".repeat(40)});
        assert!(validate_plan_receipt(&run, git.as_object().unwrap()).is_err());
        assert!(validate_plan_receipt(&json!({}), git.as_object().unwrap()).is_ok());
        assert!(validate_plan_receipt(&json!({}), json!({"head": "x"}).as_object().unwrap()).is_err());
    }

    // ActiveTimeBudget: the time attempts ran since the recovery clock started (finished steps' attempts, a running
    // one up to now, earlier attempts as recorded once per failure), never a queued step's or a wait's time.
    #[test]
    fn active_time_counts_only_the_time_attempts_ran() {
        let t = |s: i64| json!(kordlet_types::rfc3339(TsUs(s * TsUs::SECOND)));
        let run = json!({"id": "run-1", "created_at": t(1_000), "recovery_clock_at": 1_050.0});
        let job = json!({"id": "job-r", "status": "failed", "started_at": t(1_500), "completed_at": t(1_520)});
        let jobs = vec![
            json!({"id": "job-i", "status": "succeeded", "started_at": t(1_100), "completed_at": t(1_400)}),
            json!({"id": "job-t", "status": "running", "started_at": t(2_000)}),
            json!({"id": "job-q", "status": "queued", "started_at": t(1_000), "completed_at": t(1_900)}),
            job.clone(),
        ];
        let entry = |failure: &str, at: f64, s: f64| {
            json!({"run_id": "run-1", "failure_id": failure, "applied": true, "at": at,
                "evidence": {"attempt_active_s": s}})
        };
        let history = vec![
            entry("f-1", 1_200.0, 50.0),
            entry("f-1", 1_210.0, 50.0),
            entry("f-0", 1_010.0, 900.0),
            json!({"run_id": "run-1", "failure_id": "f-2", "applied": false, "at": 1_300.0,
                "evidence": {"attempt_active_s": 70.0}}),
        ];
        let (total, attempt) = active_time(&run, &job, &jobs, &history, 2_200.0);
        assert_eq!(attempt, 20.0);
        // A repair keeps the failed row (its interval counts) beside the history entry naming that same attempt:
        // counted once, from the row.
        let failed = json!({"id": "job-f", "status": "failed", "attempt": 1,
            "started_at": t(1_600), "completed_at": t(1_640)});
        let mut repaired = jobs.clone();
        repaired.push(failed);
        let mut with_repair = history.clone();
        with_repair.push(
            json!({"run_id": "run-1", "failure_id": "f-3", "applied": true, "at": 1_650.0,
            "evidence": {"attempt_active_s": 40.0, "attempt_job_id": "job-f", "attempt_no": 1}}),
        );
        let (repaired_total, _) = active_time(&run, &job, &repaired, &with_repair, 2_200.0);
        assert_eq!(repaired_total, 570.0 + 40.0, "the failed attempt counts once");
        // 300 (implement) + 200 (running test) + 20 (this attempt) + 50 (f-1, once); not f-0 (before the clock),
        // not f-2 (not applied), not the queued step.
        assert_eq!(total, 570.0);
    }

    // A replan of a run whose implementation already ran supersedes the replaced plan's implementations: here the
    // builtin code ladder retries an implementation that changed nothing twice and then replans. The new plan stays in
    // the run's cycle (an integration seed and lead turns read cycle 0), and the old failed implementation no longer
    // counts for it; before, it stayed `failed` in that cycle and the run never left Implement.
    #[test]
    fn a_replan_after_a_failed_implementation_supersedes_the_replaced_plan() {
        let mut world = World::new();
        let a = "a".repeat(40);
        world.view.put(
            &Run::from_v1(
                &json!({"id": "run-2", "project": "demo", "idea": "Add a page", "status": "running",
                "created_at": 1_700_000_000, "base_commit": a, "cycle": 0}),
            )
            .unwrap(),
        );
        world.view.put(
            &Step::from_v1(
                &json!({"id": "run-2-plan", "run_id": "run-2", "project": "demo", "stage": "plan",
                "status": "succeeded", "attempt": 0, "cycle": 0, "depends_on": [], "harness": "codex",
                "prompt": "Plan it", "requirements": {}}),
            )
            .unwrap(),
        );
        let unchanged = json!({"ok": false, "error": "no_source_change",
            "summary": "The implementation changed nothing",
            "data": {"failure": {"category": "code", "reason": "no_source_change"},
                "failure_code": "code.no_progress", "git": {"base_commit": a, "head": a}}});
        let mut implementation = json!({"id": "run-2-impl", "run_id": "run-2", "project": "demo",
            "stage": "implement", "status": "failed", "attempt": 1, "cycle": 0, "depends_on": [],
            "harness": "codex", "worker_id": "worker-a", "prompt": "Add a page", "requirements": {}});
        implementation["result"] = unchanged.clone();
        world.view.put(&Step::from_v1(&implementation).unwrap());
        // An earlier Test of the replaced plan's work in the same cycle.
        world.view.put(
            &Step::from_v1(
                &json!({"id": "run-2-test", "run_id": "run-2", "project": "demo", "stage": "test",
                "status": "failed", "attempt": 1, "cycle": 0, "depends_on": ["run-2-impl"]}),
            )
            .unwrap(),
        );
        let mut actions = Vec::new();
        for _ in 0..4 {
            world
                .recover_on("run-2", "run-2-impl", &FAKES, &ladders_on(), &EchoKit)
                .unwrap();
            let action = last_decision(&world, "run-2")["action"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            actions.push(action.clone());
            if action == "replan" {
                break;
            }
            // The worker's next attempt of the re-queued step changes nothing again.
            let mut again = world.step("run-2-impl");
            again["attempt"] = json!(again["attempt"].as_i64().unwrap_or(0) + 1);
            again["status"] = json!("failed");
            again["result"] = unchanged.clone();
            world.view.put(&Step::from_v1(&again).unwrap());
        }
        assert_eq!(actions.last().map(String::as_str), Some("replan"), "{actions:?}");
        let run = world.view.run("run-2").unwrap().to_v1();
        assert_eq!(run["cycle"], json!(0), "{run}");
        let plan_id = run["recovery"]["job_id"].as_str().unwrap().to_string();
        let plan = world.step(&plan_id);
        assert_eq!(plan["stage"], json!("plan"));
        assert_eq!(plan["cycle"], json!(0));
        let replaced = world.step("run-2-impl");
        assert_eq!(replaced["status"], json!("superseded"), "{replaced}");
        assert_eq!(replaced["superseded_by"], json!(plan_id));
        assert_eq!(
            world.step("run-2-test")["status"],
            json!("superseded"),
            "its Test is replaced too"
        );
        assert_eq!(
            world.step("run-2-plan")["status"],
            json!("succeeded"),
            "only implementations are replaced"
        );
    }
}
