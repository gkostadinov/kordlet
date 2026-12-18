//! CHAT-PROPOSALS-01: task changes an answer proposes and only the owner applies.
//!
//! The task chat's answer agent has no tools and changes nothing. When the owner asks it to change the task, it ends
//! its answer with one fenced block, [`BLOCK_TAG`], holding a JSON object `{"changes": [...]}` in a fixed vocabulary
//! ([`Change`]): `rewrite_task`, `move_step`, `switch_agent` and `add_note`. That block is data, never authorization:
//! the controller takes it out of the answer ([`extract`]), checks every change against the card, its run, the
//! project and the machines as they are, computes what applying would do itself ([`plan`]) and records the result on
//! the answer message as a pending proposal ([`FIELD`]), or, when the block is invalid, a short note why
//! ([`NOTE_FIELD`]). The answer text is shown either way.
//!
//! Nothing happens until the owner applies the proposal ([`apply`], `POST /api/v1/runs/<id>/proposals/<id>/apply`,
//! owner only). Apply checks the proposal again against the state at that moment and refuses a stale one with a
//! reason (a step finished or started, the card moved, a machine went offline), applying nothing. Otherwise it applies
//! every change in one decision, through the operations the owner's own buttons use: a running step is restarted on
//! the restart path, which keeps its work and spends no attempt (`operator::restart_step_on`); a new task text cancels
//! the run and plans again in the same decision (`board::lanes::restart_from_plan`), so an Auto card never picks up
//! the old text in between; a note is a queued steer. A repeated apply answers what the first one did. The owner may
//! dismiss a proposal instead ([`cancel`]). Each step journals `proposal.created`, `proposal.applied`,
//! `proposal.refused` or `proposal.cancelled`.
//!
//! [`move_step`] is also the owner's own operation for a step's machine (`POST /api/v1/runs/<id>/move-step`).

use std::collections::BTreeSet;

use kordlet_types::{Flags, NewEvent, TsUs, new_id, rfc3339};
use serde_json::{Map, Value, json};

use crate::board::card::{Doc, Work};
use crate::board::completion::{Live, Seams};
use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, on_top};
use crate::entities::message;
use crate::entities::run::{Run, is_terminal_text, truthy};
use crate::entities::step::{self, Step};
use crate::reply::Reply;
use crate::view::{View, fields_set, v1_event};

/// The info string of the fenced block an answer proposes changes in.
pub const BLOCK_TAG: &str = "kordlet-proposal";
/// The answer message's field that holds its proposal.
pub const FIELD: &str = "proposal";
/// The answer message's field that says why its block was not offered.
pub const NOTE_FIELD: &str = "proposal_note";
/// The agents a change may name.
pub const HARNESSES: [&str; 2] = ["claude", "codex"];
/// The most changes one proposal holds.
pub const MAX_CHANGES: usize = 6;
/// The longest block, in characters.
pub const MAX_BLOCK_CHARS: usize = 24_000;
/// A card title's limit (`board::card::update`).
pub const TITLE_LIMIT: usize = 240;
/// A card description's limit (`board::card::update`).
pub const DESCRIPTION_LIMIT: usize = 20_000;
/// A steer's limit (`lease::steer`).
pub const NOTE_LIMIT: usize = 8_000;
/// The steps a proposal may move, switch or send a note to: the agent steps.
const AGENT_STAGES: [&str; 3] = ["plan", "implement", "review"];
/// The actors a facade submits for the owner.
const OWNER_ACTORS: [&str; 2] = ["operator", "owner"];

// ---------------------------------------------------------------------------------------------------------------
// The vocabulary
// ---------------------------------------------------------------------------------------------------------------

/// One proposed change, in the only vocabulary an answer may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Replace the card's task text (and title) and plan again from Plan.
    RewriteTask { description: String, title: Option<String> },
    /// Run a queued or running plan, implementation or review on another machine.
    MoveStep { job_id: String, machine: String },
    /// Change the agent of one step, or, without a step, of the card's later steps.
    SwitchAgent { job_id: Option<String>, harness: String },
    /// Guidance the card's next agent step receives, as a queued steer.
    AddNote { text: String },
}

impl Change {
    /// The change's `type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Change::RewriteTask { .. } => "rewrite_task",
            Change::MoveStep { .. } => "move_step",
            Change::SwitchAgent { .. } => "switch_agent",
            Change::AddNote { .. } => "add_note",
        }
    }

    /// The change as the proposal records it.
    pub fn to_json(&self) -> Value {
        match self {
            Change::RewriteTask { description, title } => {
                let mut out = json!({"type": self.kind(), "description": description});
                if let Some(title) = title {
                    out["title"] = json!(title);
                }
                out
            }
            Change::MoveStep { job_id, machine } => json!({"type": self.kind(), "job_id": job_id, "machine": machine}),
            Change::SwitchAgent { job_id, harness } => {
                let mut out = json!({"type": self.kind(), "harness": harness});
                if let Some(job_id) = job_id {
                    out["job_id"] = json!(job_id);
                }
                out
            }
            Change::AddNote { text } => json!({"type": self.kind(), "text": text}),
        }
    }

    /// One change of a block, checked for its shape only: its type, its keys and the form of each value.
    pub fn from_json(value: &Value) -> Result<Change, String> {
        let Some(map) = value.as_object() else {
            return Err("Each change must be an object".into());
        };
        let kind = match map.get("type") {
            Some(Value::String(kind)) => kind.as_str(),
            _ => return Err("Each change needs a \"type\"".into()),
        };
        let keys: &[&str] = match kind {
            "rewrite_task" => &["type", "description", "title"],
            "move_step" => &["type", "job_id", "machine"],
            "switch_agent" => &["type", "job_id", "harness"],
            "add_note" => &["type", "text"],
            other => {
                return Err(format!(
                    "Unknown change type {}; use rewrite_task, move_step, switch_agent or add_note",
                    quoted(other)
                ));
            }
        };
        if let Some(key) = map.keys().find(|k| !keys.contains(&k.as_str())) {
            return Err(format!("{kind} does not take {}", quoted(key)));
        }
        match kind {
            "rewrite_task" => {
                let description = bounded(map.get("description"), kind, "description", DESCRIPTION_LIMIT)?;
                let title = match map.get("title") {
                    None | Some(Value::Null) => None,
                    some => {
                        let title = bounded(some, kind, "title", TITLE_LIMIT)?;
                        if title.chars().any(char::is_control) {
                            return Err("rewrite_task needs a title on one line".into());
                        }
                        Some(title)
                    }
                };
                Ok(Change::RewriteTask { description, title })
            }
            "move_step" => Ok(Change::MoveStep {
                job_id: name(map.get("job_id"), kind, "job_id")?,
                machine: name(map.get("machine"), kind, "machine")?,
            }),
            "switch_agent" => {
                let job_id = match map.get("job_id") {
                    None | Some(Value::Null) => None,
                    some => Some(name(some, kind, "job_id")?),
                };
                let harness = match map.get("harness") {
                    Some(Value::String(h)) if HARNESSES.contains(&h.as_str()) => h.clone(),
                    _ => return Err("switch_agent needs harness \"claude\" or \"codex\"".into()),
                };
                Ok(Change::SwitchAgent { job_id, harness })
            }
            _ => Ok(Change::AddNote {
                text: bounded(map.get("text"), kind, "text", NOTE_LIMIT)?,
            }),
        }
    }
}

/// Untrusted text quoted into a note: clipped and in quotation marks.
fn quoted(text: &str) -> String {
    format!("“{}”", clip(text, 40))
}

fn clip(text: &str, limit: usize) -> String {
    crate::attention::util::clip(text, limit)
}

/// A text value of 1 to `limit` characters once trimmed.
fn bounded(value: Option<&Value>, kind: &str, key: &str, limit: usize) -> Result<String, String> {
    match value {
        Some(Value::String(text)) => {
            let text = text.trim();
            if (1..=limit).contains(&text.chars().count()) {
                Ok(text.to_string())
            } else {
                Err(format!("{kind} needs {key} of 1 to {limit} characters"))
            }
        }
        _ => Err(format!("{kind} needs {key} as text")),
    }
}

/// A step id or machine name: an identifier.
fn name(value: Option<&Value>, kind: &str, key: &str) -> Result<String, String> {
    match value {
        Some(Value::String(text)) if crate::sched::eligible::is_identifier(text) => Ok(text.clone()),
        _ => Err(format!(
            "{kind} needs {key} as a name of letters, digits, '.', '_' or '-'"
        )),
    }
}

/// The changes of one block's JSON, checked for shape and for how they combine.
pub fn parse_block(body: &str) -> Result<Vec<Change>, String> {
    if body.chars().count() > MAX_BLOCK_CHARS {
        return Err(format!(
            "The proposal block is longer than {MAX_BLOCK_CHARS} characters"
        ));
    }
    let value: Value =
        serde_json::from_str(body.trim()).map_err(|_| "The proposal block is not valid JSON".to_string())?;
    let Some(items) = value
        .as_object()
        .filter(|map| map.len() == 1)
        .and_then(|map| map.get("changes"))
    else {
        return Err("The proposal block must be one object with only \"changes\"".into());
    };
    let Some(items) = items.as_array().filter(|a| (1..=MAX_CHANGES).contains(&a.len())) else {
        return Err(format!("\"changes\" must list 1 to {MAX_CHANGES} changes"));
    };
    let changes = items.iter().map(Change::from_json).collect::<Result<Vec<_>, _>>()?;
    combination(&changes)?;
    Ok(changes)
}

/// How changes may combine: one task text, one note, one agent for the later steps, one move and one switch per step,
/// and no step change beside a new task text (which replaces the run those steps belong to).
fn combination(changes: &[Change]) -> Result<(), String> {
    let count = |f: &dyn Fn(&Change) -> bool| changes.iter().filter(|c| f(c)).count();
    if count(&|c| matches!(c, Change::RewriteTask { .. })) > 1 {
        return Err("Propose rewrite_task at most once".into());
    }
    if count(&|c| matches!(c, Change::AddNote { .. })) > 1 {
        return Err("Propose add_note at most once".into());
    }
    if count(&|c| matches!(c, Change::SwitchAgent { job_id: None, .. })) > 1 {
        return Err("Propose switch_agent for the task's later steps at most once".into());
    }
    let mut moved = BTreeSet::new();
    let mut switched = BTreeSet::new();
    for change in changes {
        match change {
            Change::MoveStep { job_id, .. } if !moved.insert(job_id) => {
                return Err(format!("Propose at most one move_step for step {}", quoted(job_id)));
            }
            Change::SwitchAgent {
                job_id: Some(job_id), ..
            } if !switched.insert(job_id) => {
                return Err(format!("Propose at most one switch_agent for step {}", quoted(job_id)));
            }
            _ => {}
        }
    }
    let rewrite = count(&|c| matches!(c, Change::RewriteTask { .. })) > 0;
    if rewrite && (!moved.is_empty() || !switched.is_empty()) {
        return Err(
            "rewrite_task plans the task again, so it cannot be combined with move_step or with switch_agent for a step"
                .into(),
        );
    }
    Ok(())
}

