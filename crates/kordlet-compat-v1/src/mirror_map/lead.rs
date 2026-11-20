//! Lead session (flag `LeadSession`, handback class degrade): a card's warm session is a v2 `session` document, and
//! its `session.*` events are not v1-visible, so nothing of it reaches v1's tables. The turns it runs are v1 jobs
//! already (implement, test, review, repair as `implement`), which v1 finishes one by one after a handback, each in a
//! cold session as v1 always ran them: that is the degradation.
//!
//! What would go wrong is the way back: v1 moves the card on without the session, so a lead session left open in the
//! journal would be resumed after a later flip from a conversation that never saw v1's turns, and it keeps the card
//! from opening a fresh one (`command::session` allows one open lead session per card). The handback therefore ends
//! every open session of a card whose run v1 may still move: a run not finished, and a failed or blocked one, which
//! v1's owner retry and repair start again ([`end_open_sessions`], reason [`REASON`]); the next flip
//! opens a new session with a handoff brief generated from the journal, which then holds v1's turns too.

use kordlet_domain::command::session::card_key;
use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::session::{CARD_INDEX, KIND};
use kordlet_domain::view::View;
use kordlet_types::events::session::{SessionEnded, SessionEvent};
use kordlet_types::{Event, Flag, IndexArg, NewEvent};
use serde_json::Value;

use crate::mirror::MirrorMap;

/// Mirror mapping for the `lead` family of state.
pub struct Map;

/// The reason an open session is ended with at handback.
pub const REASON: &str = "handback";

/// The run statuses v1 can start again (owner retry, repair): their cards' sessions end too.
pub const RESTARTABLE: [&str; 2] = ["failed", "blocked"];

/// `session.ended` for every open session of a card whose run v1 may still move, once per session.
pub fn end_open_sessions(view: &dyn View) -> Vec<NewEvent> {
    let mut ended: Vec<String> = Vec::new();
    let mut runs: Vec<Value> = view.nonterminal_runs().iter().map(|r| r.to_v1()).collect();
    for status in RESTARTABLE {
        runs.extend(
            view.query("run_status", &[IndexArg::from(status)])
                .into_iter()
                .map(|d| d.doc),
        );
    }
    for doc in runs {
        // A run without a card is its own card (`command::session::card_key`).
        let card = card_key(&doc);
        if card.is_empty() {
            continue;
        }
        for session in view.query(CARD_INDEX, &[IndexArg::from(card.as_str())]) {
            if session.doc.get("status").and_then(Value::as_str) == Some("open") && !ended.contains(&session.id) {
                ended.push(session.id);
            }
        }
    }
    ended
        .into_iter()
        .map(|id| NewEvent {
            stream: format!("{}:{id}", KIND.as_str()),
            event: Event::Session(SessionEvent::Ended(SessionEnded {
                session_id: id,
                reason: REASON.to_string(),
            })),
            actor: crate::handback::ACTOR.to_string(),
            cause: None,
            corr: None,
        })
        .collect()
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::LeadSession
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = (view, doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        end_open_sessions(ctx.view)
    }
}

/// Registration point: this mapping.
pub fn map() -> Box<dyn MirrorMap> {
    Box::new(Map)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_domain::entities::run::Run;
    use kordlet_domain::view::MemView;
    use kordlet_types::EntityDoc;
    use serde_json::json;

    use super::*;

    fn session(view: &mut MemView, id: &str, card: &str, status: &str, read_only: bool) {
        view.put_doc(EntityDoc {
            kind: KIND,
            id: id.into(),
            rev: 1,
            status: Some(status.into()),
            doc: json!({"id": id, "card_id": card, "read_only": read_only, "status": status, "turns": [],
                "resume_ref": "slot:x"}),
        });
    }

    #[test]
    fn the_handback_ends_the_open_sessions_of_unfinished_cards_only() {
        let mut view = MemView::new();
        for (id, card, status) in [("run-1", "card-1", "implementing"), ("run-2", "card-2", "completed")] {
            view.put(&Run::from_v1(&json!({"id": id, "card_id": card, "status": status, "project": "demo"})).unwrap());
        }
        session(&mut view, "sess-lead", "card-1", "open", false);
        session(&mut view, "sess-plan", "card-1", "open", true);
        session(&mut view, "sess-old", "card-1", "ended", false);
        session(&mut view, "sess-done", "card-2", "open", false);
        let events = end_open_sessions(&view);
        let ids: Vec<&str> = events.iter().map(|e| e.stream.as_str()).collect();
        assert_eq!(ids, ["session:sess-lead", "session:sess-plan"]);
        assert!(events.iter().all(|e| e.actor == crate::handback::ACTOR));
        view.apply_events(&events);
        let status = |id: &str| view.get_doc(&KIND, id).unwrap().doc["status"].clone();
        assert_eq!(status("sess-lead"), "ended");
        assert_eq!(view.get_doc(&KIND, "sess-lead").unwrap().doc["ended_reason"], REASON);
        assert_eq!(
            status("sess-done"),
            "open",
            "a finished card's session is not v1's business"
        );
        assert!(end_open_sessions(&view).is_empty(), "a second handback ends nothing");
    }

    // A run without a card is its own card: its lead session (recorded mid-repair) ends at handback as a card's does,
    // and v1 finishes the repair it holds as a job in a cold session.
    #[test]
    fn a_runs_own_lead_session_ends_at_handback_when_it_has_no_card() {
        let mut view = MemView::new();
        view.put(&Run::from_v1(&json!({"id": "run-9", "status": "implementing", "project": "demo"})).unwrap());
        session(&mut view, "lead-job-1", "run-9", "open", false);
        let events = end_open_sessions(&view);
        assert_eq!(
            events.iter().map(|e| e.stream.as_str()).collect::<Vec<_>>(),
            ["session:lead-job-1"]
        );
    }

    #[test]
    fn a_failed_or_blocked_run_that_v1_may_retry_has_its_session_ended_too() {
        let mut view = MemView::new();
        for (id, card, status) in [("run-f", "card-f", "failed"), ("run-b", "card-b", "blocked")] {
            view.put(&Run::from_v1(&json!({"id": id, "card_id": card, "status": status, "project": "demo"})).unwrap());
        }
        session(&mut view, "sess-f", "card-f", "open", false);
        session(&mut view, "sess-b", "card-b", "open", false);
        let mut ids: Vec<String> = end_open_sessions(&view).into_iter().map(|e| e.stream).collect();
        ids.sort();
        assert_eq!(ids, ["session:sess-b", "session:sess-f"]);
    }
}
