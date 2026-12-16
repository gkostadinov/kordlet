//! Command family `landing`: the landing train's entries (`crate::landing`, `ARCHITECTURE.md` 4.7). Flag
//! `LandingTrain`.
//!
//! `Enqueue` puts a verified card on its target's train. `Observe` feeds an entry what the landing service saw and
//! answers what the service must do next: the decision is `crate::landing::advance_landing`, with the train's answer
//! to whether the entry may enter the critical section. An observation that changes nothing writes nothing, so a
//! service that looks every few seconds does not grow the journal. `Resume` is the owner's answer to a parked entry:
//! it goes back to the queue with fresh budgets.

use kordlet_types::events::landing::{LandingAdvanced, LandingEnqueued, LandingEvent};
use kordlet_types::{EntityDoc, Envelope, Event, Flag, Flags, IndexArg, NewEvent, TsUs, new_id};
use serde_json::{Value, json};

use crate::config::Config;
use crate::engine::{Actor, Command, Ctx, Decision, Rejection, Submission};
use crate::entities::landing::{CARD_INDEX, KIND, TARGET_INDEX};
use crate::entities::step::Step;
use crate::landing::{LandingAction, LandingEntry, LandingObservation, LandingState, Train, advance_landing};
use crate::view::View;

/// Commands of the `landing` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// A verified card joins its target's train: `base..head` is its verified delta, which `delta_ref` holds on the
    /// target's remote.
    Enqueue {
        card_id: String,
        target: String,
        base: String,
        head: String,
        delta_ref: Option<String>,
    },
    /// What the landing service saw for one entry.
    Observe {
        entry_id: String,
        observation: LandingObservation,
    },
    /// The owner sends a parked entry back to the queue.
    Resume { entry_id: String },
    /// The lead session resolved an entry's conflict: `base..head` is the new verified delta, integrated next.
    Resolved {
        entry_id: String,
        delta_base: String,
        delta_head: String,
    },
    /// The controller-side form of `target`'s train follows its merge steps ([`sync`]): an entry whose step landed
    /// lands, one whose step ended otherwise leaves the train, and the next entry is let into the critical section.
    Sync { target: String },
}

/// Whether a value is a commit id: 7 to 64 lowercase hex characters. Checked before anything reaches Git, so no
/// value can become an option (`-...`) or a forced refspec (`+...`).
pub fn is_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a value is a ref Kordlet may fetch: `refs/...`, no `..`, no whitespace, and none of `: + ~ ^ \ ? * [`.
pub fn is_ref(value: &str) -> bool {
    value.starts_with("refs/")
        && value.len() <= 255
        && !value.contains("..")
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, ':' | '+' | '~' | '^' | '\\' | '?' | '*' | '['))
}

/// Replies of the `landing` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The entry now, and what the service must do next.
    Entry {
        entry: Box<LandingEntry>,
        actions: Vec<LandingAction>,
    },
}