/// The answer text with its proposal block taken out, and the block's changes (or why they are not offered); `None`
/// when the answer holds no block. The block is a fence of its own lines, opened by `` ```kordlet-proposal `` and
/// closed by `` ``` ``; one answer holds at most one.
pub fn extract(text: &str) -> (String, Option<Result<Vec<Change>, String>>) {
    let opener = format!("```{BLOCK_TAG}");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut blocks: Vec<Option<String>> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() == opener {
            let start = i + 1;
            match (start..lines.len()).find(|&j| lines[j].trim() == "```") {
                Some(end) => {
                    blocks.push(Some(lines[start..end].join("\n")));
                    i = end + 1;
                }
                None => {
                    blocks.push(None);
                    i = lines.len();
                }
            }
        } else {
            kept.push(lines[i]);
            i += 1;
        }
    }
    if blocks.is_empty() {
        return (text.to_string(), None);
    }
    let shown = kept.join("\n").trim_end().to_string();
    let changes = match blocks.as_slice() {
        [Some(body)] => parse_block(body),
        [None] => Err("The proposal block is not closed".to_string()),
        _ => Err("The answer holds more than one proposal block".to_string()),
    };
    (shown, Some(changes))
}

// ---------------------------------------------------------------------------------------------------------------
// The state a proposal is checked against
// ---------------------------------------------------------------------------------------------------------------

fn s<'a>(doc: &'a Doc, key: &str) -> &'a str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn doc_of(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// An agent's name as the owner reads it.
pub fn harness_label(harness: &str) -> String {
    match harness {
        "claude" => "Claude".into(),
        "codex" => "Codex".into(),
        "" => "its agent".into(),
        other => other.to_string(),
    }
}

fn stage_label(stage: &str) -> String {
    match stage {
        "plan" => "Plan".into(),
        "implement" => "Implement".into(),
        "review" => "Review".into(),
        "test" => "Test".into(),
        "merge" => "Merge".into(),
        "deploy" => "Deploy".into(),
        "answer" => "Answer".into(),
        other => other.to_string(),
    }
}

fn lane_label(lane: &str) -> String {
    match lane {
        "backlog" => "To do".into(),
        "" => "no lane".into(),
        other => stage_label(other),
    }
}

/// A step as the owner reads it: its stage, and an implementation's title.
fn label(step: &Doc) -> String {
    let stage = s(step, "stage");
    let title = s(step, "title").trim();
    if stage == "implement" && !title.is_empty() && title != "Implement" {
        format!("{} “{}”", stage_label(stage), clip(title, 60))
    } else {
        stage_label(stage)
    }
}

/// What a step that left the queue for good did, as the owner reads it.
fn ended(status: &str) -> &'static str {
    match status {
        "succeeded" => "has finished",
        "failed" => "has failed",
        "cancelled" => "was cancelled",
        "blocked" => "is blocked",
        "lost" => "was lost",
        _ => "is no longer queued or running",
    }
}

/// The card, run, steps and project a proposal is checked against.
struct Scene<'a> {
    view: &'a dyn View,
    config: &'a Config,
    flags: &'a Flags,
    now: TsUs,
    run: Doc,
    /// The run's card (Trash state applied), when the run is a card's.
    card: Option<Doc>,
    /// The run's steps.
    steps: Vec<Doc>,
    policy: Doc,
}

impl<'a> Scene<'a> {
    fn load(ctx: &Ctx<'a>, run_id: &str) -> Result<Scene<'a>, String> {
        let run = ctx.view.run(run_id).ok_or("The run is gone")?;
        let run = doc_of(run.to_v1());
        let card_id = s(&run, "card_id").to_string();
        let card = if card_id.is_empty() {
            None
        } else {
            Some(crate::board::card::raw_in(ctx.view, &card_id).map_err(|_| "The task's card is gone".to_string())?)
        };
        let policy = crate::board::card::project_policy(ctx.view, ctx.config, s(&run, "project"))
            .map_err(|_| "The task's project is not enrolled".to_string())?;
        let steps = ctx
            .view
            .steps_of_run(run_id)
            .into_iter()
            .map(|step| doc_of(step.to_v1()))
            .collect();
        Ok(Scene {
            view: ctx.view,
            config: ctx.config,
            flags: ctx.flags,
            now: ctx.now,
            run,
            card,
            steps,
            policy,
        })
    }

    fn project(&self) -> &str {
        s(&self.run, "project")
    }

    fn run_id(&self) -> &str {
        s(&self.run, "id")
    }

    fn terminal(&self) -> bool {
        is_terminal_text(self.run.get("status").and_then(Value::as_str))
    }

    /// The card's current run, `None` when it has none (it is in To do).
    fn card_run(&self) -> Option<&str> {
        self.card
            .as_ref()
            .map(|card| s(card, "run_id"))
            .filter(|id| !id.is_empty())
    }

    /// Whether this run is the one whose steps can change: the card's current run, or a run without a card.
    fn current(&self) -> bool {
        self.card.is_none() || self.card_run() == Some(self.run_id())
    }

    fn step(&self, id: &str) -> Option<&Doc> {
        self.steps.iter().find(|step| s(step, "id") == id)
    }

    fn allowed(&self) -> Vec<String> {
        crate::board::card::allowed_harnesses(&Value::Object(self.policy.clone()))
    }

    /// The machine a step runs on: its own record, its worker's machine, or its worker's id.
    fn machine_of(&self, step: &Doc) -> String {
        let worker = s(step, "worker_id");
        [s(step, "machine").to_string(), {
            self.view
                .worker(worker)
                .map(|w| s(&doc_of(w.to_v1()), "machine").to_string())
                .unwrap_or_default()
        }]
        .into_iter()
        .find(|m| !m.is_empty())
        .unwrap_or_else(|| {
            if worker.is_empty() {
                "its machine".into()
            } else {
                worker.to_string()
            }
        })
    }

    fn online(&self, worker: &Value) -> bool {
        crate::sched::eligible::last_seen(self.view, worker)
            .is_some_and(|seen| self.now.0 as f64 / 1e6 - seen <= self.config.fresh_seconds as f64)
    }

    /// Whether the scheduler's gate for the run holds back every step now (a paused or blocked run); a move or switch
    /// is then judged by the machine alone.
    fn gate_closed(&self) -> bool {
        crate::sched::eligible::work_block_reason(self.view, self.config, &Value::Object(self.run.clone()), self.now)
            .map_or(true, |reason| reason.is_some())
    }

    /// The step as it would wait in the queue for `machine` (canonical) and `harness`.
    fn probe(step: &Doc, machine: Option<&str>, harness: &str) -> Value {
        let mut probe = step.clone();
        probe.insert("status".into(), json!("queued"));
        probe.insert("worker_id".into(), Value::Null);
        probe.insert("harness".into(), json!(harness));
        if let Some(machine) = machine {
            let mut requirements = probe
                .get("requirements")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            requirements.insert("machines".into(), json!([machine]));
            requirements.remove("worker_id");
            probe.insert("requirements".into(), Value::Object(requirements));
            probe.remove("recovery_target");
        }
        Value::Object(probe)
    }

    /// The machine named `machine`, by its enrolled name, when it may run `step` with `harness`: an enabled node
    /// enrolled for the project that offers the agent, online, and allowed by the project and the step's own
    /// requirements. Load is not counted: a busy machine takes the step when it has room.
    fn machine_for(&self, step: &Doc, machine: &str, harness: &str) -> Result<String, String> {
        let wanted = machine.to_lowercase();
        let candidates: Vec<Value> = self
            .view
            .workers()
            .iter()
            .map(|w| w.to_v1())
            .filter(|w| w.get("machine").and_then(Value::as_str).map(str::to_lowercase) == Some(wanted.clone()))
            .collect();
        let Some(first) = candidates.first() else {
            return Err(format!("No enrolled machine is named {machine}"));
        };
        let name = first
            .get("machine")
            .and_then(Value::as_str)
            .unwrap_or(machine)
            .to_string();
        let project = self.project();
        let stage = s(step, "stage");
        let pinned = self
            .policy
            .get("stage_workers")
            .and_then(|pins| pins.get(stage))
            .and_then(Value::as_str)
            .filter(|pin| !pin.is_empty());
        let mut reason: Option<String> = None;
        let mut fit: Vec<Value> = Vec::new();
        for worker in &candidates {
            let id = worker.get("id").and_then(Value::as_str).unwrap_or_default();
            let node = self.view.node(id).map(|n| n.to_v1()).unwrap_or(Value::Null);
            let why = if node.get("revoked").is_some_and(truthy) {
                Some(format!("{name} is revoked"))
            } else if node.get("enabled") == Some(&Value::Bool(false)) {
                Some(format!("{name} is disabled"))
            } else if !crate::sched::eligible::node_allows(self.view, self.config, id, Some(project))
                || !strings(worker.get("projects")).iter().any(|p| p == project)
            {
                Some(format!("{name} is not enrolled for this project"))
            } else if !strings(worker.get("harnesses")).iter().any(|h| h == harness) {
                Some(format!("{name} does not offer {}", harness_label(harness)))
            } else if !self.online(worker) {
                Some(format!("{name} is offline"))
            } else if pinned.is_some_and(|pin| pin != id) {
                Some(format!(
                    "This project runs every {} on another machine",
                    stage_label(stage)
                ))
            } else {
                None
            };
            match why {
                Some(why) => {
                    reason.get_or_insert(why);
                }
                None => fit.push(worker.clone()),
            }
        }
        if fit.is_empty() {
            return Err(reason.unwrap_or_else(|| format!("{name} cannot take this step")));
        }
        let probe = Scene::probe(step, Some(&name), harness);
        match crate::sched::eligible::eligible_docs(
            self.view,
            self.config,
            self.now,
            &probe,
            &Value::Object(self.run.clone()),
            &fit,
            &[],
        ) {
            Ok(list) if !list.is_empty() => Ok(name),
            Ok(_) if self.gate_closed() => Ok(name),
            Ok(_) => Err(format!(
                "{name} cannot take the {}: it does not meet the step's requirements",
                label(step)
            )),
            Err(raised) => Err(raised.message),
        }
    }

    /// Whether some online machine may run `step` with `harness` where its requirements allow.
    fn some_machine(&self, step: &Doc, harness: &str) -> Result<(), String> {
        let probe = Scene::probe(step, None, harness);
        let workers: Vec<Value> = self.view.workers().iter().map(|w| w.to_v1()).collect();
        match crate::sched::eligible::eligible_docs(
            self.view,
            self.config,
            self.now,
            &probe,
            &Value::Object(self.run.clone()),
            &workers,
            &[],
        ) {
            Ok(list) if !list.is_empty() => Ok(()),
            Ok(_) if self.gate_closed() => Ok(()),
            Ok(_) => Err(format!(
                "No online machine that may run the {} offers {}",
                label(step),
                harness_label(harness)
            )),
            Err(raised) => Err(raised.message),
        }
    }

    /// Why a running step cannot restart and keep its work (`operator::restart_step`'s refusals), or `None`.
    fn restart_refusal(&self, step: &Doc) -> Option<String> {
        let label = label(step);
        let row = crate::pipeline::Row::stored(step::KIND, Value::Object(step.clone()));
        if crate::failure_routing::may_have_published(&row) {
            return Some(format!(
                "The {label} may have published its result, so it cannot restart"
            ));
        }
        if crate::failure_routing::restart_requested(&Value::Object(step.clone())) {
            return Some(format!("A restart of the {label} is already under way"));
        }
        let capable = self.view.worker(s(step, "worker_id")).is_some_and(|w| {
            strings(w.to_v1().get("capabilities"))
                .iter()
                .any(|c| c == kordlet_types::link::RESTART_CAPABILITY)
        });
        if !capable {
            return Some(format!(
                "The worker on {} cannot restart a step and keep its work; update it, or wait for the {label} to finish",
                self.machine_of(step)
            ));
        }
        None
    }

    /// Why the card's task cannot change now, or `None`.
    fn card_closed(&self) -> Option<String> {
        let card = self.card.as_ref()?;
        if card.get("deleted_at").is_some_and(truthy) || card.get("restore_paused").is_some_and(truthy) {
            return Some("This task is in Trash; restore it first".into());
        }
        if card.get("managed_externally").is_some_and(truthy) {
            return Some(crate::board::card::EXTERNAL_REASON.into());
        }
        if self.policy.get("history_only").is_some_and(truthy) {
            return Some("Connect source and verification checks before starting agent work".into());
        }
        if s(card, "lane") == "done" {
            return Some("Completed tasks cannot change; create a follow-up task".into());
        }
        None
    }

    /// The steps of the card's current run that a note or a new task text reaches: its queued or running work. An
    /// answer in the run's conversation is not the task's work, and the one that proposes is still finishing.
    fn live_steps(&self) -> Vec<&Doc> {
        if !self.current() {
            return Vec::new();
        }
        self.steps
            .iter()
            .filter(|step| matches!(s(step, "status"), "queued" | "running") && s(step, "stage") != "answer")
            .collect()
    }
}

/// Whether a step takes notes: an agent step with an agent, not a context-only answer.
fn takes_notes(step: &Doc) -> bool {
    AGENT_STAGES.contains(&s(step, "stage"))
        && step.get("harness").is_some_and(truthy)
        && !step.get("evidence_only").is_some_and(truthy)
}

// ---------------------------------------------------------------------------------------------------------------
// Checking a proposal and computing its effects
// ---------------------------------------------------------------------------------------------------------------

/// One thing applying a proposal does, in plain words; `stops` when it stops running work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    pub text: String,
    pub stops: bool,
    /// The exact text the change applies (a new task text, a note), shown to the owner under the line so Apply never
    /// applies words the owner did not see; it is part of what an apply compares.
    pub quote: Option<String>,
}

