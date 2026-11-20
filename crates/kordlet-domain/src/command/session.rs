//! Command family `session`: one warm lead session per card (`ARCHITECTURE.md` 4.6, `crate::workflow::lead`). Flag
//! `LeadSession`.
//!
//! `Open` starts a session for a card with the mandatory learning fields. A card has at most one open lead session;
//! a read-only session (the plan, when the executor cannot hold per-turn permissions) is apart from it. `Turn` records
//! a turn (implement, repair, integrate, review) and where the resume token is kept; a read-only session takes only
//! plan turns. `Close` ends it.
//!
//! The pipeline records the lead session itself ([`record_turn`], called by `pipeline::advance`): when an
//! implementation of a run succeeds, its CLI session becomes the run's lead, with the point a later turn resumes it
//! at ([`ResumePoint`]: the CLI, its session id, the worker and the working directory the worker reported in the
//! step's `data.session`). Each later implement turn of the run (a repair, an integration) moves that point to where
//! its own session ended, or clears it when its CLI saved nothing. A run without a card is its own card
//! ([`card_key`]). The run's completion or cancellation ends the session ([`end_with_run`]).

use kordlet_types::events::session::{ResumePoint, SessionEnded, SessionEvent, SessionStarted, SessionTurned};
use kordlet_types::session::{Known, SessionStart};
use kordlet_types::{EntityDoc, Envelope, Event, Flag, Flags, IndexArg, NewEvent, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission, on_top};
use crate::entities::run::Run;
use crate::entities::session::{CARD_INDEX, KIND};
use crate::entities::step::Step;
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
        /// Where the next turn resumes the session; `None` when the turn's CLI saved nothing. Boxed: every command
        /// is as large as the largest.
        resume: Option<Box<ResumePoint>>,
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
            resume,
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
                    resume,
                    attempt: None,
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
                let mut entry = json!({"turn": t.turn, "step_id": t.step_id});
                if let Some(attempt) = t.attempt {
                    entry["attempt"] = json!(attempt);
                }
                list.push(entry);
            }
            if let Some(r) = &t.resume_ref {
                map.insert("resume_ref".into(), json!(r));
            }
            // The latest turn decides where the next one resumes: a turn whose CLI saved nothing clears it.
            let resume = t
                .resume
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok())
                .unwrap_or(Value::Null);
            map.insert("resume".into(), resume);
        }
        SessionEvent::Ended(e) => {
            map.insert("status".into(), json!("ended"));
            map.insert("ended_reason".into(), json!(e.reason));
        }
    }
    doc.status = map.get("status").and_then(Value::as_str).map(str::to_string);
    doc.doc = Value::Object(map);
}

/// The reason a run's lead session is ended with when another run of the same card takes the lead.
pub const SUPERSEDED: &str = "superseded";
/// The reason a lead session is ended with when its run completed.
pub const CARD_DONE: &str = "card_done";
/// The reason a lead session is ended with when its run was cancelled.
pub const CANCELLED: &str = "cancelled";
/// The role a lead session's start record names.
pub const LEAD_ROLE: &str = "lead";
/// The title of v1's integration of parallel changes (`recovery::wrapper`): its turn is `integrate`.
pub const COMBINE_TITLE: &str = "Combine parallel changes";

/// The card a run's sessions belong to: its card, or the run itself when it has none.
pub fn card_key(run: &Value) -> String {
    match run.get("card_id").and_then(Value::as_str).filter(|c| !c.is_empty()) {
        Some(card) => card.to_string(),
        None => run.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
    }
}

/// The open lead session of a card (any run), as its document.
fn open_lead(view: &dyn View, card: &str) -> Option<EntityDoc> {
    view.query(CARD_INDEX, &[IndexArg::from(card)]).into_iter().find(|d| {
        d.doc.get("status").and_then(Value::as_str) == Some("open")
            && d.doc.get("read_only").and_then(Value::as_bool) == Some(false)
    })
}

/// The open lead session of a run (a v1 run document), as its document: the card's open lead when it was opened for
/// this run.
pub fn lead_of_run(view: &dyn View, run: &Value) -> Option<EntityDoc> {
    let run_id = run.get("id").and_then(Value::as_str)?;
    open_lead(view, &card_key(run)).filter(|d| d.doc.get("run_id").and_then(Value::as_str) == Some(run_id))
}

