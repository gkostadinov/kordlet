//! The eval budgeter (`ARCHITECTURE.md` 7.4, 4.5, P7-09).
//!
//! Evaluation spends surplus only: capacity a subscription window would let expire unused at its reset, priced by
//! the account ledger's scarcity price (`kordlet_domain::sched::quota`). [`surplus`] answers the share an eval run may
//! use on an account now: the smallest surplus over the account's windows, never more than 30% of a window, and zero
//! on a window whose reading is unknown. Metered spend defaults to $0 ([`Budget::metered_usd`]); only the owner
//! raises it. A running eval yields the account the moment a production step waits for it ([`EvalRun::step`]).

use kordlet_domain::sched::quota::{BACKGROUND_CAP_PCT, Window, surplus_pct};
use serde_json::Value;

/// What an eval run may spend on one account.
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    pub account: String,
    /// Percent of the tightest window.
    pub pct: f64,
    /// The window that bounds it.
    pub window: Option<String>,
    /// Metered dollars; zero unless the owner allowed more.
    pub metered_usd: f64,
}

/// The eval budget of an account document at `now_s` (unix seconds). A metered account gets `metered_allowance_usd`
/// (zero by default) and no window share.
pub fn surplus(account: &Value, now_s: i64, metered_allowance_usd: f64) -> Budget {
    let id = account
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if account.get("cost_basis").and_then(Value::as_str) == Some("metered") {
        return Budget {
            account: id,
            pct: 0.0,
            window: None,
            metered_usd: metered_allowance_usd.max(0.0),
        };
    }
    let reserve = account.get("owner_reserve_pct").and_then(Value::as_f64).unwrap_or(15.0);
    let names: Vec<String> = account
        .get("windows")
        .and_then(Value::as_object)
        .map(|w| w.keys().cloned().collect())
        .unwrap_or_default();
    let mut best: Option<(f64, String)> = None;
    for name in names {
        let w = Window::of(account, &name);
        let s = surplus_pct(&w, reserve, now_s);
        if best.as_ref().is_none_or(|(b, _)| s < *b) {
            best = Some((s, name));
        }
    }
    let (pct, window) = best.map_or((0.0, None), |(p, n)| {
        let p = if p.is_finite() {
            p.clamp(0.0, BACKGROUND_CAP_PCT)
        } else {
            0.0
        };
        (p, Some(n))
    });
    Budget {
        account: id,
        pct,
        window,
        metered_usd: 0.0,
    }
}

/// What a running eval does next.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    Continue,
    /// Stop and give the account back: a production step waits, or the budget is spent.
    Yield(&'static str),
}

/// One eval run's spend against its budget.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalRun {
    pub budget: Budget,
    pub spent_pct: f64,
    pub spent_usd: f64,
}

impl EvalRun {
    pub fn new(budget: Budget) -> EvalRun {
        EvalRun {
            budget,
            spent_pct: 0.0,
            spent_usd: 0.0,
        }
    }

    /// Records one session's use and decides whether to go on. `production_waiting` is whether a production step is
    /// ready for the same account.
    pub fn step(&mut self, used_pct: f64, used_usd: f64, production_waiting: bool) -> Next {
        self.spent_pct += used_pct.max(0.0);
        self.spent_usd += used_usd.max(0.0);
        if production_waiting {
            return Next::Yield("a production step waits for this account");
        }
        // A metered account is bounded by dollars, a subscription by its window share.
        let metered = self.budget.window.is_none();
        let spent = if metered {
            self.spent_usd >= self.budget.metered_usd
        } else {
            self.spent_pct >= self.budget.pct || self.spent_usd > 0.0
        };
        if spent {
            return Next::Yield("the eval budget is spent");
        }
        Next::Continue
    }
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
    use super::*;
    use serde_json::json;

    fn account(used: f64, reset_in_s: i64, now: i64) -> Value {
        json!({"id": "max", "cost_basis": "subscription", "owner_reserve_pct": 15.0,
            "windows": {"five_hour": {"utilization_pct": used, "reset_at": now + reset_in_s, "reservations": {}}}})
    }

    #[test]
    fn evals_spend_surplus_only_and_yield_to_production() {
        let now = 1_800_000_000;
        // Ten minutes before a reset with 40% used: most of the free capacity would expire, capped at 30%.
        let b = surplus(&account(40.0, 600, now), now, 0.0);
        assert!(b.pct > 0.0 && b.pct <= 30.0, "{b:?}");
        // A fresh window has no surplus.
        assert_eq!(surplus(&account(40.0, 5 * 3600, now), now, 0.0).pct, 0.0);
        // An unknown reading has none either.
        let unknown = json!({"id": "x", "windows": {"five_hour": {"utilization_pct": null, "reset_at": null}}});
        assert_eq!(surplus(&unknown, now, 0.0).pct, 0.0);
        let metered = json!({"id": "api", "cost_basis": "metered"});
        assert_eq!(
            surplus(&metered, now, 0.0).metered_usd,
            0.0,
            "metered eval spend defaults to $0"
        );
        let mut run = EvalRun::new(b.clone());
        assert_eq!(run.step(1.0, 0.0, false), Next::Continue);
        assert_eq!(
            run.step(1.0, 0.0, true),
            Next::Yield("a production step waits for this account")
        );
        let mut greedy = EvalRun::new(b);
        assert_eq!(greedy.step(31.0, 0.0, false), Next::Yield("the eval budget is spent"));
        let mut paid = EvalRun::new(surplus(&metered, now, 0.0));
        assert_eq!(paid.step(0.0, 0.01, false), Next::Yield("the eval budget is spent"));
        let mut allowed = EvalRun::new(surplus(&metered, now, 5.0));
        assert_eq!(
            allowed.step(0.0, 1.0, false),
            Next::Continue,
            "the owner's allowance is usable"
        );
        assert_eq!(allowed.step(0.0, 4.0, false), Next::Yield("the eval budget is spent"));
    }
}
