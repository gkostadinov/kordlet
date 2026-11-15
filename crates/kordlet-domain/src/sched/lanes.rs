//! Lanes, slot classes and the scheduling pass (`ARCHITECTURE.md` 4.3, 4.4). Flag `Slots`.
//!
//! [`schedule`] places ready steps on nodes. Steps go in lane order (interactive, landing, recovery, normal,
//! background), and within a lane by `ready_at`, older first, so a lower lane never delays a higher one. A placement
//! is feasible when the node is eligible by v1's rules (online, enrolled, harness and provider constraints: a pinned
//! provider is never switched), has a free slot of the step's class with its governor open for that class, does not
//! still hold the card's worktree for an earlier attempt, and the quota ledger admits it (`sched::quota::Ledger`, flag
//! `QuotaDispatch`: off, quota plays no part, whatever accounts the journal holds). A placement reserves its share of
//! the account's windows for the rest of the pass, so two steps never both take the last headroom. The interactive
//! slot is reserved: batch work never takes it. Among feasible nodes the [`score`] decides, ties on a stable hash.
//! Every ready step left unassigned gets an [`Explain`] with the binding constraint.
//!
//! A node's slots come from its document (`slots: {agent: 4, ...}`); without them, from its cores with the default
//! counts: `interactive 1`, `agent clamp(cores / 2, 2, 6)`, `command max(1, cores / 4)`, `heavy 1`, `landing 1`.
//! v1's capacity (1 to 8) caps the classes other than interactive when the node reports no slots.

use std::collections::BTreeMap;

use kordlet_types::{Flags, TsUs};
use serde_json::Value;

use super::explain::Explain;
use super::quota::{Admission, Ledger};
use super::score::{NodeLoad, Weights, score, stable_hash};
use crate::config::Config;
use crate::entities::step::Step;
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
    let cores = node.get("cores").and_then(Value::as_u64).unwrap_or(2);
    let capacity = node.get("capacity").and_then(Value::as_u64).unwrap_or(1).clamp(1, 8);
    let mut slots = default_slots(u32::try_from(cores).unwrap_or(2));
    for (class, n) in slots.iter_mut() {
        if *class != SlotClass::Interactive {
            *n = (*n).min(u32::try_from(capacity).unwrap_or(1));
        }
    }
    slots
}

/// Whether a node's governor admits a class (`governor: {"agent": false}` closes it; missing means open), with the
/// reason it gives when closed.
fn governor_closed(node: &Value, class: SlotClass) -> Option<String> {
    let g = node.get("governor")?;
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
    let micros = |k: &str| -> Option<i64> {
        match step.get(k)? {
            Value::Number(n) => n.as_f64().map(|s| (s * 1_000_000.0) as i64),
            Value::String(s) => kordlet_types::parse_rfc3339(s).map(|t| t.0),
            _ => None,
        }
    };
    micros("ready_at")
        .or_else(|| micros("recovery_queue_since"))
        .or_else(|| micros("created_at"))
        .unwrap_or(0)
}

/// The scheduling pass: assignments for the ready steps that can run now, and an explain record for every other.
pub fn schedule(
    view: &dyn View,
    now: TsUs,
    config: &Config,
    flags: &Flags,
    policy: &Policy,
) -> (Vec<Assignment>, Vec<Explain>) {
    let mut ledger = Ledger::new(view, config, flags);
    let mut ready: Vec<(Step, Value)> = view
        .queued_steps()
        .into_iter()
        .map(|s| {
            let doc = s.to_v1();
            (s, doc)
        })
        .collect();
    ready.sort_by(|(_, a), (_, b)| {
        (lane_of(a), ready_at(a), text(a, "id")).cmp(&(lane_of(b), ready_at(b), text(b, "id")))
    });
    // Free slots and load per node, from what runs now.
    let running = view.running_steps();
    let mut free: BTreeMap<String, BTreeMap<SlotClass, u32>> = BTreeMap::new();
    let mut load: BTreeMap<String, NodeLoad> = BTreeMap::new();
    for worker in view.workers() {
        let doc = worker.to_v1();
        let id = text(&doc, "id").to_string();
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
        free.insert(id, f);
    }
    let mut assignments = Vec::new();
    let mut explains = Vec::new();
    for (step, doc) in ready {
        let step_id = text(&doc, "id").to_string();
        let class = slot_of(&doc);
        let lane = lane_of(&doc);
        let card_id = view
            .run(step.run_id())
            .map(|r| text(&r.to_v1(), "card_id").to_string())
            .unwrap_or_default();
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
            let pinned = text(&doc, "harness");
            explains.push(Explain::new(
                &step_id,
                "queued.provider_unavailable",
                format!("no online node can run it (harness {pinned})"),
                "a node that offers it comes online",
            ));
            continue;
        }
        let mut best: Option<(f64, u64, String)> = None;
        let mut binding: Option<Explain> = None;
        for worker in &candidates {
            let wdoc = worker.to_v1();
            let wid = text(&wdoc, "id").to_string();
            let open = free.get(&wid).and_then(|f| f.get(&class)).copied().unwrap_or(0);
            if open == 0 {
                let total = slots_of(&wdoc).get(&class).copied().unwrap_or(0);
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
            if let Some(reason) = governor_closed(&wdoc, class) {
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
            // The card's worktree on this node is still held by an earlier, fenced attempt that has not been
            // confirmed ended.
            let held = running.iter().any(|r| {
                let r = r.to_v1();
                text(&r, "worker_id") == wid
                    && text(&r, "run_id") == step.run_id()
                    && r.get("lease_fenced").and_then(Value::as_bool) == Some(true)
            });
            if held {
                binding.get_or_insert_with(|| {
                    Explain::new(
                        &step_id,
                        "queued.workspace_busy",
                        format!("{wid} has not confirmed the end of an earlier attempt"),
                        "the earlier attempt's process tree is confirmed ended",
                    )
                });
                continue;
            }
            if let Admission::Defer { reason, .. } = ledger.admit(&step, worker, now) {
                binding.get_or_insert_with(|| Explain::new(&step_id, "queued.quota", reason, "the window resets"));
                continue;
            }
            let l = load.get(&wid).copied().unwrap_or_default();
            let s = score(&card_id, &wdoc, l, &policy.weights);
            let h = stable_hash(&step_id, &wid);
            let better = match &best {
                None => true,
                Some((bs, bh, _)) => s > *bs || (s == *bs && h < *bh),
            };
            if better {
                best = Some((s, h, wid));
            }
        }
        match best {
            Some((s, _, wid)) => {
                // The placement holds its share of the account's windows for the rest of the pass.
                if let Some(worker) = candidates.iter().find(|w| w.id() == wid)
                    && let Ok(Some(account)) = ledger.account_for(&step, worker, now)
                {
                    ledger.reserve(&step, &account);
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

    #[test]
    fn a_pinned_provider_is_never_switched_and_the_reason_is_explained() {
        let jobs = vec![queued("pinned", "implement", Some("claude"), NOW)];
        let (assigned, explained) = pass(jobs, vec![worker("w1", &["codex"])]);
        assert!(assigned.is_empty());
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
}
