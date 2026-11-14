//! Quota (flag `QuotaDispatch`, handback class degrade): a queued step that no worker offering its harness may take
//! for lack of headroom waits for the earliest window reset (`queued.quota`, `kordlet_domain::sched::quota`). That
//! wait is the scheduler's verdict, not a stored field, and v1 knows no accounts, so it would dispatch the step at once
//! and spend a retry on the quota failure. The handback therefore renders each quota wait as a queued job with a not
//! before time ([`waits`]): `recovery_not_before`, which v1's claim already honours (`controller.py:736`), set to the
//! earliest reset. After that time v1 dispatches the job as it would have. A step that some worker may take now, or
//! whose wait has no known reset, is left as v1 would have it. Accounts are v2 documents outside v1's tables and stay
//! in the journal.

use kordlet_domain::config::Config;
use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::step;
use kordlet_domain::sched::quota::{Admission, admit};
use kordlet_domain::view::{View, fields_set};
use kordlet_types::{Flag, NewEvent, TsUs};
use serde_json::{Map as Fields, Value, json};

use crate::mirror::MirrorMap;

/// The v1 job field a quota wait renders as.
pub const NOT_BEFORE: &str = "recovery_not_before";

/// Mirror mapping for the `quota` family of state.
pub struct Map;

/// The queued steps in a quota wait, each with the time (Unix seconds) v1 may dispatch it: every worker that offers
/// the step's harness defers it, and the earliest of their known resets is later than the job's own not-before time.
pub fn waits(view: &dyn View, config: &Config, now: TsUs) -> Vec<(String, i64)> {
    let workers = view.workers();
    let mut out = Vec::new();
    for s in view.queued_steps() {
        let doc = s.to_v1();
        let Some(harness) = doc.get("harness").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
            continue;
        };
        let offering: Vec<_> = workers
            .iter()
            .filter(|w| {
                w.to_v1()
                    .get("harnesses")
                    .and_then(Value::as_array)
                    .is_some_and(|hs| hs.iter().any(|h| h.as_str() == Some(harness)))
            })
            .collect();
        if offering.is_empty() {
            continue;
        }
        let mut earliest: Option<i64> = None;
        let mut deferred_all = true;
        for w in offering {
            match admit(view, &s, w, config, now) {
                Admission::Admit => {
                    deferred_all = false;
                    break;
                }
                Admission::Defer { until, .. } => {
                    if let Some(until) = until {
                        let secs = until.0.div_euclid(TsUs::SECOND);
                        earliest = Some(earliest.map_or(secs, |e| e.min(secs)));
                    }
                }
            }
        }
        let own = doc.get(NOT_BEFORE).and_then(Value::as_f64).unwrap_or(0.0);
        if let (true, Some(until)) = (deferred_all, earliest)
            && until as f64 > own
        {
            out.push((s.id().to_string(), until));
        }
    }
    out
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::QuotaDispatch
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = (view, doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        waits(ctx.view, ctx.config, ctx.now)
            .into_iter()
            .map(|(id, until)| {
                let mut set = Fields::new();
                set.insert(NOT_BEFORE.into(), json!(until as f64));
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
    use kordlet_domain::entities::account;
    use kordlet_domain::entities::step::Step;
    use kordlet_domain::entities::worker::Worker;
    use kordlet_domain::view::MemView;
    use kordlet_types::{EntityDoc, Flags};

    use super::*;

    struct Zero;

    impl kordlet_types::Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    const NOW: i64 = 1_767_225_600;

    fn handback(view: &MemView) -> Vec<NewEvent> {
        let (config, flags) = (Config::default(), Flags::none());
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view,
            now: TsUs::from_secs(NOW),
            config: &config,
            flags: &flags,
            prompts: &crate::shadow::NoPrompts,
            entropy: &mut entropy,
        };
        Map.at_handback(&mut ctx)
    }

    #[test]
    fn a_quota_wait_reaches_v1_as_a_queued_job_with_not_before_and_others_are_untouched() {
        let mut view = MemView::new();
        for (id, harnesses) in [("w1", json!(["claude"])), ("w2", json!(["claude", "codex"]))] {
            view.put(
                &Worker::from_v1(
                    &json!({"id": id, "machine": id, "harnesses": harnesses, "projects": ["demo"],
                    "capacity": 1}),
                )
                .unwrap(),
            );
        }
        let account = |id: &str, bindings: Value, used: f64, reset: i64| EntityDoc {
            kind: account::KIND,
            id: id.into(),
            rev: 1,
            status: None,
            doc: json!({"id": id, "harness": "claude", "owner_reserve_pct": 15.0, "bindings": bindings,
                "windows": {"five_hour": {"utilization_pct": used, "reset_at": reset, "reservations": {}}}}),
        };
        // Both claude workers are bound to accounts with no headroom; the second resets first.
        view.put_doc(account("max-1", json!(["w1"]), 95.0, NOW + 3600));
        view.put_doc(account("max-2", json!(["w2"]), 90.0, NOW + 1800));
        let job = |id: &str, harness: Option<&str>, stage: &str| {
            Step::from_v1(
                &json!({"id": id, "run_id": "run-1", "project": "demo", "stage": stage, "status": "queued",
                "harness": harness, "attempt": 0, "depends_on": []}),
            )
            .unwrap()
        };
        view.put(&job("job-claude", Some("claude"), "implement"));
        view.put(&job("job-codex", Some("codex"), "implement"));
        view.put(&job("job-test", None, "test"));
        let events = handback(&view);
        assert_eq!(events.len(), 1);
        view.apply_events(&events);
        let doc = |id: &str| view.step(id).unwrap().to_v1();
        assert_eq!(doc("job-claude")["status"], "queued");
        assert_eq!(doc("job-claude")[NOT_BEFORE], json!((NOW + 1800) as f64));
        assert!(doc("job-codex").get(NOT_BEFORE).is_none(), "no account for codex: v1");
        assert!(
            doc("job-test").get(NOT_BEFORE).is_none(),
            "a command stage spends no quota"
        );

        // A second handback finds the wait already rendered; headroom on one worker lifts the wait.
        assert!(handback(&view).is_empty());
        let mut freed = view.clone();
        freed.put_doc(account("max-2", json!(["w2"]), 10.0, NOW + 1800));
        assert!(waits(&freed, &Config::default(), TsUs::from_secs(NOW)).is_empty());
    }
}