fn event(entry_id: &str, e: LandingEvent) -> NewEvent {
    NewEvent {
        stream: format!("{}:{entry_id}", KIND.as_str()),
        event: Event::Landing(e),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

/// The entry a document holds.
pub fn entry_of(doc: &Value) -> Option<LandingEntry> {
    serde_json::from_value(doc.clone()).ok()
}

/// A target's train from the view, in queue order (`queued_at`, then id).
pub fn train(view: &dyn View, target: &str) -> Train {
    let mut docs = view.query(TARGET_INDEX, &[IndexArg::from(target)]);
    docs.sort_by(|a, b| {
        let at = |d: &EntityDoc| d.doc.get("queued_at").and_then(Value::as_i64).unwrap_or(0);
        at(a).cmp(&at(b)).then_with(|| a.id.cmp(&b.id))
    });
    Train {
        target: target.to_string(),
        entries: docs.iter().filter_map(|d| entry_of(&d.doc)).collect(),
    }
}

fn reply(d: &mut Decision, entry: LandingEntry, actions: Vec<LandingAction>) {
    d.reply = crate::Reply::Landing(Reply::Entry {
        entry: Box::new(entry),
        actions,
    });
}

fn advanced(entry: &LandingEntry, observation: Value, actions: &[LandingAction]) -> NewEvent {
    event(
        &entry.id,
        LandingEvent::Advanced(LandingAdvanced {
            entry_id: entry.id.clone(),
            observation,
            entry: serde_json::to_value(entry).unwrap_or(Value::Null),
            actions: serde_json::to_value(actions).unwrap_or(Value::Null),
        }),
    )
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    if !ctx.flags.on(Flag::LandingTrain) {
        return Err(Rejection::BadRequest("The landing train is off".into()));
    }
    match cmd {
        Cmd::Enqueue {
            card_id,
            target,
            base,
            head,
            delta_ref,
        } => {
            if [&card_id, &target].iter().any(|s| s.trim().is_empty()) {
                return Err(Rejection::BadRequest("card_id and target are required".into()));
            }
            if !is_sha(&base) || !is_sha(&head) {
                return Err(Rejection::BadRequest("base and head must be commit ids".into()));
            }
            if delta_ref.as_deref().is_some_and(|r| !is_ref(r)) {
                return Err(Rejection::BadRequest("delta_ref must be a plain refs/ name".into()));
            }
            let open = ctx
                .view
                .query(CARD_INDEX, &[IndexArg::from(card_id.as_str())])
                .iter()
                .filter_map(|d| entry_of(&d.doc))
                .any(|e| e.target == target && !e.state.is_final());
            if open {
                return Err(Rejection::Conflict(
                    "The card already has an entry on this train".into(),
                ));
            }
            let id = new_id("land", ctx.now, ctx.entropy);
            let entry = LandingEntry::new(&id, &card_id, &target, &base, &head);
            let mut d = Decision::events(vec![event(
                &id,
                LandingEvent::Enqueued(LandingEnqueued {
                    entry: serde_json::to_value(&entry).unwrap_or(Value::Null),
                    queued_at: ctx.now,
                    delta_ref,
                    merge_step_id: None,
                    run_id: None,
                }),
            )]);
            reply(&mut d, entry, vec![LandingAction::Observe]);
            Ok(d)
        }
        Cmd::Observe { entry_id, observation } => {
            let doc = ctx.view.entity(KIND, &entry_id).ok_or(Rejection::NotFound)?;
            let before = entry_of(&doc).ok_or_else(|| Rejection::Conflict("The entry cannot be read".into()))?;
            let may_enter = train(ctx.view, &before.target).may_enter(&entry_id);
            let mut entry = before.clone();
            let actions = advance_landing(&mut entry, &observation, may_enter);
            let quiet = entry == before && actions.iter().all(|a| *a == LandingAction::Observe);
            let mut d = if quiet {
                Decision::empty()
            } else {
                Decision::events(vec![advanced(
                    &entry,
                    serde_json::to_value(&observation).unwrap_or(Value::Null),
                    &actions,
                )])
            };
            reply(&mut d, entry, actions);
            Ok(d)
        }
        Cmd::Resolved {
            entry_id,
            delta_base,
            delta_head,
        } => {
            if !is_sha(&delta_base) || !is_sha(&delta_head) {
                return Err(Rejection::BadRequest("the resolved delta must be commit ids".into()));
            }
            let doc = ctx.view.entity(KIND, &entry_id).ok_or(Rejection::NotFound)?;
            let before = entry_of(&doc).ok_or_else(|| Rejection::Conflict("The entry cannot be read".into()))?;
            if before.state != LandingState::Conflict {
                return Err(Rejection::Conflict("Only an entry in conflict can be resolved".into()));
            }
            let may_enter = train(ctx.view, &before.target).may_enter(&entry_id);
            let mut entry = before;
            let actions = advance_landing(&mut entry, &LandingObservation::LeadResolved, may_enter);
            let observation = json!({"kind": "lead_resolved", "delta_base": delta_base, "delta_head": delta_head});
            let mut d = Decision::events(vec![advanced(&entry, observation, &actions)]);
            reply(&mut d, entry, actions);
            Ok(d)
        }
        Cmd::Sync { target } => Ok(Decision::events(sync(ctx, &target))),
        Cmd::Resume { entry_id } => {
            let doc = ctx.view.entity(KIND, &entry_id).ok_or(Rejection::NotFound)?;
            let mut entry = entry_of(&doc).ok_or_else(|| Rejection::Conflict("The entry cannot be read".into()))?;
            if entry.state != LandingState::Parked {
                return Err(Rejection::Conflict("Only a parked entry can be resumed".into()));
            }
            entry.state = LandingState::Queued;
            entry.park_reason = None;
            entry.iteration = 0;
            entry.agent_integrations = 0;
            let actions = vec![LandingAction::Observe];
            let mut d = Decision::events(vec![advanced(&entry, json!({"kind": "owner_resumed"}), &actions)]);
            reply(&mut d, entry, actions);
            Ok(d)
        }
    }
}

/// Registration point: folds one event of the `LandingEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &LandingEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    let entry = match event {
        LandingEvent::Enqueued(e) => {
            map.insert("queued_at".into(), json!(e.queued_at.0));
            // The verified delta, kept apart from the entry's integrated base and head.
            map.insert("delta_base".into(), e.entry.get("base").cloned().unwrap_or(Value::Null));
            map.insert("delta_head".into(), e.entry.get("head").cloned().unwrap_or(Value::Null));
            map.insert("delta_ref".into(), json!(e.delta_ref));
            if let Some(step_id) = &e.merge_step_id {
                map.insert(MERGE_STEP.into(), json!(step_id));
            }
            if let Some(run_id) = &e.run_id {
                map.insert("run_id".into(), json!(run_id));
            }
            &e.entry
        }
        LandingEvent::Advanced(a) => {
            map.insert("last_actions".into(), a.actions.clone());
            // A lead session's resolution replaces the verified delta the next integration re-applies.
            if a.observation.get("kind").and_then(Value::as_str) == Some("lead_resolved") {
                for key in ["delta_base", "delta_head"] {
                    if let Some(v) = a.observation.get(key) {
                        map.insert(key.into(), v.clone());
                    }
                }
            }
            &a.entry
        }
    };
    for (k, v) in entry.as_object().into_iter().flatten() {
        map.insert(k.clone(), v.clone());
    }
    doc.status = map.get("state").and_then(Value::as_str).map(str::to_string);
    doc.doc = Value::Object(map);
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (now, config);
    if !flags.on(Flag::LandingTrain) {
        return Vec::new();
    }
    let mut out: Vec<Submission> = Vec::new();
    for env in applied.iter().filter(|e| e.kind == "step.fields_set") {
        let Some(step) = env
            .payload
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| view.step(id))
        else {
            continue;
        };
        if step.stage() != "merge" {
            continue;
        }
        for doc in entries_of_step(view, &step) {
            let Some(target) = doc.doc.get("target").and_then(Value::as_str) else {
                continue;
            };
            let submission = Submission::new(
                Command::Landing(Cmd::Sync {
                    target: target.to_string(),
                }),
                Actor::new("system"),
            );
            if !out.contains(&submission) {
                out.push(submission);
            }
        }
    }
    out
}

