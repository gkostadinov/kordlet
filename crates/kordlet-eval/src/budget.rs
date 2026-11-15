//! The eval budgeter (`ARCHITECTURE.md` 7.4, 4.5, P7-09).
//!
//! Evaluation spends surplus only: capacity a subscription window would let expire unused at its reset, priced by
//! the account ledger's scarcity price (`kordlet_domain::sched::quota`). [`surplus`] answers the share an eval run may
//! use on an account now: the smallest surplus over the account's windows, never more than 30% of a window, and zero
//! on a window whose reading is unknown or whose reset has passed. Metered spend defaults to $0
//! ([`Budget::metered_usd`]); only the owner raises it. [`pick`] chooses the account of a provider with the most
//! surplus, passing over any account a production step waits for ([`production_waits`]).
//!
//! A running eval yields the account the moment a production step waits for it: [`EvalRun::step`] between sessions,
//! and [`Budgeted`] between the turns of one model session (the improver's), which ends the session with
//! [`YIELDED`] as soon as its probe sees a production step ready for the same account.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use kordlet_domain::sched::lanes::{Lane, lane_of};
use kordlet_domain::sched::quota::{BACKGROUND_CAP_PCT, Window, reserve_pct, surplus_pct};
use kordlet_exec::apiloop::engine::{Message, ModelTurn};
use serde_json::Value;

use crate::improver::ImproverModel;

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
        // A reading whose reset has passed says nothing about the new window: unknown, so no surplus.
        let w = Window::of(account, &name).at(now_s);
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

    /// Whether the run may start a session now: not while a production step waits for the account, and not on an
    /// empty budget (no surplus, or a metered account the owner allowed no dollars on).
    pub fn may_start(&self, production_waiting: bool) -> Next {
        if production_waiting {
            return Next::Yield(PRODUCTION_WAITS);
        }
        let left = if self.budget.window.is_none() {
            self.budget.metered_usd - self.spent_usd
        } else {
            self.budget.pct - self.spent_pct
        };
        if left > 0.0 { Next::Continue } else { Next::Yield(SPENT) }
    }

    /// Records one session's use and decides whether to go on. `production_waiting` is whether a production step is
    /// ready for the same account. `used_usd` is what counts toward the dollar caps
    /// (`kordlet_domain::sched::quota::cost_toward_caps`): zero on a subscription, so any dollar a subscription
    /// session does charge (overage) ends the run.
    pub fn step(&mut self, used_pct: f64, used_usd: f64, production_waiting: bool) -> Next {
        self.spent_pct += used_pct.max(0.0);
        self.spent_usd += used_usd.max(0.0);
        if production_waiting {
            return Next::Yield(PRODUCTION_WAITS);
        }
        // A metered account is bounded by dollars, a subscription by its window share.
        let metered = self.budget.window.is_none();
        let spent = if metered {
            self.spent_usd >= self.budget.metered_usd
        } else {
            self.spent_pct >= self.budget.pct || self.spent_usd > 0.0
        };
        if spent {
            return Next::Yield(SPENT);
        }
        Next::Continue
    }
}

/// Why a run yields to production.
pub const PRODUCTION_WAITS: &str = "a production step waits for this account";
/// Why a run stops on its budget.
pub const SPENT: &str = "the eval budget is spent";
/// The model error a [`Budgeted`] session ends with when it yields.
pub const YIELDED: &str = "yielded: a production step waits for this account";

fn text<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Whether `step` is production work waiting for `account`: queued or parked on quota, of the account's harness,
/// spending model quota, in any lane but background (evals are background work themselves).
pub fn production_waits(account: &Value, step: &Value) -> bool {
    let harness = text(account, "harness");
    !harness.is_empty()
        && matches!(text(step, "status"), "queued" | "parked")
        && text(step, "harness") == harness
        && reserve_pct(step) > 0.0
        && lane_of(step) != Lane::Background
}

/// Whether an account document belongs to `provider`: its `provider`, or its `harness` where it names none.
pub fn of_provider(account: &Value, provider: &str) -> bool {
    let p = text(account, "provider");
    !provider.is_empty() && (p == provider || (p.is_empty() && text(account, "harness") == provider))
}

/// The budget an eval run on `provider` gets now: the account of that provider with the most to spend, passing over
/// any a production step waits for. `Err` says in plain words why there is none; evals spend surplus only, so an
/// unknown account, a waiting production step and no surplus all mean no eval session now.
pub fn pick<'a>(
    accounts: impl IntoIterator<Item = &'a Value>,
    steps: &[&Value],
    provider: &str,
    now_s: i64,
    metered_allowance_usd: f64,
) -> Result<Budget, String> {
    let mine: Vec<&Value> = accounts.into_iter().filter(|a| of_provider(a, provider)).collect();
    if mine.is_empty() {
        return Err(format!(
            "no account of {provider} is known, and evals spend only an account's surplus"
        ));
    }
    let free: Vec<&Value> = mine
        .into_iter()
        .filter(|a| !steps.iter().any(|s| production_waits(a, s)))
        .collect();
    if free.is_empty() {
        return Err(format!("a production step waits for every account of {provider}"));
    }
    let worth = |b: &Budget| if b.window.is_none() { b.metered_usd } else { b.pct };
    free.into_iter()
        .map(|a| surplus(a, now_s, metered_allowance_usd))
        .filter(|b| worth(b) > 0.0)
        .max_by(|a, b| worth(a).total_cmp(&worth(b)).then_with(|| b.account.cmp(&a.account)))
        .ok_or_else(|| format!("no surplus on any account of {provider} now"))
}

