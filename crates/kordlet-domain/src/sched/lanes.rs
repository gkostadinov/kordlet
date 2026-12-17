//! Lanes, slot classes and the scheduling pass (`ARCHITECTURE.md` 4.3, 4.4). Flag `Slots`.
//!
//! [`schedule`] places ready steps on nodes. Steps go in lane order (interactive, landing, recovery, normal,
//! background), and within a lane by `ready_at`, older first, so a lower lane never delays a higher one. A step is
//! ready as the claim's scan decides it ([`ready`]: its run open, no recovery or publication holding it back, no
//! routing ticket out, every dependency done). A merge step the landing train holds back (`LandingTrain`,
//! `command::landing::holds`) is not placed: the claim does not offer it, so it takes no slot and gets the explain
//! record `queued.landing_train`. A placement is feasible when the node is eligible by v1's rules
//! (online, enrolled, harness and provider constraints: a pinned provider is never switched), a lead turn's affinity
//! allows it (`LeadSession`), the node has a free slot of the step's class with its governor open for that class, does
//! not still run an earlier attempt in the card's worktree ([`worktree`]), enforces egress where the phase needs it,
//! and the quota ledger admits it (`sched::quota::Ledger`, flag `QuotaDispatch`: off, quota plays no part, whatever
//! accounts the journal holds; on, a binding runs at most 2 sessions until its CLI passed the concurrent-refresh
//! check). A placement reserves its share of the account's windows for the rest of the pass, so two steps never both
//! take the last headroom. The interactive slot is reserved: batch work never takes it. Among feasible nodes the
//! [`score`] decides (warm-worktree affinity ignored where an expired attempt's end is unconfirmed), ties on a stable
//! hash; a node whose route for the step's agent is cautioned (RETRY-DISPLAY-01, `sched::route::caution`) takes it
//! only when no other node is feasible. Every ready step left unassigned gets an [`Explain`] with the binding
//! constraint.
//!
//! With `Slots` on the claim follows the pass (`claim::scan` through [`admits`]): the scan goes in lane order, and a
//! step's candidates are the eligible workers with a free slot of its class once the steps placed on them ahead of it
//! are counted, an open governor, a free worktree and egress where needed; v1's routing then chooses among them. The tick keeps each waiting
//! step's explain record on the step ([`explain_events`]), and `GET /api/v2/machines/queue` shows the pass.
//!
//! A node's slots come from its document (`slots: {agent: 4, ...}`), else from what its beats report
//! (`command::link::MACHINE`), else from its cores with the default counts: `interactive 1`, `agent clamp(cores / 2,
//! 2, 6)`, `command max(1, cores / 4)`, `heavy 1`, `landing 1`. v1's capacity (1 to 8) caps the classes other than
//! interactive when the node reports no slots.

use std::collections::BTreeMap;

use kordlet_types::{Flag, Flags, TsUs};
use serde_json::{Value, json};

use super::explain::Explain;
use super::quota::{Admission, Ledger};
use super::score::{NodeLoad, Weights, score, stable_hash};
use crate::command::link::{HELD, LINK, MACHINE, REPLAY_ATTESTED};
use crate::config::Config;
use crate::entities::run::V1Entity;
use crate::entities::step::{Step, StepStatus};
use crate::entities::worker::Worker;
use crate::view::View;

/// A lane, highest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Lane {
    Interactive,
    Landing,
    Recovery,
    Normal,
    Background,
}

/// A slot class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotClass {
    Interactive,
    Agent,
    Command,
    Heavy,
    Landing,
}

impl SlotClass {
    pub const ALL: [SlotClass; 5] = [
        SlotClass::Interactive,
        SlotClass::Agent,
        SlotClass::Command,
        SlotClass::Heavy,
        SlotClass::Landing,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SlotClass::Interactive => "interactive",
            SlotClass::Agent => "agent",
            SlotClass::Command => "command",
            SlotClass::Heavy => "heavy",
            SlotClass::Landing => "landing",
        }
    }
}

fn text<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn is_landing_stage(stage: &str) -> bool {
    matches!(stage, "merge" | "land" | "landing")
}

/// The lane of a step (its v1 document).
pub fn lane_of(step: &Value) -> Lane {
    let stage = text(step, "stage");
    let requirements = step.get("requirements");
    if stage == "answer" || crate::sched::eligible::interactive_job(step) {
        Lane::Interactive
    } else if is_landing_stage(stage) {
        Lane::Landing
    } else if !text(step, "recovery_action").is_empty() || step.get("attempt").and_then(Value::as_i64).unwrap_or(0) > 1
    {
        Lane::Recovery
    } else if requirements.and_then(|r| r.get("lane")).and_then(Value::as_str) == Some("background") {
        Lane::Background
    } else {
        Lane::Normal
    }
}