// --------------------------------------------------------------------- the controller-side form (P4-05)

/// The document field that makes an entry the controller-side form of the train: the v1 merge step it holds.
pub const MERGE_STEP: &str = "merge_step_id";

/// Rounds of [`sync`] per decision: each lands or ejects at most one entry per target and admits the next.
const SYNC_ROUNDS: usize = 8;

/// A target's name on the train: the project's forge repository (or the project) and the branch.
pub fn target_of(project: &Value, project_id: &str, branch: &str) -> String {
    let repo = project
        .get("github_repo")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
        .unwrap_or(project_id);
    format!("{repo}#{branch}")
}

/// The open controller-side entries that hold merge step `step`.
fn entries_of_step(view: &dyn View, step: &Step) -> Vec<EntityDoc> {
    let Some(card_id) = view.run(step.run_id()).and_then(|r| r.card_id.get().cloned()) else {
        return Vec::new();
    };
    view.query(CARD_INDEX, &[IndexArg::from(card_id.as_str())])
        .into_iter()
        .filter(|d| d.doc.get(MERGE_STEP).and_then(Value::as_str) == Some(step.id()))
        .collect()
}

/// Whether the train holds merge step `step` back (flag `LandingTrain`): its controller-side entry has not entered
/// its target's critical section yet. A step whose entry landed, left the train or was parked is v1's again.
///
/// Only an entry that is still alive holds the step back: one in the critical section, or ahead of it in queue order,
/// whose own merge step is still queued or running (an entry the service drives counts by its state alone). An
/// entry whose merge step ended while nobody synced the train (after a handback, say) holds nothing; the next
/// [`sync`] lands or removes it.
pub fn holds(view: &dyn View, flags: &Flags, step: &Step) -> bool {
    if !flags.on(Flag::LandingTrain) || step.stage() != "merge" {
        return false;
    }
    // IDEAS-01: a finish run's merge step that only turns GitHub's auto-merge off changes no branch, so it never
    // waits its turn on the target's train.
    if crate::idea_finish::is_disable_followup(&step.to_v1()) {
        return false;
    }
    let waiting = |e: &LandingEntry| {
        !e.state.is_final()
            && !e.state.is_critical()
            && !matches!(e.state, LandingState::Parked | LandingState::Conflict)
    };
    let Some(own) = entries_of_step(view, step)
        .iter()
        .filter_map(|d| entry_of(&d.doc))
        .find(waiting)
    else {
        return false;
    };
    let alive = |doc: &EntityDoc| match doc.doc.get(MERGE_STEP).and_then(Value::as_str) {
        Some(id) => view.step(id).is_some_and(|s| {
            matches!(
                s.to_v1().get("status").and_then(Value::as_str),
                Some("queued" | "running")
            )
        }),
        None => true,
    };
    let mut docs = view.query(TARGET_INDEX, &[IndexArg::from(own.target.as_str())]);
    docs.sort_by(|a, b| {
        let at = |d: &EntityDoc| d.doc.get("queued_at").and_then(Value::as_i64).unwrap_or(0);
        at(a).cmp(&at(b)).then_with(|| a.id.cmp(&b.id))
    });
    let mut ahead = true;
    docs.iter().any(|doc| {
        if doc.id == own.id {
            ahead = false;
            return false;
        }
        let Some(other) = entry_of(&doc.doc) else {
            return false;
        };
        let blocks = other.state.is_critical() || (ahead && waiting(&other));
        blocks && alive(doc)
    })
}

