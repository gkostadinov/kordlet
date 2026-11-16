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
//!
//! Every model session of the eval role runs under an [`EvalRun`] of its [`Budget`] ([`Budgeted`]): before each turn
//! it counts what the session spent so far and ends it with [`BUDGET_STOP`] once that, with the next turn's input,
//! reaches the budget: the account's surplus share (at most 30% of the window) on a subscription, the owner's dollar
//! allowance per session on a metered account (never used at an allowance of zero). What a turn spent is what the
//! model reports ([`crate::improver::Usage`]) or the turn's size ([`estimate_tokens`], priced pessimistically by
//! [`EST_WINDOW_PCT_PER_MTOK`], [`EST_USD_PER_MTOK_IN`] and [`EST_USD_PER_MTOK_OUT`]), whichever is more; a turn
//! that failed counts its size only, since the model's last report may be an earlier turn's. On a subscription a newer utilization reading of the budget's window, read from the
//! journal between turns, counts instead when it shows more spent than the estimate. Between sessions,
//! [`WindowSpend`] carries what earlier sessions in the same window spent until the window's readings show it.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use kordlet_domain::sched::lanes::{Lane, lane_of};
use kordlet_domain::sched::quota::{BACKGROUND_CAP_PCT, Window, reserve_pct, surplus_pct};
use kordlet_exec::apiloop::engine::{Message, ModelTurn};
use serde_json::Value;

use crate::improver::{ImproverModel, Usage};

/// What a candidate replay costs the eval budget, by where it runs (`crate::role::ReplayRoute`).
///
/// A replay on a custody-leased key is metered: the gate pass reserves its worst case in the role's metered ledger
/// before it is queued and settles it at what the custody process settled, within `metered_eval_usd` per window. A
/// replay on an allowlisted worker's own Codex login is subscription surplus, treated as the improver's model calls on
/// the login are: it takes no account's window share (the login reports no window reading the budget could read, and
/// unknown stays unknown here), it never touches the metered ledger, and no dollar is charged for it; what bounds it is
/// the owner's caps for model calls (per hour and day, counted per session, `max_concurrent`) and the backoff after a
/// usage limit, which the controller enforces when it is queued and offered (`kordlet_domain::model_call`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayCost {
    Metered,
    Subscription,
}

impl ReplayCost {
    /// Whether the replay reserves and settles in the metered ledger.
    pub fn metered(self) -> bool {
        self == ReplayCost::Metered
    }
}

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
    /// When the bounding window resets (unix seconds), as read.
    pub reset_at: Option<i64>,
    /// The bounding window's utilization reading the budget was computed from.
    pub window_pct: Option<f64>,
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
            metered_usd: if metered_allowance_usd.is_finite() {
                metered_allowance_usd.max(0.0)
            } else {
                0.0
            },
            reset_at: None,
            window_pct: None,
        };
    }
    let reserve = account.get("owner_reserve_pct").and_then(Value::as_f64).unwrap_or(15.0);
    let names: Vec<String> = account
        .get("windows")
        .and_then(Value::as_object)
        .map(|w| w.keys().cloned().collect())
        .unwrap_or_default();
    let mut best: Option<(f64, Window)> = None;
    for name in names {
        // A reading whose reset has passed says nothing about the new window: unknown, so no surplus.
        let w = Window::of(account, &name).at(now_s);
        let s = surplus_pct(&w, reserve, now_s);
        if best.as_ref().is_none_or(|(b, _)| s < *b) {
            best = Some((s, w));
        }
    }
    let (pct, window) = best.map_or((0.0, None), |(p, w)| {
        let p = if p.is_finite() {
            p.clamp(0.0, BACKGROUND_CAP_PCT)
        } else {
            0.0
        };
        (p, Some(w))
    });
    Budget {
        account: id,
        pct,
        reset_at: window.as_ref().and_then(|w| w.reset_at),
        window_pct: window.as_ref().and_then(|w| w.utilization_pct),
        window: window.map(|w| w.name),
        metered_usd: 0.0,
    }
}

impl Budget {
    /// Whether the budget is a metered account's dollars rather than a window share.
    pub fn metered(&self) -> bool {
        self.window.is_none()
    }

