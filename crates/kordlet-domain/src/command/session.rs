//! Command family `session`: one warm lead session per card (`ARCHITECTURE.md` 4.6, `crate::workflow::lead`). Flag
//! `LeadSession`.
//!
//! `Open` starts a session for a card with the mandatory learning fields. A card has at most one open lead session;
//! a read-only session (the plan, when the executor cannot hold per-turn permissions) is apart from it. `Turn` records
//! a turn (implement, repair, integrate, review) and where the resume token is kept; a read-only session takes only
//! plan turns. `Close` ends it.

use kordlet_types::events::session::{SessionEnded, SessionEvent, SessionStarted, SessionTurned};
use kordlet_types::session::SessionStart;
use kordlet_types::{EntityDoc, Envelope, Event, Flag, Flags, IndexArg, NewEvent, TsUs, new_id};
use serde_json::{Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::session::{CARD_INDEX, KIND};
use crate::view::View;

/// The turns a session takes.
pub const TURNS: [&str; 5] = ["plan", "implement", "repair", "integrate", "review"];

/// Commands of the `session` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Open {
        card_id: String,
        run_id: Option<String>,
        read_only: bool,
        start: Box<SessionStart>,
    },
    Turn {
        session_id: String,
        turn: String,
        step_id: Option<String>,
        resume_ref: Option<String>,
    },
    Close {
        session_id: String,
        reason: String,
    },
}

/// Replies of the `session` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Session { session_id: String },
}

