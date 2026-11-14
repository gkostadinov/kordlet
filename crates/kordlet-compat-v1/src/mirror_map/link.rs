//! Link (flag `LinkV2`, handback class exact with a precondition): the attempts a Rust worker holds over link v2 are
//! ordinary v1 jobs (`running`, its `worker_id`, a lease token, a `lease_until`), so rows pass through unchanged and
//! v1's heartbeat renews each with its own `job_id` and `lease_token` once the worker switched protocol at handback.
//! The precondition is held by the handback, which refuses while an attempt is `disconnected` or `suspended`
//! (`crate::handback`).
//!
//! What v1 cannot know is that such a worker must drain: v1 hands a worker new work while it runs fewer jobs than its
//! `capacity` (`controller.py:545`). The handback therefore sets `capacity` to 1 for every worker that spoke link v2
//! (it has a recorded beat, [`LINK`]) and has another capacity ([`capacity_one`]). A worker that holds several
//! attempts then takes no new work from v1 until all but one have finished and runs with capacity 1 from there, as
//! the Rust worker does on the v1 protocol. A Python worker never beats on link v2 and keeps its row exactly.

use kordlet_domain::command::link::LINK;
use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::worker;
use kordlet_domain::view::{View, fields_set};
use kordlet_types::{Flag, NewEvent};
use serde_json::{Map as Fields, Value, json};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `link` family of state.
pub struct Map;

/// The field changes that put every link v2 worker at capacity 1.
pub fn capacity_one(view: &dyn View) -> Vec<NewEvent> {
    view.workers()
        .iter()
        .filter(|w| !w.id().is_empty() && view.volatile(LINK, w.id(), "beat").is_some())
        .filter(|w| w.to_v1().get("capacity") != Some(&json!(1)))
        .map(|w| {
            let mut set = Fields::new();
            set.insert("capacity".into(), json!(1));
            let mut event = fields_set(worker::KIND, w.id(), set, Vec::new());
            event.actor = crate::handback::ACTOR.to_string();
            event
        })
        .collect()
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::LinkV2
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = (view, doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        capacity_one(ctx.view)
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
    use kordlet_domain::entities::step::Step;
    use kordlet_domain::entities::worker::Worker;
    use kordlet_domain::view::MemView;
    use kordlet_types::{Flags, TsUs};

    use super::*;

    struct Zero;

    impl kordlet_types::Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    fn handback(view: &MemView, now: TsUs) -> Vec<NewEvent> {
        let (config, flags) = (Config::default(), Flags::none());
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view,
            now,
            config: &config,
            flags: &flags,
            prompts: &crate::shadow::NoPrompts,
            entropy: &mut entropy,
        };
        Map.at_handback(&mut ctx)
    }

    #[test]
    fn a_link_v2_worker_drains_at_capacity_one_and_its_attempts_stay_v1_jobs() {
        let mut view = MemView::new();
        let worker = |id: &str, capacity: i64| {
            Worker::from_v1(
                &json!({"id": id, "machine": id, "harnesses": ["claude"], "projects": ["demo"],
                "capacity": capacity}),
            )
            .unwrap()
        };
        view.put(&worker("rust-1", 4));
        view.put(&worker("rust-2", 1));
        view.put(&worker("python-1", 2));
        for w in ["rust-1", "rust-2"] {
            view.volatile.insert(
                (LINK.as_str().into(), w.into(), "beat".into()),
                json!({"boot": 1, "sequence": 9, "at": 0}),
            );
        }
        for i in 1..=3 {
            view.put(
                &Step::from_v1(
                    &json!({"id": format!("job-{i}"), "run_id": "run-1", "stage": "implement",
                    "status": "running", "worker_id": "rust-1", "attempt": 1, "lease_token_sha256": "ab"}),
                )
                .unwrap(),
            );
        }
        let events = handback(&view, TsUs(0));
        assert_eq!(events.len(), 1, "only the link v2 worker with another capacity changes");
        view.apply_events(&events);
        let capacity = |id: &str| view.worker(id).unwrap().to_v1()["capacity"].clone();
        assert_eq!(capacity("rust-1"), json!(1));
        assert_eq!(capacity("rust-2"), json!(1));
        assert_eq!(capacity("python-1"), json!(2), "a Python worker keeps its row");
        // The held attempts reach v1 as they are: running jobs of that worker.
        let mut row = json!({"id": "job-1", "run_id": "run-1", "status": "running",
            "data": view.step("job-1").unwrap().to_v1()});
        let before = row.clone();
        Map.to_v1(&view, &mut row);
        assert_eq!(row, before);
    }
}