    /// The budget less what earlier eval sessions in the same window spent that its reading does not show yet: the
    /// share their estimate says is gone beyond how far the window's reading rose since the first of them started.
    pub fn less_unreflected(mut self, earlier: Option<&WindowSpend>) -> Budget {
        let same = |e: &&WindowSpend| !self.metered() && e.window == self.window && e.reset_at == self.reset_at;
        if let Some(e) = earlier.filter(same) {
            let risen = match (self.window_pct, e.reading_at_start) {
                (Some(now), Some(start)) => (now - start).max(0.0),
                _ => 0.0,
            };
            self.pct = (self.pct - (e.estimated_pct - risen).max(0.0)).max(0.0);
        }
        self
    }
}

/// What the eval sessions on one account spent in one window, as counted, and the window's reading when the first of
/// them started: [`Budget::less_unreflected`] keeps a later session in the same window from spending again the share
/// an earlier one spent before the readings show it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WindowSpend {
    pub window: Option<String>,
    pub reset_at: Option<i64>,
    pub reading_at_start: Option<f64>,
    pub estimated_pct: f64,
}

impl WindowSpend {
    /// `earlier` with a session's spend under `budget` added; a new window starts the account over.
    pub fn add(earlier: Option<WindowSpend>, budget: &Budget, spent_pct: f64) -> WindowSpend {
        let mut e = earlier
            .filter(|e| e.window == budget.window && e.reset_at == budget.reset_at)
            .unwrap_or_else(|| WindowSpend {
                window: budget.window.clone(),
                reset_at: budget.reset_at,
                reading_at_start: budget.window_pct,
                estimated_pct: 0.0,
            });
        if spent_pct.is_finite() {
            e.estimated_pct += spent_pct.max(0.0);
        }
        e
    }
}

/// Characters per token when a model reports no usage.
pub const CHARS_PER_TOKEN: f64 = 4.0;
/// Percent of a subscription window one million tokens are taken to use: a deliberately pessimistic estimate (the
/// window's own reading counts instead once it shows more).
pub const EST_WINDOW_PCT_PER_MTOK: f64 = 20.0;
/// Dollars per million input tokens on a metered account whose model reports no cost: deliberately pessimistic.
pub const EST_USD_PER_MTOK_IN: f64 = 15.0;
/// Dollars per million output tokens on a metered account whose model reports no cost: deliberately pessimistic.
pub const EST_USD_PER_MTOK_OUT: f64 = 75.0;

fn turn_chars(turn: &ModelTurn) -> usize {
    turn.text.len()
        + turn
            .tool_calls
            .iter()
            .map(|c| c.id.len() + c.name.len() + c.input.to_string().len())
            .sum::<usize>()
}

fn message_chars(m: &Message) -> usize {
    match m {
        Message::User(t) => t.len(),
        Message::Assistant(turn) => turn_chars(turn),
        Message::ToolResult { call_id, output, .. } => call_id.len() + output.len(),
    }
}

fn tokens_of(chars: usize) -> u64 {
    (chars as f64 / CHARS_PER_TOKEN).ceil() as u64
}