impl Effect {
    fn plain(text: String) -> Effect {
        Effect {
            text,
            stops: false,
            quote: None,
        }
    }

    fn stopping(text: String) -> Effect {
        Effect {
            text,
            stops: true,
            quote: None,
        }
    }

    fn quoting(text: String, quote: &str) -> Effect {
        Effect {
            text,
            stops: false,
            quote: Some(quote.to_string()),
        }
    }

    fn to_json(&self) -> Value {
        match &self.quote {
            Some(quote) => json!({"text": self.text, "stops": self.stops, "quote": quote}),
            None => json!({"text": self.text, "stops": self.stops}),
        }
    }
}

/// What a proposal does to one step of the run: a move, a switch of agent, or both.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StepChange {
    id: String,
    stage: String,
    label: String,
    running: bool,
    /// The machine a running step runs on now.
    from: String,
    /// The machine the step moves to, by its enrolled name.
    machine: Option<String>,
    /// The agent the step switches to.
    harness: Option<String>,
    /// The agent the step has now.
    current: String,
}

impl StepChange {
    /// The agent the step runs with after the change.
    fn next_harness(&self) -> &str {
        self.harness.as_deref().unwrap_or(&self.current)
    }

    /// What stopping the running step for the restart does to its work.
    fn stop_effect(&self) -> Effect {
        let (kept, mut continues) = match self.stage.as_str() {
            "implement" => ("its work is kept".to_string(), "continues".to_string()),
            stage => (
                format!(
                    "nothing is lost, since a {} changes no files",
                    stage_label(stage).to_lowercase()
                ),
                "starts again".to_string(),
            ),
        };
        if let Some(machine) = &self.machine {
            continues.push_str(&format!(" on {machine}"));
        }
        if let Some(harness) = &self.harness {
            continues.push_str(&format!(" with {}", harness_label(harness)));
        }
        Effect::stopping(format!(
            "Stops the running {} on {} — {kept}, and it {continues} without spending an attempt",
            self.label, self.from
        ))
    }
}

/// Who receives a note.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NoteTarget {
    /// The first agent step of the run a new task text starts.
    NewRun,
    /// These running steps, as a queued steer.
    Running(Vec<String>),
    /// This queued step, when it starts.
    Queued(String),
}

/// A proposal checked against the state: what to do, what that does, and the state it was checked on.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub changes: Vec<Change>,
    pub effects: Vec<Effect>,
    /// The state the effects were computed on: the card's lane and run, and the steps they name.
    pub basis: Value,
    rewrite: Option<(String, Option<String>)>,
    card_harness: Option<String>,
    steps: Vec<StepChange>,
    note: Option<(String, NoteTarget)>,
}

impl Planned {
    /// Whether applying stops running work.
    pub fn stops_running(&self) -> bool {
        self.effects.iter().any(|e| e.stops)
    }
}

fn step_change(scene: &Scene<'_>, job_id: &str) -> Result<StepChange, String> {
    if !scene.current() {
        return Err("This conversation is about an earlier run of the task; ask on its current run".into());
    }
    let Some(step) = scene.step(job_id) else {
        return Err(format!("Step {} is not part of this task's run", quoted(job_id)));
    };
    let label = label(step);
    let stage = s(step, "stage").to_string();
    if !AGENT_STAGES.contains(&stage.as_str()) {
        return Err(format!(
            "Only a plan, implementation or review can move or change agent; the {label} cannot"
        ));
    }
    if scene.terminal() {
        return Err("This run has ended; plan the task again to change its steps".into());
    }
    let running = match s(step, "status") {
        "queued" => false,
        "running" => true,
        other => return Err(format!("The {label} {}", ended(other))),
    };
    Ok(StepChange {
        id: job_id.to_string(),
        stage,
        label,
        running,
        from: if running { scene.machine_of(step) } else { String::new() },
        machine: None,
        harness: None,
        current: s(step, "harness").to_string(),
    })
}