/// A model session that yields its account: before every turn it asks `waiting` whether a production step is ready
/// for the same account, and once one is it ends the session with the model error [`YIELDED`].
pub struct Budgeted<'a> {
    inner: &'a dyn ImproverModel,
    waiting: Mutex<Box<dyn FnMut() -> bool + Send + 'a>>,
    yielded: AtomicBool,
}

impl<'a> Budgeted<'a> {
    pub fn new(inner: &'a dyn ImproverModel, waiting: impl FnMut() -> bool + Send + 'a) -> Budgeted<'a> {
        Budgeted {
            inner,
            waiting: Mutex::new(Box::new(waiting)),
            yielded: AtomicBool::new(false),
        }
    }

    /// Whether the session gave its account back to production.
    pub fn yielded(&self) -> bool {
        self.yielded.load(Ordering::SeqCst)
    }
}

impl ImproverModel for Budgeted<'_> {
    fn id(&self) -> String {
        self.inner.id()
    }

    fn turn(&self, system: &str, messages: &[Message], tools: &[(&'static str, Value)]) -> Result<ModelTurn, String> {
        // A probe that cannot answer (poisoned) cannot say the account is free: yield.
        let waits = self.yielded() || self.waiting.lock().map_or(true, |mut probe| (*probe)());
        if waits {
            self.yielded.store(true, Ordering::SeqCst);
            return Err(YIELDED.to_string());
        }
        self.inner.turn(system, messages, tools)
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
        // A reading whose reset has passed is unknown again: no surplus from a stale window.
        assert_eq!(surplus(&account(40.0, -60, now), now, 0.0).pct, 0.0);
        assert_eq!(
            EvalRun::new(surplus(&metered, now, 0.0)).may_start(false),
            Next::Yield(SPENT)
        );
        assert_eq!(
            EvalRun::new(surplus(&account(40.0, 600, now), now, 0.0)).may_start(true),
            Next::Yield(PRODUCTION_WAITS)
        );
    }

    fn lab(id: &str, used: f64, now: i64) -> Value {
        json!({"id": id, "provider": "anthropic", "harness": "claude", "cost_basis": "subscription",
            "owner_reserve_pct": 15.0,
            "windows": {"five_hour": {"utilization_pct": used, "reset_at": now + 600, "reservations": {}}}})
    }

    #[test]
    fn pick_takes_the_account_with_most_surplus_and_passes_over_one_production_waits_for() {
        let now = 1_800_000_000;
        let accounts = [lab("a", 60.0, now), lab("b", 20.0, now)];
        assert_eq!(pick(&accounts, &[], "anthropic", now, 0.0).unwrap().account, "b");
        // A queued implement step of the same harness waits for every claude account.
        let queued = json!({"status": "queued", "harness": "claude", "stage": "implement"});
        let err = pick(&accounts, &[&queued], "anthropic", now, 0.0).unwrap_err();
        assert!(err.contains("a production step waits"), "{err}");
        // Background work, a step of another harness, and a running step do not count.
        for s in [
            json!({"status": "queued", "harness": "claude", "stage": "implement",
                "requirements": {"lane": "background"}}),
            json!({"status": "queued", "harness": "codex", "stage": "implement"}),
            json!({"status": "running", "harness": "claude", "stage": "implement"}),
            json!({"status": "queued", "harness": "claude", "stage": "test"}),
        ] {
            assert!(!production_waits(&accounts[0], &s), "{s}");
        }
        let parked = json!({"status": "parked", "harness": "claude", "stage": "plan"});
        assert!(
            production_waits(&accounts[1], &parked),
            "a step parked on quota waits too"
        );
        assert!(
            pick(&accounts, &[], "openai", now, 0.0)
                .unwrap_err()
                .contains("no account of openai")
        );
        let full = [lab("c", 90.0, now)];
        assert!(
            pick(&full, &[], "anthropic", now, 0.0)
                .unwrap_err()
                .contains("no surplus")
        );
    }

    struct Talky;

    impl ImproverModel for Talky {
        fn id(&self) -> String {
            "fake/talky".into()
        }
        fn turn(&self, _: &str, _: &[Message], _: &[(&'static str, Value)]) -> Result<ModelTurn, String> {
            Ok(ModelTurn {
                text: "thinking".into(),
                tool_calls: Vec::new(),
                truncated: false,
            })
        }
    }

    #[test]
    fn an_eval_session_yields_the_account_when_a_production_step_becomes_ready() {
        let account = lab("a", 20.0, 1_800_000_000);
        let steps = std::sync::Mutex::new(Vec::<Value>::new());
        let model = Talky;
        let budgeted = Budgeted::new(&model, || {
            steps.lock().unwrap().iter().any(|s| production_waits(&account, s))
        });
        assert!(budgeted.turn("s", &[], &[]).is_ok());
        assert!(budgeted.turn("s", &[], &[]).is_ok());
        // A production step of the same account becomes ready between two turns: the next turn yields.
        steps
            .lock()
            .unwrap()
            .push(json!({"status": "queued", "harness": "claude", "stage": "review"}));
        assert_eq!(budgeted.turn("s", &[], &[]), Err(YIELDED.to_string()));
        assert!(budgeted.yielded());
        // Once yielded it stays yielded, even if the step was dispatched meanwhile.
        steps.lock().unwrap().clear();
        assert_eq!(budgeted.turn("s", &[], &[]), Err(YIELDED.to_string()));
        assert_eq!(budgeted.id(), "fake/talky");
    }
}
