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
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::landing::{CARD_INDEX, KIND, TARGET_INDEX};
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
    let _ = (view, applied, now, flags, config);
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
}