fn event(session_id: &str, e: SessionEvent) -> NewEvent {
    NewEvent {
        stream: format!("{}:{session_id}", KIND.as_str()),
        event: Event::Session(e),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

fn open_doc(view: &dyn View, session_id: &str) -> Result<Value, Rejection> {
    let doc = view.entity(KIND, session_id).ok_or(Rejection::NotFound)?;
    if doc.get("status").and_then(Value::as_str) != Some("open") {
        return Err(Rejection::Conflict("The session has ended".into()));
    }
    Ok(doc)
}

/// The card's open lead session, if any.
pub fn lead_of(view: &dyn View, card_id: &str) -> Option<String> {
    view.query(CARD_INDEX, &[IndexArg::from(card_id)])
        .into_iter()
        .find(|d| {
            d.doc.get("status").and_then(Value::as_str) == Some("open")
                && d.doc.get("read_only").and_then(Value::as_bool) == Some(false)
        })
        .map(|d| d.id)
}

fn answered(session_id: &str, events: Vec<NewEvent>) -> Decision {
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Session(Reply::Session {
        session_id: session_id.to_string(),
    });
    d
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    if !ctx.flags.on(Flag::LeadSession) {
        return Err(Rejection::BadRequest("not built".to_string()));
    }
    match cmd {
        Cmd::Open {
            card_id,
            run_id,
            read_only,
            start,
        } => {
            if card_id.trim().is_empty() {
                return Err(Rejection::BadRequest("card_id is required".into()));
            }
            if !read_only && lead_of(ctx.view, &card_id).is_some() {
                return Err(Rejection::Conflict("The card already has an open lead session".into()));
            }
            let session_id = new_id("sess", ctx.now, ctx.entropy);
            let e = event(
                &session_id,
                SessionEvent::Started(Box::new(SessionStarted {
                    session_id: session_id.clone(),
                    card_id,
                    run_id,
                    read_only,
                    start: *start,
                })),
            );
            Ok(answered(&session_id, vec![e]))
        }
        Cmd::Turn {
            session_id,
            turn,
            step_id,
            resume_ref,
        } => {
            let doc = open_doc(ctx.view, &session_id)?;
            if !TURNS.contains(&turn.as_str()) {
                return Err(Rejection::BadRequest(format!("unknown turn {turn:?}")));
            }
            if doc.get("read_only").and_then(Value::as_bool) == Some(true) && turn != "plan" {
                return Err(Rejection::Forbidden("A read-only session takes plan turns only".into()));
            }
            let e = event(
                &session_id,
                SessionEvent::Turned(SessionTurned {
                    session_id: session_id.clone(),
                    turn,
                    step_id,
                    resume_ref,
                }),
            );
            Ok(answered(&session_id, vec![e]))
        }
        Cmd::Close { session_id, reason } => {
            open_doc(ctx.view, &session_id)?;
            let e = event(
                &session_id,
                SessionEvent::Ended(SessionEnded {
                    session_id: session_id.clone(),
                    reason,
                }),
            );
            Ok(answered(&session_id, vec![e]))
        }
    }
}

/// Registration point: folds one event of the `SessionEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SessionEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    match event {
        SessionEvent::Started(s) => {
            map.insert("id".into(), json!(s.session_id));
            map.insert("card_id".into(), json!(s.card_id));
            map.insert("run_id".into(), json!(s.run_id));
            map.insert("read_only".into(), json!(s.read_only));
            map.insert("start".into(), serde_json::to_value(&s.start).unwrap_or(Value::Null));
            map.insert("turns".into(), json!([]));
            map.insert("status".into(), json!("open"));
        }
        SessionEvent::Turned(t) => {
            let turns = map.entry("turns").or_insert_with(|| json!([]));
            if let Some(list) = turns.as_array_mut() {
                list.push(json!({"turn": t.turn, "step_id": t.step_id}));
            }
            if let Some(r) = &t.resume_ref {
                map.insert("resume_ref".into(), json!(r));
            }
        }
        SessionEvent::Ended(e) => {
            map.insert("status".into(), json!("ended"));
            map.insert("ended_reason".into(), json!(e.reason));
        }
    }
    doc.status = map.get("status").and_then(Value::as_str).map(str::to_string);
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
    use kordlet_types::Entropy;

    use super::*;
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

    fn start() -> Box<SessionStart> {
        Box::new(
            serde_json::from_value(
                json!({"executor": "claude-cli", "provider": "anthropic", "model": "unknown",
                "effort": "unknown", "account": "unknown", "kit_hash": "unknown", "kit_layers": [],
                "retrieval_id": "unknown", "route": "unknown", "sandbox_profile": "unknown", "role": "lead",
                "parent_session": null}),
            )
            .unwrap(),
        )
    }

    fn run(view: &mut MemView, entropy: &mut Counter, cmd: Cmd) -> Result<String, Rejection> {
        let config = Config::default();
        let flags = Flags::from_iter([Flag::LeadSession]);
        let mut ctx = Ctx {
            view,
            now: TsUs(1_800_000_000_000_000),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(Command::Session(cmd), Actor::new("system")))?;
        view.apply_events(&d.events);
        match d.reply {
            crate::Reply::Session(Reply::Session { session_id }) => Ok(session_id),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_lead_session_per_card_and_a_read_only_plan_session_takes_plan_turns_only() {
        let (mut view, mut e) = (MemView::new(), Counter(0));
        let open = |read_only| Cmd::Open {
            card_id: "card-1".into(),
            run_id: Some("run-1".into()),
            read_only,
            start: start(),
        };
        let lead = run(&mut view, &mut e, open(false)).unwrap();
        assert_eq!(
            run(&mut view, &mut e, open(false)).unwrap_err(),
            Rejection::Conflict("The card already has an open lead session".into())
        );
        let plan = run(&mut view, &mut e, open(true)).expect("a read-only plan session beside the lead");
        let turn = |s: &str, t: &str| Cmd::Turn {
            session_id: s.into(),
            turn: t.into(),
            step_id: None,
            resume_ref: None,
        };
        assert!(run(&mut view, &mut e, turn(&plan, "plan")).is_ok());
        assert!(matches!(
            run(&mut view, &mut e, turn(&plan, "implement")),
            Err(Rejection::Forbidden(_))
        ));
        for t in ["implement", "repair", "integrate"] {
            assert!(run(&mut view, &mut e, turn(&lead, t)).is_ok());
        }
        assert_eq!(lead_of(&view, "card-1"), Some(lead.clone()));
        run(
            &mut view,
            &mut e,
            Cmd::Close {
                session_id: lead.clone(),
                reason: "card_done".into(),
            },
        )
        .unwrap();
        assert_eq!(lead_of(&view, "card-1"), None);
        assert!(
            run(&mut view, &mut e, turn(&lead, "repair")).is_err(),
            "an ended session takes no turn"
        );
        assert_eq!(
            view.entity(KIND, &plan).unwrap()["turns"].as_array().map(Vec::len),
            Some(1)
        );
    }
}
