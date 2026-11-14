//! Budget (flag `ActiveTimeBudget`, handback class degrade): with the flag the 72 h elapsed budget of a run counts
//! active time only, while v1 counts wall-clock time from `recovery_clock_at` (or the run's creation,
//! `recovery.py:267-270`) and would stop a long-lived run as `elapsed_budget_exhausted` at its next failure. The
//! handback therefore sets `recovery_clock_at` of every run that is not finished to the handback time ([`reset_clocks`]),
//! so the run gets a fresh 72 h under v1 and its failures stay retryable. The reset is journaled, so the mirror carries
//! it like any other field and rows need no rewrite. A finished run needs none: v1's owner retry sets the clock itself
//! (`controller.py:2433`).

use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::run;
use kordlet_domain::pipeline::v1_time;
use kordlet_domain::view::{View, fields_set};
use kordlet_types::{Flag, NewEvent, TsUs};
use serde_json::{Map as Fields, Value};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `budget` family of state.
pub struct Map;

/// The field changes that restart v1's elapsed-budget clock at `now` for every run that is not finished.
pub fn reset_clocks(view: &dyn View, now: TsUs) -> Vec<NewEvent> {
    view.nonterminal_runs()
        .iter()
        .filter(|r| !r.id().is_empty())
        .map(|r| {
            let mut set = Fields::new();
            set.insert("recovery_clock_at".into(), v1_time(now));
            let mut event = fields_set(run::KIND, r.id(), set, Vec::new());
            event.actor = crate::handback::ACTOR.to_string();
            event
        })
        .collect()
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::ActiveTimeBudget
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = (view, doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        reset_clocks(ctx.view, ctx.now)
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
    use kordlet_domain::entities::run::Run;
    use kordlet_domain::view::MemView;
    use kordlet_types::Flags;
    use serde_json::json;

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
    fn the_handback_restarts_the_clock_of_every_unfinished_run_and_leaves_finished_ones() {
        let mut view = MemView::new();
        let created = "2026-01-01T00:00:00+00:00";
        for (id, status) in [
            ("run-1", "implementing"),
            ("run-2", "parked"),
            ("run-3", "completed"),
            ("run-4", "failed"),
        ] {
            view.put(
                &Run::from_v1(
                    &json!({"id": id, "status": status, "project": "demo", "created_at": created,
                    "recovery_clock_at": 1_767_225_600.0}),
                )
                .unwrap(),
            );
        }
        let now = TsUs::from_secs(1_767_225_600 + 100 * 3600);
        let events = handback(&view, now);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.actor == crate::handback::ACTOR));
        view.apply_events(&events);
        let clock = |id: &str| view.run(id).unwrap().to_v1()["recovery_clock_at"].clone();
        assert_eq!(clock("run-1"), json!(1_767_225_600.0 + 100.0 * 3600.0));
        assert_eq!(clock("run-2"), json!(1_767_225_600.0 + 100.0 * 3600.0));
        assert_eq!(clock("run-3"), json!(1_767_225_600.0), "a finished run keeps its clock");
        assert_eq!(clock("run-4"), json!(1_767_225_600.0));
        let mut row = json!({"id": "run-1", "status": "implementing", "data": view.run("run-1").unwrap().to_v1()});
        let before = row.clone();
        Map.to_v1(&view, &mut row);
        assert_eq!(row, before, "rows carry the journaled clock as they are");
    }
}