/// Puts a card whose verified run just queued its v1 merge step on its target's train (flag `LandingTrain`): the
/// controller-side form. The step's own merge (any policy: a pull request through the forge, or a direct push) is
/// unchanged; the train only lets one merge step per target run at a time, in queue order, so two verified cards
/// never invalidate each other at push time. An earlier open entry of the card on the same target is superseded.
/// The first entry of an idle train is let in at once ([`sync`]). Nothing when the run has no exact base and head.
pub fn board_enqueue(ctx: &mut Ctx<'_>, run: &serde_json::Map<String, Value>, step_id: &str) -> Vec<NewEvent> {
    if !ctx.flags.on(Flag::LandingTrain) {
        return Vec::new();
    }
    let text = |k: &str| run.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let (run_id, card_id, branch, project_id) = (text("id"), text("card_id"), text("target_branch"), text("project"));
    let base = text("base_commit");
    let head = Some(text("verified_commit"))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| text("tested_commit"));
    if [&run_id, &card_id, &branch].iter().any(|s| s.is_empty()) || !is_sha(&base) || !is_sha(&head) {
        return Vec::new();
    }
    let project = crate::config::effective_project(ctx.view, ctx.config, &project_id)
        .map(|p| p.to_v1())
        .unwrap_or(Value::Null);
    let target = target_of(&project, &project_id, &branch);
    let mut out: Vec<NewEvent> = ctx
        .view
        .query(CARD_INDEX, &[IndexArg::from(card_id.as_str())])
        .iter()
        .filter_map(|d| entry_of(&d.doc))
        .filter(|e| e.target == target && !e.state.is_final())
        .map(|e| {
            leave(
                e,
                json!({"kind": "superseded", "merge_step_id": step_id}),
                "a newer merge of the card replaced it",
            )
        })
        .collect();
    let id = new_id("land", ctx.now, ctx.entropy);
    let entry = LandingEntry::new(&id, &card_id, &target, &base, &head);
    out.push(event(
        &id,
        LandingEvent::Enqueued(LandingEnqueued {
            entry: serde_json::to_value(&entry).unwrap_or(Value::Null),
            queued_at: ctx.now,
            delta_ref: None,
            merge_step_id: Some(step_id.to_string()),
            run_id: Some(run_id),
        }),
    ));
    let more = crate::engine::on_top(ctx, &out, |c| sync(c, &target));
    out.extend(more);
    out
}

/// An entry leaves the train: its merge step ended without landing (or was replaced), and the step's own v1
/// handling (failure routing, recovery, destination update, the owner) owns the card from here.
fn leave(mut entry: LandingEntry, observation: Value, reason: &str) -> NewEvent {
    entry.state = LandingState::Ejected;
    let actions = vec![LandingAction::Eject {
        reason: reason.to_string(),
    }];
    advanced(&entry, observation, &actions)
}

/// Feeds observations to an entry through the train's state machine, one `landing.advanced` per step.
fn feed(entry: &mut LandingEntry, observations: &[LandingObservation], may_enter: bool) -> Vec<NewEvent> {
    observations
        .iter()
        .map(|o| {
            let actions = advance_landing(entry, o, may_enter);
            advanced(entry, serde_json::to_value(o).unwrap_or(Value::Null), &actions)
        })
        .collect()
}

/// The controller-side form of `target`'s train follows its v1 merge steps:
///
/// - an entry in the critical section whose merge step succeeded has landed (pushed, its pull request merged after
///   its checks, the merge proved by the step's receipt, which the run's completion still checks as v1 does);
/// - one whose merge step ended any other way (failed, blocked, lost, cancelled, gone) leaves the train, and v1's
///   handling of that step goes on as before (a moved destination's catch-up, CI repair, the owner's reconciliation);
/// - a queued entry whose merge step was cancelled or gone leaves the train;
/// - the first queued entry may then enter: the run's own Test and Review steps verified its head on its base, so it
///   moves through `testing` (the full trusted set ran in the run) into `pushing`, and its merge step may be claimed.
///   A step that was claimed before its entry moved (no live entry held it, [`holds`]) is let in the same way and
///   followed from there; one claimed while a live entry held the section leaves the train.
///
/// A merge step that is still queued or running keeps its entry where it is (a pull request waiting for checks
/// holds the critical section). Entries the landing service drives itself are left alone.
pub fn sync(ctx: &mut Ctx<'_>, target: &str) -> Vec<NewEvent> {
    let mut out: Vec<NewEvent> = Vec::new();
    for _ in 0..SYNC_ROUNDS {
        let step = crate::engine::on_top(ctx, &out, |c| sync_once(c.view, target));
        if step.is_empty() {
            break;
        }
        out.extend(step);
    }
    out
}

