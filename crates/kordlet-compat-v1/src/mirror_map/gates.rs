//! Gates (flag `ParallelGates`, handback class degrade): gate steps are v1 test and review jobs already. A review
//! started beside its test carries `kordlet_domain::workflow::lead::PARALLEL_GATE` until its test succeeds and the test's
//! advance settles it (`kordlet_domain::pipeline::try_advance`): joined, it is rewritten as the review v1 would have
//! queued. v1 keeps the field it does not know, but would run an open parallel review differently: its `_workspace`
//! checks a review out at the newest successful test's head, and its `_advance` queues a review of its own when the
//! test succeeds, so the open one would run beside v1's and continue the run a second time.
//!
//! An open parallel review that has not started (queued or blocked) therefore reaches v1 cancelled ([`cancel`]): v1
//! runs the test, then its own review, in its sequence. The rendering is row-local, and the mirror applies every
//! mapping to every row on every build, the handback's included, whatever the flags: the rollback path turns the flag
//! off first and hands back after, and a review started while it was on is still open then. With the flag on,
//! [`Map::at_handback`] journals the same cancellations, so the journal agrees with the mirror. Handback refuses while
//! any attempt is open (`crate::handback`), so no parallel gate is running then; one that already finished was
//! continued or routed by the Rust controller, or is reviewed again by v1 after its test. A card held by the duplicate
//! check is `PlanDedupe`'s state and mapped by [`super::dedupe`].

use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::step::{self, Step};
use kordlet_domain::view::{View, fields_set};
use kordlet_domain::workflow::lead;
use kordlet_types::{Flag, IndexArg, NewEvent};
use serde_json::{Map as Fields, Value, json};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `gates` family of state.
pub struct Map;

/// Whether a v1 job dict is an open parallel review that has not started.
fn unstarted(job: &Fields<String, Value>) -> bool {
    lead::open_parallel_review(job) && matches!(job.get("status").and_then(Value::as_str), Some("queued" | "blocked"))
}

/// Renders a `jobs` row (`{id, run_id, status, data}`), or a bare job dict, of an open parallel review that has not
/// started as cancelled. Every other row is left as it is.
pub fn cancel(doc: &mut Value) {
    match doc.get("data").and_then(Value::as_object).map(unstarted) {
        Some(true) => {
            doc["data"]["status"] = json!("cancelled");
            if doc.get("status").is_some() {
                doc["status"] = json!("cancelled");
            }
        }
        Some(false) => {}
        None => {
            if doc.as_object().is_some_and(unstarted) {
                doc["status"] = json!("cancelled");
            }
        }
    }
}

/// The open parallel reviews that have not started, which v1 must not run as they are.
pub fn unjoined(view: &dyn View) -> Vec<String> {
    let blocked: Vec<Step> = view
        .query("step_status", &[IndexArg::from("blocked")])
        .into_iter()
        .filter_map(|d| Step::from_v1(&d.doc).ok())
        .collect();
    let mut out: Vec<String> = Vec::new();
    for s in view.queued_steps().into_iter().chain(blocked) {
        let open = s.to_v1().as_object().is_some_and(unstarted);
        if open && !out.iter().any(|id| id == s.id()) {
            out.push(s.id().to_string());
        }
    }
    out
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::ParallelGates
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = view;
        cancel(doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        unjoined(ctx.view)
            .into_iter()
            .map(|id| {
                let mut set = Fields::new();
                set.insert("status".into(), json!("cancelled"));
                let mut event = fields_set(step::KIND, &id, set, Vec::new());
                event.actor = crate::handback::ACTOR.to_string();
                event
            })
            .collect()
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
    use kordlet_domain::config::Config;
    use kordlet_domain::view::MemView;
    use kordlet_types::{Flags, TsUs};

    use super::*;

    struct Zero;

    impl kordlet_types::Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    fn handback(view: &MemView) -> Vec<NewEvent> {
        let (config, flags) = (Config::default(), Flags::none());
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view,
            now: TsUs::from_secs(1_767_225_600),
            config: &config,
            flags: &flags,
            prompts: &crate::shadow::NoPrompts,
            entropy: &mut entropy,
        };
        Map.at_handback(&mut ctx)
    }

    fn put(view: &mut MemView, doc: Value) {
        view.put(&Step::from_v1(&doc).unwrap());
    }

    #[test]
    fn gate_jobs_pass_through_and_a_held_card_is_left_to_the_dedupe_map() {
        let view = kordlet_domain::view::MemView::new();
        let mut job = json!({"id": "s2", "stage": "review", "status": "running", "data": {"stage": "review"}});
        let before = job.clone();
        Map.to_v1(&view, &mut job);
        assert_eq!(job, before);
        let mut card = json!({"id": "card-1", "data": {"lane": "held", "autopilot": true}});
        Map.to_v1(&view, &mut card);
        assert_eq!(card["data"]["lane"], "held");
        super::super::dedupe::Map.to_v1(&view, &mut card);
        assert_eq!(card["data"]["lane"], "backlog");
    }

    #[test]
    fn an_open_parallel_review_that_has_not_started_reaches_v1_cancelled_and_others_stay_v1_jobs() {
        let mut view = MemView::new();
        let gate = |test: &str| json!({"test_job_id": test, "head": "b".repeat(40), "bundle": null});
        let review = |id: &str, status: &str, gate: Value| json!({"id": id, "run_id": "r", "stage": "review", "status": status, "parallel_gate": gate});
        put(&mut view, review("v1", "queued", gate("t1")));
        put(&mut view, review("v2", "blocked", gate("t2")));
        put(&mut view, review("v3", "succeeded", gate("t1")));
        put(&mut view, review("v4", "queued", Value::Null));
        assert_eq!(unjoined(&view), ["v1", "v2"]);
        let events = handback(&view);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.actor == crate::handback::ACTOR));
        // The mirror's rendering of the rows, without any view: the open unstarted review only.
        let mut row =
            json!({"id": "v1", "run_id": "r", "status": "queued", "data": review("v1", "queued", gate("t1"))});
        Map.to_v1(&view, &mut row);
        assert_eq!(
            (row["status"].clone(), row["data"]["status"].clone()),
            (json!("cancelled"), json!("cancelled"))
        );
        for doc in [
            review("v3", "succeeded", gate("t1")),
            review("v4", "queued", Value::Null),
        ] {
            let mut row = json!({"id": doc["id"], "run_id": "r", "status": doc["status"], "data": doc});
            let before = row.clone();
            Map.to_v1(&view, &mut row);
            assert_eq!(row, before);
        }
    }
}
