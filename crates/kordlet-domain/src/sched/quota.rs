//! Quota admission of a dispatch: the account ledger (`ARCHITECTURE.md` 4.5, P5-02). Flag `QuotaDispatch`.
//!
//! A step is dispatched to a worker only when one of the worker's accounts for the step's provider has headroom on
//! every window: `used + reservations + reserve(step) <= 100 - safety margin - owner reserve`. The owner reserve
//! (15% by default on subscriptions) is never spent by Kordlet. A window whose reading is unknown stays unknown: it
//! admits under a concurrency ceiling of 2 attempts and learns from the first rejection. The background lane may
//! spend only surplus, capacity that would expire unused at the reset, and never more than 30% of a window. A step
//! with no headroom anywhere waits (`queued.quota`) until the earliest reset; no retry budget is spent. With no
//! account defined for the step's provider (the flag off, or none configured) every dispatch is admitted, as v1.

use std::collections::BTreeMap;

use kordlet_types::{IndexArg, TsUs};
use serde_json::Value;

use crate::config::Config;
use crate::entities::account::HARNESS_INDEX;
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::view::View;

/// Percent of every window kept free for estimation error.
pub const SAFETY_MARGIN_PCT: f64 = 5.0;
/// Concurrent attempts admitted on a window whose reading is unknown.
pub const UNKNOWN_CONCURRENCY: usize = 2;
/// The most of a window the background lane may spend.
pub const BACKGROUND_CAP_PCT: f64 = 30.0;

/// Whether a step may be dispatched to a worker now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Admit,
    Defer { until: Option<TsUs>, reason: String },
}

/// One window of an account as the ledger sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub name: String,
    pub utilization_pct: Option<f64>,
    /// Unix seconds.
    pub reset_at: Option<i64>,
    pub reservations: BTreeMap<String, f64>,
}

impl Window {
    /// The window `name` of an account document.
    pub fn of(doc: &Value, name: &str) -> Window {
        let w = doc
            .get("windows")
            .and_then(|w| w.get(name))
            .cloned()
            .unwrap_or(Value::Null);
        Window {
            name: name.to_string(),
            utilization_pct: w.get("utilization_pct").and_then(Value::as_f64),
            reset_at: w.get("reset_at").and_then(Value::as_i64),
            reservations: w
                .get("reservations")
                .and_then(Value::as_object)
                .map(|r| r.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect())
                .unwrap_or_default(),
        }
    }

    fn reserved(&self) -> f64 {
        self.reservations.values().sum()
    }
}

/// The length of a window, in seconds, by name.
pub fn window_len_s(name: &str) -> i64 {
    match name {
        "five_hour" => 5 * 3600,
        "seven_day" => 7 * 86_400,
        "rpm" | "tpm" => 60,
        _ => 86_400,
    }
}

/// The price of capacity on a window: 1 when the reset is a full window away, falling toward 0 as the reset nears
/// with capacity left (that capacity is surplus); 1 when the reading or the reset is unknown.
pub fn scarcity_price(w: &Window, now_s: i64) -> f64 {
    let (Some(used), Some(reset)) = (w.utilization_pct, w.reset_at) else {
        return 1.0;
    };
    if used >= 100.0 {
        return 1.0;
    }
    let left = (reset - now_s).clamp(0, window_len_s(&w.name)) as f64;
    left / window_len_s(&w.name) as f64
}

/// Capacity that would expire unused at the reset, in percent, capped at [`BACKGROUND_CAP_PCT`]: what the background
/// lane may spend.
pub fn surplus_pct(w: &Window, owner_reserve_pct: f64, now_s: i64) -> f64 {
    let Some(used) = w.utilization_pct else {
        return 0.0;
    };
    let free = (100.0 - SAFETY_MARGIN_PCT - owner_reserve_pct - used - w.reserved()).max(0.0);
    (free * (1.0 - scarcity_price(w, now_s))).min(BACKGROUND_CAP_PCT)
}