/// The slot class a step takes.
pub fn slot_of(step: &Value) -> SlotClass {
    let stage = text(step, "stage");
    let heavy = step
        .get("requirements")
        .and_then(|r| r.get("heavy"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if lane_of(step) == Lane::Interactive {
        SlotClass::Interactive
    } else if is_landing_stage(stage) {
        SlotClass::Landing
    } else if heavy {
        SlotClass::Heavy
    } else if matches!(stage, "test" | "deploy") {
        SlotClass::Command
    } else {
        SlotClass::Agent
    }
}

/// The default slot counts of a node with `cores` cores.
pub fn default_slots(cores: u32) -> BTreeMap<SlotClass, u32> {
    BTreeMap::from([
        (SlotClass::Interactive, 1),
        (SlotClass::Agent, (cores / 2).clamp(2, 6)),
        (SlotClass::Command, (cores / 4).max(1)),
        (SlotClass::Heavy, 1),
        (SlotClass::Landing, 1),
    ])
}

/// A node's slot counts: its own, or the defaults for its cores capped by its v1 capacity.
pub fn slots_of(node: &Value) -> BTreeMap<SlotClass, u32> {
    if let Some(own) = node.get("slots").and_then(Value::as_object) {
        return SlotClass::ALL
            .into_iter()
            .map(|c| {
                let n = own.get(c.as_str()).and_then(Value::as_u64).unwrap_or(0);
                (c, u32::try_from(n).unwrap_or(0))
            })
            .collect();
    }
    let capacity = node.get("capacity").and_then(Value::as_u64).unwrap_or(1).clamp(1, 8);
    let capacity = u32::try_from(capacity).unwrap_or(1);
    // A node that names neither its slots nor its cores gets v1's promise: every batch class may use its capacity
    // (v1's total cap still applies through eligibility), so the classes never hold it below what v1 would run.
    let Some(cores) = node.get("cores").and_then(Value::as_u64) else {
        let mut slots = default_slots(2);
        for (class, n) in slots.iter_mut() {
            if *class != SlotClass::Interactive {
                *n = capacity;
            }
        }
        return slots;
    };
    let mut slots = default_slots(u32::try_from(cores).unwrap_or(2));
    for (class, n) in slots.iter_mut() {
        if *class != SlotClass::Interactive {
            *n = (*n).min(capacity);
        }
    }
    slots
}

/// Why a node's governor has closed a class, or `None` while it admits it. The node's document may say so
/// (`governor: {"agent": false, "reason": ...}`); a link worker's beats say it per class (`command::link::MACHINE`,
/// merged into the document by [`node_doc`] as `governor.reasons`).
pub fn governor_closed(node: &Value, class: SlotClass) -> Option<String> {
    let g = node.get("governor")?;
    if let Some(reason) = g
        .get("reasons")
        .and_then(|r| r.get(class.as_str()))
        .and_then(Value::as_str)
    {
        return Some(reason.to_string());
    }
    (g.get(class.as_str()).and_then(Value::as_bool) == Some(false))
        .then(|| text(g, "reason").to_string())
        .map(|r| {
            if r.is_empty() {
                "capacity.memory_pressure".to_string()
            } else {
                r
            }
        })
}

/// A worker's document as the scheduler reads it: its registration, with what its last beat said about its machine
/// (`Slots`, `command::link::MACHINE`): the classes its governor closed (`governor.reasons`) and, when the document
/// names no slots of its own, its slot counts per class.
pub fn node_doc(view: &dyn View, worker: &Worker) -> Value {
    let mut doc = worker.to_v1();
    let Some(machine) = view.volatile(LINK, worker.id(), MACHINE) else {
        return doc;
    };
    if let Some(reasons) = machine
        .get("classes")
        .filter(|c| c.as_object().is_some_and(|m| !m.is_empty()))
    {
        doc["governor"] = json!({"reasons": reasons});
    }
    if doc.get("slots").is_none()
        && let Some(slots) = machine
            .get("slots")
            .filter(|s| s.as_object().is_some_and(|m| !m.is_empty()))
    {
        doc["slots"] = slots.clone();
    }
    doc
}

/// Whether the card's worktree on a node is still in use by an earlier attempt (`ARCHITECTURE.md` 4.3, 4.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Worktree {
    /// No earlier attempt of the run ended there unconfirmed.
    Free,
    /// An earlier attempt there expired and the node has not beaten since: it may still run. Feasible (the worker's
    /// worktree lock makes the new attempt wait), but warm affinity does not count.
    Unconfirmed,
    /// The node's last beat, after the expiry, still held the earlier attempt: its process tree is alive.
    Held,
}

fn micros_of(step: &Value, key: &str) -> Option<i64> {
    match step.get(key)? {
        Value::Number(n) => n.as_f64().map(|s| (s * 1_000_000.0) as i64),
        Value::String(s) => kordlet_types::parse_rfc3339(s).map(|t| t.0),
        _ => None,
    }
}

/// [`Worktree`] of `step`'s run on `worker_id`: an earlier step of the run that ran there and was fenced by an expiry,
/// whose end the node has not confirmed. A worker without link beats (v1's protocol, capacity 1) claims only when it
/// holds nothing, so its claim confirms the end.
pub fn worktree(view: &dyn View, step: &Step, worker_id: &str) -> Worktree {
    let beat = view
        .volatile(LINK, worker_id, "beat")
        .and_then(|b| b.get("at").and_then(Value::as_i64));
    let Some(beat_at) = beat else {
        return Worktree::Free;
    };
    let held = view.volatile(LINK, worker_id, HELD);
    let held_ids: Vec<String> = held
        .as_ref()
        .and_then(|h| h.get("jobs"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let mut state = Worktree::Free;
    for earlier in view.steps_of_run(step.run_id()) {
        if earlier.id() == step.id() {
            continue;
        }
        let doc = earlier.to_v1();
        if text(&doc, "worker_id") != worker_id
            || doc.get("lease_fenced").and_then(Value::as_bool) != Some(true)
            || doc.get("outcome_reconciled").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let fenced_at = micros_of(&doc, "completed_at").unwrap_or(i64::MAX);
        if beat_at <= fenced_at {
            state = Worktree::Unconfirmed;
        } else if held_ids.iter().any(|h| h == earlier.id()) {
            return Worktree::Held;
        }
    }
    state
}

/// Whether a step needs a node that enforces egress (`requirements.egress_enforced`), and whether `node` does: its
/// last beat attested it (`command::link::REPLAY_ATTESTED`) or its registration lists the `egress_enforced`
/// capability.
fn egress_refused(view: &dyn View, step: &Value, node: &Value) -> bool {
    let needs = step
        .get("requirements")
        .and_then(|r| r.get("egress_enforced"))
        .and_then(Value::as_bool)
        == Some(true);
    if !needs {
        return false;
    }
    let id = text(node, "id");
    let attested = view
        .volatile(LINK, id, REPLAY_ATTESTED)
        .is_some_and(|a| a.get("egress_enforced") == Some(&Value::Bool(true)));
    let listed = node
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|c| c.iter().any(|c| c.as_str() == Some("egress_enforced")));
    !(attested || listed)
}

/// One placement.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub step_id: String,
    pub worker_id: String,
    pub slot: SlotClass,
    pub lane: Lane,
    pub score: f64,
}

/// The policy of a pass.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Policy {
    pub weights: Weights,
}

/// When a step became ready: `ready_at`, else the time its recovery queued it, else its creation (microseconds).
pub fn ready_at(step: &Value) -> i64 {
    micros_of(step, "ready_at")
        .or_else(|| micros_of(step, "recovery_queue_since"))
        .or_else(|| micros_of(step, "created_at"))
        .unwrap_or(0)
}