/// The input tokens of a turn estimated from its size: the system prompt, the whole conversation and the tool
/// schemas, which every turn sends again.
pub fn estimate_tokens(system: &str, messages: &[Message], tools: &[(&'static str, Value)]) -> u64 {
    tokens_of(
        system.len()
            + messages.iter().map(message_chars).sum::<usize>()
            + tools.iter().map(|(n, v)| n.len() + v.to_string().len()).sum::<usize>(),
    )
}

/// What one turn spent under `budget`: window percent on a subscription, dollars on a metered account. Dollars are
/// the reported cost or the tokens priced by the estimates above, whichever is more, so a reported cost of zero (or
/// one that is not a number) never makes tokens free. A subscription's dollars never count
/// (`kordlet_domain::sched::quota::cost_toward_caps`); its window share does.
pub fn turn_cost(budget: &Budget, usage: &Usage) -> (f64, f64) {
    let (input, output) = (usage.input_tokens as f64, usage.output_tokens as f64);
    if budget.metered() {
        let estimated = input * EST_USD_PER_MTOK_IN / 1e6 + output * EST_USD_PER_MTOK_OUT / 1e6;
        let reported = usage.cost_usd.filter(|c| c.is_finite() && *c >= 0.0).unwrap_or(0.0);
        (0.0, reported.max(estimated))
    } else {
        ((input + output) * EST_WINDOW_PCT_PER_MTOK / 1e6, 0.0)
    }
}

/// What a turn is counted as: its reported tokens or its size, whichever is more, with the reported cost if any
/// ([`turn_cost`] keeps that from undercutting the tokens).
fn counted_usage(reported: Option<Usage>, size: Usage) -> Usage {
    match reported {
        Some(r) => Usage {
            input_tokens: r.input_tokens.max(size.input_tokens),
            output_tokens: r.output_tokens.max(size.output_tokens),
            cost_usd: r.cost_usd,
        },
        None => size,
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
        if self.is_spent() {
            Next::Yield(SPENT)
        } else {
            Next::Continue
        }
    }

    /// Whether the budget is spent: a metered account by its dollars, a subscription by its window share (and any
    /// dollar a subscription session does charge, overage, spends it).
    fn is_spent(&self) -> bool {
        if self.budget.metered() {
            self.spent_usd >= self.budget.metered_usd
        } else {
            self.spent_pct >= self.budget.pct || self.spent_usd > 0.0
        }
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
        if self.is_spent() {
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
/// The model error a [`Budgeted`] session ends with when its budget is spent.
pub const BUDGET_STOP: &str = "stopped: the eval budget is spent";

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
    pick_among(mine, steps, provider, now_s, metered_allowance_usd)
}

/// [`pick`] for the one controller account the owner named for a provider (`account` in its `model_providers`
/// entry): never another account, so a provider id that happens to equal an account's id is never charged to it.
pub fn pick_account<'a>(
    accounts: impl IntoIterator<Item = &'a Value>,
    steps: &[&Value],
    account: &str,
    now_s: i64,
    metered_allowance_usd: f64,
) -> Result<Budget, String> {
    let named: Vec<&Value> = accounts
        .into_iter()
        .filter(|a| !account.is_empty() && text(a, "id") == account)
        .collect();
    pick_among(named, steps, account, now_s, metered_allowance_usd)
}

fn pick_among(
    mine: Vec<&Value>,
    steps: &[&Value],
    provider: &str,
    now_s: i64,
    metered_allowance_usd: f64,
) -> Result<Budget, String> {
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
    let worth = |b: &Budget| if b.metered() { b.metered_usd } else { b.pct };
    free.into_iter()
        .map(|a| surplus(a, now_s, metered_allowance_usd))
        .filter(|b| worth(b) > 0.0)
        .max_by(|a, b| worth(a).total_cmp(&worth(b)).then_with(|| b.account.cmp(&a.account)))
        .ok_or_else(|| format!("no surplus on any account of {provider} now"))
}

/// What the account looks like between two turns of an eval session.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Probe {
    /// A production step waits for the account.
    pub production_waits: bool,
    /// The latest utilization reading of the budget's window the journal holds, if any.
    pub window_pct: Option<f64>,
}

impl Probe {
    /// A probe that sees no reading, only whether a production step waits.
    pub fn waits(production_waits: bool) -> Probe {
        Probe {
            production_waits,
            window_pct: None,
        }
    }
}

struct Session<'a> {
    probe: Box<dyn FnMut() -> Probe + Send + 'a>,
    run: EvalRun,
    /// What the session's turns spent in window percent, as reported or estimated.
    estimated_pct: f64,
    /// What the last turn spent (percent, dollars): the conversation only grows, so the next turn costs at least
    /// as much.
    last: (f64, f64),
}

/// A model session under an eval budget ([`EvalRun`]). Before every turn it asks its probe whether a production step
/// is ready for the same account, and once one is it ends the session with the model error [`YIELDED`]; it ends the
/// session with [`BUDGET_STOP`] once what the session spent, with the next turn's input, reaches the budget.
pub struct Budgeted<'a> {
    inner: &'a dyn ImproverModel,
    session: Mutex<Session<'a>>,
    yielded: AtomicBool,
    stopped: AtomicBool,
}