/// Where a lead session document says its next turn resumes, if anywhere.
pub fn resume_of(lead: &EntityDoc) -> Option<ResumePoint> {
    lead.doc
        .get("resume")
        .filter(|r| r.is_object())
        .and_then(|r| serde_json::from_value(r.clone()).ok())
}

/// The step id of a lead session's latest turn.
pub fn last_turn_step(lead: &EntityDoc) -> Option<&str> {
    lead.doc
        .get("turns")
        .and_then(Value::as_array)
        .and_then(|t| t.last())
        .and_then(|t| t.get("step_id"))
        .and_then(Value::as_str)
}

fn text<'v>(doc: &'v Value, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `[A-Za-z0-9][A-Za-z0-9_.:-]{0,159}`: v1's grammar of a provider session id (`session_links.valid_session_id`).
fn session_id_ok(id: &str) -> bool {
    (1..=160).contains(&id.chars().count())
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

/// An absolute directory of a worker (POSIX, or a Windows drive or share), at most 4,096 characters, with no control
/// characters.
fn directory_ok(cwd: &str) -> bool {
    let chars: Vec<char> = cwd.chars().collect();
    let windows =
        chars.len() >= 3 && chars[0].is_ascii_alphabetic() && chars[1] == ':' && matches!(chars[2], '\\' | '/')
            || cwd.starts_with("\\\\");
    (1..=4096).contains(&chars.len()) && !chars.iter().any(|c| c.is_control()) && (cwd.starts_with('/') || windows)
}

/// The point a finished agent step's session can be resumed at: the worker's record of the session (`data.session`,
/// built by the worker from its own working directory, never from the agent's text) when it says the CLI saved the
/// session (`resumable`), and it names the worker that held the step's lease. `None` otherwise.
pub fn resume_point(step: &Value) -> Option<ResumePoint> {
    let session = step.get("result")?.get("data")?.get("session")?;
    if session.get("resumable") != Some(&Value::Bool(true)) {
        return None;
    }
    let worker = text(step, "worker_id");
    let harness = text(session, "harness");
    let id = text(session, "session_id");
    let cwd = text(session, "cwd");
    if worker.is_empty()
        || text(session, "worker_id") != worker
        || harness.is_empty()
        || harness != text(step, "harness")
        || !session_id_ok(id)
        || !directory_ok(cwd)
    {
        return None;
    }
    Some(ResumePoint {
        harness: harness.to_string(),
        session_id: id.to_string(),
        worker_id: worker.to_string(),
        machine: text(session, "machine").to_string(),
        cwd: cwd.to_string(),
    })
}

fn cycle_of(step: &Value) -> i64 {
    step.get("cycle").and_then(Value::as_i64).unwrap_or(0)
}

/// Whether an implement step (a v1 job document) is a turn of the run's lead session rather than one of the plan's
/// implementations: a repair or an integration (a later cycle), or a task repaired in place by recovery.
pub fn is_lead_turn(step: &Value) -> bool {
    text(step, "stage") == "implement" && (cycle_of(step) > 0 || text(step, "recovery_action") == "repair")
}

/// The turn an implement step is in its run's lead session: `integrate` for an integration of parallel changes,
/// `repair` for any other lead turn, `implement` for one of the plan's implementations.
pub fn turn_of(step: &Value) -> &'static str {
    if !is_lead_turn(step) {
        "implement"
    } else if text(step, "title") == COMBINE_TITLE {
        "integrate"
    } else {
        "repair"
    }
}

/// The learning fields of a lead session opened from a step: what the step records (its executor, the kit its claim
/// recorded), `unknown` for the rest (rule R9), the role `lead`.
fn lead_start(step: &Value) -> SessionStart {
    let known = |key: &str| -> Known<String> {
        step.get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map_or(Known::Unknown, |v| Known::Value(v.to_string()))
    };
    let layers = step
        .get("kit_layers")
        .and_then(Value::as_array)
        .map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    SessionStart {
        executor: known("harness"),
        provider: Known::Unknown,
        model: Known::Unknown,
        effort: Known::Unknown,
        account: Known::Unknown,
        kit_hash: known("kit_hash"),
        kit_layers: layers,
        retrieval_id: Known::Unknown,
        route: Known::Unknown,
        sandbox_profile: Known::Unknown,
        role: Known::Value(LEAD_ROLE.to_string()),
        parent_session: None,
    }
}

