//! Gates (flag `ParallelGates`, handback class degrade): gate steps are v1 test and review jobs already. A review
//! started beside its test (`kordlet_domain::workflow::lead::PARALLEL_GATE`) is a v1 review job too, and v1 keeps the
//! field it does not know, but v1 would run it differently: its `_workspace` checks a review out at the newest
//! successful test's head, and its `_advance` queues a review of its own when the test succeeds. A parallel review that
//! has not started while its test has not succeeded is therefore cancelled at handback ([`unjoined`]): v1 runs the
//! test, then its own review, in its sequence. A parallel review whose test already succeeded stays queued, and v1
//! reviews the tested head and continues from it, as it would have. Handback refuses while any attempt is open
//! (`crate::handback`), so no parallel gate is running then; a parallel review that already finished was continued or
//! routed by the Rust controller, or v1 reviews again after its test. A card held by the duplicate check is
//! `PlanDedupe`'s state and mapped by [`super::dedupe`].

use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::step::{self, Step};
use kordlet_domain::view::{View, fields_set};
use kordlet_domain::workflow::lead;
use kordlet_types::{Flag, IndexArg, NewEvent};
use serde_json::{Map as Fields, Value, json};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `gates` family of state.
pub struct Map;

/// The parallel reviews v1 must not run as they are: queued or blocked, with their test not (yet) succeeded.
pub fn unjoined(view: &dyn View) -> Vec<String> {
    let blocked: Vec<Step> = view
        .query("step_status", &[IndexArg::from("blocked")])
        .into_iter()
        .filter_map(|d| Step::from_v1(&d.doc).ok())
        .collect();
    let mut out = Vec::new();
    for s in view.queued_steps().into_iter().chain(blocked) {
        if s.stage() != "review" {
            continue;
        }
        let doc = s.to_v1();
        let Some(gate) = doc.as_object().and_then(lead::parallel_gate) else {
            continue;
        };
        let tested = view
            .step(lead::joined_test(gate))
            .is_some_and(|t| t.status() == Some(step::StepStatus::Succeeded));
        if !tested && !out.iter().any(|id| id == s.id()) {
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
        let _ = (view, doc);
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
    fn an_unstarted_parallel_review_before_its_test_succeeded_is_cancelled_and_others_stay_v1_jobs() {
        let mut view = MemView::new();
        let gate = |test: &str| json!({"test_job_id": test, "head": "b".repeat(40), "bundle": null});
        for (id, status) in [("t1", "running"), ("t2", "succeeded"), ("t3", "queued")] {
            put(
                &mut view,
                json!({"id": id, "run_id": "r", "stage": "test", "status": status}),
            );
        }
        put(
            &mut view,
            json!({"id": "v1", "run_id": "r", "stage": "review", "status": "queued", "parallel_gate": gate("t1")}),
        );
        put(
            &mut view,
            json!({"id": "v2", "run_id": "r", "stage": "review", "status": "queued", "parallel_gate": gate("t2")}),
        );
        put(
            &mut view,
            json!({"id": "v3", "run_id": "r", "stage": "review", "status": "blocked", "parallel_gate": gate("t3")}),
        );
        put(
            &mut view,
            json!({"id": "v4", "run_id": "r", "stage": "review", "status": "succeeded", "parallel_gate": gate("t1")}),
        );
        put(
            &mut view,
            json!({"id": "v5", "run_id": "r", "stage": "review", "status": "queued"}),
        );
        assert_eq!(unjoined(&view), ["v1", "v3"]);
        let events = handback(&view);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.actor == crate::handback::ACTOR));
    }
}