impl<'a> Budgeted<'a> {
    /// `budget` is the one [`pick`] chose (less [`Budget::less_unreflected`]); `probe` reads the journal between
    /// turns.
    pub fn new(
        inner: &'a dyn ImproverModel,
        budget: Budget,
        mut probe: impl FnMut() -> Probe + Send + 'a,
    ) -> Budgeted<'a> {
        let mut budget = budget;
        // The reading the session counts from: the journal's newest, or the one the budget was computed from.
        budget.window_pct = probe().window_pct.or(budget.window_pct);
        Budgeted {
            inner,
            session: Mutex::new(Session {
                probe: Box::new(probe),
                run: EvalRun::new(budget),
                estimated_pct: 0.0,
                last: (0.0, 0.0),
            }),
            yielded: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        }
    }

    /// Whether the session gave its account back to production.
    pub fn yielded(&self) -> bool {
        self.yielded.load(Ordering::SeqCst)
    }

    /// Whether the session was ended because its budget was spent.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// What the session spent: window percent and dollars.
    pub fn spent(&self) -> (f64, f64) {
        self.session
            .lock()
            .map_or((f64::INFINITY, f64::INFINITY), |s| (s.run.spent_pct, s.run.spent_usd))
    }

    fn stop(&self, flag: &AtomicBool, why: &str) -> Result<ModelTurn, String> {
        flag.store(true, Ordering::SeqCst);
        Err(why.to_string())
    }
}