/// Whether a queued step may start now, before any node is considered, as the claim's scan decides it: its run is
/// open (or the step may run on a finished one), no recovery or publication holds it back, no routing ticket is
/// outstanding, and every dependency succeeded. A step that is not ready gets no explain record: it does not wait
/// for a slot.
pub fn ready(view: &dyn View, step: &Value, now: TsUs) -> bool {
    if text(step, "status") != "queued" {
        return false;
    }
    let Some(run) = view.run(text(step, "run_id")) else {
        return false;
    };
    if run.is_terminal() && !crate::sched::eligible::after_completion(step) {
        return false;
    }
    let now_s = now.0 as f64 / 1e6;
    let number = |k: &str| step.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    if number("recovery_not_before").max(number("publication_not_before")) > now_s {
        return false;
    }
    let pending_until = step
        .get("routing_pending")
        .and_then(|p| p.get("until"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if pending_until > now_s {
        return false;
    }
    step.get("depends_on")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .all(|d| view.step(d).is_some_and(|s| s.status() == Some(StepStatus::Succeeded)))
}

/// The scheduling pass: assignments for the ready steps that can run now, and an explain record for every other ready
/// step. Nothing is placed while the controller is paused.
pub fn schedule(
    view: &dyn View,
    now: TsUs,
    config: &Config,
    flags: &Flags,
    policy: &Policy,
) -> (Vec<Assignment>, Vec<Explain>) {
    if view.setting("paused").is_some_and(|p| crate::entities::run::truthy(&p)) {
        return (Vec::new(), Vec::new());
    }
    let mut ledger = Ledger::new(view, config, flags);
    let mut ready_steps: Vec<(Step, Value)> = view
        .queued_steps()
        .into_iter()
        .map(|s| {
            let doc = s.to_v1();
            (s, doc)
        })
        .filter(|(_, doc)| ready(view, doc, now))
        .collect();
    // A stable sort: ties keep the queue's own order (v1's scan order), never the random step id.
    ready_steps.sort_by_key(|(_, doc)| (lane_of(doc), ready_at(doc)));
    // Free slots and load per node, from what runs now.
    let running = view.running_steps();
    let mut free: BTreeMap<String, BTreeMap<SlotClass, u32>> = BTreeMap::new();
    let mut load: BTreeMap<String, NodeLoad> = BTreeMap::new();
    let mut docs: BTreeMap<String, Value> = BTreeMap::new();
    for worker in view.workers() {
        let doc = node_doc(view, &worker);
        let id = worker.id().to_string();
        let slots = slots_of(&doc);
        let mut f = slots.clone();
        let mut n = 0;
        for r in &running {
            let r = r.to_v1();
            if text(&r, "worker_id") == id {
                n += 1;
                if let Some(slot) = f.get_mut(&slot_of(&r)) {
                    *slot = slot.saturating_sub(1);
                }
            }
        }
        let pressure = doc
            .get("gauges")
            .and_then(|g| g.get("memory_pressure"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        load.insert(
            id.clone(),
            NodeLoad {
                running: n,
                slots: slots
                    .iter()
                    .filter(|(c, _)| **c != SlotClass::Interactive)
                    .map(|(_, n)| *n as usize)
                    .sum(),
                pressure,
                unconfirmed_worktree: false,
            },
        );
        free.insert(id.clone(), f);
        docs.insert(id, doc);
    }
    let mut assignments = Vec::new();
    let mut explains = Vec::new();
    for (step, doc) in ready_steps {
        let step_id = text(&doc, "id").to_string();
        let class = slot_of(&doc);
        let lane = lane_of(&doc);
        let card_id = view
            .run(step.run_id())
            .map(|r| text(&r.to_v1(), "card_id").to_string())
            .unwrap_or_default();
        // `LandingTrain`: a merge step the train holds back is not offered by the claim, so it takes no slot here
        // either. A slot it held would refuse the merge steps of other targets placed behind it for as long as its
        // own target's critical section stays busy.
        if crate::command::landing::holds(view, flags, &step) {
            explains.push(Explain::new(
                &step_id,
                "queued.landing_train",
                "waits its turn on its target's landing train",
                "the entry ahead of it on that target lands or leaves the train",
            ));
            continue;
        }
        // IDEAS-01: nor does a landing in an idea branch that waits while another landing of the idea is with a
        // worker: the claim never offers it, and the slot it held would keep other steps from being placed.
        if let Some(why) = crate::idea_finish::landing_hold(view, &step) {
            explains.push(Explain::new(
                &step_id,
                "queued.idea_landing",
                why,
                "the other landing of the idea ends",
            ));
            continue;
        }
        let candidates = match crate::sched::eligible::eligible_workers(view, &step, config, now) {
            Ok(c) => c,
            Err(raised) => {
                explains.push(Explain::new(
                    &step_id,
                    "queued.ineligible",
                    raised.message,
                    "fix the step's requirements",
                ));
                continue;
            }
        };
        if candidates.is_empty() {
            // IDEAS-01: a merge step of a GitHub project waits for a machine that may publish it: one whose GitHub
            // login can push to the repository advertises the publishing capabilities.
            let project = (step.stage() == "merge")
                .then(|| crate::config::effective_projects(view, config).remove(text(&doc, "project")))
                .flatten();
            // A step pinned to one publisher (by the step or the project's `merge_worker`) waits for that machine.
            let publisher = doc
                .get("requirements")
                .and_then(|r| r.get("worker_id"))
                .and_then(Value::as_str)
                .filter(|w| !w.is_empty())
                .or_else(|| {
                    project
                        .as_ref()
                        .and_then(|p| p.get("merge_worker"))
                        .and_then(Value::as_str)
                        .filter(|w| !w.is_empty())
                })
                .map(str::to_string);
            if let (Some(publisher), true) = (publisher, project.is_some()) {
                explains.push(Explain::new(
                    &step_id,
                    "queued.publisher_unavailable",
                    format!("its publisher {publisher} is offline or cannot publish it now"),
                    "that machine comes online with a GitHub login that can push to the repository",
                ));
                continue;
            }
            if let Some(repo) = project
                .and_then(|p| p.get("github_repo").and_then(Value::as_str).map(str::to_string))
                .filter(|r| !r.is_empty())
            {
                explains.push(Explain::new(
                    &step_id,
                    "queued.publisher_unavailable",
                    format!(
                        "no online machine can publish it to {repo}: it needs one whose GitHub login can push there"
                    ),
                    "a machine whose GitHub login can push to the repository comes online",
                ));
                continue;
            }
            // PLAN-MACHINES-01: a step whose machines name no machine that can take its project's work (a plan accepted
            // before the plan's machines were checked) waits for a machine that does not exist, not for a node.
            let wanted: Vec<String> = doc
                .pointer("/requirements/machines")
                .and_then(Value::as_array)
                .map(|m| m.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let machines = crate::nodes::project_machines(view, config, text(&doc, "project"));
            if let Some(detail) = crate::plan::unknown_machines(&wanted, &machines) {
                explains.push(Explain::new(
                    &step_id,
                    "queued.unknown_machine",
                    detail,
                    "the task is planned again with a listed machine, or a machine of that name enrolls",
                ));
                continue;
            }
            let pinned = text(&doc, "harness");
            explains.push(Explain::new(
                &step_id,
                "queued.provider_unavailable",
                format!("no online node can run it (harness {pinned})"),
                "a node that offers it comes online",
            ));
            continue;
        }
        // `LeadSession`: a lead turn waits a bounded time for the worker its session lives on.
        let candidates = if flags.on(Flag::LeadSession) {
            let placed = crate::workflow::lead::place(view, config, flags, &step, candidates, now);
            if placed.is_empty() {
                explains.push(Explain::new(
                    &step_id,
                    "queued.lead_affinity",
                    "waits for the worker its lead session lives on",
                    "that worker frees a slot, or the wait ends",
                ));
                continue;
            }
            placed
        } else {
            candidates
        };
        let mut best: Option<(f64, u64, String)> = None;
        let mut cautioned: Option<(f64, u64, String)> = None;
        let mut binding: Option<Explain> = None;
        for worker in &candidates {
            let wid = worker.id().to_string();
            let Some(wdoc) = docs.get(&wid) else {
                continue;
            };
            let open = free.get(&wid).and_then(|f| f.get(&class)).copied().unwrap_or(0);
            if open == 0 {
                let total = slots_of(wdoc).get(&class).copied().unwrap_or(0);
                binding.get_or_insert_with(|| {
                    Explain::new(
                        &step_id,
                        "queued.no_slot",
                        format!("{total} of {total} {} slots busy on {wid}", class.as_str()),
                        "a slot frees",
                    )
                });
                continue;
            }
            if let Some(reason) = governor_closed(wdoc, class) {
                binding.get_or_insert_with(|| {
                    Explain::new(
                        &step_id,
                        &reason,
                        format!("{wid} closed {} admission", class.as_str()),
                        "the pressure falls",
                    )
                });
                continue;
            }
            let tree = worktree(view, &step, &wid);
            if tree == Worktree::Held {
                binding.get_or_insert_with(|| {
                    Explain::new(
                        &step_id,
                        "queued.workspace_busy",
                        format!("{wid} still runs an earlier attempt in the card's worktree"),
                        "the earlier attempt's process tree is confirmed ended",
                    )
                });
                continue;
            }
            if egress_refused(view, &doc, wdoc) {
                binding.get_or_insert_with(|| {
                    Explain::new(
                        &step_id,
                        "queued.egress",
                        format!("the phase needs enforced egress and {wid} does not attest it"),
                        "a node that enforces egress comes online",
                    )
                });
                continue;
            }
            // `QuotaDispatch`: a route that failed its attestation is the provider being unavailable on this node, and
            // it lifts when the route attests again, not when a window resets.
            if let Some(reason) = ledger.route_refusal(&step, worker, now) {
                binding.get_or_insert_with(|| {
                    Explain::new(
                        &step_id,
                        "queued.provider_unavailable",
                        reason,
                        "the route attests again",
                    )
                });
                continue;
            }
            if let Admission::Defer { reason, until } = ledger.admit(&step, worker, now) {
                let lifts = if until.is_some() {
                    "the window resets"
                } else {
                    "an attempt on the account ends"
                };
                binding.get_or_insert_with(|| Explain::new(&step_id, "queued.quota", reason, lifts));
                continue;
            }
            let l = NodeLoad {
                unconfirmed_worktree: tree == Worktree::Unconfirmed,
                ..load.get(&wid).copied().unwrap_or_default()
            };
            let s = score(&card_id, wdoc, l, &policy.weights);
            let h = stable_hash(&step_id, &wid);
            // RETRY-DISPLAY-01: a route that just failed its sign-in or the context-only safety check takes the step
            // only when no other feasible node can (`sched::route::prefer_uncautioned`, as the claim decides).
            let harness = step.harness.as_deref().unwrap_or_default();
            let slot = if crate::sched::route::caution(view, &wid, harness, now).is_some() {
                &mut cautioned
            } else {
                &mut best
            };
            let better = match &*slot {
                None => true,
                Some((bs, bh, _)) => s > *bs || (s == *bs && h < *bh),
            };
            if better {
                *slot = Some((s, h, wid));
            }
        }
        match best.or(cautioned) {
            Some((s, _, wid)) => {
                // The placement holds its share of the account's windows for the rest of the pass.
                if let Some(worker) = candidates.iter().find(|w| w.id() == wid)
                    && let Ok(Some(account)) = ledger.account_for(&step, worker, now)
                {
                    ledger.reserve_on(&step, &account, worker);
                }
                if let Some(f) = free.get_mut(&wid).and_then(|f| f.get_mut(&class)) {
                    *f -= 1;
                }
                if let Some(l) = load.get_mut(&wid) {
                    l.running += 1;
                }
                assignments.push(Assignment {
                    step_id,
                    worker_id: wid,
                    slot: class,
                    lane,
                    score: s,
                });
            }
            None => explains.push(
                binding.unwrap_or_else(|| Explain::new(&step_id, "queued.no_slot", "no feasible node", "a slot frees")),
            ),
        }
    }
    (assignments, explains)
}

/// What the claim of a worker may do with a step under `Slots` ([`admits`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// The worker can run it now: it is one of the step's candidates.
    Take,
    /// The worker cannot run it now.
    Leave,
}

/// `Slots`: whether `worker` is a candidate for `step` now, given the pass's `assignments`: it has a free slot of the
/// step's class once the steps the pass placed on it ahead of this one (an earlier lane, or an older `ready_at`) are
/// counted, its governor admits the class, it does not still run an earlier attempt in the card's worktree, and it
/// enforces egress where the phase needs it. The claim keeps v1's routing among the candidates (the external router,
/// or the deterministic rule), so the pass decides who may run a step and in what order, never which of them the
/// router picks.
pub fn admits(view: &dyn View, assignments: &[Assignment], step: &Step, worker: &Worker) -> Verdict {
    admits_in(view, assignments, &QueueOrder::of(view), step, worker)
}

/// The queue's own order of the queued steps (v1's scan order, as [`schedule`] and the claim's scan keep it): each
/// step's position. Built once per claim ([`QueueOrder::of`]) and handed to every [`admits_in`] of it, so a claim that
/// asks for each queued step and each candidate worker does not list the queue again for every question.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueOrder(BTreeMap<String, usize>);

impl QueueOrder {
    /// The order of `view`'s queued steps now.
    pub fn of(view: &dyn View) -> QueueOrder {
        QueueOrder(
            view.queued_steps()
                .iter()
                .enumerate()
                .map(|(position, s)| (s.id().to_string(), position))
                .collect(),
        )
    }

    /// A step's position; a step not queued comes after every queued one.
    pub fn position(&self, id: &str) -> usize {
        self.0.get(id).copied().unwrap_or(usize::MAX)
    }
}

/// [`admits`] with the queue's order built by the caller ([`QueueOrder::of`]), once for all its questions.
pub fn admits_in(
    view: &dyn View,
    assignments: &[Assignment],
    order: &QueueOrder,
    step: &Step,
    worker: &Worker,
) -> Verdict {
    let doc = step.to_v1();
    let class = slot_of(&doc);
    // "Ahead" is the pass's own order: lane, then `ready_at`, then the queue's own order (v1's scan order, as
    // [`schedule`] and the claim's scan keep it), never the random step id. With the id, a step the pass placed on
    // this worker that only sorted first by its id took the slot of the step the scan offers first, so the claim
    // skipped that step and handed the worker a later one.
    let position = |id: &str| order.position(id);
    let key = (lane_of(&doc), ready_at(&doc), position(step.id()));
    let wdoc = node_doc(view, worker);
    let total = slots_of(&wdoc).get(&class).copied().unwrap_or(0);
    let busy = view
        .running_steps()
        .iter()
        .map(V1Entity::to_v1)
        .filter(|r| text(r, "worker_id") == worker.id() && slot_of(r) == class)
        .count();
    let ahead = assignments
        .iter()
        .filter(|a| a.worker_id == worker.id() && a.slot == class && a.step_id != step.id())
        .filter(|a| {
            view.step(&a.step_id).is_some_and(|s| {
                let d = s.to_v1();
                (lane_of(&d), ready_at(&d), position(&a.step_id)) < key
            })
        })
        .count();
    let free = (total as usize).saturating_sub(busy + ahead);
    if free == 0
        || governor_closed(&wdoc, class).is_some()
        || worktree(view, step, worker.id()) == Worktree::Held
        || egress_refused(view, &doc, &wdoc)
    {
        Verdict::Leave
    } else {
        Verdict::Take
    }
}

/// The explain records of a pass as the step field a tick keeps them in ([`EXPLAIN_FIELD`]): only the steps whose
/// record changed, with the events that write it.
pub const EXPLAIN_FIELD: &str = "queued_explain";

/// `Slots`: the events that keep each unassigned ready step's [`EXPLAIN_FIELD`] current: `{code, detail, lifts, at}`,
/// written only when the code or the detail changed, so a pass that finds the same reasons writes nothing. A step the
/// pass placed keeps its last record until it starts (the time ledger reads it only while the step is queued).
pub fn explain_events(view: &dyn View, explains: &[Explain], now: TsUs) -> Vec<kordlet_types::NewEvent> {
    let mut out = Vec::new();
    for e in explains {
        let Some(step) = view.step(&e.step_id) else {
            continue;
        };
        let doc = step.to_v1();
        let current = doc.get(EXPLAIN_FIELD);
        let same = current.is_some_and(|c| text(c, "code") == e.code && text(c, "detail") == e.detail);
        if same {
            continue;
        }
        let mut record = e.to_json();
        if let Some(r) = record.as_object_mut() {
            r.remove("step_id");
            r.insert("at".into(), json!(now.0));
        }
        let mut set = serde_json::Map::new();
        set.insert(EXPLAIN_FIELD.into(), record);
        out.push(crate::view::fields_set(
            crate::entities::step::KIND,
            &e.step_id,
            set,
            Vec::new(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::sched::eligible::fixture::{self, NOW, job, run, worker};

    fn demo() -> Config {
        fixture::config(json!({"demo": {"allowed_harnesses": ["codex", "claude"]}}))
    }

    fn pass(jobs: Vec<Value>, workers: Vec<Value>) -> (Vec<Assignment>, Vec<Explain>) {
        let view = fixture::view(&json!({"runs": [run()], "jobs": jobs, "workers": workers}));
        schedule(&view, fixture::now(), &demo(), &Flags::none(), &Policy::default())
    }

    fn queued(id: &str, stage: &str, harness: Option<&str>, ready: i64) -> Value {
        let mut j = job(id, stage, harness);
        j["ready_at"] = json!(ready);
        j
    }

    #[test]
    fn the_interactive_lane_never_waits_behind_batch_and_older_ready_steps_go_first() {
        let mut w = worker("w1", &["codex"]);
        w["slots"] = json!({"interactive": 1, "agent": 1});
        let jobs = vec![
            queued("batch-new", "implement", Some("codex"), NOW - 10),
            queued("batch-old", "implement", Some("codex"), NOW - 100),
            queued("ask", "answer", Some("codex"), NOW),
        ];
        let (assigned, explained) = pass(jobs, vec![w]);
        let placed: Vec<(&str, SlotClass)> = assigned.iter().map(|a| (a.step_id.as_str(), a.slot)).collect();
        assert_eq!(
            placed,
            [("ask", SlotClass::Interactive), ("batch-old", SlotClass::Agent)]
        );
        assert_eq!(explained.len(), 1);
        assert_eq!(explained[0].step_id, "batch-new");
        assert_eq!(explained[0].code, "queued.no_slot");
        assert!(
            explained[0].detail.contains("1 of 1 agent slots busy"),
            "{}",
            explained[0].detail
        );
    }

    // RETRY-DISPLAY-01: the pass places a step on a node whose route for its agent is cautioned only when no other node
    // can take it, as the claim decides.
    #[test]
    fn a_cautioned_route_takes_a_step_only_when_no_other_node_can() {
        let jobs = vec![queued("ask", "answer", Some("codex"), NOW)];
        let workers = vec![worker("a-win", &["codex"]), worker("b-mac", &["codex"])];
        let mut view = fixture::view(&json!({"runs": [run()], "jobs": jobs, "workers": workers}));
        let mut failed = job("job-0", "answer", Some("codex"));
        failed["worker_id"] = json!("a-win");
        failed["evidence_only"] = json!(true);
        let result = json!({"ok": false, "summary": "x", "data": {"failure": {"source": "isolation"}}});
        let events = crate::sched::route::route_outcome(
            &view,
            &fixture::step(&failed),
            result.as_object().unwrap(),
            fixture::now(),
        );
        view.apply_events(&events);
        let (assigned, _) = pass_on(&view);
        assert_eq!(assigned[0].worker_id, "b-mac");
        // With b-mac gone, the cautioned node still takes it.
        let mut alone = view.clone();
        let mut gone = alone.worker("b-mac").unwrap().to_v1();
        gone["last_seen"] = json!(NOW - 3600);
        alone.put(&Worker::from_v1(&gone).unwrap());
        let (assigned, explained) = pass_on(&alone);
        assert_eq!(assigned[0].worker_id, "a-win");
        assert!(explained.is_empty());
    }

    #[test]
    fn steps_ready_at_the_same_moment_keep_the_queues_order_not_their_ids() {
        let mut w = worker("w1", &["codex"]);
        w["slots"] = json!({"agent": 1});
        let jobs = vec![
            queued("z-queued-first", "implement", Some("codex"), NOW),
            queued("a-queued-second", "implement", Some("codex"), NOW),
        ];
        let (assigned, explained) = pass(jobs, vec![w]);
        assert_eq!(assigned[0].step_id, "z-queued-first");
        assert_eq!(explained[0].step_id, "a-queued-second");
    }

    #[test]
    fn a_pinned_provider_is_never_switched_and_the_reason_is_explained() {
        let jobs = vec![queued("pinned", "implement", Some("claude"), NOW)];
        let (assigned, explained) = pass(jobs, vec![worker("w1", &["codex"])]);
        assert!(assigned.is_empty());
        assert_eq!(explained[0].code, "queued.provider_unavailable");
    }

    // PLAN-MACHINES-01: a step queued for a machine no enrolled machine is called (an OS word a plan used before plans
    // were checked) says which machine it needs and which exist, instead of blaming the nodes; one that names an
    // existing machine that cannot take it now keeps the usual reason.
    #[test]
    fn a_step_for_a_machine_no_one_enrolled_names_the_missing_machine() {
        let mut windows = worker("w2", &["codex"]);
        windows["machine"] = json!("win-box");
        windows["capabilities"] = json!(["os:windows"]);
        let mut wanted = queued("check", "implement", Some("codex"), NOW);
        wanted["requirements"] = json!({"machines": ["windows"]});
        let (assigned, explained) = pass(vec![wanted.clone()], vec![worker("w1", &["codex"]), windows.clone()]);
        assert!(assigned.is_empty());
        assert_eq!(explained[0].code, "queued.unknown_machine");
        assert_eq!(
            explained[0].detail,
            "it needs machine 'windows', and no enrolled machine has that name (machines: w1-host, win-box (windows))"
        );
        windows["last_seen"] = json!(NOW - 3600);
        wanted["requirements"] = json!({"machines": ["win-box"]});
        let (_, explained) = pass(vec![wanted], vec![worker("w1", &["codex"]), windows]);
        assert_eq!(explained[0].code, "queued.provider_unavailable");
    }

    #[test]
    fn a_closed_governor_or_a_held_worktree_keeps_work_off_a_node() {
        let mut pressed = worker("w1", &["codex"]);
        pressed["slots"] = json!({"agent": 4});
        pressed["governor"] = json!({"agent": false, "reason": "capacity.memory_pressure"});
        let (assigned, explained) = pass(
            vec![queued("j", "implement", Some("codex"), NOW)],
            vec![pressed.clone()],
        );
        assert!(assigned.is_empty());
        assert_eq!(explained[0].code, "capacity.memory_pressure");
        // Another node with room takes it.
        let mut free = worker("w2", &["codex"]);
        free["slots"] = json!({"agent": 1});
        let (assigned, _) = pass(vec![queued("j", "implement", Some("codex"), NOW)], vec![pressed, free]);
        assert_eq!(assigned[0].worker_id, "w2");
    }

    #[test]
    fn several_sessions_share_a_node_and_nothing_starves() {
        // Four agent slots on one node; ten steps; each pass the oldest four run, then finish.
        let mut w = worker("w1", &["codex"]);
        w["slots"] = json!({"agent": 4});
        let mut waiting: Vec<Value> = (0..10)
            .map(|n| queued(&format!("s{n}"), "implement", Some("codex"), NOW - 100 + n))
            .collect();
        let mut order = Vec::new();
        for _ in 0..5 {
            if waiting.is_empty() {
                break;
            }
            let (assigned, _) = pass(waiting.clone(), vec![w.clone()]);
            assert!(assigned.len() <= 4);
            for a in &assigned {
                order.push(a.step_id.clone());
            }
            waiting.retain(|j| !assigned.iter().any(|a| a.step_id == j["id"]));
        }
        assert!(waiting.is_empty(), "every step ran");
        assert_eq!(
            order,
            (0..10).map(|n| format!("s{n}")).collect::<Vec<_>>(),
            "in ready order"
        );
    }

    #[test]
    fn lanes_and_slot_classes_follow_the_step() {
        let s = |v: Value| (lane_of(&v), slot_of(&v));
        assert_eq!(
            s(json!({"stage": "answer"})),
            (Lane::Interactive, SlotClass::Interactive)
        );
        assert_eq!(s(json!({"stage": "merge"})), (Lane::Landing, SlotClass::Landing));
        assert_eq!(
            s(json!({"stage": "test", "attempt": 2})),
            (Lane::Recovery, SlotClass::Command)
        );
        assert_eq!(
            s(json!({"stage": "implement", "requirements": {"lane": "background", "heavy": true}})),
            (Lane::Background, SlotClass::Heavy)
        );
        assert_eq!(s(json!({"stage": "implement"})), (Lane::Normal, SlotClass::Agent));
    }

    #[test]
    fn default_slots_follow_the_cores_and_v1_capacity_caps_them() {
        let d = default_slots(16);
        assert_eq!((d[&SlotClass::Agent], d[&SlotClass::Command]), (6, 4));
        assert_eq!(default_slots(2)[&SlotClass::Agent], 2);
        let capped = slots_of(&json!({"cores": 16, "capacity": 3}));
        assert_eq!((capped[&SlotClass::Agent], capped[&SlotClass::Interactive]), (3, 1));
        let own = slots_of(&json!({"slots": {"agent": 4}}));
        assert_eq!((own[&SlotClass::Agent], own[&SlotClass::Command]), (4, 0));
    }

    #[test]
    fn ready_at_prefers_its_own_field_then_recovery_then_creation() {
        assert_eq!(ready_at(&json!({"ready_at": 2.0, "created_at": 1.0})), 2_000_000);
        assert_eq!(
            ready_at(&json!({"recovery_queue_since": 3.0, "created_at": 1.0})),
            3_000_000
        );
        assert_eq!(ready_at(&json!({"created_at": "1970-01-01T00:00:01Z"})), 1_000_000);
    }

    fn set_volatile(view: &mut crate::view::MemView, worker: &str, key: &str, value: Value) {
        view.volatile
            .insert((LINK.as_str().to_string(), worker.to_string(), key.to_string()), value);
    }

    fn pass_on(view: &crate::view::MemView) -> (Vec<Assignment>, Vec<Explain>) {
        schedule(view, fixture::now(), &demo(), &Flags::none(), &Policy::default())
    }

    // What a link worker's beats report closes admission per class: memory pressure closes the agent class, so a
    // test (command class) still runs there while an implementation waits with the governor's reason. The slot counts
    // per class come from the beats when the registration names none.
    #[test]
    fn the_governor_a_worker_reports_closes_admission_per_class() {
        let mut w = worker("w1", &["codex"]);
        w["capacity"] = json!(4);
        let mut view = fixture::view(&json!({"runs": [run()], "workers": [w], "jobs": [
            queued("impl", "implement", Some("codex"), NOW - 20),
            queued("test", "test", Some("codex"), NOW - 10),
        ]}));
        set_volatile(
            &mut view,
            "w1",
            MACHINE,
            json!({"classes": {"agent": "capacity.memory_pressure"}, "slots": {"agent": 3, "command": 1}}),
        );
        let (assigned, explained) = pass_on(&view);
        assert_eq!(
            assigned
                .iter()
                .map(|a| (a.step_id.as_str(), a.slot))
                .collect::<Vec<_>>(),
            [("test", SlotClass::Command)]
        );
        assert_eq!(explained.len(), 1);
        assert_eq!(
            (explained[0].step_id.as_str(), explained[0].code.as_str()),
            ("impl", "capacity.memory_pressure")
        );
        let doc = node_doc(&view, &view.worker("w1").unwrap());
        assert_eq!(slots_of(&doc)[&SlotClass::Agent], 3, "the counts the beats report");
        // Reopened, both run.
        set_volatile(
            &mut view,
            "w1",
            MACHINE,
            json!({"classes": {}, "slots": {"agent": 3, "command": 1}}),
        );
        assert_eq!(pass_on(&view).0.len(), 2);
    }

    // Only a ready step takes a slot or is explained: one whose dependency has not succeeded, whose recovery holds it
    // back, or that waits for the router does not hold a slot another ready step could use.
    #[test]
    fn a_step_that_is_not_ready_takes_no_slot_and_gets_no_explain() {
        let mut w = worker("w1", &["codex"]);
        w["slots"] = json!({"agent": 1});
        let mut blocked = queued("blocked", "implement", Some("codex"), NOW - 100);
        blocked["depends_on"] = json!(["missing"]);
        let mut held = queued("held", "implement", Some("codex"), NOW - 90);
        held["recovery_not_before"] = json!(NOW + 60);
        let mut routing = queued("routing", "implement", Some("codex"), NOW - 80);
        routing["routing_pending"] = json!({"id": "t", "until": NOW + 30});
        let ready_one = queued("ready", "implement", Some("codex"), NOW - 10);
        let (assigned, explained) = pass(vec![blocked, held, routing, ready_one], vec![w]);
        assert_eq!(assigned.len(), 1);
        assert_eq!(assigned[0].step_id, "ready");
        assert!(explained.is_empty(), "{explained:?}");
    }

    // An earlier attempt of the run expired on a node: while the node's last beat still holds it, its process tree is
    // alive and the card's worktree is busy there; a node that has not beaten since is unconfirmed (feasible, without
    // warm affinity); a beat without it confirms the end. A worker on v1's protocol (no beats) confirms by claiming.
    #[test]
    fn an_earlier_attempts_worktree_keeps_its_node_busy_until_the_node_confirms_its_end() {
        let mut fenced = job("old", "implement", Some("codex"));
        fenced["status"] = json!("blocked");
        fenced["worker_id"] = json!("w1");
        fenced["lease_fenced"] = json!(true);
        fenced["completed_at"] = json!("2027-01-15T08:00:00+00:00");
        let fenced_at = kordlet_types::parse_rfc3339("2027-01-15T08:00:00+00:00").unwrap().0;
        let mut w1 = worker("w1", &["codex"]);
        w1["slots"] = json!({"agent": 2});
        let mut view = fixture::view(&json!({"runs": [run()], "workers": [w1],
            "jobs": [fenced, queued("new", "implement", Some("codex"), NOW)]}));
        let new = view.step("new").unwrap();
        assert_eq!(worktree(&view, &new, "w1"), Worktree::Free, "no beats: a v1 worker");
        set_volatile(&mut view, "w1", "beat", json!({"at": fenced_at - 1}));
        assert_eq!(worktree(&view, &new, "w1"), Worktree::Unconfirmed);
        set_volatile(&mut view, "w1", "beat", json!({"at": fenced_at + 1}));
        set_volatile(&mut view, "w1", HELD, json!({"jobs": ["old"], "at": fenced_at + 1}));
        assert_eq!(worktree(&view, &new, "w1"), Worktree::Held);
        let (assigned, explained) = pass_on(&view);
        assert!(assigned.is_empty());
        assert_eq!(explained[0].code, "queued.workspace_busy");
        set_volatile(&mut view, "w1", HELD, json!({"jobs": [], "at": fenced_at + 1}));
        assert_eq!(worktree(&view, &new, "w1"), Worktree::Free);
        assert_eq!(pass_on(&view).0.len(), 1);
    }

    // A phase that needs enforced egress goes only to a node that attests it, or lists it among its capabilities.
    #[test]
    fn a_phase_that_needs_enforced_egress_goes_only_to_a_node_that_enforces_it() {
        let mut step = queued("j", "implement", Some("codex"), NOW);
        step["requirements"] = json!({"egress_enforced": true});
        let (assigned, explained) = pass(vec![step.clone()], vec![worker("w1", &["codex"])]);
        assert!(assigned.is_empty());
        assert_eq!(explained[0].code, "queued.egress");
        let mut enforcing = worker("w2", &["codex"]);
        enforcing["capabilities"] = json!(["egress_enforced"]);
        let (assigned, _) = pass(vec![step], vec![worker("w1", &["codex"]), enforcing]);
        assert_eq!(assigned[0].worker_id, "w2");
    }

    // The claim's candidates follow the pass: a worker is one when it has a free slot of the step's class after the
    // steps placed on it ahead of this one, and an open governor. Every such worker stays a candidate, so v1's router
    // still chooses among them.
    #[test]
    fn the_claims_candidates_are_the_workers_with_room_ahead_of_the_step() {
        let view = fixture::view(&json!({"runs": [run()], "workers": [worker("w1", &["codex"]),
            worker("w2", &["codex"])], "jobs": [queued("old", "implement", Some("codex"), NOW - 10),
            queued("new", "implement", Some("codex"), NOW)]}));
        let (assigned, _) = pass_on(&view);
        assert_eq!(assigned.len(), 2, "one agent slot each");
        let old = view.step("old").unwrap();
        let new = view.step("new").unwrap();
        let old_on = assigned.iter().find(|a| a.step_id == "old").unwrap().worker_id.clone();
        let other = if old_on == "w1" { "w2" } else { "w1" };
        for w in ["w1", "w2"] {
            assert_eq!(
                admits(&view, &assigned, &old, &view.worker(w).unwrap()),
                Verdict::Take,
                "{w}"
            );
        }
        assert_eq!(
            admits(&view, &assigned, &new, &view.worker(&old_on).unwrap()),
            Verdict::Leave,
            "the older step holds that worker's one slot"
        );
        assert_eq!(
            admits(&view, &assigned, &new, &view.worker(other).unwrap()),
            Verdict::Take
        );
        let step = old;
        let mut closed = view.clone();
        set_volatile(
            &mut closed,
            "w1",
            MACHINE,
            json!({"classes": {"agent": "capacity.load_high"}}),
        );
        assert_eq!(
            admits(&closed, &[], &step, &closed.worker("w1").unwrap()),
            Verdict::Leave
        );
    }

    // Steps ready at the same moment are ahead of one another in the queue's own order, as the pass and the claim's
    // scan order them, never by their ids: the step queued first is a candidate on every worker with a free slot,
    // even on the one the pass placed a later step with a smaller id on.
    #[test]
    fn the_claims_candidates_count_the_steps_ahead_in_the_queues_order_not_by_their_ids() {
        let view = fixture::view(&json!({"runs": [run()], "workers": [worker("w1", &["codex"]),
            worker("w2", &["codex"])], "jobs": [queued("z-queued-first", "implement", Some("codex"), NOW),
            queued("a-queued-second", "implement", Some("codex"), NOW)]}));
        let (assigned, _) = pass_on(&view);
        assert_eq!(assigned.len(), 2, "one agent slot each");
        assert_eq!(assigned[0].step_id, "z-queued-first");
        let first = view.step("z-queued-first").unwrap();
        let second = view.step("a-queued-second").unwrap();
        let first_on = assigned[0].worker_id.clone();
        let second_on = assigned[1].worker_id.clone();
        for w in ["w1", "w2"] {
            assert_eq!(
                admits(&view, &assigned, &first, &view.worker(w).unwrap()),
                Verdict::Take,
                "the step queued first is a candidate on {w}"
            );
        }
        assert_eq!(
            admits(&view, &assigned, &second, &view.worker(&first_on).unwrap()),
            Verdict::Leave,
            "the step queued first holds that worker's one slot"
        );
        assert_eq!(
            admits(&view, &assigned, &second, &view.worker(&second_on).unwrap()),
            Verdict::Take
        );
    }

    // REVIEW-FIXES-03 (Low 6): admits listed the whole queue again for every step and worker a claim asked about. The
    // claim now builds the queue's order once and hands it to each question; the order it is given is the one read.
    #[test]
    fn the_claims_candidates_read_the_queue_order_they_are_given() {
        let view = fixture::view(&json!({"runs": [run()], "workers": [worker("w1", &["codex"]),
            worker("w2", &["codex"])], "jobs": [queued("z-queued-first", "implement", Some("codex"), NOW),
            queued("a-queued-second", "implement", Some("codex"), NOW)]}));
        let (assigned, _) = pass_on(&view);
        let order = QueueOrder::of(&view);
        assert_eq!(order.position("z-queued-first"), 0);
        assert_eq!(order.position("a-queued-second"), 1);
        assert_eq!(order.position("not-queued"), usize::MAX);
        let first = view.step("z-queued-first").unwrap();
        let second = view.step("a-queued-second").unwrap();
        let first_on = view.worker(&assigned[0].worker_id).unwrap();
        for (step, worker) in [(&first, &first_on), (&second, &first_on)] {
            assert_eq!(
                admits_in(&view, &assigned, &order, step, worker),
                admits(&view, &assigned, step, worker)
            );
        }
        // In the queue's order the step placed on that worker is ahead of the second one; handed the reverse order, it
        // is not: the order handed over is the one counted.
        assert_eq!(admits(&view, &assigned, &second, &first_on), Verdict::Leave);
        let reversed = QueueOrder(BTreeMap::from([
            ("a-queued-second".to_string(), 0),
            ("z-queued-first".to_string(), 1),
        ]));
        assert_eq!(
            admits_in(&view, &assigned, &reversed, &second, &first_on),
            Verdict::Take
        );
    }

    // The tick keeps each waiting step's explain record on the step, written only when its reason changed.
    #[test]
    fn explain_records_are_written_only_when_they_change() {
        let view = fixture::view(&json!({"runs": [run()], "workers": [],
            "jobs": [queued("j", "implement", Some("codex"), NOW)]}));
        let (_, explained) = pass_on(&view);
        let events = explain_events(&view, &explained, fixture::now());
        assert_eq!(events.len(), 1);
        let mut folded = view.clone();
        folded.apply_events(&events);
        let record = folded.step("j").unwrap().to_v1()[EXPLAIN_FIELD].clone();
        assert_eq!(record["code"], "queued.provider_unavailable");
        assert_eq!(record["at"], fixture::now().0);
        assert!(record.get("step_id").is_none());
        assert!(
            explain_events(&folded, &explained, fixture::now()).is_empty(),
            "the same reason again"
        );
    }

    // A merge step the landing train holds back takes no landing slot: the claim does not offer it, so a slot it held
    // would refuse another target's merge step for as long as the first target's critical section stays busy (a pull
    // request waiting for its checks: hours). Target one has card A in its critical section and card B waiting;
    // target two's card C became ready after B; the worker has one landing slot.
    #[test]
    fn a_merge_step_the_landing_train_holds_back_takes_no_landing_slot() {
        use crate::command::landing::{board_enqueue, holds};
        use crate::entities::run::Run;
        use crate::pipeline::testing::{A40, B40, World, demo_project};

        let mut project = demo_project();
        project["github_repo"] = json!("acme/demo");
        let mut w = World::with_project(project);
        w.flags.set(Flag::LandingTrain, true);
        w.flags.set(Flag::Slots, true);
        let mut node = worker("w1", &["codex"]);
        node["slots"] = json!({"interactive": 1, "agent": 1, "command": 1, "heavy": 1, "landing": 1});
        w.view.put(&Worker::from_v1(&node).unwrap());
        let card = |w: &mut World, n: i64, branch: &str, patch: Value| {
            let (run_id, step_id) = (format!("run-{n}"), format!("merge-{n}"));
            let run = json!({"id": run_id, "project": "demo", "status": "merging", "card_id": format!("card-{n}"),
                "base_commit": A40, "verified_commit": B40, "target_branch": branch, "cycle": 0});
            w.view.put(&Run::from_v1(&run).unwrap());
            let mut doc = json!({"id": step_id, "run_id": run_id, "project": "demo", "stage": "merge",
                "status": "queued", "depends_on": [], "requirements": {}, "attempt": 0, "cycle": 0, "result": {},
                "ready_at": NOW - 100 + n});
            for (k, v) in patch.as_object().unwrap() {
                doc[k] = v.clone();
            }
            w.view.put(&Step::from_v1(&doc).unwrap());
            let events = board_enqueue(&mut w.ctx(), run.as_object().unwrap(), &step_id);
            w.apply(&events);
            w.now = TsUs(w.now.0 + 1);
            step_id
        };
        // A's pull request waits for its checks: its step is queued again behind its publication poll.
        let a = card(&mut w, 1, "main", json!({"publication_not_before": NOW + 3600}));
        let b = card(&mut w, 2, "main", json!({}));
        let c = card(&mut w, 3, "release", json!({}));
        assert!(!holds(&w.view, &w.flags, &w.view.step(&a).unwrap()));
        assert!(holds(&w.view, &w.flags, &w.view.step(&b).unwrap()), "B waits behind A");
        assert!(
            !holds(&w.view, &w.flags, &w.view.step(&c).unwrap()),
            "C is first on its own target"
        );

        let (assigned, explained) = schedule(&w.view, fixture::now(), &w.config, &w.flags, &Policy::default());
        let placed: Vec<(&str, SlotClass)> = assigned.iter().map(|a| (a.step_id.as_str(), a.slot)).collect();
        assert_eq!(
            placed,
            [(c.as_str(), SlotClass::Landing)],
            "C takes the one landing slot"
        );
        let held = explained.iter().find(|e| e.step_id == b).expect("B is explained");
        assert_eq!(held.code, "queued.landing_train");
        assert_eq!(held.cause(), "landing_train");
        assert!(explained.iter().all(|e| e.step_id != a), "A is not ready: no record");
        let w1 = w.view.worker("w1").unwrap();
        assert_eq!(
            admits(&w.view, &assigned, &w.view.step(&c).unwrap(), &w1),
            Verdict::Take,
            "no held step counts ahead of C"
        );

        // With the train off nothing is held, and B, ready first, takes the slot as v1 would.
        let mut off = w.flags.clone();
        off.set(Flag::LandingTrain, false);
        let (assigned, _) = schedule(&w.view, fixture::now(), &w.config, &off, &Policy::default());
        assert_eq!(
            assigned.iter().map(|a| a.step_id.as_str()).collect::<Vec<_>>(),
            [b.as_str()]
        );
    }

    // IDEAS-01: a merge step of a GitHub project that no machine may publish names the repository and what it needs.
    #[test]
    fn a_merge_step_no_machine_may_publish_names_the_missing_publisher() {
        let config = fixture::config(json!({"demo": {"allowed_harnesses": ["codex"], "managed": true,
            "github_repo": "acme/demo", "merge_policy": "pull_request", "merge_enabled": true}}));
        let view = fixture::view(&json!({"runs": [run()], "jobs": [queued("m1", "merge", None, NOW - 5)],
            "workers": [worker("w1", &["codex"])]}));
        let (placed, explains) = schedule(&view, fixture::now(), &config, &Flags::none(), &Policy::default());
        assert!(placed.is_empty());
        assert_eq!(explains[0].code, "queued.publisher_unavailable");
        assert!(
            explains[0].detail.contains("acme/demo") && explains[0].detail.contains("push"),
            "{}",
            explains[0].detail
        );
    }

    // IDEAS-01: a merge step pinned to a publisher that is offline names that publisher, not a missing login.
    #[test]
    fn a_merge_step_pinned_to_an_offline_publisher_names_it() {
        let config = fixture::config(json!({"demo": {"allowed_harnesses": ["codex"], "managed": true,
            "github_repo": "acme/demo", "merge_policy": "pull_request", "merge_enabled": true,
            "merge_worker": "w9"}}));
        let view = fixture::view(&json!({"runs": [run()], "jobs": [queued("m1", "merge", None, NOW - 5)],
            "workers": [worker("w1", &["codex"])]}));
        let (placed, explains) = schedule(&view, fixture::now(), &config, &Flags::none(), &Policy::default());
        assert!(placed.is_empty());
        assert_eq!(explains[0].code, "queued.publisher_unavailable");
        assert!(
            explains[0].detail.contains("its publisher w9"),
            "{}",
            explains[0].detail
        );
    }
}