/// The ledger's rule for one window.
pub fn admit_window(
    w: &Window,
    owner_reserve_pct: f64,
    reserve_pct: f64,
    background: bool,
    now_s: i64,
) -> Result<(), String> {
    match w.utilization_pct {
        None => {
            if w.reservations.len() < UNKNOWN_CONCURRENCY {
                Ok(())
            } else {
                Err(format!(
                    "{} headroom is unknown and {UNKNOWN_CONCURRENCY} attempts already run on it",
                    w.name
                ))
            }
        }
        Some(used) => {
            if background {
                let surplus = surplus_pct(w, owner_reserve_pct, now_s);
                return if reserve_pct <= surplus {
                    Ok(())
                } else {
                    Err(format!("{} has {surplus:.0}% surplus for background work", w.name))
                };
            }
            let room = 100.0 - SAFETY_MARGIN_PCT - owner_reserve_pct;
            if used + w.reserved() + reserve_pct <= room {
                Ok(())
            } else {
                Err(format!(
                    "{} is at {used:.0}% with {:.0}% reserved",
                    w.name,
                    w.reserved()
                ))
            }
        }
    }
}

/// What a step is expected to use of a window, in percent: the 75th percentile of (project, work type, model) once
/// the history has it; until then by stage. A command stage runs no model.
pub fn reserve_pct(step: &Value) -> f64 {
    match step.get("stage").and_then(Value::as_str).unwrap_or("") {
        "test" | "deploy" | "merge" => 0.0,
        "plan" | "answer" => 2.0,
        "review" => 3.0,
        _ => 5.0,
    }
}