impl ImproverModel for Budgeted<'_> {
    fn id(&self) -> String {
        self.inner.id()
    }

    fn turn(&self, system: &str, messages: &[Message], tools: &[(&'static str, Value)]) -> Result<ModelTurn, String> {
        if self.yielded() {
            return Err(YIELDED.to_string());
        }
        if self.stopped() {
            return Err(BUDGET_STOP.to_string());
        }
        // A session whose state cannot be read (poisoned) cannot say the account is free: yield.
        let Ok(mut s) = self.session.lock() else {
            return self.stop(&self.yielded, YIELDED);
        };
        let probe = (s.probe)();
        if probe.production_waits {
            return self.stop(&self.yielded, YIELDED);
        }
        // A newer reading of the window counts when it shows more spent than the estimate.
        let risen = match (probe.window_pct, s.run.budget.window_pct) {
            (Some(now), Some(start)) if !s.run.budget.metered() => (now - start).max(0.0),
            _ => 0.0,
        };
        let counted = s.estimated_pct.max(risen);
        let add = (counted - s.run.spent_pct).max(0.0);
        s.run.spent_pct += add;
        // The next turn's input is spent whatever the model answers, and costs at least what the last turn did: stop
        // when it would reach the budget.
        let next = Usage {
            input_tokens: estimate_tokens(system, messages, tools),
            output_tokens: 0,
            cost_usd: None,
        };
        let (next_pct, next_usd) = turn_cost(&s.run.budget, &next);
        let mut ahead = s.run.clone();
        ahead.spent_pct += next_pct.max(s.last.0);
        ahead.spent_usd += next_usd.max(s.last.1);
        if s.run.may_start(false) != Next::Continue || ahead.may_start(false) != Next::Continue {
            return self.stop(&self.stopped, BUDGET_STOP);
        }
        let result = self.inner.turn(system, messages, tools);
        // What the turn spent: never less than its size (a failed turn still sent its input). A failed turn's report
        // may be the previous turn's, so only a turn that answered has its report counted.
        let size = Usage {
            input_tokens: next.input_tokens,
            output_tokens: result.as_ref().map_or(0, |t| tokens_of(turn_chars(t))),
            cost_usd: None,
        };
        let reported = if result.is_ok() { self.inner.last_usage() } else { None };
        let usage = counted_usage(reported, size);
        let (pct, usd) = turn_cost(&s.run.budget, &usage);
        s.last = (pct, usd);
        s.estimated_pct += pct;
        let add = (s.estimated_pct.max(risen) - s.run.spent_pct).max(0.0);
        s.run.step(add, usd, false);
        result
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
        assert_eq!((b.reset_at, b.window_pct), (Some(now + 600), Some(40.0)));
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
        let now = 1_800_000_000;
        let account = lab("a", 20.0, now);
        let steps = std::sync::Mutex::new(Vec::<Value>::new());
        let model = Talky;
        let budget = surplus(&account, now, 0.0);
        let budgeted = Budgeted::new(&model, budget, || {
            Probe::waits(steps.lock().unwrap().iter().any(|s| production_waits(&account, s)))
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

    /// A model that answers every turn, reporting `usage` for it when given one.
    struct Metered {
        usage: Option<Usage>,
        turns: std::sync::atomic::AtomicUsize,
    }

    impl ImproverModel for Metered {
        fn id(&self) -> String {
            "fake/metered".into()
        }
        fn turn(&self, _: &str, _: &[Message], _: &[(&'static str, Value)]) -> Result<ModelTurn, String> {
            self.turns.fetch_add(1, Ordering::SeqCst);
            Ok(ModelTurn {
                text: "x".repeat(400),
                tool_calls: Vec::new(),
                truncated: false,
            })
        }
        fn last_usage(&self) -> Option<Usage> {
            self.usage
        }
    }

    fn turns_until_stopped(b: &Budgeted<'_>, input: &str) -> usize {
        let messages = vec![Message::User(input.to_string())];
        let mut n = 0;
        while n < 1_000 {
            match b.turn("system", &messages, &[]) {
                Ok(_) => n += 1,
                Err(e) => {
                    assert_eq!(e, BUDGET_STOP);
                    return n;
                }
            }
        }
        panic!("the session was never stopped");
    }

    #[test]
    fn a_session_stops_at_its_window_share_from_estimates_or_readings_and_a_metered_one_at_its_dollars() {
        let now = 1_800_000_000;
        // A subscription with a 1% share: turns of ~25k estimated tokens (0.5% each at the pessimistic rate) stop it
        // before the second would cross the share, although the model reports nothing.
        let mut budget = surplus(&lab("a", 20.0, now), now, 0.0);
        budget.pct = 1.0;
        let silent = Metered {
            usage: None,
            turns: Default::default(),
        };
        let b = Budgeted::new(&silent, budget.clone(), || Probe::waits(false));
        let input = "y".repeat(100_000);
        assert_eq!(turns_until_stopped(&b, &input), 1);
        assert!(b.stopped() && !b.yielded());
        assert!(b.spent().0 > 0.0 && b.spent().0 < 1.0, "{:?}", b.spent());
        assert_eq!(b.turn("s", &[], &[]), Err(BUDGET_STOP.to_string()), "it stays stopped");

        // The window's reading rose by the whole share between two turns: the reading counts and stops it.
        let reading = std::sync::Mutex::new(Some(20.0));
        let b = Budgeted::new(&silent, budget.clone(), || Probe {
            production_waits: false,
            window_pct: *reading.lock().unwrap(),
        });
        assert!(b.turn("s", &[], &[]).is_ok());
        *reading.lock().unwrap() = Some(21.5);
        assert_eq!(b.turn("s", &[], &[]), Err(BUDGET_STOP.to_string()));
        assert!(b.spent().0 >= 1.5);

        // A metered account with the owner's $5: reported costs of $1 a turn stop it before a turn would cross $5.
        let api = json!({"id": "api", "provider": "fake", "cost_basis": "metered"});
        let paid = Metered {
            usage: Some(Usage {
                input_tokens: 10,
                output_tokens: 10,
                cost_usd: Some(1.0),
            }),
            turns: Default::default(),
        };
        let b = Budgeted::new(&paid, surplus(&api, now, 5.0), || Probe::waits(false));
        assert_eq!(turns_until_stopped(&b, "short"), 4);
        assert!((b.spent().1 - 4.0).abs() < 1e-9, "{:?}", b.spent());
        // Without a reported cost the turns are priced by their size.
        let unpriced = Metered {
            usage: Some(Usage {
                input_tokens: 100_000,
                output_tokens: 0,
                cost_usd: None,
            }),
            turns: Default::default(),
        };
        let b = Budgeted::new(&unpriced, surplus(&api, now, 5.0), || Probe::waits(false));
        assert_eq!(
            turns_until_stopped(&b, "short"),
            3,
            "$1.50 a turn: a fourth would cross $5"
        );
        assert!(b.spent().1 <= 5.0);
        // At an allowance of zero a metered account is never picked and never used.
        let none = Budgeted::new(&paid, surplus(&api, now, 0.0), || Probe::waits(false));
        assert_eq!(none.turn("s", &[], &[]), Err(BUDGET_STOP.to_string()));
        assert!(pick([&api], &[], "fake", now, 0.0).unwrap_err().contains("no surplus"));
        assert_eq!(pick([&api], &[], "fake", now, 5.0).unwrap().metered_usd, 5.0);
    }

    #[test]
    fn a_zero_report_never_makes_tokens_free() {
        let now = 1_800_000_000;
        let api = json!({"id": "api", "provider": "fake", "cost_basis": "metered"});
        let metered = surplus(&api, now, 5.0);
        // A reported cost of zero, or one that is not a number, with tokens costs what the tokens cost.
        for cost in [Some(0.0), Some(f64::NAN), Some(-1.0), None] {
            let usage = Usage {
                input_tokens: 100_000,
                output_tokens: 0,
                cost_usd: cost,
            };
            let (_, usd) = turn_cost(&metered, &usage);
            assert!((usd - 1.5).abs() < 1e-9, "{cost:?}: {usd}");
        }
        // A reported cost above the estimate counts as reported.
        let dear = Usage {
            input_tokens: 10,
            output_tokens: 10,
            cost_usd: Some(2.0),
        };
        assert_eq!(turn_cost(&metered, &dear).1, 2.0);

        // A model reporting zero tokens and zero cost is counted by the turn's size: on a metered account ...
        let input = "y".repeat(400_000);
        let free = Metered {
            usage: Some(Usage {
                input_tokens: 0,
                output_tokens: 0,
                cost_usd: Some(0.0),
            }),
            turns: Default::default(),
        };
        let b = Budgeted::new(&free, metered, || Probe::waits(false));
        assert_eq!(
            turns_until_stopped(&b, &input),
            3,
            "$1.50 a turn: a fourth would cross $5"
        );
        assert!(b.spent().1 > 4.5, "{:?}", b.spent());
        // ... and on a subscription.
        let mut share = surplus(&lab("a", 20.0, now), now, 0.0);
        share.pct = 1.0;
        let silent = Metered {
            usage: Some(Usage {
                input_tokens: 0,
                output_tokens: 0,
                cost_usd: None,
            }),
            turns: Default::default(),
        };
        let b = Budgeted::new(&silent, share, || Probe::waits(false));
        assert_eq!(turns_until_stopped(&b, &"y".repeat(100_000)), 1);
        assert!(b.spent().0 > 0.0, "{:?}", b.spent());
    }

    /// A model whose every turn fails while its last report is still an earlier turn's.
    struct Failing {
        stale: Usage,
    }

    impl ImproverModel for Failing {
        fn id(&self) -> String {
            "fake/failing".into()
        }
        fn turn(&self, _: &str, _: &[Message], _: &[(&'static str, Value)]) -> Result<ModelTurn, String> {
            Err("provider error".into())
        }
        fn last_usage(&self) -> Option<Usage> {
            Some(self.stale)
        }
    }

    #[test]
    fn a_failed_turn_counts_its_size_not_the_previous_report() {
        let now = 1_800_000_000;
        let api = json!({"id": "api", "provider": "fake", "cost_basis": "metered"});
        let messages = vec![Message::User("y".repeat(400_000))];
        let size_usd = estimate_tokens("system", &messages, &[]) as f64 * EST_USD_PER_MTOK_IN / 1e6;
        for stale in [
            Usage {
                input_tokens: 10,
                output_tokens: 10,
                cost_usd: Some(0.0),
            },
            Usage {
                input_tokens: 10,
                output_tokens: 10,
                cost_usd: Some(3.0),
            },
        ] {
            let model = Failing { stale };
            let b = Budgeted::new(&model, surplus(&api, now, 5.0), || Probe::waits(false));
            assert_eq!(b.turn("system", &messages, &[]), Err("provider error".to_string()));
            assert!((b.spent().1 - size_usd).abs() < 1e-9, "{stale:?}: {:?}", b.spent());
        }
    }

    #[test]
    fn a_later_session_in_the_same_window_gets_only_what_earlier_ones_left_until_the_readings_show_it() {
        let now = 1_800_000_000;
        let budget = surplus(&lab("a", 20.0, now), now, 0.0);
        assert!(budget.pct > 10.0, "{budget:?}");
        let spent = WindowSpend::add(None, &budget, 8.0);
        let next = budget.clone().less_unreflected(Some(&spent));
        assert!((budget.pct - next.pct - 8.0).abs() < 1e-9, "{next:?}");
        // The reading has risen by 5 of the 8 since: only 3 are still unreflected.
        let mut later = budget.clone();
        later.window_pct = Some(25.0);
        let next = later.clone().less_unreflected(Some(&spent));
        assert!((later.pct - next.pct - 3.0).abs() < 1e-9, "{next:?}");
        // A new window starts over.
        let mut fresh = budget.clone();
        fresh.reset_at = Some(now + 5 * 3600);
        assert_eq!(fresh.clone().less_unreflected(Some(&spent)).pct, fresh.pct);
        assert_eq!(WindowSpend::add(Some(spent), &fresh, 1.0).estimated_pct, 1.0);
    }
}