fn sync_once(view: &dyn View, target: &str) -> Vec<NewEvent> {
    let train = train(view, target);
    let mut docs = view.query(TARGET_INDEX, &[IndexArg::from(target)]);
    docs.sort_by(|a, b| {
        let at = |d: &EntityDoc| d.doc.get("queued_at").and_then(Value::as_i64).unwrap_or(0);
        at(a).cmp(&at(b)).then_with(|| a.id.cmp(&b.id))
    });
    for doc in &docs {
        let Some(step_id) = doc.doc.get(MERGE_STEP).and_then(Value::as_str) else {
            continue;
        };
        let Some(mut entry) = entry_of(&doc.doc) else {
            continue;
        };
        if entry.state.is_final() || entry.state == LandingState::Parked {
            continue;
        }
        let step = view.step(step_id);
        let status = step
            .as_ref()
            .map(|s| {
                s.to_v1()
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            })
            .unwrap_or_else(|| "gone".into());
        let ended = |status: &str| json!({"kind": "merge_step_ended", "merge_step_id": step_id, "status": status});
        if entry.state.is_critical() {
            match status.as_str() {
                "queued" | "running" => continue,
                "succeeded" => {
                    let merge = step
                        .as_ref()
                        .and_then(|s| s.to_v1().pointer("/result/data/merge").cloned())
                        .unwrap_or(Value::Null);
                    let commit = merge
                        .get("merge_commit")
                        .and_then(Value::as_str)
                        .unwrap_or(entry.head.as_str())
                        .to_string();
                    let number = merge.get("pr_number").and_then(Value::as_u64).unwrap_or(0);
                    return feed(
                        &mut entry,
                        &[
                            LandingObservation::Pushed,
                            LandingObservation::PrOpened { number },
                            LandingObservation::ChecksPassed,
                            LandingObservation::Merged { commit },
                            LandingObservation::Proved { ok: true },
                        ],
                        true,
                    );
                }
                other => {
                    return vec![leave(
                        entry,
                        ended(other),
                        "the merge step ended without landing; its own handling owns the card",
                    )];
                }
            }
        }
        match status.as_str() {
            // A step claimed (or even finished) between the train's moves, because no live entry held it, is let in
            // first and followed from there.
            "queued" | "running" | "succeeded" if train.may_enter(&entry.id) => {
                let base = entry.base.clone();
                return feed(
                    &mut entry,
                    &[
                        LandingObservation::TargetHead { head: base },
                        LandingObservation::TestsPassed,
                    ],
                    true,
                );
            }
            "queued" => {}
            other => {
                return vec![leave(
                    entry,
                    ended(other),
                    "the merge step was not taken through the train; its own handling owns the card",
                )];
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::Flags;

    use super::*;
    use kordlet_types::Entropy;

    use crate::engine::{Actor, Command};
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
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

    struct World {
        view: MemView,
        flags: Flags,
        entropy: Counter,
        now: i64,
    }

    impl World {
        fn new() -> World {
            World {
                view: MemView::new(),
                flags: Flags::from_iter([Flag::LandingTrain]),
                entropy: Counter(0),
                now: 1_800_000_000_000_000,
            }
        }

        fn submit(&mut self, cmd: Cmd) -> Result<(LandingEntry, Vec<LandingAction>, usize), Rejection> {
            self.now += 1_000_000;
            let config = Config::default();
            let mut ctx = Ctx {
                view: &self.view,
                now: TsUs(self.now),
                config: &config,
                flags: &self.flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            };
            let d = crate::engine::decide(&mut ctx, Submission::new(Command::Landing(cmd), Actor::new("system")))?;
            self.view.apply_events(&d.events);
            match d.reply {
                crate::Reply::Landing(Reply::Entry { entry, actions }) => Ok((*entry, actions, d.events.len())),
                other => panic!("{other:?}"),
            }
        }

        fn enqueue(&mut self, card: &str) -> String {
            let (entry, _, _) = self
                .submit(Cmd::Enqueue {
                    card_id: card.into(),
                    target: "acme/demo#main".into(),
                    base: "b0b0b0b".into(),
                    head: format!("{:07x}", 0xabc0000 + card.len()),
                    delta_ref: None,
                })
                .expect("enqueued");
            entry.id
        }

        fn observe(&mut self, id: &str, observation: LandingObservation) -> (LandingEntry, Vec<LandingAction>, usize) {
            self.submit(Cmd::Observe {
                entry_id: id.into(),
                observation,
            })
            .expect("observed")
        }
    }

    fn head(h: &str) -> LandingObservation {
        LandingObservation::TargetHead { head: h.into() }
    }

    #[test]
    fn the_train_admits_one_entry_at_a_time_in_queue_order() {
        let mut w = World::new();
        let first = w.enqueue("card-1");
        let second = w.enqueue("card-2");
        assert_eq!(
            w.submit(Cmd::Enqueue {
                card_id: "card-1".into(),
                target: "acme/demo#main".into(),
                base: "b0b0b0b".into(),
                head: "abcdef1".into(),
                delta_ref: None,
            })
            .unwrap_err(),
            Rejection::Conflict("The card already has an entry on this train".into())
        );
        for id in [&first, &second] {
            let (e, a, _) = w.observe(id, head("b0b0b0b"));
            assert_eq!(
                (e.state, a),
                (LandingState::Testing, vec![LandingAction::RunTrustedTests])
            );
        }
        let (e, a, _) = w.observe(&second, LandingObservation::TestsPassed);
        assert_eq!(
            (e.state, a),
            (LandingState::Ready, vec![LandingAction::Observe]),
            "the second waits its turn"
        );
        let (e, a, _) = w.observe(&first, LandingObservation::TestsPassed);
        assert_eq!((e.state, a), (LandingState::Pushing, vec![LandingAction::Push]));
        // Looking again while the first is in the critical section changes nothing and writes nothing.
        let (e, _, written) = w.observe(&second, head("b0b0b0b"));
        assert_eq!((e.state, written), (LandingState::Ready, 0));
        for obs in [
            LandingObservation::Pushed,
            LandingObservation::PrOpened { number: 7 },
            LandingObservation::ChecksPassed,
            LandingObservation::Merged { commit: "m1".into() },
            LandingObservation::Proved { ok: true },
        ] {
            w.observe(&first, obs);
        }
        assert_eq!(
            entry_of(&w.view.entity(KIND, &first).unwrap()).unwrap().state,
            LandingState::Landed
        );
        // The destination moved (the first landed): the second integrates again before it pushes.
        let (e, a, _) = w.observe(&second, head("m1"));
        assert_eq!(e.state, LandingState::Integrating);
        assert_eq!(a, vec![LandingAction::Integrate { onto: "m1".into() }]);
        assert_eq!(e.iteration, 1);
    }

    #[test]
    fn a_parked_entry_resumes_with_fresh_budgets_and_the_flag_gates_the_family() {
        let mut w = World::new();
        let id = w.enqueue("card-1");
        w.observe(&id, head("b0b0b0b"));
        w.observe(&id, LandingObservation::TestsPassed);
        w.observe(&id, LandingObservation::Pushed);
        w.observe(&id, LandingObservation::PrOpened { number: 1 });
        w.observe(&id, LandingObservation::ChecksPassed);
        let (e, _, _) = w.observe(&id, LandingObservation::MergeRefused { protected: true });
        assert_eq!(e.park_reason.as_deref(), Some("destination.protected_refused"));
        let (e, a, _) = w.submit(Cmd::Resume { entry_id: id.clone() }).unwrap();
        assert_eq!(
            (e.state, e.iteration, a),
            (LandingState::Queued, 0, vec![LandingAction::Observe])
        );
        assert!(
            w.submit(Cmd::Resume { entry_id: id }).is_err(),
            "only a parked entry resumes"
        );
        w.flags = Flags::none();
        assert_eq!(
            w.submit(Cmd::Resume { entry_id: "x".into() }).unwrap_err(),
            Rejection::BadRequest("The landing train is off".into())
        );
    }

    #[test]
    fn values_that_could_reach_git_as_options_or_forced_refspecs_are_refused() {
        assert!(is_sha("0123abc") && !is_sha("+0123abc") && !is_sha("-0123abc") && !is_sha("012"));
        assert!(is_ref("refs/heads/kordlet/card-1"));
        for bad in [
            "refs/heads/a..b",
            "+refs/heads/x",
            "refs/heads/x:y",
            "heads/x",
            "refs/heads/a b",
        ] {
            assert!(!is_ref(bad), "{bad}");
        }
        let mut w = World::new();
        let bad = w.submit(Cmd::Enqueue {
            card_id: "card-1".into(),
            target: "t".into(),
            base: "--output=/tmp/x".into(),
            head: "abcdef1".into(),
            delta_ref: None,
        });
        assert_eq!(
            bad.unwrap_err(),
            Rejection::BadRequest("base and head must be commit ids".into())
        );
    }

    #[test]
    fn a_lead_resolution_rejoins_the_train_with_the_new_delta() {
        let mut w = World::new();
        let id = w.enqueue("card-1");
        w.observe(&id, head("b0b0b0b"));
        w.observe(&id, LandingObservation::TestsPassed);
        w.observe(&id, LandingObservation::Pushed);
        w.observe(&id, LandingObservation::PrOpened { number: 1 });
        w.observe(&id, head("c1c1c1c"));
        let (e, _, _) = w.observe(
            &id,
            LandingObservation::Integrated {
                base: "c1c1c1c".into(),
                head: String::new(),
                conflict: true,
                line_identical: false,
            },
        );
        assert_eq!(e.state, LandingState::Conflict);
        let (e, a, _) = w
            .submit(Cmd::Resolved {
                entry_id: id.clone(),
                delta_base: "c1c1c1c".into(),
                delta_head: "d2d2d2d".into(),
            })
            .unwrap();
        assert_eq!(e.state, LandingState::Integrating);
        // It integrates onto its last base; a moved target sends it round again on the next look.
        assert_eq!(a, vec![LandingAction::Integrate { onto: "b0b0b0b".into() }]);
        let doc = w.view.entity(KIND, &id).unwrap();
        assert_eq!(
            (doc["delta_base"].as_str(), doc["delta_head"].as_str()),
            (Some("c1c1c1c"), Some("d2d2d2d"))
        );
    }

    // ------------------------------------------------------------------- the controller-side form

    mod controller_side {
        use kordlet_types::Flag;
        use serde_json::{Value, json};

        use crate::command::landing::{CARD_INDEX, KIND, MERGE_STEP, board_enqueue, entry_of, holds, sync, target_of};
        use crate::entities::run::Run;
        use crate::entities::step::Step;
        use crate::landing::LandingState;
        use crate::pipeline::testing::{A40, B40, World, demo_project};
        use crate::view::View;

        const TARGET: &str = "acme/demo#main";

        fn world() -> World {
            let mut project = demo_project();
            project["github_repo"] = json!("acme/demo");
            let mut world = World::with_project(project);
            world.flags.set(Flag::LandingTrain, true);
            world
        }

        /// A verified card whose run queued its merge step, put on the train as the board's merge lane does.
        fn verified(world: &mut World, n: u8) -> String {
            let (run_id, step_id) = (format!("run-{n}"), format!("job-{n}"));
            let run = json!({"id": run_id, "project": "demo", "status": "merging", "card_id": format!("card-{n}"),
                "base_commit": A40, "verified_commit": B40, "target_branch": "main", "cycle": 0});
            world.view.put(&Run::from_v1(&run).unwrap());
            set_step(world, &step_id, &run_id, json!({"status": "queued"}));
            let events = board_enqueue(&mut world.ctx(), run.as_object().unwrap(), &step_id);
            world.apply(&events);
            step_id
        }

        fn set_step(world: &mut World, id: &str, run_id: &str, patch: Value) {
            let mut doc = world.view.step(id).map(|s| s.to_v1()).unwrap_or_else(
                || json!({"id": id, "run_id": run_id, "project": "demo", "stage": "merge", "cycle": 0}),
            );
            for (k, v) in patch.as_object().unwrap() {
                doc[k] = v.clone();
            }
            world.view.put(&Step::from_v1(&doc).unwrap());
        }

        fn state_of(world: &World, card: &str) -> LandingState {
            let docs = world.view.query(CARD_INDEX, &[kordlet_types::IndexArg::from(card)]);
            let mut entries: Vec<_> = docs.iter().filter_map(|d| entry_of(&d.doc)).collect();
            entries.sort_by(|a, b| a.id.cmp(&b.id));
            entries.last().unwrap().state
        }

        fn held(world: &World, step: &str) -> bool {
            holds(&world.view, &world.flags, &world.view.step(step).unwrap())
        }

        fn synced(world: &mut World) {
            let events = sync(&mut world.ctx(), TARGET);
            world.apply(&events);
        }

        // Two verified cards for one target: the first enters the critical section at once and its merge step may
        // be claimed; the second waits with its step held. A pull request that waits for its checks keeps the
        // section; once the first lands, the second is let in; a merge step that ends without landing leaves the
        // train and is v1's again.
        #[test]
        fn one_merge_step_per_target_runs_at_a_time_in_queue_order() {
            let mut w = world();
            assert_eq!(target_of(&json!({"github_repo": "acme/demo"}), "demo", "main"), TARGET);
            let first = verified(&mut w, 1);
            assert_eq!(state_of(&w, "card-1"), LandingState::Pushing);
            assert!(!held(&w, &first));
            w.now = kordlet_types::TsUs(w.now.0 + 1);
            let second = verified(&mut w, 2);
            assert_eq!(state_of(&w, "card-2"), LandingState::Queued);
            assert!(held(&w, &second), "the second card waits its turn");
            let doc = w
                .view
                .query(CARD_INDEX, &[kordlet_types::IndexArg::from("card-2")])
                .remove(0);
            assert_eq!(doc.doc[MERGE_STEP], json!(second));
            assert_eq!(doc.doc["target"], TARGET);

            // A running merge, and a pull request queued again to wait for its checks, hold the section.
            set_step(&mut w, &first, "run-1", json!({"status": "running"}));
            synced(&mut w);
            set_step(
                &mut w,
                &first,
                "run-1",
                json!({"status": "queued", "result": {"ok": false, "error": "publication_pending"}}),
            );
            synced(&mut w);
            assert_eq!(state_of(&w, "card-1"), LandingState::Pushing);
            assert!(!held(&w, &first), "its own poll is not held");
            assert!(held(&w, &second));

            // The first lands: the second is let in.
            set_step(
                &mut w,
                &first,
                "run-1",
                json!({"status": "succeeded", "result": {"ok": true, "data": {"merge": {"merged": true,
                    "pr_number": 7, "merge_commit": "c".repeat(40), "head": B40}}}}),
            );
            synced(&mut w);
            assert_eq!(state_of(&w, "card-1"), LandingState::Landed);
            assert_eq!(state_of(&w, "card-2"), LandingState::Pushing);
            assert!(!held(&w, &second));
            let landed = w
                .view
                .query(CARD_INDEX, &[kordlet_types::IndexArg::from("card-1")])
                .remove(0);
            assert_eq!(landed.doc["last_actions"], json!([]));

            // The second's merge fails: it leaves the train and its step is v1's (its own failure handling).
            set_step(&mut w, &second, "run-2", json!({"status": "failed"}));
            synced(&mut w);
            assert_eq!(state_of(&w, "card-2"), LandingState::Ejected);
            assert!(!held(&w, &second));
            assert!(sync(&mut w.ctx(), TARGET).is_empty(), "a settled train writes nothing");
        }

        // A queued entry whose merge step was cancelled leaves the train, and the next one goes in; a card merged
        // again replaces its earlier entry. With the flag off, or without exact revisions, nothing is written and
        // nothing is held.
        #[test]
        fn a_cancelled_or_replaced_merge_leaves_the_train_and_the_flag_off_is_v1() {
            let mut w = world();
            let first = verified(&mut w, 1);
            w.now = kordlet_types::TsUs(w.now.0 + 1);
            let second = verified(&mut w, 2);
            w.now = kordlet_types::TsUs(w.now.0 + 1);
            let third = verified(&mut w, 3);
            set_step(&mut w, &second, "run-2", json!({"status": "cancelled"}));
            synced(&mut w);
            assert_eq!(state_of(&w, "card-2"), LandingState::Ejected);
            assert!(held(&w, &third), "the first still holds the section");
            set_step(&mut w, &first, "run-1", json!({"status": "lost"}));
            synced(&mut w);
            assert_eq!(state_of(&w, "card-1"), LandingState::Ejected);
            assert_eq!(state_of(&w, "card-3"), LandingState::Pushing);
            assert!(!held(&w, &third));
            // The third card's merge is queued again in a new step: its earlier entry is replaced.
            let run = w.view.run("run-3").unwrap().to_v1();
            set_step(&mut w, "job-3b", "run-3", json!({"status": "queued"}));
            let events = board_enqueue(&mut w.ctx(), run.as_object().unwrap(), "job-3b");
            w.apply(&events);
            let entries: Vec<_> = w
                .view
                .query(CARD_INDEX, &[kordlet_types::IndexArg::from("card-3")])
                .iter()
                .filter_map(|d| entry_of(&d.doc))
                .filter(|e| !e.state.is_final())
                .collect();
            assert_eq!(entries.len(), 1, "one open entry per card and target");
            assert!(!held(&w, "job-3b"));

            let mut off = world();
            off.flags.set(Flag::LandingTrain, false);
            let step = verified(&mut off, 1);
            assert_eq!(off.view.docs_of(&KIND).count(), 0);
            assert!(!held(&off, &step));
            let mut bare = world();
            let run = json!({"id": "run-9", "project": "demo", "card_id": "card-9", "target_branch": "main",
                "base_commit": A40});
            assert!(board_enqueue(&mut bare.ctx(), run.as_object().unwrap(), "job-9").is_empty());
        }

        // An entry whose merge step ended while nobody synced the train (v1 finished it after a handback) holds
        // nothing, so no step waits behind a stale entry; the next sync lands it and lets in the step that went ahead.
        #[test]
        fn a_stale_entry_holds_nothing_and_the_next_sync_catches_up() {
            let mut w = world();
            let first = verified(&mut w, 1);
            w.now = kordlet_types::TsUs(w.now.0 + 1);
            let second = verified(&mut w, 2);
            assert!(held(&w, &second));
            set_step(
                &mut w,
                &first,
                "run-1",
                json!({"status": "succeeded", "result": {"ok": true, "data": {"merge": {"merged": true}}}}),
            );
            assert!(!held(&w, &second), "a finished step's entry holds nothing");
            set_step(&mut w, &second, "run-2", json!({"status": "running"}));
            synced(&mut w);
            assert_eq!(state_of(&w, "card-1"), LandingState::Landed);
            assert_eq!(state_of(&w, "card-2"), LandingState::Pushing);
        }
    }
}