/// The ledger's answer for dispatching `step` to `worker` now.
pub fn admit(view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> Admission {
    let _ = config;
    let doc = step.to_v1();
    let harness = doc.get("harness").and_then(Value::as_str).unwrap_or("");
    let worker_id = worker
        .to_v1()
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let accounts: Vec<Value> = view
        .query(HARNESS_INDEX, &[IndexArg::from(harness)])
        .into_iter()
        .map(|d| d.doc)
        .filter(|a| {
            a.get("bindings")
                .and_then(Value::as_array)
                .is_some_and(|b| b.iter().any(|x| x.as_str() == Some(worker_id.as_str())))
        })
        .collect();
    if accounts.is_empty() {
        return Admission::Admit;
    }
    let now_s = now.0.div_euclid(TsUs::SECOND);
    let background = crate::sched::lanes::lane_of(&doc) == crate::sched::lanes::Lane::Background;
    let reserve = reserve_pct(&doc);
    let mut reasons = Vec::new();
    let mut earliest: Option<i64> = None;
    for account in &accounts {
        let owner_reserve = account.get("owner_reserve_pct").and_then(Value::as_f64).unwrap_or(0.0);
        let windows: Vec<String> = account
            .get("windows")
            .and_then(Value::as_object)
            .map(|w| w.keys().cloned().collect())
            .unwrap_or_default();
        let refused: Vec<(String, Option<i64>)> = windows
            .iter()
            .map(|name| Window::of(account, name))
            .filter_map(|w| {
                admit_window(&w, owner_reserve, reserve, background, now_s)
                    .err()
                    .map(|why| (why, w.reset_at))
            })
            .collect();
        if refused.is_empty() {
            return Admission::Admit;
        }
        for (why, reset) in refused {
            reasons.push(why);
            if let Some(r) = reset.filter(|r| *r > now_s) {
                earliest = Some(earliest.map_or(r, |e| e.min(r)));
            }
        }
    }
    Admission::Defer {
        until: earliest.map(TsUs::from_secs),
        reason: reasons.join("; "),
    }
}

#[cfg(test)]
mod tests {
    use kordlet_types::{EntityDoc, EntityKind, IdemReceipt, IndexArg, LeaseState};

    use super::*;
    use crate::entities::card::Card;
    use crate::entities::message::Message;
    use crate::entities::node::Node;
    use crate::entities::project::Project;
    use crate::entities::run::Run;

    struct EmptyView;

    impl View for EmptyView {
        fn run(&self, _: &str) -> Option<Run> {
            None
        }
        fn step(&self, _: &str) -> Option<Step> {
            None
        }
        fn steps_of_run(&self, _: &str) -> Vec<Step> {
            Vec::new()
        }
        fn card(&self, _: &str) -> Option<Card> {
            None
        }
        fn worker(&self, _: &str) -> Option<Worker> {
            None
        }
        fn workers(&self) -> Vec<Worker> {
            Vec::new()
        }
        fn node(&self, _: &str) -> Option<Node> {
            None
        }
        fn project(&self, _: &str) -> Option<Project> {
            None
        }
        fn setting(&self, _: &str) -> Option<serde_json::Value> {
            None
        }
        fn queued_steps(&self) -> Vec<Step> {
            Vec::new()
        }
        fn running_steps(&self) -> Vec<Step> {
            Vec::new()
        }
        fn nonterminal_runs(&self) -> Vec<Run> {
            Vec::new()
        }
        fn messages_of_run(&self, _: &str) -> Vec<Message> {
            Vec::new()
        }
        fn idem(&self, _: &str, _: &str) -> Option<IdemReceipt> {
            None
        }
        fn entity(&self, _: EntityKind, _: &str) -> Option<serde_json::Value> {
            None
        }
        fn query(&self, _: &str, _: &[IndexArg]) -> Vec<EntityDoc> {
            Vec::new()
        }
        fn lease(&self, _: &str) -> Option<LeaseState> {
            None
        }
        fn worker_seen(&self, _: &str) -> Option<TsUs> {
            None
        }
        fn volatile(&self, _: EntityKind, _: &str, _: &str) -> Option<serde_json::Value> {
            None
        }
    }

    #[test]
    fn admits_every_dispatch_until_the_quota_ledger_exists() {
        let admission = admit(
            &EmptyView,
            &Step::default(),
            &Worker::default(),
            &Config::default(),
            TsUs(0),
        );
        assert_eq!(admission, Admission::Admit);
    }

    fn window(used: Option<f64>, reset: Option<i64>, reservations: &[(&str, f64)]) -> Window {
        Window {
            name: "five_hour".into(),
            utilization_pct: used,
            reset_at: reset,
            reservations: reservations.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    #[test]
    fn the_owner_reserve_is_never_spent_and_unknown_stays_unknown() {
        // 15% owner reserve, 5% margin: 80% is Kordlet's.
        assert!(admit_window(&window(Some(70.0), None, &[("a", 5.0)]), 15.0, 5.0, false, 0).is_ok());
        assert!(admit_window(&window(Some(71.0), None, &[("a", 5.0)]), 15.0, 5.0, false, 0).is_err());
        // Unknown: two attempts, not three.
        assert!(admit_window(&window(None, None, &[("a", 5.0)]), 15.0, 5.0, false, 0).is_ok());
        assert!(admit_window(&window(None, None, &[("a", 5.0), ("b", 5.0)]), 15.0, 5.0, false, 0).is_err());
    }

    #[test]
    fn background_work_spends_only_surplus_capped_at_thirty_percent() {
        let now = 1_000_000;
        // Reset a full window away: no surplus yet.
        let fresh = window(Some(10.0), Some(now + window_len_s("five_hour")), &[]);
        assert_eq!(surplus_pct(&fresh, 15.0, now), 0.0);
        assert!(admit_window(&fresh, 15.0, 5.0, true, now).is_err());
        // Reset a minute away with 70% free: surplus, capped at 30.
        let ending = window(Some(10.0), Some(now + 60), &[]);
        let surplus = surplus_pct(&ending, 15.0, now);
        assert!(surplus > 29.0 && surplus <= BACKGROUND_CAP_PCT, "{surplus}");
        assert!(admit_window(&ending, 15.0, 5.0, true, now).is_ok());
        assert!(scarcity_price(&ending, now) < 0.01);
    }

    #[test]
    fn a_step_with_no_headroom_waits_for_the_earliest_reset_and_one_without_accounts_runs() {
        use crate::sched::eligible::fixture;
        let now = fixture::now();
        let reset = fixture::NOW + 1800;
        let mut view = fixture::view(&serde_json::json!({"workers": [fixture::worker("w1", &["claude"])]}));
        let step = fixture::step(&fixture::job("s1", "implement", Some("claude")));
        let worker = view.worker("w1").unwrap();
        assert_eq!(
            admit(&view, &step, &worker, &Config::default(), now),
            Admission::Admit,
            "no account: v1"
        );
        view.put_doc(kordlet_types::EntityDoc {
            kind: crate::entities::account::KIND,
            id: "max".into(),
            rev: 1,
            status: None,
            doc: serde_json::json!({"id": "max", "harness": "claude", "owner_reserve_pct": 15.0, "bindings": ["w1"],
                "windows": {"five_hour": {"utilization_pct": 79.0, "reset_at": reset, "reservations": {}}}}),
        });
        match admit(&view, &step, &worker, &Config::default(), now) {
            Admission::Defer { until, reason } => {
                assert_eq!(until, Some(TsUs::from_secs(reset)));
                assert!(reason.contains("five_hour is at 79%"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        // A step on another worker the account is not bound to is not this account's business.
        let other = fixture::worker("w2", &["claude"]);
        let other = crate::entities::worker::Worker::from_v1(&other).unwrap();
        assert_eq!(admit(&view, &step, &other, &Config::default(), now), Admission::Admit);
    }
}
