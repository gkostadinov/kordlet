//! Command family `hub`: what the read-only indexer of the hub share journals (`BUILD_PLAN` P9-02, stage H0).
//!
//! The controller's hub service submits these as `system`. Everything lands on one entity, `hub:share`: the last
//! pass's summary (journaled only when a count changed), and whether the share answers (journaled only when that
//! flips, or when the retry schedule moves on). The snapshot itself, the participants, tasks, locks and messages,
//! stays in the service's memory; nothing here writes to the share.

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;
use kordlet_types::events::hub::{HubEvent, IndexSummary};
use kordlet_types::{EntityDoc, EntityKind, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};
use serde_json::{Map, Value, json};

/// The entity kind of the share's record.
pub const KIND: EntityKind = EntityKind::new("hub");
/// The one record's id.
pub const SHARE: &str = "share";
/// The longest reason kept.
pub const REASON_MAX: usize = 500;

/// Commands of the `hub` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// A pass completed.
    Indexed(Box<IndexSummary>),
    /// A pass failed: the share did not answer; the next try is at `next_at_us`.
    Unavailable {
        reason: String,
        failures: u32,
        next_at_us: i64,
    },
    /// The share answers again.
    Available { at_us: i64 },
}

/// Replies of the `hub` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Recorded (`changed` false when nothing new was journaled).
    Done { changed: bool },
}

fn event(e: HubEvent) -> NewEvent {
    NewEvent {
        stream: format!("{}:{SHARE}", KIND.as_str()),
        event: Event::Hub(e),
        actor: "system".to_string(),
        cause: None,
        corr: None,
    }
}

fn reply(events: Vec<NewEvent>) -> Decision {
    let changed = !events.is_empty();
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Hub(Reply::Done { changed });
    d
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let doc = ctx.view.entity(KIND, SHARE).unwrap_or(Value::Null);
    match cmd {
        Cmd::Indexed(summary) => {
            let mut events = Vec::new();
            // A pass completed: the share answers, whatever the record said before (a restart during an outage).
            if doc.get("available") == Some(&json!(false)) {
                events.push(event(HubEvent::Available { at_us: summary.at_us }));
            }
            let last: Option<IndexSummary> = doc
                .get("summary")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            if !last.is_some_and(|l| l.same_counts(&summary)) {
                events.push(event(HubEvent::Indexed(summary)));
            }
            Ok(reply(events))
        }
        Cmd::Unavailable {
            reason,
            failures,
            next_at_us,
        } => {
            if reason.trim().is_empty() || reason.chars().count() > REASON_MAX || failures == 0 {
                return Err(Rejection::BadRequest(
                    "an unavailable share has a reason of at most 500 characters and a failure count".into(),
                ));
            }
            let same = doc.get("available") == Some(&json!(false))
                && doc.get("failures") == Some(&json!(failures))
                && doc.get("next_at_us") == Some(&json!(next_at_us));
            if same {
                return Ok(reply(Vec::new()));
            }
            Ok(reply(vec![event(HubEvent::Unavailable {
                reason,
                failures,
                next_at_us,
            })]))
        }
        Cmd::Available { at_us } => {
            if doc.get("available") != Some(&json!(false)) {
                return Ok(reply(Vec::new()));
            }
            Ok(reply(vec![event(HubEvent::Available { at_us })]))
        }
    }
}

/// Registration point: folds one event of the `HubEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &HubEvent) {
    let mut map: Map<String, Value> = doc.doc.as_object().cloned().unwrap_or_default();
    map.insert("id".into(), json!(SHARE));
    match event {
        HubEvent::Indexed(s) => {
            map.insert(
                "summary".into(),
                serde_json::to_value(s.as_ref()).unwrap_or(Value::Null),
            );
            map.insert("available".into(), json!(true));
            map.insert("failures".into(), json!(0));
            map.insert("next_at_us".into(), Value::Null);
            map.insert("reason".into(), Value::Null);
        }
        HubEvent::Unavailable {
            reason,
            failures,
            next_at_us,
        } => {
            map.insert("available".into(), json!(false));
            map.insert("failures".into(), json!(failures));
            map.insert("next_at_us".into(), json!(next_at_us));
            map.insert("reason".into(), json!(reason));
        }
        HubEvent::Available { at_us } => {
            map.insert("available".into(), json!(true));
            map.insert("failures".into(), json!(0));
            map.insert("next_at_us".into(), Value::Null);
            map.insert("reason".into(), Value::Null);
            map.insert("available_since_us".into(), json!(at_us));
        }
    }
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

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::Entropy;

    use super::*;
    use crate::engine::{Actor, Command, Submission};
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

    struct Seq(u8);

    impl Entropy for Seq {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    fn run(view: &mut MemView, cmd: Cmd) -> Result<bool, Rejection> {
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Seq(0);
        let mut ctx = Ctx {
            view,
            now: TsUs(1),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(Command::Hub(cmd), Actor::new("system")))?;
        view.apply_events(&d.events);
        match d.reply {
            crate::Reply::Hub(Reply::Done { changed }) => Ok(changed),
            other => panic!("{other:?}"),
        }
    }

    fn summary(agents: u32, at_us: i64) -> Cmd {
        Cmd::Indexed(Box::new(IndexSummary {
            agents,
            present: 1,
            tasks: 2,
            active_tasks: 1,
            locks: 1,
            stale_locks: 0,
            leftover_mutations: 3,
            old_registrations: 0,
            unreadable: 0,
            at_us,
        }))
    }

    #[test]
    fn only_a_change_is_journaled_and_the_share_record_follows_availability() {
        let mut view = MemView::new();
        assert!(run(&mut view, summary(3, 1)).unwrap());
        assert!(
            !run(&mut view, summary(3, 2)).unwrap(),
            "the same counts later: nothing new"
        );
        assert!(run(&mut view, summary(4, 3)).unwrap());
        assert!(
            !run(&mut view, Cmd::Available { at_us: 4 }).unwrap(),
            "already available"
        );
        let down = |failures: u32, next: i64| Cmd::Unavailable {
            reason: "the share did not answer".into(),
            failures,
            next_at_us: next,
        };
        assert!(run(&mut view, down(1, 30)).unwrap());
        assert!(
            !run(&mut view, down(1, 30)).unwrap(),
            "the same failure is not journaled twice"
        );
        assert!(run(&mut view, down(2, 90)).unwrap());
        let doc = view.entity(KIND, SHARE).unwrap();
        assert_eq!(
            (doc["available"].clone(), doc["failures"].clone()),
            (json!(false), json!(2))
        );
        assert_eq!(
            doc["summary"]["agents"], 4,
            "the last summary is kept while the share is down"
        );
        // The share answers again with the same counts (as after a restart during the outage): still recorded.
        assert!(run(&mut view, summary(4, 100)).unwrap());
        assert_eq!(view.entity(KIND, SHARE).unwrap()["available"], true);
        assert!(
            !run(&mut view, Cmd::Available { at_us: 101 }).unwrap(),
            "already available"
        );
        assert!(
            run(
                &mut view,
                Cmd::Unavailable {
                    reason: " ".into(),
                    failures: 1,
                    next_at_us: 0
                }
            )
            .is_err()
        );
    }
}