/// Checks `changes` against `scene` and computes what applying them does. `Err` says why the proposal cannot be
/// offered (or applied) now.
fn plan(scene: &Scene<'_>, changes: &[Change]) -> Result<Planned, String> {
    if let Some(reason) = scene.card_closed() {
        return Err(reason);
    }
    let mut touched: BTreeSet<String> = BTreeSet::new();
    // The steps the proposal moves or switches, in the order the block first names them.
    let mut steps: Vec<StepChange> = Vec::new();
    for change in changes {
        let (job_id, machine, harness) = match change {
            Change::MoveStep { job_id, machine } => (job_id, Some(machine), None),
            Change::SwitchAgent {
                job_id: Some(job_id),
                harness,
            } => (job_id, None, Some(harness)),
            _ => continue,
        };
        let at = match steps.iter().position(|c| &c.id == job_id) {
            Some(at) => at,
            None => {
                steps.push(step_change(scene, job_id)?);
                steps.len() - 1
            }
        };
        if let Some(machine) = machine {
            steps[at].machine = Some(machine.clone());
        }
        if let Some(harness) = harness {
            steps[at].harness = Some(harness.clone());
        }
    }
    let allowed = scene.allowed();
    for change in &mut steps {
        touched.insert(change.id.clone());
        let step = scene.step(&change.id).cloned().unwrap_or_default();
        if let Some(harness) = &change.harness {
            if !allowed.contains(harness) {
                return Err(format!("This project does not allow {}", harness_label(harness)));
            }
            if harness == &change.current {
                return Err(format!(
                    "The {} already runs with {}",
                    change.label,
                    harness_label(harness)
                ));
            }
        }
        if let Some(machine) = change.machine.clone() {
            let name = scene.machine_for(&step, &machine, change.next_harness())?;
            if change.running && name.eq_ignore_ascii_case(&change.from) {
                return Err(format!("The {} already runs on {name}", change.label));
            }
            let pinned = strings(step.get("requirements").and_then(|r| r.get("machines")));
            if !change.running && pinned.len() == 1 && pinned[0].eq_ignore_ascii_case(&name) {
                return Err(format!("The queued {} is already set to run on {name}", change.label));
            }
            change.machine = Some(name);
        } else if let Some(harness) = &change.harness {
            scene.some_machine(&step, harness)?;
        }
        if change.running
            && let Some(reason) = scene.restart_refusal(&step)
        {
            return Err(reason);
        }
    }
    let restarted: BTreeSet<&str> = steps.iter().filter(|c| c.running).map(|c| c.id.as_str()).collect();
    // A new task text.
    let rewrite = changes.iter().find_map(|c| match c {
        Change::RewriteTask { description, title } => Some((description.clone(), title.clone())),
        _ => None,
    });
    if let Some((description, title)) = &rewrite {
        let Some(card) = &scene.card else {
            return Err("Only a task on the board can get a new task text".into());
        };
        if s(card, "lane") == crate::dedupe::HELD_LANE {
            return Err("This task is held as a likely duplicate; start it anyway from the board first".into());
        }
        if let Some(reason) = crate::board::deps::dependency_reason(scene.view, scene.config, card) {
            return Err(reason);
        }
        if scene.card_run().is_some() && !scene.current() {
            return Err("This conversation is about an earlier run of the task; ask on its current run".into());
        }
        let publishing = scene.live_steps().into_iter().any(|step| {
            matches!(s(step, "stage"), "merge" | "deploy")
                || (s(step, "status") == "running"
                    && crate::failure_routing::may_have_published(&crate::pipeline::Row::stored(
                        step::KIND,
                        Value::Object(step.clone()),
                    )))
        });
        if publishing {
            return Err("A merge or deploy of this task is under way; wait for it to finish".into());
        }
        if description == s(card, "description") && title.as_deref().is_none_or(|t| t == s(card, "title")) {
            return Err("The new task text is the same as the current one".into());
        }
        for step in scene.live_steps() {
            touched.insert(s(step, "id").to_string());
        }
    }
    // The agent of the card's later steps.
    let card_harness = changes.iter().find_map(|c| match c {
        Change::SwitchAgent { job_id: None, harness } => Some(harness.clone()),
        _ => None,
    });
    if let Some(harness) = &card_harness {
        let Some(card) = &scene.card else {
            return Err("Only a task on the board has later steps to switch".into());
        };
        if !allowed.contains(harness) {
            return Err(format!("This project does not allow {}", harness_label(harness)));
        }
        let assignee = card.get("assignee").cloned().unwrap_or(Value::Null);
        if assignee.get("harness").and_then(Value::as_str) == Some(harness.as_str()) {
            return Err(format!("This task's agent is already {}", harness_label(harness)));
        }
        let mut wanted = json!({"harness": harness});
        if let Some(worker) = assignee.get("worker_id").filter(|w| truthy(w)) {
            wanted["worker_id"] = worker.clone();
        }
        crate::board::card::assignee(scene.view, scene.config, scene.project(), Some(&wanted)).map_err(
            |r| match r {
                Rejection::BadRequest(m) | Rejection::Conflict(m) | Rejection::Forbidden(m) => m,
                _ => "The task's agent cannot change".to_string(),
            },
        )?;
        for step in scene.live_steps() {
            if matches!(s(step, "stage"), "plan" | "implement") {
                touched.insert(s(step, "id").to_string());
            }
        }
    }
    // The note and who receives it.
    let note = match changes.iter().find_map(|c| match c {
        Change::AddNote { text } => Some(text.clone()),
        _ => None,
    }) {
        None => None,
        Some(text) if rewrite.is_some() => Some((text, NoteTarget::NewRun)),
        Some(text) => {
            let limit = crate::config::steer_limit(scene.flags, scene.config);
            let full = |step: &Doc| {
                step.get("steering")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|item| matches!(item.get("status").and_then(Value::as_str), Some("pending" | "applied")))
                    .count()
                    >= limit
            };
            let live = scene.live_steps();
            let running: Vec<&Doc> = live
                .iter()
                .copied()
                .filter(|step| s(step, "status") == "running" && takes_notes(step))
                .collect();
            let reachable: Vec<&Doc> = running
                .iter()
                .copied()
                .filter(|step| !restarted.contains(s(step, "id")))
                .collect();
            let target = if !reachable.is_empty() {
                if let Some(step) = reachable.iter().find(|step| full(step)) {
                    return Err(format!("The {} already holds the most notes it takes", label(step)));
                }
                NoteTarget::Running(reachable.iter().map(|step| s(step, "id").to_string()).collect())
            } else if let Some(step) = running.first() {
                return Err(format!(
                    "A note cannot reach the {} while this proposal restarts it; send the note once it runs again",
                    label(step)
                ));
            } else {
                let mut queued: Vec<&Doc> = live
                    .iter()
                    .copied()
                    .filter(|step| s(step, "status") == "queued" && takes_notes(step))
                    .collect();
                queued.sort_by(|a, b| s(a, "created_at").cmp(s(b, "created_at")));
                let Some(step) = queued.first() else {
                    return Err(
                        "No plan, implementation or review of this task is running or queued to receive the note"
                            .into(),
                    );
                };
                if full(step) {
                    return Err(format!("The {} already holds the most notes it takes", label(step)));
                }
                NoteTarget::Queued(s(step, "id").to_string())
            };
            match &target {
                NoteTarget::Running(ids) => touched.extend(ids.iter().cloned()),
                NoteTarget::Queued(id) => {
                    touched.insert(id.clone());
                }
                NoteTarget::NewRun => {}
            }
            Some((text, target))
        }
    };
    // What applying does, in the order the block names the changes.
    let mut effects: Vec<Effect> = Vec::new();
    let mut stopped: BTreeSet<String> = BTreeSet::new();
    let find = |id: &str| steps.iter().find(|c| c.id == id);
    for change in changes {
        match change {
            Change::RewriteTask { title, description } => {
                let card = scene.card.as_ref().cloned().unwrap_or_default();
                let named = title
                    .as_ref()
                    .map(|t| format!(" under the title “{}”", clip(t, 80)))
                    .unwrap_or_default();
                effects.push(Effect::quoting(
                    format!("Replace the task text{named} and plan again from Plan"),
                    description,
                ));
                effects.push(Effect::plain(match scene.card_run() {
                    Some(_) if !scene.terminal() => "Cancels the current run and plans again with the new task text".into(),
                    Some(_) => "Starts a new run that plans with the new task text; the finished run stays in the task's history".into(),
                    None => "Starts planning with the new task text".into(),
                }));
                for step in scene.live_steps() {
                    let label = label(step);
                    if s(step, "status") == "running" {
                        let lost = if s(step, "stage") == "implement" {
                            " — its unfinished changes are not kept"
                        } else {
                            ""
                        };
                        effects.push(Effect::stopping(format!(
                            "Stops the running {label} on {}{lost}",
                            scene.machine_of(step)
                        )));
                    } else {
                        effects.push(Effect::plain(format!("Cancels the queued {label}")));
                    }
                }
                effects.push(Effect::plain(if card.get("autopilot").is_some_and(truthy) {
                    "Auto stays on, so the new plan carries on by itself".into()
                } else {
                    "Auto stays off, so the task waits for you after the new plan".into()
                }));
            }
            Change::MoveStep { job_id, .. } => {
                let Some(c) = find(job_id) else { continue };
                let to = c.machine.clone().unwrap_or_default();
                if c.running {
                    effects.push(Effect::plain(format!(
                        "Move the running {} from {} to {to}",
                        c.label, c.from
                    )));
                    if stopped.insert(c.id.clone()) {
                        effects.push(c.stop_effect());
                    }
                } else {
                    effects.push(Effect::plain(format!("Move the queued {} to {to}", c.label)));
                }
            }
            Change::SwitchAgent {
                job_id: Some(job_id), ..
            } => {
                let Some(c) = find(job_id) else { continue };
                let to = harness_label(c.next_harness());
                let from = harness_label(&c.current);
                if c.running {
                    effects.push(Effect::plain(format!(
                        "Restart the running {} with {to} instead of {from}",
                        c.label
                    )));
                    if stopped.insert(c.id.clone()) {
                        effects.push(c.stop_effect());
                    }
                } else {
                    effects.push(Effect::plain(format!(
                        "Run the queued {} with {to} instead of {from}",
                        c.label
                    )));
                }
            }
            Change::SwitchAgent { job_id: None, harness } => {
                let card = scene.card.as_ref().cloned().unwrap_or_default();
                let before = card
                    .get("assignee")
                    .and_then(|a| a.get("harness"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                effects.push(Effect::plain(format!(
                    "Run this task's later steps with {} instead of {}",
                    harness_label(harness),
                    harness_label(&before)
                )));
                for step in scene.live_steps() {
                    let id = s(step, "id");
                    if !matches!(s(step, "stage"), "plan" | "implement") || find(id).is_some() {
                        continue;
                    }
                    let has = s(step, "harness");
                    if s(step, "status") == "queued" && has != harness {
                        effects.push(Effect::plain(format!(
                            "The queued {} switches to {}",
                            label(step),
                            harness_label(harness)
                        )));
                    } else if s(step, "status") == "running" && has != harness {
                        effects.push(Effect::plain(format!(
                            "The running {} keeps {} until it finishes",
                            label(step),
                            harness_label(has)
                        )));
                    }
                }
            }
            Change::AddNote { .. } => {
                let Some((text, target)) = &note else { continue };
                match target {
                    NoteTarget::NewRun => effects.push(Effect::quoting(
                        "Gives the new run's first step the note when it starts".into(),
                        text,
                    )),
                    NoteTarget::Running(ids) => {
                        for id in ids {
                            if let Some(step) = scene.step(id) {
                                effects.push(Effect::quoting(
                                    format!(
                                        "Sends the note to the running {} on {}; it reads it at its next turn",
                                        label(step),
                                        scene.machine_of(step)
                                    ),
                                    text,
                                ));
                            }
                        }
                    }
                    NoteTarget::Queued(id) => {
                        if let Some(step) = scene.step(id) {
                            effects.push(Effect::quoting(
                                format!("Gives the queued {} the note when it starts", label(step)),
                                text,
                            ));
                        }
                    }
                }
            }
        }
    }
    let mut basis_steps = Map::new();
    for id in &touched {
        if let Some(step) = scene.step(id) {
            basis_steps.insert(
                id.clone(),
                json!({"status": s(step, "status"), "attempt": step.get("attempt").cloned().unwrap_or(json!(0))}),
            );
        }
    }
    let basis = json!({
        "card_lane": scene.card.as_ref().map(|c| json!(s(c, "lane"))).unwrap_or(Value::Null),
        "card_run_id": scene.card_run(),
        "steps": basis_steps,
    });
    Ok(Planned {
        changes: changes.to_vec(),
        effects,
        basis,
        rewrite,
        card_harness,
        steps,
        note,
    })
}

/// Why the state moved since `basis` was recorded, as the owner reads it, or `None`.
fn moved_since(scene: &Scene<'_>, basis: &Value) -> Option<String> {
    let lane = scene.card.as_ref().map(|c| s(c, "lane").to_string());
    if let (Some(was), Some(now)) = (basis.get("card_lane").and_then(Value::as_str), lane.as_deref())
        && was != now
    {
        return Some(format!(
            "The task moved from {} to {} since this proposal was made",
            lane_label(was),
            lane_label(now)
        ));
    }
    if basis.get("card_run_id").and_then(Value::as_str) != scene.card_run() && scene.card.is_some() {
        return Some("The task started another run since this proposal was made".into());
    }
    let steps = basis
        .get("steps")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (id, was) in &steps {
        let Some(step) = scene.step(id) else {
            return Some("A step this proposal names is gone".into());
        };
        let label = label(step);
        let was_status = was.get("status").and_then(Value::as_str).unwrap_or_default();
        let now_status = s(step, "status");
        if was_status != now_status {
            return Some(match (was_status, now_status) {
                ("queued", "running") => format!(
                    "The {label} started running since this proposal was made; ask again to see what applying would stop"
                ),
                ("running", "queued") => format!("The {label} went back to the queue since this proposal was made"),
                (_, other) => format!("The {label} {} since this proposal was made", ended(other)),
            });
        }
        if was.get("attempt") != step.get("attempt").or(Some(&json!(0))) {
            return Some(format!(
                "The {label} started another attempt since this proposal was made"
            ));
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------------------------
// The answer, the prompt and the proposal on the message
// ---------------------------------------------------------------------------------------------------------------

/// The proposal a block's changes make on `run_id`, as the message records it, or why none is offered.
fn propose(ctx: &mut Ctx<'_>, run_id: &str, changes: &[Change]) -> Result<Value, String> {
    let planned = {
        let scene = Scene::load(ctx, run_id)?;
        if scene.card.is_none() {
            return Err("Task changes can be proposed only for a task on the board".into());
        }
        plan(&scene, changes)?
    };
    let run = ctx.view.run(run_id).map(|r| doc_of(r.to_v1())).unwrap_or_default();
    Ok(json!({
        "id": new_id("prop", ctx.now, ctx.entropy),
        "status": "pending",
        "created_at": rfc3339(ctx.now),
        "run_id": run_id,
        "card_id": s(&run, "card_id"),
        "changes": planned.changes.iter().map(Change::to_json).collect::<Vec<_>>(),
        "effects": planned.effects.iter().map(Effect::to_json).collect::<Vec<_>>(),
        "stops_running": planned.stops_running(),
        "basis": planned.basis,
    }))
}

/// An answer step finished with `summary`: its answer message, with the proposal its block makes (or why the block is
/// not offered) on it. An answer without a block, and a brainstorm follow-up's, is recorded as before
/// (`answers::answer_message`).
pub fn answer(ctx: &mut Ctx<'_>, run: &Run, step: &Step, summary: &str, source: &str) -> Vec<NewEvent> {
    if step.to_v1().get("brainstorm_followup_id").is_some_and(truthy) {
        return crate::answers::answer_message(ctx, run, step, summary, "answered", source);
    }
    let (shown, block) = extract(summary);
    let shown = if block.is_some() && shown.trim().is_empty() {
        "I propose a change to this task; review it below.".to_string()
    } else {
        shown
    };
    let mut events = crate::answers::answer_message(ctx, run, step, &shown, "answered", source);
    let Some(message_id) = on_top(ctx, &events, |c| {
        c.view
            .step(step.id())
            .and_then(|s| s.answer_message_id.as_deref().map(str::to_string))
    }) else {
        return events;
    };
    let prior = ctx.view.entity(message::KIND, &message_id).unwrap_or(Value::Null);
    // A proposal the owner already applied, refused or dismissed stays as it was decided.
    if prior
        .get(FIELD)
        .and_then(|p| p.get("status"))
        .is_some_and(|status| status != "pending")
    {
        return events;
    }
    let Some(block) = block else {
        // A new answer without a block leaves no earlier pending proposal or note behind on its message.
        let stale: Vec<String> = [FIELD, NOTE_FIELD]
            .into_iter()
            .filter(|key| prior.get(key).is_some())
            .map(str::to_string)
            .collect();
        if !stale.is_empty() {
            events.push(fields_set(message::KIND, &message_id, Map::new(), stale));
        }
        return events;
    };
    let outcome = block.and_then(|changes| on_top(ctx, &events, |c| propose(c, run.id(), &changes)));
    match outcome {
        Ok(proposal) => {
            let created = json!({"proposal_id": proposal["id"], "message_id": message_id, "job_id": step.id(),
                "changes": proposal["changes"].as_array().map(|a| a.iter().map(|c| c["type"].clone()).collect::<Vec<_>>()),
                "stops_running": proposal["stops_running"]});
            events.push(fields_set(
                message::KIND,
                &message_id,
                doc_of(json!({FIELD: proposal})),
                vec![NOTE_FIELD.to_string()],
            ));
            events.extend(v1_event("proposal.created", doc_of(created), Some(run.id())));
        }
        Err(reason) => {
            let note = clip(&format!("No change was offered: {reason}"), 600);
            events.push(fields_set(
                message::KIND,
                &message_id,
                doc_of(json!({NOTE_FIELD: note})),
                vec![FIELD.to_string()],
            ));
        }
    }
    events
}

/// The part of an answer prompt that tells the agent how to propose a change to the task: only for a run of a card on
/// the board. It lists the machines enrolled for the project, so a move names a real one.
pub fn prompt_note(view: &dyn View, config: &Config, now: TsUs, run: &Value) -> String {
    let card_id = run.get("card_id").and_then(Value::as_str).unwrap_or_default();
    if card_id.is_empty() || view.card(card_id).is_none() {
        return String::new();
    }
    let project = run.get("project").and_then(Value::as_str).unwrap_or_default();
    let mut machines: Vec<(String, BTreeSet<String>, bool)> = Vec::new();
    for worker in view.workers() {
        let doc = worker.to_v1();
        let id = doc.get("id").and_then(Value::as_str).unwrap_or_default();
        let machine = doc
            .get("machine")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if machine.is_empty()
            || !crate::sched::eligible::node_allows(view, config, id, Some(project))
            || !strings(doc.get("projects")).iter().any(|p| p == project)
        {
            continue;
        }
        let online = crate::sched::eligible::last_seen(view, &doc)
            .is_some_and(|seen| now.0 as f64 / 1e6 - seen <= config.fresh_seconds as f64);
        let harnesses: BTreeSet<String> = strings(doc.get("harnesses"))
            .into_iter()
            .filter(|h| HARNESSES.contains(&h.as_str()))
            .collect();
        match machines.iter_mut().find(|(m, _, _)| m == &machine) {
            Some(entry) => {
                entry.1.extend(harnesses);
                entry.2 |= online;
            }
            None => machines.push((machine, harnesses, online)),
        }
    }
    machines.sort_by(|a, b| a.0.cmp(&b.0));
    let listed: Vec<String> = machines
        .iter()
        .take(20)
        .map(|(machine, harnesses, online)| {
            let agents: Vec<&str> = harnesses.iter().map(String::as_str).collect();
            format!(
                "{machine} ({}; {})",
                if agents.is_empty() {
                    "no agents".to_string()
                } else {
                    agents.join(", ")
                },
                if *online { "online" } else { "offline" }
            )
        })
        .collect();
    let machines = if listed.is_empty() {
        "none".to_string()
    } else {
        listed.join(", ")
    };
    format!(
        "\nTask changes:\nYou cannot change this task yourself. When the owner asks you to change it (its task text, the \
machine or agent of a step, or guidance for its next step), say in words what you propose and end your answer with \
exactly one block in this format; Kordlet checks it and shows the owner what applying it would do, and only the owner \
applies it:\n```{BLOCK_TAG}\n{{\"changes\": [{{\"type\": \"move_step\", \"job_id\": \"<step id>\", \"machine\": \
\"<machine>\"}}]}}\n```\nChange types, and no others:\n- {{\"type\": \"rewrite_task\", \"description\": \"<the whole \
new task text>\", \"title\": \"<optional new title>\"}}: replace the task text and plan again from Plan.\n- \
{{\"type\": \"move_step\", \"job_id\": \"<a queued or running plan, implement or review step>\", \"machine\": \
\"<machine>\"}}: run that step on another machine; a running step restarts there and keeps its work.\n- {{\"type\": \
\"switch_agent\", \"job_id\": \"<optional step>\", \"harness\": \"claude\" or \"codex\"}}: change the agent of that \
step, or without job_id of this task's later steps.\n- {{\"type\": \"add_note\", \"text\": \"<guidance>\"}}: guidance \
the task's next plan, implementation or review step receives.\nUse step ids from the evidence and only these machines: \
{machines}. Without such a request add no block, and never say that a change was made.\n"
    )
}

// ---------------------------------------------------------------------------------------------------------------
// Applying
// ---------------------------------------------------------------------------------------------------------------

/// The message that holds proposal `proposal_id` of run `run_id`, and the proposal.
fn find(view: &dyn View, run_id: &str, proposal_id: &str) -> Result<(String, Doc), Rejection> {
    if !crate::sched::eligible::is_identifier(proposal_id) {
        return Err(Rejection::BadRequest("Invalid proposal id".into()));
    }
    view.run(run_id).ok_or(Rejection::NotFound)?;
    view.messages_of_run(run_id)
        .into_iter()
        .map(|m| doc_of(m.to_v1()))
        .find_map(|msg| {
            let proposal = msg.get(FIELD).and_then(Value::as_object).cloned()?;
            (proposal.get("id").and_then(Value::as_str) == Some(proposal_id))
                .then(|| (s(&msg, "id").to_string(), proposal))
        })
        .ok_or(Rejection::NotFound)
}

fn owner_only(actor: &str) -> Result<(), Rejection> {
    if OWNER_ACTORS.contains(&actor) {
        Ok(())
    } else {
        Err(Rejection::Forbidden(
            "Only the owner can apply or dismiss a proposal".into(),
        ))
    }
}

/// The changes a recorded proposal holds.
fn recorded_changes(proposal: &Doc) -> Result<Vec<Change>, String> {
    let items = proposal
        .get("changes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let changes = items.iter().map(Change::from_json).collect::<Result<Vec<_>, _>>()?;
    if changes.is_empty() {
        return Err("The proposal holds no change".into());
    }
    combination(&changes)?;
    Ok(changes)
}

fn reply_of(message_id: &str, proposal: &Doc) -> Reply {
    Reply::V1(json!({"ok": true, "message_id": message_id, "proposal": proposal}))
}

/// The proposal closed with `status` and its journal event.
fn close(
    ctx: &Ctx<'_>,
    run_id: &str,
    message_id: &str,
    proposal: &mut Doc,
    status: &str,
    reason: Option<&str>,
) -> Vec<NewEvent> {
    proposal.insert("status".into(), json!(status));
    proposal.insert("decided_at".into(), json!(rfc3339(ctx.now)));
    let mut data = json!({"proposal_id": proposal.get("id"), "message_id": message_id, "actor": "owner"});
    if let Some(reason) = reason {
        proposal.insert("reason".into(), json!(reason));
        data["reason"] = json!(reason);
    }
    if status == "applied" {
        data["changes"] = json!(
            proposal
                .get("changes")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|c| c["type"].clone()).collect::<Vec<_>>())
        );
        data["stops_running"] = proposal.get("stops_running").cloned().unwrap_or(json!(false));
    }
    let mut events = vec![fields_set(
        message::KIND,
        message_id,
        doc_of(json!({FIELD: Value::Object(proposal.clone())})),
        vec![],
    )];
    events.extend(v1_event(&format!("proposal.{status}"), doc_of(data), Some(run_id)));
    events
}

/// `POST /api/v1/runs/<id>/proposals/<proposal_id>/apply` (owner only): applies a pending proposal, or refuses it as
/// stale with the reason and applies nothing. A repeat answers what the first apply did.
pub fn apply(ctx: &mut Ctx<'_>, run_id: &str, proposal_id: &str, actor: &str) -> Result<Decision, Rejection> {
    apply_with(&Live, ctx, run_id, proposal_id, actor)
}

/// [`apply`] with the board's seams given.
pub(crate) fn apply_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    run_id: &str,
    proposal_id: &str,
    actor: &str,
) -> Result<Decision, Rejection> {
    owner_only(actor)?;
    let (message_id, mut proposal) = find(ctx.view, run_id, proposal_id)?;
    match proposal.get("status").and_then(Value::as_str) {
        Some("pending") => {}
        Some("applied") => return Ok(Decision::reply(reply_of(&message_id, &proposal))),
        Some("refused") => {
            let reason = proposal
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("This proposal was refused");
            return Err(Rejection::Conflict(reason.to_string()));
        }
        _ => return Err(Rejection::Conflict("This proposal was dismissed".into())),
    }
    let checked: Result<Planned, String> = (|| {
        let changes = recorded_changes(&proposal)?;
        let scene = Scene::load(ctx, run_id)?;
        if let Some(reason) = proposal.get("basis").and_then(|basis| moved_since(&scene, basis)) {
            return Err(reason);
        }
        let planned = plan(&scene, &changes)?;
        let shown: Vec<Value> = planned.effects.iter().map(Effect::to_json).collect();
        if proposal.get("effects") != Some(&Value::Array(shown)) {
            return Err("What applying would do changed since this proposal was made; ask again".into());
        }
        Ok(planned)
    })();
    let outcome = match checked {
        Err(reason) => Err(reason),
        Ok(planned) => match execute(seams, ctx, run_id, &planned) {
            Ok(decision) => Ok(decision),
            // A passing refusal leaves the proposal pending, so the owner can apply it again in a moment.
            Err(Rejection::RateLimited) => return Err(Rejection::RateLimited),
            Err(Rejection::BadRequest(m) | Rejection::Conflict(m) | Rejection::Forbidden(m)) => Err(m),
            Err(Rejection::NotFound) => Err("A record this proposal needs is gone".into()),
        },
    };
    match outcome {
        Ok(mut decision) => {
            let events = close(ctx, run_id, &message_id, &mut proposal, "applied", None);
            decision.events.extend(events);
            decision.reply = reply_of(&message_id, &proposal);
            Ok(decision)
        }
        Err(reason) => {
            let events = close(ctx, run_id, &message_id, &mut proposal, "refused", Some(&reason));
            let mut decision = Decision::events(events);
            decision.reply = Reply::RejectedAfterCommit(Rejection::Conflict(reason));
            Ok(decision)
        }
    }
}

/// `POST /api/v1/runs/<id>/proposals/<proposal_id>/cancel` (owner only): the owner dismisses a pending proposal. A
/// closed one is answered as it is.
pub fn cancel(ctx: &mut Ctx<'_>, run_id: &str, proposal_id: &str, actor: &str) -> Result<Decision, Rejection> {
    owner_only(actor)?;
    let (message_id, mut proposal) = find(ctx.view, run_id, proposal_id)?;
    match proposal.get("status").and_then(Value::as_str) {
        Some("pending") => {
            let events = close(ctx, run_id, &message_id, &mut proposal, "cancelled", None);
            let mut decision = Decision::events(events);
            decision.reply = reply_of(&message_id, &proposal);
            Ok(decision)
        }
        Some("applied") => Err(Rejection::Conflict("This proposal was already applied".into())),
        _ => Ok(Decision::reply(reply_of(&message_id, &proposal))),
    }
}

/// Every change of `planned`, in one decision: the later steps' agent, the new task text with its new plan, each
/// step's move or switch (a running one through the restart that keeps its work), and the note.
fn execute(seams: &dyn Seams, ctx: &mut Ctx<'_>, run_id: &str, planned: &Planned) -> Result<Decision, Rejection> {
    let card_id = ctx
        .view
        .run(run_id)
        .and_then(|r| r.to_v1().get("card_id").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let mut work = Work::new(ctx);
    if let Some(harness) = &planned.card_harness {
        later_steps_agent(&mut work, &card_id, harness)?;
    }
    if let Some((description, title)) = &planned.rewrite {
        let mut card = work.raw(&card_id)?;
        card.insert("description".into(), json!(description));
        if let Some(title) = title {
            // A title the owner applied is the owner's: the plan this rewrite starts never renames it (AUTO-TITLE-01).
            card.insert("title".into(), json!(title));
            card.insert(
                crate::board::card::TITLE_SOURCE.into(),
                json!(crate::board::card::TITLE_OWNER),
            );
        }
        work.put_card(card);
        work.clear_auto_checked(&card_id);
        crate::board::lanes::restart_from_plan(seams, &mut work, &card_id)?;
        if let Reply::RejectedAfterCommit(rejection) = std::mem::replace(&mut work.d.reply, Reply::Empty) {
            return Err(rejection);
        }
    }
    for change in &planned.steps {
        reassign(&mut work, run_id, change)?;
    }
    if let Some((text, target)) = &planned.note {
        match target {
            NoteTarget::Running(ids) => {
                for id in ids {
                    let body = doc_of(json!({"text": text, "mode": "queue"}));
                    let decision = work.seam(|c| crate::lease::steer(c, id, &body))?;
                    work.absorb(decision);
                }
            }
            NoteTarget::Queued(id) => note_queued(&mut work, id, text)?,
            NoteTarget::NewRun => {
                let run = work
                    .raw(&card_id)?
                    .get("run_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let mut queued: Vec<Doc> = run
                    .map(|run| work.steps_of_run(&run))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|step| s(step, "status") == "queued" && takes_notes(step))
                    .collect();
                queued.sort_by(|a, b| s(a, "created_at").cmp(s(b, "created_at")));
                let Some(first) = queued.first() else {
                    return Err(Rejection::Conflict(
                        "The new run has no step to receive the note".into(),
                    ));
                };
                note_queued(&mut work, s(first, "id"), text)?;
            }
        }
    }
    let mut decision = work.finish();
    decision.reply = Reply::Empty;
    Ok(decision)
}

/// The card's later steps run with `harness`: the card's agent (an explicit assignment, as the owner's own choice is),
/// its run's, and each queued plan or implementation of the run.
fn later_steps_agent(work: &mut Work<'_, '_>, card_id: &str, harness: &str) -> Result<(), Rejection> {
    let mut card = work.raw(card_id)?;
    let project = s(&card, "project").to_string();
    let mut wanted = json!({"harness": harness});
    if let Some(worker) = card
        .get("assignee")
        .and_then(|a| a.get("worker_id"))
        .filter(|w| truthy(w))
    {
        wanted["worker_id"] = worker.clone();
    }
    let assignee = crate::board::card::assignee(&work.view(), work.ctx.config, &project, Some(&wanted))?;
    card.insert("assignee".into(), assignee.clone());
    card.insert("assignment_explicit".into(), json!(true));
    let run_id = s(&card, "run_id").to_string();
    work.put_card(card);
    work.clear_auto_checked(card_id);
    if run_id.is_empty() {
        return Ok(());
    }
    if let Some(mut run) = work.run(&run_id) {
        run.insert("assignee".into(), assignee);
        work.put_run(&run);
    }
    for mut step in work.steps_of_run(&run_id) {
        if s(&step, "status") == "queued"
            && matches!(s(&step, "stage"), "plan" | "implement")
            && s(&step, "harness") != harness
        {
            step.insert("harness".into(), json!(harness));
            work.put_step(&step);
        }
    }
    Ok(())
}

/// One step's move or switch: a queued step changes in place; a running one gets its new machine requirement and is
/// restarted on the restart path, which keeps its work and spends no attempt, onto its next agent.
fn reassign(work: &mut Work<'_, '_>, run_id: &str, change: &StepChange) -> Result<(), Rejection> {
    let step = work.view().step(&change.id).ok_or(Rejection::NotFound)?;
    let mut doc = doc_of(step.to_v1());
    if let Some(machine) = &change.machine {
        let mut requirements = doc
            .get("requirements")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        requirements.insert("machines".into(), json!([machine]));
        requirements.remove("worker_id");
        doc.insert("requirements".into(), Value::Object(requirements));
        // A recovery that targets one worker would hold the step away from the machine the owner chose.
        doc.remove("recovery_target");
    }
    if change.harness.is_some() {
        // The owner chose this step's agent: no fallback, rehoming or caution switches it back.
        doc.insert(crate::sched::fallback::OWNER_HARNESS.into(), json!(true));
    }
    if !change.running
        && let Some(harness) = &change.harness
    {
        doc.insert("harness".into(), json!(harness));
    }
    work.put_step(&doc);
    work.push(v1_event(
        "job.reassigned",
        doc_of(json!({"job_id": change.id, "stage": change.stage, "status": if change.running { "running" } else { "queued" },
            "machine": change.machine, "harness": change.next_harness(), "previous_harness": change.current,
            "restart": change.running, "actor": "owner"})),
        Some(run_id),
    ));
    if change.running {
        let body = doc_of(json!({"job_id": change.id}));
        let next = change.next_harness().to_string();
        let decision = work.seam(|c| crate::operator::restart_step_on(c, run_id, &body, Some(&next)))?;
        work.absorb(decision);
    }
    Ok(())
}

/// A note for a queued step: a pending queued steer it receives once it runs (`lease::pending_steer`), with the
/// owner's message on the run, as `lease::steer` records one for a running step.
fn note_queued(work: &mut Work<'_, '_>, job_id: &str, text: &str) -> Result<(), Rejection> {
    let step = work.view().step(job_id).ok_or(Rejection::NotFound)?;
    let mut doc = doc_of(step.to_v1());
    let run_id = step.run_id().to_string();
    let now = work.now();
    let steer_id = new_id("steer", now, &mut *work.ctx.entropy);
    let message_id = new_id("msg", now, &mut *work.ctx.entropy);
    let created = rfc3339(now);
    let mut steering = match doc.remove("steering") {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    steering.push(
        json!({"id": steer_id, "text": text, "mode": "queue", "status": "pending", "created_at": created,
        "key": null}),
    );
    doc.insert("steering".into(), Value::Array(steering));
    work.put_step(&doc);
    work.push(Some(fields_set(
        message::KIND,
        &message_id,
        doc_of(
            json!({"id": message_id, "run_id": run_id, "role": "user", "text": text, "created_at": created,
            "kind": "steer", "job_id": job_id, "steer_id": steer_id, "mode": "queue"}),
        ),
        vec![],
    )));
    work.push(v1_event(
        "job.steer",
        doc_of(json!({"job_id": job_id, "steer_id": steer_id, "mode": "queue"})),
        Some(&run_id),
    ));
    Ok(())
}

/// `POST /api/v1/runs/<id>/move-step` (owner only), `{"job_id", "machine"}`: runs a queued plan, implementation or
/// review on another machine, or restarts a running one there, keeping its work and spending no attempt. The checks
/// are a proposal's: the machine is an enabled node enrolled for the project that offers the step's agent and is
/// online.
pub fn move_step(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let change = Change::from_json(&json!({"type": "move_step", "job_id": body.get("job_id"),
        "machine": body.get("machine")}))
    .map_err(|_| Rejection::BadRequest("move-step needs job_id and machine as names".into()))?;
    if body.keys().any(|k| k != "job_id" && k != "machine") {
        return Err(Rejection::BadRequest("move-step takes only job_id and machine".into()));
    }
    ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    let planned = {
        let scene = Scene::load(ctx, run_id).map_err(Rejection::Conflict)?;
        plan(&scene, std::slice::from_ref(&change)).map_err(Rejection::Conflict)?
    };
    let Some(moved) = planned.steps.first().cloned() else {
        return Err(Rejection::Conflict("Nothing to move".into()));
    };
    let mut work = Work::new(ctx);
    reassign(&mut work, run_id, &moved)?;
    let mut decision = work.finish();
    decision.reply = Reply::V1(json!({"ok": true, "job_id": moved.id, "machine": moved.machine,
        "restart": moved.running, "effects": planned.effects.iter().map(Effect::to_json).collect::<Vec<_>>()}));
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use kordlet_types::link::RESTART_CAPABILITY;
    use serde_json::{Value, json};

    use super::*;
    use crate::board::completion::fixtures::{T0, World};
    use crate::entities::worker::{self, Worker};
    use crate::entities::{card as card_entity, run as run_entity};

    /// The board's world with a second machine, `win-box`, and both workers able to restart a step and keep its work.
    fn world() -> World {
        let mut w = World::new();
        let win = json!({"id": "win", "machine": "win-box", "harnesses": ["codex", "claude"], "projects": ["demo"],
            "capacity": 1, "capabilities": [RESTART_CAPABILITY]});
        w.view.put(&Worker::from_v1(&win).expect("worker"));
        w.view.seen.insert("win".to_string(), T0);
        w.patch(worker::KIND, "worker", json!({"capabilities": [RESTART_CAPABILITY]}));
        w
    }

    fn text_of<'a>(doc: &'a Doc, key: &str) -> &'a str {
        doc.get(key).and_then(Value::as_str).unwrap_or_default()
    }

    /// A card planned and moved to Implement: its id, its run and its queued implementation.
    fn at_implement(w: &mut World) -> (String, String, String) {
        let card = w
            .create(
                json!({"description": "Add CSV export", "autopilot": false, "lane": "plan",
                "target_branch": "main", "publish_mode": "per_card"}),
            )
            .expect("card");
        let id = text_of(&card, "id").to_string();
        w.plan("claude");
        w.mv(&id, "implement").expect("implement");
        let run_id = text_of(&w.card(&id), "run_id").to_string();
        let job = w
            .steps(&run_id)
            .into_iter()
            .find(|s| text_of(s, "stage") == "implement" && text_of(s, "status") == "queued")
            .expect("queued implementation");
        (id, run_id, text_of(&job, "id").to_string())
    }

    fn step_doc(w: &World, id: &str) -> Doc {
        w.doc(&step::KIND, id)
    }

    fn block(changes: Value) -> String {
        format!(
            "Sure, here is what I propose.\n```{BLOCK_TAG}\n{}\n```\n",
            json!({ "changes": changes })
        )
    }

    /// An answer step of `run_id` finishes with `summary`; the answer message it leaves.
    fn answer_with(w: &mut World, run_id: &str, summary: &str) -> Doc {
        answered(w, run_id, summary).0
    }

    /// [`answer_with`], with the decision's v1 event kinds.
    fn answered(w: &mut World, run_id: &str, summary: &str) -> (Doc, Vec<String>) {
        let job_id = format!("job-answer-{}", w.view.messages_of_run(run_id).len());
        w.patch(
            step::KIND,
            &job_id,
            json!({"id": job_id, "run_id": run_id, "project": "demo", "stage": "answer", "status": "running",
                "harness": "codex", "attempt": 1, "worker_id": "worker", "evidence_only": true}),
        );
        let run = w.view.run(run_id).expect("run");
        let step = w.view.step(&job_id).expect("step");
        let summary = summary.to_string();
        let decision = w
            .run(|_, ctx| Ok(Decision::events(answer(ctx, &run, &step, &summary, "agent"))))
            .expect("answered");
        let message_id = w
            .view
            .step(&job_id)
            .and_then(|s| s.answer_message_id.as_deref().map(str::to_string))
            .expect("message id");
        (w.doc(&message::KIND, &message_id), kinds(&decision))
    }

    fn proposal_of(message: &Doc) -> Doc {
        message
            .get(FIELD)
            .and_then(Value::as_object)
            .cloned()
            .expect("a proposal")
    }

    fn effects(proposal: &Doc) -> Vec<String> {
        proposal["effects"]
            .as_array()
            .expect("effects")
            .iter()
            .map(|e| e["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn apply_as(w: &mut World, run_id: &str, proposal_id: &str, actor: &str) -> Result<Decision, Rejection> {
        w.run(|fake, ctx| apply_with(fake, ctx, run_id, proposal_id, actor))
    }

    fn refusal(decision: &Decision) -> Option<String> {
        match &decision.reply {
            Reply::RejectedAfterCommit(Rejection::Conflict(reason)) => Some(reason.clone()),
            _ => None,
        }
    }

    fn kinds(decision: &Decision) -> Vec<String> {
        decision
            .events
            .iter()
            .filter_map(|e| match &e.event {
                kordlet_types::Event::V1(v1) => Some(v1.kind().to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_block_is_taken_out_of_the_answer_and_read_in_the_fixed_vocabulary() {
        let text = format!(
            "I would move it.\n```{BLOCK_TAG}\n{{\"changes\": [{{\"type\": \"move_step\", \"job_id\": \"job-1\", \
             \"machine\": \"win-box\"}}, {{\"type\": \"switch_agent\", \"harness\": \"codex\"}}, {{\"type\": \
             \"add_note\", \"text\": \"  Keep the CSV header  \"}}]}}\n```\nThat is all."
        );
        let (shown, block) = extract(&text);
        assert_eq!(shown, "I would move it.\nThat is all.");
        assert_eq!(
            block.expect("a block").expect("valid"),
            vec![
                Change::MoveStep {
                    job_id: "job-1".into(),
                    machine: "win-box".into()
                },
                Change::SwitchAgent {
                    job_id: None,
                    harness: "codex".into()
                },
                Change::AddNote {
                    text: "Keep the CSV header".into()
                },
            ]
        );
        assert_eq!(
            extract("No change asked.\n```json\n{}\n```"),
            ("No change asked.\n```json\n{}\n```".into(), None)
        );
        let rewrite =
            parse_block(r#"{"changes": [{"type": "rewrite_task", "description": "New text", "title": "New"}]}"#);
        assert_eq!(
            rewrite.expect("valid"),
            vec![Change::RewriteTask {
                description: "New text".into(),
                title: Some("New".into())
            }]
        );
    }

    #[test]
    fn an_invalid_or_hostile_block_is_refused_with_a_short_reason() {
        let refused = |body: &str| parse_block(body).expect_err(body);
        assert_eq!(refused("not json"), "The proposal block is not valid JSON");
        assert_eq!(
            refused(r#"{"changes": [], "apply": true}"#),
            "The proposal block must be one object with only \"changes\""
        );
        assert_eq!(refused(r#"{"changes": []}"#), "\"changes\" must list 1 to 6 changes");
        assert!(
            refused(r#"{"changes": [{"type": "run_command", "argv": ["rm", "-rf", "/"]}]}"#)
                .starts_with("Unknown change type")
        );
        assert_eq!(
            refused(r#"{"changes": [{"type": "add_note", "text": "x", "approved": true}]}"#),
            "add_note does not take “approved”"
        );
        assert!(
            refused(r#"{"changes": [{"type": "move_step", "job_id": "../../etc", "machine": "win-box"}]}"#)
                .contains("job_id")
        );
        assert!(
            refused(r#"{"changes": [{"type": "move_step", "job_id": "job-1", "machine": "win box; reboot"}]}"#)
                .contains("machine")
        );
        assert_eq!(
            refused(r#"{"changes": [{"type": "switch_agent", "harness": "api-loop"}]}"#),
            "switch_agent needs harness \"claude\" or \"codex\""
        );
        assert_eq!(
            refused(r#"{"changes": [{"type": "add_note", "text": "   "}]}"#),
            "add_note needs text of 1 to 8000 characters"
        );
        let long = format!(
            r#"{{"changes": [{{"type": "rewrite_task", "description": "{}"}}]}}"#,
            "x".repeat(20_001)
        );
        assert_eq!(
            refused(&long),
            "rewrite_task needs description of 1 to 20000 characters"
        );
        assert!(refused(r#"{"changes": [{"type": "rewrite_task", "description": "d"}, {"type": "move_step", "job_id": "j", "machine": "m"}]}"#).starts_with("rewrite_task plans the task again"));
        assert_eq!(
            refused(r#"{"changes": [{"type": "add_note", "text": "a"}, {"type": "add_note", "text": "b"}]}"#),
            "Propose add_note at most once"
        );
        let seven: Vec<Value> = (0..7)
            .map(|i| json!({"type": "move_step", "job_id": format!("j{i}"), "machine": "m"}))
            .collect();
        assert_eq!(
            refused(&json!({"changes": seven}).to_string()),
            "\"changes\" must list 1 to 6 changes"
        );
        // Two blocks, or one never closed, offer nothing.
        let two = format!(
            "{}{}",
            block(json!([{"type": "add_note", "text": "a"}])),
            block(json!([{"type": "add_note", "text": "b"}]))
        );
        assert_eq!(
            extract(&two).1,
            Some(Err("The answer holds more than one proposal block".into()))
        );
        let open = format!("Hi\n```{BLOCK_TAG}\n{{\"changes\": []}}");
        assert_eq!(
            extract(&open),
            ("Hi".into(), Some(Err("The proposal block is not closed".into())))
        );
    }

    #[test]
    fn an_answer_records_a_pending_proposal_with_the_effects_the_controller_computed() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let (message, events) = answered(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "WIN-BOX"}])),
        );
        assert_eq!(events, ["answer.answered", "proposal.created"]);
        assert_eq!(text_of(&message, "text"), "Sure, here is what I propose.");
        let proposal = proposal_of(&message);
        assert_eq!(proposal["status"], "pending");
        assert_eq!(proposal["changes"][0]["machine"], "WIN-BOX");
        assert_eq!(effects(&proposal), ["Move the queued Implement “Feature” to win-box"]);
        assert_eq!(proposal["stops_running"], false);
        assert!(message.get(NOTE_FIELD).is_none());
        // Nothing changed yet.
        assert!(step_doc(&w, &job)["requirements"].get("machines").is_none());
        // The same answer given again without a block leaves no pending proposal behind.
        let answer_job = text_of(&message, "job_id").to_string();
        let run = w.view.run(&run_id).expect("run");
        let step = w.view.step(&answer_job).expect("answer step");
        w.run(|_, ctx| {
            Ok(Decision::events(answer(
                ctx,
                &run,
                &step,
                "On second thought, keep it.",
                "agent",
            )))
        })
        .expect("answered again");
        let again = w.doc(&message::KIND, text_of(&message, "id"));
        assert_eq!(text_of(&again, "text"), "On second thought, keep it.");
        assert!(again.get(FIELD).is_none());
    }

    #[test]
    fn an_answer_whose_block_does_not_hold_says_why_and_offers_nothing() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let unknown = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "ghost-box"}])),
        );
        assert_eq!(text_of(&unknown, "text"), "Sure, here is what I propose.");
        assert!(unknown.get(FIELD).is_none());
        assert_eq!(
            text_of(&unknown, NOTE_FIELD),
            "No change was offered: No enrolled machine is named ghost-box"
        );
        let foreign = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "switch_agent", "job_id": "job-of-another-run", "harness": "codex"}])),
        );
        assert_eq!(
            text_of(&foreign, NOTE_FIELD),
            "No change was offered: Step “job-of-another-run” is not part of this task's run"
        );
        w.view.seen.insert("win".to_string(), TsUs(T0.0 - 3_600 * TsUs::SECOND));
        let offline = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "win-box"}])),
        );
        assert_eq!(
            text_of(&offline, NOTE_FIELD),
            "No change was offered: win-box is offline"
        );
        let (hostile, events) = answered(
            &mut w,
            &run_id,
            &format!("Done!\n```{BLOCK_TAG}\n{{\"changes\": [{{\"type\": \"shell\"}}]}}\n```"),
        );
        assert_eq!(text_of(&hostile, "text"), "Done!");
        assert!(text_of(&hostile, NOTE_FIELD).starts_with("No change was offered: Unknown change type"));
        assert_eq!(events, ["answer.answered"]);
    }

    #[test]
    fn applying_moves_a_queued_step_once_and_a_repeat_answers_the_same() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "win-box"}])),
        );
        let id = text_of(&proposal_of(&message), "id").to_string();
        let applied = apply_as(&mut w, &run_id, &id, "operator").expect("applied");
        assert_eq!(refusal(&applied), None);
        assert_eq!(kinds(&applied), ["job.reassigned", "proposal.applied"]);
        let step = step_doc(&w, &job);
        assert_eq!(step["requirements"]["machines"], json!(["win-box"]));
        assert_eq!(step["status"], "queued");
        let proposal = proposal_of(&w.doc(&message::KIND, text_of(&message, "id")));
        assert_eq!(proposal["status"], "applied");
        let again = apply_as(&mut w, &run_id, &id, "operator").expect("repeat");
        assert!(again.events.is_empty());
        assert_eq!(again.reply, applied.reply);
    }

    #[test]
    fn applying_a_move_of_a_running_step_restarts_it_there_and_keeps_its_work() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let claimed = w.claim().expect("claimed");
        assert_eq!(text_of(&claimed, "id"), job);
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "win-box"}])),
        );
        let proposal = proposal_of(&message);
        assert_eq!(
            effects(&proposal),
            [
                "Move the running Implement “Feature” from local to win-box",
                "Stops the running Implement “Feature” on local — its work is kept, and it continues on win-box \
                 without spending an attempt",
            ]
        );
        assert_eq!(proposal["stops_running"], true);
        assert_eq!(proposal["effects"][1]["stops"], true);
        let applied = apply_as(&mut w, &run_id, text_of(&proposal, "id"), "operator").expect("applied");
        assert_eq!(refusal(&applied), None);
        assert_eq!(
            kinds(&applied),
            ["job.reassigned", "job.restart_requested", "proposal.applied"]
        );
        let step = step_doc(&w, &job);
        assert_eq!(step["status"], "running");
        assert_eq!(step["requirements"]["machines"], json!(["win-box"]));
        assert_eq!(step["restart_requested"]["next_harness"], step["harness"]);
        assert_eq!(step["restart_requested"]["actor"], "owner");
    }

    #[test]
    fn a_stale_proposal_is_refused_with_its_reason_and_applies_nothing() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "win-box"}])),
        );
        let id = text_of(&proposal_of(&message), "id").to_string();
        w.claim().expect("the step started");
        let refused = apply_as(&mut w, &run_id, &id, "operator").expect("decided");
        let reason = "The Implement “Feature” started running since this proposal was made; ask again to see what \
                      applying would stop";
        assert_eq!(refusal(&refused).as_deref(), Some(reason));
        assert_eq!(kinds(&refused), ["proposal.refused"]);
        assert!(step_doc(&w, &job)["requirements"].get("machines").is_none());
        assert!(step_doc(&w, &job).get("restart_requested").is_none());
        let proposal = proposal_of(&w.doc(&message::KIND, text_of(&message, "id")));
        assert_eq!(
            (proposal["status"].as_str(), proposal["reason"].as_str()),
            (Some("refused"), Some(reason))
        );
        assert_eq!(
            apply_as(&mut w, &run_id, &id, "operator").err(),
            Some(Rejection::Conflict(reason.into()))
        );

        // A machine that went offline since.
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "win-box"}])),
        );
        w.advance(w.config.fresh_seconds + 5);
        let now = w.now;
        w.view.seen.insert("worker".to_string(), now);
        let refused = apply_as(&mut w, &run_id, text_of(&proposal_of(&message), "id"), "operator").expect("decided");
        assert_eq!(refusal(&refused).as_deref(), Some("win-box is offline"));
        assert!(step_doc(&w, &job)["requirements"].get("machines").is_none());

        // A step that finished since.
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "add_note", "text": "Use the existing writer"}])),
        );
        w.patch(step::KIND, &job, json!({"status": "succeeded"}));
        let refused = apply_as(&mut w, &run_id, text_of(&proposal_of(&message), "id"), "operator").expect("decided");
        assert_eq!(
            refusal(&refused).as_deref(),
            Some("The Implement “Feature” has finished since this proposal was made")
        );
        assert!(step_doc(&w, &job).get("steering").is_none());
    }

    #[test]
    fn a_new_task_text_on_an_auto_card_replans_in_one_decision_without_the_old_text() {
        let mut w = world();
        let card = w
            .create(
                json!({"description": "Add CSV export", "autopilot": true, "lane": "plan",
                "target_branch": "main", "publish_mode": "per_card"}),
            )
            .expect("card");
        let card_id = text_of(&card, "id").to_string();
        let old_run = text_of(&w.card(&card_id), "run_id").to_string();
        let planner = w.claim().expect("the planner runs");
        let message = answer_with(
            &mut w,
            &old_run,
            &block(
                json!([{"type": "rewrite_task", "description": "Add CSV and JSON export"},
                {"type": "add_note", "text": "Keep the CSV header as it is"}]),
            ),
        );
        let proposal = proposal_of(&message);
        assert_eq!(
            effects(&proposal),
            [
                "Replace the task text and plan again from Plan",
                "Cancels the current run and plans again with the new task text",
                "Stops the running Plan on local",
                "Auto stays on, so the new plan carries on by itself",
                "Gives the new run's first step the note when it starts",
            ]
        );
        assert_eq!(proposal["stops_running"], true);
        let submits = w.fake.called("submit");
        let applied = apply_as(&mut w, &old_run, text_of(&proposal, "id"), "operator").expect("applied");
        assert_eq!(refusal(&applied), None);
        assert_eq!(w.fake.called("submit"), submits + 1);
        let after = w.card(&card_id);
        let new_run = text_of(&after, "run_id").to_string();
        assert_ne!(new_run, old_run);
        assert_eq!(after["autopilot"], true);
        assert_eq!(after["lane"], "plan");
        assert_eq!(after["description"], "Add CSV and JSON export");
        assert!(text_of(&w.run_doc(&new_run), "idea").contains("Add CSV and JSON export"));
        assert_eq!(w.run_doc(&old_run)["status"], "cancelled");
        assert_eq!(step_doc(&w, text_of(&planner, "id"))["status"], "cancelled");
        let new_planner = w
            .steps(&new_run)
            .into_iter()
            .find(|s| text_of(s, "stage") == "plan")
            .expect("a new planner");
        assert_eq!(new_planner["steering"][0]["text"], "Keep the CSV header as it is");
        assert_eq!(new_planner["steering"][0]["status"], "pending");
        // The board's next pass starts nothing more: the card never waited in To do with its old text.
        w.tick();
        assert_eq!(w.fake.called("submit"), submits + 1);
        assert_eq!(text_of(&w.card(&card_id), "run_id"), new_run);
    }

    // The owner sees the exact text a proposal applies, a title applied through one is the owner's (its plan never
    // renames it), and a step whose agent the owner switched keeps that agent.
    #[test]
    fn a_proposal_shows_the_text_it_applies_and_what_the_owner_applies_stays_the_owners() {
        let mut w = world();
        let (card_id, run_id, job) = at_implement(&mut w);
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "add_note", "text": "Use the existing CSV writer"}])),
        );
        let proposal = proposal_of(&message);
        assert_eq!(proposal["effects"][0]["quote"], "Use the existing CSV writer");
        assert_eq!(
            refusal(&apply_as(&mut w, &run_id, text_of(&proposal, "id"), "operator").expect("applied")),
            None
        );

        let has = text_of(&step_doc(&w, &job), "harness").to_string();
        let other = if has == "codex" { "claude" } else { "codex" };
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "switch_agent", "job_id": job, "harness": other}])),
        );
        let proposal = proposal_of(&message);
        assert_eq!(
            refusal(&apply_as(&mut w, &run_id, text_of(&proposal, "id"), "operator").expect("applied")),
            None
        );
        let step = step_doc(&w, &job);
        assert_eq!(step["harness"], other);
        assert_eq!(step[crate::sched::fallback::OWNER_HARNESS], true);

        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "rewrite_task", "title": "CSV and JSON export",
                "description": "Add CSV and JSON export"}])),
        );
        let proposal = proposal_of(&message);
        assert_eq!(proposal["effects"][0]["quote"], "Add CSV and JSON export");
        assert_eq!(
            refusal(&apply_as(&mut w, &run_id, text_of(&proposal, "id"), "operator").expect("applied")),
            None
        );
        let card = w.card(&card_id);
        assert_eq!(card["title"], "CSV and JSON export");
        assert_eq!(card[crate::board::card::TITLE_SOURCE], crate::board::card::TITLE_OWNER);
    }

    #[test]
    fn switching_the_later_steps_agent_and_a_note_for_the_queued_step_apply_together() {
        let mut w = world();
        let (card_id, run_id, job) = at_implement(&mut w);
        let before = w.card(&card_id)["assignee"]["harness"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let target = if before == "codex" { "claude" } else { "codex" };
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "switch_agent", "harness": target},
                {"type": "add_note", "text": "Use the existing CSV writer"}])),
        );
        let proposal = proposal_of(&message);
        let shown = effects(&proposal);
        assert_eq!(
            shown[0],
            format!(
                "Run this task's later steps with {} instead of {}",
                harness_label(target),
                harness_label(&before)
            )
        );
        assert_eq!(
            shown.last().map(String::as_str),
            Some("Gives the queued Implement “Feature” the note when it starts")
        );
        let applied = apply_as(&mut w, &run_id, text_of(&proposal, "id"), "operator").expect("applied");
        assert_eq!(refusal(&applied), None);
        let card = w.card(&card_id);
        assert_eq!(card["assignee"]["harness"], target);
        assert_eq!(card["assignment_explicit"], true);
        let step = step_doc(&w, &job);
        assert_eq!(step["harness"], target);
        assert_eq!(step["steering"][0]["text"], "Use the existing CSV writer");
        let notes: Vec<_> = w
            .view
            .messages_of_run(&run_id)
            .into_iter()
            .map(|m| m.to_v1())
            .filter(|m| m["kind"] == "steer")
            .collect();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0]["job_id"], json!(job));
    }

    #[test]
    fn a_note_reaches_a_running_step_as_a_queued_steer() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        w.claim().expect("running");
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "add_note", "text": "Stop adding tests"}])),
        );
        let proposal = proposal_of(&message);
        assert_eq!(
            effects(&proposal),
            ["Sends the note to the running Implement “Feature” on local; it reads it at its next turn"]
        );
        let applied = apply_as(&mut w, &run_id, text_of(&proposal, "id"), "operator").expect("applied");
        assert_eq!(kinds(&applied), ["job.steer", "proposal.applied"]);
        let step = step_doc(&w, &job);
        assert_eq!(step["steering"][0]["mode"], "queue");
        assert_eq!(step["status"], "running");
    }

    #[test]
    fn only_the_owner_applies_or_dismisses_and_a_dismissed_proposal_stays_dismissed() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let message = answer_with(
            &mut w,
            &run_id,
            &block(json!([{"type": "move_step", "job_id": job, "machine": "win-box"}])),
        );
        let id = text_of(&proposal_of(&message), "id").to_string();
        for actor in ["brain:planner", "node:win", "session:abc", "system", ""] {
            assert_eq!(
                apply_as(&mut w, &run_id, &id, actor).err(),
                Some(Rejection::Forbidden(
                    "Only the owner can apply or dismiss a proposal".into()
                )),
                "{actor}"
            );
            assert!(w.run(|_, ctx| cancel(ctx, &run_id, &id, actor)).is_err());
        }
        assert_eq!(
            apply_as(&mut w, &run_id, "prop-unknown", "operator").err(),
            Some(Rejection::NotFound)
        );
        let dismissed = w
            .run(|_, ctx| cancel(ctx, &run_id, &id, "operator"))
            .expect("dismissed");
        assert_eq!(kinds(&dismissed), ["proposal.cancelled"]);
        assert_eq!(
            apply_as(&mut w, &run_id, &id, "operator").err(),
            Some(Rejection::Conflict("This proposal was dismissed".into()))
        );
        assert!(step_doc(&w, &job)["requirements"].get("machines").is_none());
        assert!(
            w.run(|_, ctx| cancel(ctx, &run_id, &id, "operator"))
                .expect("repeat")
                .events
                .is_empty()
        );
    }

    #[test]
    fn the_owner_moves_a_step_directly_with_the_same_checks() {
        let mut w = world();
        let (_, run_id, job) = at_implement(&mut w);
        let body = |machine: &str| {
            json!({"job_id": job, "machine": machine})
                .as_object()
                .cloned()
                .unwrap_or_default()
        };
        let unknown = body("ghost-box");
        assert_eq!(
            w.run(|_, ctx| move_step(ctx, &run_id, &unknown)).err(),
            Some(Rejection::Conflict("No enrolled machine is named ghost-box".into()))
        );
        let to_win = body("win-box");
        let moved = w.run(|_, ctx| move_step(ctx, &run_id, &to_win)).expect("moved");
        assert_eq!(kinds(&moved), ["job.reassigned"]);
        assert_eq!(step_doc(&w, &job)["requirements"]["machines"], json!(["win-box"]));
        assert_eq!(
            w.run(|_, ctx| move_step(ctx, &run_id, &to_win)).err(),
            Some(Rejection::Conflict(
                "The queued Implement “Feature” is already set to run on win-box".into()
            ))
        );
        // Moved to win-box, it goes nowhere else: the scheduler offers it to win-box alone, where both machines took
        // it before.
        let offered: Vec<String> =
            crate::sched::eligible::eligible_workers(&w.view, &w.view.step(&job).expect("step"), &w.config, w.now)
                .expect("eligible")
                .iter()
                .map(|worker| worker.id().to_string())
                .collect();
        assert_eq!(offered, ["win"]);
    }

    #[test]
    fn the_prompt_note_names_the_projects_machines_only_for_a_card() {
        let mut w = world();
        let (_, run_id, _) = at_implement(&mut w);
        let run = w.view.run(&run_id).expect("run").to_v1();
        let note = prompt_note(&w.view, &w.config, w.now, &run);
        assert!(note.contains(&format!("```{BLOCK_TAG}")), "{note}");
        assert!(
            note.contains("local (claude, codex; online), win-box (claude, codex; online)"),
            "{note}"
        );
        assert!(note.contains("never say that a change was made"), "{note}");
        let mut no_card = run.clone();
        no_card["card_id"] = Value::Null;
        assert_eq!(prompt_note(&w.view, &w.config, w.now, &no_card), "");
        let _ = (card_entity::KIND, run_entity::KIND);
    }
}