/// `LeadSession`: records a succeeded implement step as a turn of its run's lead session, on top of `out` (the
/// decision's events so far). The first implementation of a run opens the session (its id is the step's: `lead-<step
/// id>`, so recording the same step again changes nothing); a card's open lead of an earlier run is ended first
/// ([`SUPERSEDED`]). Every later implement turn of the run moves the session's resume point to where its own session
/// ended ([`resume_point`]). An attempt of a step already recorded is not recorded again; another attempt of the same
/// step (a task repaired in place) is a turn of its own. With the flag off nothing is recorded.
pub fn record_turn(ctx: &mut Ctx<'_>, run: &Run, step: &Step, out: &mut Vec<NewEvent>) {
    if !ctx.flags.on(Flag::LeadSession) {
        return;
    }
    let doc = step.to_v1();
    if text(&doc, "stage") != "implement" || text(&doc, "status") != "succeeded" {
        return;
    }
    let run_doc = run.to_v1();
    let card = card_key(&run_doc);
    if card.is_empty() {
        return;
    }
    let step_id = step.id().to_string();
    let attempt = step.attempt();
    let lead = on_top(ctx, out, |c| open_lead(c.view, &card));
    // A turn is one attempt of a step: a task repaired in place by recovery keeps its step id, and the attempt that
    // repaired it is a turn of its own, whose session may be another.
    let recorded = |lead: &EntityDoc| {
        lead.doc.get("turns").and_then(Value::as_array).is_some_and(|t| {
            t.iter().any(|t| {
                t.get("step_id").and_then(Value::as_str) == Some(&step_id)
                    && t.get("attempt").and_then(Value::as_i64) == Some(attempt)
            })
        })
    };
    let turned = |session_id: &str| {
        event(
            session_id,
            SessionEvent::Turned(SessionTurned {
                session_id: session_id.to_string(),
                turn: turn_of(&doc).to_string(),
                step_id: Some(step_id.clone()),
                resume_ref: None,
                resume: resume_point(&doc).map(Box::new),
                attempt: Some(attempt),
            }),
        )
    };
    match lead {
        Some(lead) if lead.doc.get("run_id").and_then(Value::as_str) == Some(run.id()) => {
            if !recorded(&lead) {
                out.push(turned(&lead.id));
            }
        }
        other => {
            let session_id = format!("lead-{step_id}");
            if on_top(ctx, out, |c| c.view.entity(KIND, &session_id)).is_some() {
                return;
            }
            if let Some(old) = other {
                out.push(event(
                    &old.id,
                    SessionEvent::Ended(SessionEnded {
                        session_id: old.id.clone(),
                        reason: SUPERSEDED.to_string(),
                    }),
                ));
            }
            out.push(event(
                &session_id,
                SessionEvent::Started(Box::new(SessionStarted {
                    session_id: session_id.clone(),
                    card_id: card,
                    run_id: Some(run.id().to_string()),
                    read_only: false,
                    start: lead_start(&doc),
                })),
            ));
            out.push(turned(&session_id));
        }
    }
}

/// `LeadSession`: ends the open lead session of a run that finished (`reason`: [`CARD_DONE`], [`CANCELLED`]), on top
/// of `out`. Nothing with the flag off or without one.
pub fn end_with_run(ctx: &mut Ctx<'_>, run: &Map<String, Value>, reason: &str, out: &mut Vec<NewEvent>) {
    if !ctx.flags.on(Flag::LeadSession) {
        return;
    }
    let run = Value::Object(run.clone());
    if let Some(lead) = on_top(ctx, out, |c| lead_of_run(c.view, &run)) {
        out.push(event(
            &lead.id,
            SessionEvent::Ended(SessionEnded {
                session_id: lead.id.clone(),
                reason: reason.to_string(),
            }),
        ));
    }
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
            resume: None,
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
