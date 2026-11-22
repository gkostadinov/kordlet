//! Quota admission of a dispatch: the account ledger (`ARCHITECTURE.md` 4.5, P5-02). Flag `QuotaDispatch`.
//!
//! A step is dispatched to a worker only when one of the worker's accounts for the step's provider has headroom on
//! every window: `used + reservations + reserve(step) <= 100 - safety margin - owner reserve`. The owner reserve
//! (15% by default on subscriptions) is never spent by Kordlet. A window whose reading is unknown stays unknown: it
//! admits under a concurrency ceiling of 2 attempts and learns from the first rejection. A reading whose reset has
//! passed is unknown again. The background lane may spend only surplus, capacity that would expire unused at the
//! reset, and never more than 30% of a window. Within a lane, projects share a scarce window by weighted fair
//! queueing (`quota_weight` in the project's policy, default 1): a project past its share waits while another
//! project's step of the same lane and provider waits and the window cannot hold both. A binding (an account on one
//! machine) runs at most 2 sessions at once until the concurrent-refresh check has passed for its CLI version: several
//! sessions refreshing one OAuth login at the same moment could sign it out. A step with no headroom anywhere waits
//! (`queued.quota`) until the earliest reset; no retry budget is spent. With no account defined for the step's
//! provider every dispatch is admitted, as v1, and so is a step that spends no model quota (a command stage, a
//! publication or its verification).
//!
//! [`Ledger`] is the flag-aware entry: with `QuotaDispatch` off it admits everything and reserves nothing, so dispatch
//! is exactly as before, even when accounts defined while the flag was on are still in the journal. `schedule()` and
//! the claim both go through it; within one pass (or one claim) it counts the attempts it already reserved, so two
//! placements never both take the last headroom. The free [`admit`] has no flag and no memory of the pass: it serves
//! the handback's quota waits and [`parked`], which run only with the flag on. Subscriptions count $0 toward the
//! dollar caps ([`cost_toward_caps`]).

use std::collections::{BTreeMap, BTreeSet};

use kordlet_types::events::account::{AccountEvent, Reserved, TruedUp};
use kordlet_types::{Event, Flag, Flags, IndexArg, NewEvent, TsUs};
use serde_json::Value;

use crate::config::Config;
use crate::entities::account::{HARNESS_INDEX, KIND};
use crate::entities::run::truthy;
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::sched::lanes::{Lane, lane_of};
use crate::view::View;

/// Percent of every window kept free for estimation error.
pub const SAFETY_MARGIN_PCT: f64 = 5.0;
/// Concurrent attempts admitted on a window whose reading is unknown.
pub const UNKNOWN_CONCURRENCY: usize = 2;
/// Sessions one binding runs at once until its CLI version passed the concurrent-refresh check.
pub const BINDING_CEILING: usize = 2;
/// The most of a window the background lane may spend.
pub const BACKGROUND_CAP_PCT: f64 = 30.0;
/// A rejection that names no reset holds its window this long; then the window is unknown again and admits under the
/// concurrency ceiling, which learns whether it reset.
pub const REJECTION_PROBE_S: i64 = 3600;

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
    /// When the reading was taken (Unix seconds), if it says.
    pub observed_at: Option<i64>,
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
            observed_at: w.get("observed_at").and_then(Value::as_i64),
            reservations: w
                .get("reservations")
                .and_then(Value::as_object)
                .map(|r| r.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect())
                .unwrap_or_default(),
        }
    }

    /// The window as it stands at `now_s`: a reading whose reset has passed says nothing about the new window. A
    /// reading that names no reset holds until a newer one comes. This is what every reader outside the ledger sees
    /// (the accounts view with `QuotaDispatch` off, the eval budget); the ledger's admission reads
    /// [`Window::at_ledger`].
    pub fn at(mut self, now_s: i64) -> Window {
        if self.reset_at.is_some_and(|r| r <= now_s) {
            self.utilization_pct = None;
            self.reset_at = None;
        }
        self
    }

    /// The window as the quota ledger's admission reads it at `now_s` (`QuotaDispatch`): as [`Window::at`], and a
    /// reading that names no reset holds for [`REJECTION_PROBE_S`] from when it was taken (one that says neither when
    /// it was taken nor when the window resets holds not at all); then the window is unknown again and admits under
    /// the concurrency ceiling, which learns. Without this a reading of a full window with no reset would hold its
    /// account's steps for good: a Claude login is read only from the streams of its own sessions, and none is
    /// admitted while the window looks full.
    pub fn at_ledger(mut self, now_s: i64) -> Window {
        let expired = match (self.reset_at, self.utilization_pct) {
            (Some(r), _) => r <= now_s,
            (None, Some(_)) => self.observed_at.is_none_or(|at| now_s - at >= REJECTION_PROBE_S),
            (None, None) => false,
        };
        if expired {
            self.utilization_pct = None;
            self.reset_at = None;
        }
        self
    }

    /// When what the window holds now stops holding (Unix seconds): its reset, else, for a reading that names no
    /// reset, [`REJECTION_PROBE_S`] after it was taken. `None` for an unknown window, which waits for an attempt on it
    /// to end rather than for a time.
    pub fn clears_at(&self) -> Option<i64> {
        self.reset_at.or_else(|| {
            self.utilization_pct?;
            self.observed_at.map(|at| at + REJECTION_PROBE_S)
        })
    }

    fn reserved(&self) -> f64 {
        // The sum of no floats is -0.0, which the owner would read as "-0% reserved".
        self.reservations.values().sum::<f64>() + 0.0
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

/// How far ahead of the controller's clock a reading's `observed_at` may be: a worker whose clock runs further ahead
/// is taken to have read the window now plus this skew, so its timestamp never pins the window against later readings.
pub const CLOCK_SKEW_S: i64 = 60;

/// What a step is expected to use of a window, in percent: the 75th percentile of (project, work type, model) once
/// the history has it; until then by stage. A command stage runs no model, and neither does a publication or its
/// verification (`publication_pending`): those spend no quota and pass admission whatever the windows hold.
pub fn reserve_pct(step: &Value) -> f64 {
    if step.get("publication_pending").is_some_and(truthy) {
        return 0.0;
    }
    match step.get("stage").and_then(Value::as_str).unwrap_or("") {
        "test" | "deploy" | "merge" => 0.0,
        "plan" | "answer" => 2.0,
        "review" => 3.0,
        _ => 5.0,
    }
}

/// What a cost counts toward the dollar caps: a metered account's cost; a subscription or a local model counts $0
/// and is shown as quota windows instead.
pub fn cost_toward_caps(account: &Value, cost_usd: f64) -> f64 {
    match account.get("cost_basis").and_then(Value::as_str) {
        Some("metered") if cost_usd.is_finite() && cost_usd > 0.0 => cost_usd,
        _ => 0.0,
    }
}

fn text<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The ledger key of a step's current attempt: `<step id>:<attempt>`.
pub fn attempt_key(step: &Value) -> String {
    format!(
        "{}:{}",
        text(step, "id"),
        step.get("attempt").and_then(Value::as_i64).unwrap_or(0)
    )
}

/// The step id of a ledger key.
pub fn step_of_key(key: &str) -> &str {
    key.rsplit_once(':').map_or(key, |(s, _)| s)
}

/// The accounts of a harness, by id.
pub fn accounts_of(view: &dyn View, harness: &str) -> Vec<Value> {
    let mut all: Vec<Value> = view
        .query(HARNESS_INDEX, &[IndexArg::from(harness)])
        .into_iter()
        .filter(|d| d.kind == KIND)
        .map(|d| d.doc)
        .collect();
    all.sort_by(|a, b| text(a, "id").cmp(text(b, "id")));
    all
}

fn bound_to(account: &Value, worker_id: &str) -> bool {
    account
        .get("bindings")
        .and_then(Value::as_array)
        .is_some_and(|b| b.iter().any(|x| x.as_str() == Some(worker_id)))
}

fn window_names(account: &Value) -> Vec<String> {
    account
        .get("windows")
        .and_then(Value::as_object)
        .map(|w| w.keys().cloned().collect())
        .unwrap_or_default()
}

/// The account that holds a reservation for `key`, if any.
pub fn holder<'a>(accounts: &'a [Value], key: &str) -> Option<&'a Value> {
    accounts.iter().find(|a| {
        a.get("windows").and_then(Value::as_object).is_some_and(|ws| {
            ws.values()
                .any(|w| w.get("reservations").and_then(|r| r.get(key)).is_some())
        })
    })
}

/// The CLI versions a binding of `harness` on `worker_id` runs: the worker's own `cli_versions.<harness>` when it
/// reports one, else the versions its node attested for routes of that provider (`node.route_attested`, P5-01: the
/// first line of the CLI's version answer, e.g. `2.1.0 (Claude Code)`). No worker reports `cli_versions`, so without
/// the attested versions the owner's `refresh_checked` list could never lift the binding ceiling.
fn binding_versions(view: &dyn View, worker: &Value, worker_id: &str, harness: &str) -> Vec<String> {
    if let Some(v) = worker
        .get("cli_versions")
        .and_then(|v| v.get(harness))
        .and_then(Value::as_str)
    {
        return vec![v.to_string()];
    }
    let Some(node) = view.node(worker_id).map(|n| crate::entities::run::V1Entity::to_v1(&n)) else {
        return Vec::new();
    };
    let mut out: Vec<String> = node
        .get("routes")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.split('|').nth(1) == Some(harness))
        .filter_map(|(_, a)| a.get("cli_version").and_then(Value::as_str).map(str::to_string))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether a binding's CLI version passed the concurrent-refresh check: every version the binding runs
/// ([`binding_versions`]) is one the account lists as passed, matched whole or by its leading version number (the
/// owner writes `2.1.0`; the CLI answers `2.1.0 (Claude Code)`). An unknown version has not passed.
fn refresh_checked(view: &dyn View, account: &Value, worker: &Value, harness: &str) -> bool {
    let versions = binding_versions(view, worker, text(worker, "id"), harness);
    let passed: Vec<&str> = account
        .get("refresh_checked")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    !versions.is_empty()
        && versions.iter().all(|v| {
            let number = v.split_whitespace().next().unwrap_or("");
            passed.iter().any(|p| *p == v || (!number.is_empty() && *p == number))
        })
}

fn project_weight(config: &Config, project: &str) -> f64 {
    config
        .projects
        .get(project)
        .and_then(|p| p.get("quota_weight"))
        .and_then(Value::as_f64)
        .filter(|w| w.is_finite() && *w > 0.0)
        .unwrap_or(1.0)
}

/// What the ledger knows beyond the journal during one pass: attempts admitted in this pass and not yet reserved,
/// and the worker each was placed on when the placement said ([`Ledger::reserve_on`]).
#[derive(Debug, Clone, Default)]
struct Held(Vec<Reserved>, BTreeMap<String, String>);

/// Why a node may not run `harness` now by its route attestations (P5-01, `ARCHITECTURE.md` 5.3), or `None`. It is
/// read here, in the `QuotaDispatch` admission, because a route is (node, account, provider, model, effort) and its
/// eligibility belongs with account-aware dispatch: with the flag off nothing is read and dispatch is v1's.
///
/// Only a node that is attesting now is held to its routes: its last link beat, within
/// [`crate::command::link::ATTESTING_FRESH_S`], carried `routes` (`command::link::ROUTES_ATTESTING`). Such a node
/// may run a harness only through a route of that provider whose last attestation passed and is fresh (twice the six
/// hours a worker attests again in, so one missed refresh is no outage) and does not name `project` among the
/// projects whose profile needs a tool the node lacks (`project_missing_tools`): one project's missing tool refuses
/// the route for that project alone. A node that never attested, stopped attesting, or no longer beats over link v2
/// keeps v1's eligibility: it is never shut out by an old record.
pub fn route_refusal(view: &dyn View, worker_id: &str, harness: &str, project: &str, now: TsUs) -> Option<String> {
    if harness.is_empty() {
        return None;
    }
    let now_s = now.0.div_euclid(TsUs::SECOND);
    let attesting = view
        .volatile(
            crate::command::link::LINK,
            worker_id,
            crate::command::link::ROUTES_ATTESTING,
        )
        .and_then(|v| v.get("at").and_then(Value::as_i64))
        .is_some_and(|at| now.0 - at <= crate::command::link::ATTESTING_FRESH_S * TsUs::SECOND);
    if !attesting {
        return None;
    }
    let node = view
        .node(worker_id)
        .map(|n| crate::entities::run::V1Entity::to_v1(&n))?;
    let routes = node.get("routes")?.as_object().filter(|r| !r.is_empty())?;
    let fresh = 2 * crate::command::link::ATTESTATION_FRESH_S;
    let mine: Vec<&Value> = routes
        .iter()
        .filter(|(key, _)| key.split('|').nth(1) == Some(harness))
        .map(|(_, v)| v)
        .collect();
    if mine.is_empty() {
        return Some(format!("{harness} has no attested route on {worker_id}"));
    }
    let lacks = |a: &Value| -> Vec<String> {
        a.get("project_missing_tools")
            .and_then(|m| m.get(project))
            .and_then(Value::as_array)
            .map(|tools| tools.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let passed = |a: &Value| {
        a.get("eligible") == Some(&Value::Bool(true))
            && a.get("at").and_then(Value::as_i64).is_some_and(|at| now_s - at < fresh)
    };
    // A project listed with no tool named still lacks one: listed at all, the route is refused for it.
    let listed = |a: &Value| a.get("project_missing_tools").and_then(|m| m.get(project)).is_some();
    if mine.iter().any(|a| passed(a) && !listed(a)) {
        return None;
    }
    let mut reasons: Vec<String> = Vec::new();
    for a in &mine {
        if passed(a) {
            let tools = lacks(a);
            reasons.push(if tools.is_empty() {
                format!("a tool project {project} needs is missing")
            } else {
                let names: Vec<String> = tools.iter().map(|t| format!("`{t}`")).collect();
                format!("project {project} needs {} on this node", names.join(", "))
            });
        } else {
            reasons.extend(
                a.get("reasons")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string),
            );
        }
    }
    reasons.dedup();
    reasons.truncate(3);
    Some(if reasons.is_empty() {
        format!("{harness}'s route on {worker_id} has no fresh passing attestation")
    } else {
        format!(
            "{harness}'s route on {worker_id} failed attestation: {}",
            reasons.join("; ")
        )
    })
}

/// The admission of one step on one worker: the account it would run on (`None` when no account covers it), or the
/// earliest known reset and the reasons.
fn decide(
    view: &dyn View,
    config: &Config,
    held: &Held,
    step: &Value,
    worker: &Value,
    now: TsUs,
) -> Result<Option<String>, (Option<i64>, String)> {
    // A step that spends no model quota is never held back by it.
    if reserve_pct(step) <= 0.0 {
        return Ok(None);
    }
    let harness = text(step, "harness");
    let worker_id = text(worker, "id");
    // P5-01: a route is eligible only while its last attestation passed (`command::link::route_attestations`).
    if let Some(why) = route_refusal(view, worker_id, harness, text(step, "project"), now) {
        return Err((None, why));
    }
    let all = accounts_of(view, harness);
    let accounts: Vec<&Value> = all.iter().filter(|a| bound_to(a, worker_id)).collect();
    if accounts.is_empty() {
        return Ok(None);
    }
    let now_s = now.0.div_euclid(TsUs::SECOND);
    let lane = lane_of(step);
    let background = lane == Lane::Background;
    let reserve = reserve_pct(step);
    let running: Vec<Value> = view
        .running_steps()
        .iter()
        .map(Step::to_v1)
        .filter(|r| text(r, "harness") == harness && reserve_pct(r) > 0.0)
        .collect();
    let queued: Vec<Value> = view.queued_steps().iter().map(Step::to_v1).collect();
    let mut reasons = Vec::new();
    let mut earliest: Option<i64> = None;
    for account in accounts {
        let id = text(account, "id");
        // Sessions on this account: running attempts it holds, attempts admitted in this pass, and running attempts
        // on its bound workers that no account holds yet.
        let mine = |r: &Value| match holder(&all, &attempt_key(r)) {
            Some(h) => text(h, "id") == id,
            None => bound_to(account, text(r, "worker_id")),
        };
        let pending: Vec<&Reserved> = held.0.iter().filter(|h| h.account_id == id).collect();
        // A placement of this pass counts toward this binding unless it is known to be on another worker: a binding is
        // one machine's login, so another machine's sessions never fill it.
        let pending_keys: BTreeSet<&str> = pending
            .iter()
            .map(|h| h.attempt.as_str())
            .filter(|k| held.1.get(*k).is_none_or(|w| w == worker_id))
            .collect();
        let on_binding = running
            .iter()
            .filter(|r| text(r, "worker_id") == worker_id && mine(r))
            .count()
            + pending_keys.len();
        if on_binding >= BINDING_CEILING && !refresh_checked(view, account, worker, harness) {
            reasons.push(format!(
                "{id} on {worker_id} runs {on_binding} sessions; at most {BINDING_CEILING} until its CLI passed the \
                 concurrent-refresh check"
            ));
            continue;
        }
        let unheld: Vec<String> = running
            .iter()
            .filter(|r| holder(&all, &attempt_key(r)).is_none() && mine(r))
            .map(attempt_key)
            .collect();
        let owner_reserve = account.get("owner_reserve_pct").and_then(Value::as_f64).unwrap_or(0.0);
        let mut refused = Vec::new();
        for name in window_names(account) {
            let mut w = Window::of(account, &name).at_ledger(now_s);
            for h in pending.iter().filter(|h| h.window == name) {
                w.reservations.insert(h.attempt.clone(), h.amount_pct);
            }
            for key in &unheld {
                w.reservations.entry(key.clone()).or_insert(0.0);
            }
            let verdict = admit_window(&w, owner_reserve, reserve, background, now_s)
                .and_then(|()| fair_share(view, config, &w, owner_reserve, step, reserve, &queued));
            if let Err(why) = verdict {
                refused.push((why, w.clears_at()));
            }
        }
        if refused.is_empty() {
            return Ok(Some(id.to_string()));
        }
        for (why, reset) in refused {
            reasons.push(format!("{id}: {why}"));
            if let Some(r) = reset.filter(|r| *r > now_s) {
                earliest = Some(earliest.map_or(r, |e| e.min(r)));
            }
        }
    }
    Err((earliest, reasons.join("; ")))
}

/// Weighted fair queueing of a scarce window between the projects of a lane. Work-conserving: while the window can
/// hold this step and one step of every other waiting project, nobody waits for fairness.
fn fair_share(
    view: &dyn View,
    config: &Config,
    w: &Window,
    owner_reserve: f64,
    step: &Value,
    reserve: f64,
    queued: &[Value],
) -> Result<(), String> {
    let (Some(used), false) = (w.utilization_pct, lane_of(step) == Lane::Background) else {
        return Ok(());
    };
    let project = text(step, "project");
    let lane = lane_of(step);
    let harness = text(step, "harness");
    let mut competing: BTreeMap<&str, f64> = BTreeMap::new();
    for q in queued {
        let p = text(q, "project");
        if p != project && text(q, "harness") == harness && lane_of(q) == lane {
            competing.entry(p).or_insert_with(|| reserve_pct(q));
        }
    }
    competing.retain(|_, r| *r > 0.0);
    if competing.is_empty() {
        return Ok(());
    }
    let pool = 100.0 - SAFETY_MARGIN_PCT - owner_reserve - used;
    let free_after = pool - w.reserved() - reserve;
    if free_after >= competing.values().sum::<f64>() {
        return Ok(());
    }
    let mut held: BTreeMap<String, f64> = BTreeMap::new();
    for (key, amount) in &w.reservations {
        let p = view
            .step(step_of_key(key))
            .map(|s| text(&s.to_v1(), "project").to_string())
            .unwrap_or_default();
        *held.entry(p).or_default() += amount;
    }
    let mut active: BTreeSet<&str> = competing.keys().copied().collect();
    active.insert(project);
    active.extend(held.keys().filter(|p| !p.is_empty()).map(String::as_str));
    let total: f64 = active.iter().map(|p| project_weight(config, p)).sum();
    let share = pool * project_weight(config, project) / total;
    let mine = held.get(project).copied().unwrap_or(0.0);
    if mine + reserve <= share {
        Ok(())
    } else {
        Err(format!(
            "{} is scarce and project {project} holds {mine:.0}% of its {share:.0}% share while {} wait",
            w.name,
            competing.keys().copied().collect::<Vec<_>>().join(", ")
        ))
    }
}

fn admission(r: Result<Option<String>, (Option<i64>, String)>) -> Admission {
    match r {
        Ok(_) => Admission::Admit,
        Err((until, reason)) => Admission::Defer {
            until: until.map(TsUs::from_secs),
            reason,
        },
    }
}

/// The ledger's answer for dispatching `step` to `worker` now.
pub fn admit(view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> Admission {
    admission(decide(
        view,
        config,
        &Held::default(),
        &step.to_v1(),
        &worker.to_v1(),
        now,
    ))
}

/// The quota ledger over a view: admission, reservation and true-up. Off (`QuotaDispatch` off) it admits everything
/// and reserves nothing.
pub struct Ledger<'a> {
    view: &'a dyn View,
    config: &'a Config,
    on: bool,
    held: Held,
}

impl<'a> Ledger<'a> {
    pub fn new(view: &'a dyn View, config: &'a Config, flags: &Flags) -> Ledger<'a> {
        Ledger {
            view,
            config,
            on: flags.on(Flag::QuotaDispatch),
            held: Held::default(),
        }
    }

    /// Why `worker`'s attested routes refuse `step` now ([`route_refusal`]), or `None`: always `None` with the ledger
    /// off or for a step that spends no model quota, exactly as [`Ledger::admit`] decides. The scheduler explains such
    /// a wait as the provider being unavailable on that node (it lifts when the route attests again), not as quota.
    pub fn route_refusal(&self, step: &Step, worker: &Worker, now: TsUs) -> Option<String> {
        let doc = step.to_v1();
        if !self.on || reserve_pct(&doc) <= 0.0 {
            return None;
        }
        route_refusal(
            self.view,
            worker.id(),
            text(&doc, "harness"),
            text(&doc, "project"),
            now,
        )
    }

    /// Whether `step` may run on `worker` now, counting the attempts this ledger reserved in this pass.
    pub fn admit(&self, step: &Step, worker: &Worker, now: TsUs) -> Admission {
        if !self.on {
            return Admission::Admit;
        }
        admission(decide(
            self.view,
            self.config,
            &self.held,
            &step.to_v1(),
            &worker.to_v1(),
            now,
        ))
    }

    /// The account an admitted step runs on, or `None` when no account covers it (or the ledger is off).
    pub fn account_for(&self, step: &Step, worker: &Worker, now: TsUs) -> Result<Option<String>, Admission> {
        if !self.on {
            return Ok(None);
        }
        decide(self.view, self.config, &self.held, &step.to_v1(), &worker.to_v1(), now).map_err(|e| admission(Err(e)))
    }

    /// The reservations of the step's current attempt on `account`, one per window, held for the rest of the pass.
    /// Nothing for a command stage, an unknown account, or with the ledger off.
    pub fn reserve(&mut self, step: &Step, account_id: &str) -> Vec<Reserved> {
        let doc = step.to_v1();
        let amount = reserve_pct(&doc);
        if !self.on || amount <= 0.0 {
            return Vec::new();
        }
        let Some(account) = self.view.entity(KIND, account_id) else {
            return Vec::new();
        };
        let key = attempt_key(&doc);
        let out: Vec<Reserved> = window_names(&account)
            .into_iter()
            .filter(|w| {
                account["windows"][w.as_str()]["reservations"].get(&key).is_none()
                    && !self.held.0.iter().any(|h| h.attempt == key && &h.window == w)
            })
            .map(|window| Reserved {
                account_id: account_id.to_string(),
                window,
                attempt: key.clone(),
                amount_pct: amount,
            })
            .collect();
        self.held.0.extend(out.iter().cloned());
        out
    }

    /// [`Ledger::reserve`] for a placement on `worker`: the rest of the pass counts it toward that worker's binding
    /// only, never toward the binding of the same account on another machine.
    pub fn reserve_on(&mut self, step: &Step, account_id: &str, worker: &Worker) -> Vec<Reserved> {
        let out = self.reserve(step, account_id);
        if !out.is_empty() {
            self.held.1.insert(attempt_key(&step.to_v1()), worker.id().to_string());
        }
        out
    }

    /// The true-ups of an ended attempt of a step on `harness`: each window that holds it gets what it used,
    /// `used(window, reserved)`.
    pub fn true_up(&self, harness: &str, attempt: &str, used: impl Fn(&str, f64) -> f64) -> Vec<TruedUp> {
        if !self.on {
            return Vec::new();
        }
        let mut out = Vec::new();
        for doc in accounts_of(self.view, harness) {
            for name in window_names(&doc) {
                let w = Window::of(&doc, &name);
                if let Some(amount) = w.reservations.get(attempt) {
                    out.push(TruedUp {
                        account_id: text(&doc, "id").to_string(),
                        window: name.clone(),
                        attempt: attempt.to_string(),
                        used_pct: used(&name, *amount).clamp(0.0, 100.0),
                    });
                }
            }
        }
        out
    }
}

/// The journal event of a reservation a decision outside the `account` command family makes: a claim's grant. The
/// writer fills in the actor.
pub fn reserved_event(r: Reserved) -> NewEvent {
    NewEvent {
        stream: format!("{}:{}", KIND.as_str(), r.account_id),
        event: Event::Account(AccountEvent::Reserved(r)),
        actor: String::new(),
        cause: None,
        corr: None,
    }
}

/// A queued step whose pinned provider has no headroom on any worker that offers it: it parks until `until` (the
/// earliest reset). A step some worker may take now, or whose wait has no known reset, is not parked.
#[derive(Debug, Clone, PartialEq)]
pub struct Park {
    pub step_id: String,
    /// Unix seconds.
    pub until: i64,
    pub reason: String,
}

/// The quota waits of the queued steps, as [`Park`]s.
pub fn parked(view: &dyn View, config: &Config, now: TsUs) -> Vec<Park> {
    let workers: Vec<Value> = view.workers().iter().map(Worker::to_v1).collect();
    let mut out = Vec::new();
    for s in view.queued_steps() {
        let doc = s.to_v1();
        let harness = text(&doc, "harness");
        if harness.is_empty() || accounts_of(view, harness).is_empty() {
            continue;
        }
        let offering: Vec<&Value> = workers
            .iter()
            .filter(|w| {
                w.get("harnesses")
                    .and_then(Value::as_array)
                    .is_some_and(|hs| hs.iter().any(|h| h.as_str() == Some(harness)))
            })
            .collect();
        if offering.is_empty() {
            continue;
        }
        let mut earliest: Option<i64> = None;
        let mut reasons = Vec::new();
        let mut all_deferred = true;
        for w in offering {
            match decide(view, config, &Held::default(), &doc, w, now) {
                Ok(_) => {
                    all_deferred = false;
                    break;
                }
                Err((until, reason)) => {
                    reasons.push(reason);
                    if let Some(u) = until {
                        earliest = Some(earliest.map_or(u, |e| e.min(u)));
                    }
                }
            }
        }
        if let (true, Some(until)) = (all_deferred, earliest) {
            out.push(Park {
                step_id: s.id().to_string(),
                until,
                reason: reasons.join("; "),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use kordlet_types::{EntityDoc, EntityKind, IdemReceipt, IndexArg, LeaseState};
    use serde_json::json;

    use super::*;
    use crate::entities::card::Card;
    use crate::entities::message::Message;
    use crate::entities::node::Node;
    use crate::entities::project::Project;
    use crate::entities::run::Run;
    use crate::sched::eligible::fixture;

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
            observed_at: None,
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
        // A reading whose reset passed is unknown again.
        let stale = window(Some(99.0), Some(100), &[]).at(100);
        assert_eq!((stale.utilization_pct, stale.reset_at), (None, None));
        let stale = window(Some(99.0), Some(100), &[]).at_ledger(100);
        assert_eq!((stale.utilization_pct, stale.reset_at), (None, None));
    }

    // REVIEW-FIXES-02: the expiry of a reading that names no reset was added to `Window::at`, which the accounts view
    // and the eval budget read whatever the flag; with `QuotaDispatch` off they changed. Only the ledger's admission
    // (`at_ledger`) lets such a reading lapse after the rejection probe time; `at` keeps it until a newer one comes.
    #[test]
    fn only_the_ledger_lets_a_reading_with_no_reset_lapse() {
        let full = Window {
            observed_at: Some(1_000),
            ..window(Some(100.0), None, &[])
        };
        let later = 1_000 + REJECTION_PROBE_S;
        let kept = full.clone().at(later);
        assert_eq!(kept.utilization_pct, Some(100.0), "outside the ledger it holds");
        assert_eq!(full.clone().at_ledger(later - 1).utilization_pct, Some(100.0));
        assert_eq!(
            full.clone().at_ledger(later).utilization_pct,
            None,
            "the ledger lets it lapse"
        );
        let unstamped = window(Some(100.0), None, &[]);
        assert_eq!(unstamped.clone().at(later).utilization_pct, Some(100.0));
        assert_eq!(unstamped.at_ledger(later).utilization_pct, None);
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
        // Half a window left: the price is a half.
        let half = window(Some(10.0), Some(now + window_len_s("five_hour") / 2), &[]);
        assert!((scarcity_price(&half, now) - 0.5).abs() < 1e-9);
        assert_eq!(
            scarcity_price(&window(None, None, &[]), now),
            1.0,
            "unknown is full price"
        );
    }

    fn account(windows: Value) -> EntityDoc {
        EntityDoc {
            kind: KIND,
            id: "max".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "max", "harness": "claude", "cost_basis": "subscription", "owner_reserve_pct": 15.0,
                "bindings": ["w1"], "windows": windows}),
        }
    }

    #[test]
    fn a_step_with_no_headroom_waits_for_the_earliest_reset_and_one_without_accounts_runs() {
        let now = fixture::now();
        let reset = fixture::NOW + 1800;
        let mut view = fixture::view(&json!({"workers": [fixture::worker("w1", &["claude"])]}));
        let step = fixture::step(&fixture::job("s1", "implement", Some("claude")));
        let worker = view.worker("w1").unwrap();
        assert_eq!(
            admit(&view, &step, &worker, &Config::default(), now),
            Admission::Admit,
            "no account: v1"
        );
        view.put_doc(account(
            json!({"five_hour": {"utilization_pct": 79.0, "reset_at": reset, "reservations": {}}}),
        ));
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
        // After the reset the window is unknown and admits under the ceiling.
        assert_eq!(
            admit(&view, &step, &worker, &Config::default(), TsUs::from_secs(reset)),
            Admission::Admit
        );
    }

    #[test]
    fn a_pinned_provider_with_no_headroom_parks_with_the_reset_time() {
        let now = fixture::now();
        let reset = fixture::NOW + 1800;
        let mut view = fixture::view(&json!({"runs": [fixture::run()],
            "jobs": [fixture::job("s1", "implement", Some("claude")), fixture::job("s2", "implement", None)],
            "workers": [fixture::worker("w1", &["claude"])]}));
        view.put_doc(account(
            json!({"five_hour": {"utilization_pct": 100.0, "reset_at": reset, "reservations": {}}}),
        ));
        let parks = parked(&view, &Config::default(), now);
        assert_eq!(parks.len(), 1, "only the pinned step parks: {parks:?}");
        assert_eq!((parks[0].step_id.as_str(), parks[0].until), ("s1", reset));
        assert!(parks[0].reason.contains("five_hour"), "{}", parks[0].reason);
        // A second worker with its own account that has headroom: no park.
        view.put(&Worker::from_v1(&fixture::worker("w2", &["claude"])).unwrap());
        let mut other = account(json!({"five_hour": {"utilization_pct": 10.0, "reset_at": reset, "reservations": {}}}));
        other.id = "pro".into();
        other.doc["id"] = json!("pro");
        other.doc["bindings"] = json!(["w2"]);
        view.put_doc(other);
        assert!(parked(&view, &Config::default(), now).is_empty());
    }

    #[test]
    fn the_owner_reserve_is_never_spent_by_kordlet_whatever_runs() {
        // Fill the window attempt by attempt through the ledger: it stops before the owner's 15%.
        let now = fixture::now();
        let jobs: Vec<Value> = (0..40)
            .map(|i| fixture::job(&format!("s{i:02}"), "implement", Some("claude")))
            .collect();
        let mut view = fixture::view(&json!({"runs": [fixture::run()], "jobs": jobs,
            "workers": [fixture::worker("w1", &["claude"])]}));
        let mut doc = account(
            json!({"five_hour": {"utilization_pct": 20.0, "reset_at": fixture::NOW + 3600,
            "reservations": {}}}),
        );
        doc.doc["refresh_checked"] = json!(["2.1.0"]);
        view.put_doc(doc);
        let mut w = fixture::worker("w1", &["claude"]);
        w["cli_versions"] = json!({"claude": "2.1.0"});
        view.put(&Worker::from_v1(&w).unwrap());
        let worker = view.worker("w1").unwrap();
        let flags = Flags::from_iter([Flag::QuotaDispatch]);
        let config = Config::default();
        let mut ledger = Ledger::new(&view, &config, &flags);
        let mut reserved = 0.0;
        for s in view.queued_steps() {
            if let Ok(Some(account)) = ledger.account_for(&s, &worker, now) {
                reserved += ledger.reserve(&s, &account).iter().map(|r| r.amount_pct).sum::<f64>();
            }
        }
        assert!(20.0 + reserved <= 100.0 - 15.0 - SAFETY_MARGIN_PCT, "{reserved}");
        assert_eq!(
            reserved, 60.0,
            "everything up to the margin and the reserve is Kordlet's"
        );
        // With the flag off the ledger admits and reserves nothing, exactly as before.
        let off = Ledger::new(&view, &config, &Flags::none());
        let s = view.queued_steps().remove(0);
        assert_eq!(off.admit(&s, &worker, now), Admission::Admit);
        assert_eq!(off.account_for(&s, &worker, now), Ok(None));
    }

    #[test]
    fn a_binding_runs_two_sessions_until_its_cli_passed_the_refresh_check() {
        let now = fixture::now();
        let mut running = Vec::new();
        for id in ["r1", "r2"] {
            let mut j = fixture::job(id, "implement", Some("claude"));
            j["status"] = json!("running");
            j["worker_id"] = json!("w1");
            j["attempt"] = json!(1);
            running.push(j);
        }
        running.push(fixture::job("s1", "implement", Some("claude")));
        let mut view = fixture::view(&json!({"runs": [fixture::run()], "jobs": running,
            "workers": [fixture::worker("w1", &["claude"])]}));
        view.put_doc(account(
            json!({"five_hour": {"utilization_pct": 10.0, "reset_at": fixture::NOW + 3600, "reservations": {}}}),
        ));
        let step = view.step("s1").unwrap();
        let worker = view.worker("w1").unwrap();
        match admit(&view, &step, &worker, &Config::default(), now) {
            Admission::Defer { until, reason } => {
                assert_eq!(until, None, "a binding cap has no reset");
                assert!(reason.contains("concurrent-refresh"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        let mut doc = account(
            json!({"five_hour": {"utilization_pct": 10.0, "reset_at": fixture::NOW + 3600, "reservations": {}}}),
        );
        doc.doc["refresh_checked"] = json!(["2.1.0"]);
        view.put_doc(doc);
        let mut w = fixture::worker("w1", &["claude"]);
        w["cli_versions"] = json!({"claude": "2.1.0"});
        view.put(&Worker::from_v1(&w).unwrap());
        let worker = view.worker("w1").unwrap();
        assert_eq!(admit(&view, &step, &worker, &Config::default(), now), Admission::Admit);
    }

    // O-6: no worker reports `cli_versions`, so the version a binding runs is the one its node attested for the
    // provider's routes (`node.route_attested`), and the owner's `refresh_checked` list names it by its number. Before,
    // the ceiling of 2 sessions per binding could never be lifted.
    #[test]
    fn the_refresh_check_reads_the_cli_version_the_node_attested() {
        let now = fixture::now();
        let mut jobs = Vec::new();
        for id in ["r1", "r2"] {
            let mut j = fixture::job(id, "implement", Some("claude"));
            j["status"] = json!("running");
            j["worker_id"] = json!("w1");
            j["attempt"] = json!(1);
            jobs.push(j);
        }
        jobs.push(fixture::job("s1", "implement", Some("claude")));
        let mut view = fixture::view(&json!({"runs": [fixture::run()], "jobs": jobs,
            "workers": [fixture::worker("w1", &["claude"])]}));
        let mut doc = account(
            json!({"five_hour": {"utilization_pct": 10.0, "reset_at": fixture::NOW + 3600, "reservations": {}}}),
        );
        doc.doc["refresh_checked"] = json!(["2.1.0"]);
        view.put_doc(doc);
        let node = |versions: &[&str]| {
            let routes: serde_json::Map<String, Value> = versions
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    (
                        format!("acct-{i}|claude|default|default"),
                        json!({"eligible": true, "cli_version": v, "at": fixture::NOW}),
                    )
                })
                .collect();
            Node::from_v1(&json!({"id": "w1", "machine": "m1", "routes": routes})).unwrap()
        };
        let step = view.step("s1").unwrap();
        let worker = view.worker("w1").unwrap();
        let config = Config::default();
        assert!(
            matches!(admit(&view, &step, &worker, &config, now), Admission::Defer { .. }),
            "no version known: the ceiling holds"
        );
        view.put(&node(&["2.1.0 (Claude Code)"]));
        assert_eq!(admit(&view, &step, &worker, &config, now), Admission::Admit);
        view.put(&node(&["2.1.0 (Claude Code)", "2.2.0 (Claude Code)"]));
        assert!(
            matches!(admit(&view, &step, &worker, &config, now), Admission::Defer { .. }),
            "a version that did not pass keeps the ceiling"
        );
        view.put(&node(&["3.0.0"]));
        assert!(matches!(
            admit(&view, &step, &worker, &config, now),
            Admission::Defer { .. }
        ));
    }

    // O-6: a reading of a full window that names no reset parks the step until the probe time, and then the window is
    // unknown again and admits under the ceiling. Before, it deferred with no time and held the step for good while no
    // new reading came (a Claude login is read only from its own sessions' streams).
    #[test]
    fn a_full_reading_with_no_reset_holds_only_for_the_probe_time() {
        let now = fixture::now();
        let mut view = fixture::view(&json!({"runs": [fixture::run()],
            "jobs": [fixture::job("s1", "implement", Some("claude"))],
            "workers": [fixture::worker("w1", &["claude"])]}));
        view.put_doc(account(
            json!({"five_hour": {"utilization_pct": 100.0, "reset_at": null,
            "observed_at": fixture::NOW, "reservations": {}}}),
        ));
        let step = view.step("s1").unwrap();
        let worker = view.worker("w1").unwrap();
        let config = Config::default();
        let probe = fixture::NOW + REJECTION_PROBE_S;
        assert_eq!(
            admit(&view, &step, &worker, &config, now),
            Admission::Defer {
                until: Some(TsUs::from_secs(probe)),
                reason: "max: five_hour is at 100% with 0% reserved".into()
            }
        );
        let parks = parked(&view, &config, now);
        assert_eq!(parks.len(), 1, "the step parks with a time and a reason");
        assert_eq!(parks[0].until, probe);
        assert_eq!(
            admit(&view, &step, &worker, &config, TsUs::from_secs(probe)),
            Admission::Admit
        );
        // A reading that says neither when it was taken nor when the window resets holds not at all.
        view.put_doc(account(
            json!({"five_hour": {"utilization_pct": 100.0, "reset_at": null,
            "reservations": {}}}),
        ));
        assert_eq!(admit(&view, &step, &worker, &config, now), Admission::Admit);
        // A known reset still holds until the reset.
        view.put_doc(account(
            json!({"five_hour": {"utilization_pct": 100.0, "reset_at": probe + 60,
            "observed_at": fixture::NOW, "reservations": {}}}),
        ));
        assert!(matches!(
            admit(&view, &step, &worker, &config, TsUs::from_secs(probe)),
            Admission::Defer { .. }
        ));
    }

    #[test]
    fn unknown_headroom_admits_two_attempts_in_one_pass_and_learns() {
        let now = fixture::now();
        let jobs: Vec<Value> = (0..3)
            .map(|i| fixture::job(&format!("s{i}"), "implement", Some("claude")))
            .collect();
        let mut view = fixture::view(&json!({"runs": [fixture::run()], "jobs": jobs,
            "workers": [fixture::worker("w1", &["claude"])]}));
        let mut doc = account(json!({"five_hour": {"utilization_pct": null, "reset_at": null, "reservations": {}}}));
        doc.doc["refresh_checked"] = json!(["2"]);
        view.put_doc(doc);
        let mut w = fixture::worker("w1", &["claude"]);
        w["cli_versions"] = json!({"claude": "2"});
        view.put(&Worker::from_v1(&w).unwrap());
        let worker = view.worker("w1").unwrap();
        let config = Config::default();
        let mut ledger = Ledger::new(&view, &config, &Flags::from_iter([Flag::QuotaDispatch]));
        let mut admitted = 0;
        for s in view.queued_steps() {
            if let Ok(Some(a)) = ledger.account_for(&s, &worker, now) {
                assert_eq!(ledger.reserve(&s, &a).len(), 1);
                admitted += 1;
            }
        }
        assert_eq!(admitted, UNKNOWN_CONCURRENCY);
    }

    #[test]
    fn projects_share_a_scarce_window_by_weight_within_a_lane() {
        let now = fixture::now();
        let job = |id: &str, project: &str, status: &str| {
            let mut j = fixture::job(id, "implement", Some("claude"));
            j["project"] = json!(project);
            j["status"] = json!(status);
            if status == "running" {
                j["worker_id"] = json!("w1");
                j["attempt"] = json!(1);
            }
            j
        };
        let mut view = fixture::view(&json!({"runs": [fixture::run()], "jobs": [
            job("a1", "alpha", "running"), job("a2", "alpha", "running"), job("a3", "alpha", "queued"),
            job("b1", "beta", "queued")], "workers": [fixture::worker("w1", &["claude"])]}));
        // 62% used, 15% reserve, 5% margin: a pool of 18%; alpha holds 10% of it, and what is left holds one more
        // step, not one of each project.
        let mut doc = account(
            json!({"five_hour": {"utilization_pct": 62.0, "reset_at": fixture::NOW + 3600,
            "reservations": {"a1:1": 5.0, "a2:1": 5.0}}}),
        );
        doc.doc["refresh_checked"] = json!(["2"]);
        view.put_doc(doc);
        let mut w = fixture::worker("w1", &["claude"]);
        w["cli_versions"] = json!({"claude": "2"});
        view.put(&Worker::from_v1(&w).unwrap());
        let worker = view.worker("w1").unwrap();
        let config = fixture::config(json!({"alpha": {}, "beta": {}}));
        let a3 = view.step("a3").unwrap();
        let b1 = view.step("b1").unwrap();
        match admit(&view, &a3, &worker, &config, now) {
            Admission::Defer { reason, .. } => assert!(reason.contains("share"), "{reason}"),
            other => panic!("alpha is past its share while beta waits: {other:?}"),
        }
        assert_eq!(admit(&view, &b1, &worker, &config, now), Admission::Admit);
        // With beta weighted down to nothing much, alpha's share covers it again.
        let weighted = fixture::config(json!({"alpha": {"quota_weight": 9.0}, "beta": {"quota_weight": 1.0}}));
        assert_eq!(admit(&view, &a3, &worker, &weighted, now), Admission::Admit);
    }

    struct NoKit;

    impl crate::prompts::Prompts for NoKit {
        fn render(&self, key: crate::prompts::PromptKey, _: &crate::prompts::PromptVars) -> crate::prompts::Rendered {
            crate::prompts::Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Counter(u8);

    impl kordlet_types::Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    /// Submits account commands through the engine, as the controller's accounts service does.
    fn submit(view: &mut crate::view::MemView, flags: &Flags, cmds: Vec<crate::command::account::Cmd>) {
        use crate::engine::{Actor, Command, Ctx, Submission, decide};
        for cmd in cmds {
            let config = Config::default();
            let mut entropy = Counter(0);
            let mut ctx = Ctx {
                view,
                now: fixture::now(),
                config: &config,
                flags,
                prompts: &NoKit,
                entropy: &mut entropy,
            };
            if let Ok(d) = decide(&mut ctx, Submission::new(Command::Account(cmd), Actor::new("system"))) {
                view.apply_events(&d.events);
            }
        }
    }

    #[test]
    fn with_the_flag_off_dispatch_is_exactly_as_before() {
        use kordlet_types::events::account::{AccountDefined, WindowRead};

        use crate::command::account::Cmd;
        use crate::sched::lanes::{Policy, schedule};
        let config = fixture::config(json!({"demo": {"allowed_harnesses": ["claude"]}}));
        let state = json!({"runs": [fixture::run()], "jobs": [fixture::job("s1", "implement", Some("claude")),
            fixture::job("s2", "review", Some("claude"))], "workers": [fixture::worker("w1", &["claude"])]});
        let pass = |view: &crate::view::MemView| {
            let flags = Flags::from_iter([Flag::QuotaDispatch]);
            let (a, e) = schedule(view, fixture::now(), &config, &flags, &Policy::default());
            (
                a.into_iter().map(|a| (a.step_id, a.worker_id)).collect::<Vec<_>>(),
                e.into_iter().map(|e| (e.step_id, e.code)).collect::<Vec<_>>(),
            )
        };
        let plain = fixture::view(&state);
        let before = pass(&plain);
        assert_eq!(before.0.len(), 1, "one agent slot: {before:?}");
        // The same owner actions (an exhausted account on the only worker) with the flag off change nothing.
        let actions = || {
            vec![
                Cmd::Define(Box::new(AccountDefined {
                    account_id: "max".into(),
                    provider: "claude-code".into(),
                    harness: Some("claude".into()),
                    cost_basis: "subscription".into(),
                    owner_reserve_pct: 15.0,
                    windows: vec!["five_hour".into()],
                    bindings: vec!["w1".into()],
                    refresh_checked: Vec::new(),
                    spend_caps: Default::default(),
                    account_ref: None,
                })),
                Cmd::Read(WindowRead {
                    account_id: "max".into(),
                    window: "five_hour".into(),
                    utilization_pct: Some(100.0),
                    reset_at: Some(fixture::NOW + 1800),
                    source: "rejection".into(),
                    observed_at: Some(fixture::NOW),
                }),
            ]
        };
        let mut off = fixture::view(&state);
        submit(&mut off, &Flags::none(), actions());
        assert!(off.entity(KIND, "max").is_none());
        assert_eq!(pass(&off), before);
        assert!(parked(&off, &config, fixture::now()).is_empty());
        // With it on the account exists and the step waits for the reset.
        let mut on = fixture::view(&state);
        submit(&mut on, &Flags::from_iter([Flag::QuotaDispatch]), actions());
        let (assigned, explained) = pass(&on);
        assert!(assigned.is_empty());
        assert!(
            explained.iter().all(|(_, code)| code == "queued.quota"),
            "{explained:?}"
        );
        assert_eq!(parked(&on, &config, fixture::now()).len(), 2);
    }

    /// `(step, worker)` per assignment and `(step, code)` per explain record.
    type Pass = (Vec<(String, String)>, Vec<(String, String)>);

    fn scheduled(view: &crate::view::MemView, config: &Config, flags: &Flags) -> Pass {
        use crate::sched::lanes::{Policy, schedule};
        let (a, e) = schedule(view, fixture::now(), config, flags, &Policy::default());
        (
            a.into_iter().map(|a| (a.step_id, a.worker_id)).collect(),
            e.into_iter().map(|e| (e.step_id, e.code)).collect(),
        )
    }

    // O-6: a step held back only by a node's failed route attestation is explained as the provider being unavailable
    // there, lifted when the route attests again; before, it read `queued.quota`, "the window resets", which no reset
    // ever lifted. With the flag off the route plays no part.
    #[test]
    fn a_failed_route_attestation_is_explained_as_the_provider_unavailable() {
        let config = fixture::config(json!({"demo": {"allowed_harnesses": ["claude"]}}));
        let mut w = fixture::worker("w1", &["claude"]);
        w["slots"] = json!({"agent": 2});
        let mut view = fixture::view(&json!({"runs": [fixture::run()],
            "jobs": [fixture::job("s1", "implement", Some("claude"))], "workers": [w]}));
        view.put(
            &Node::from_v1(
                &json!({"id": "w1", "machine": "m1", "routes": {"default|claude|default|default":
                {"eligible": false, "reasons": ["the micro-request failed: env.tool_missing"], "at": fixture::NOW}}}),
            )
            .unwrap(),
        );
        view.volatile.insert(
            (
                crate::command::link::LINK.as_str().to_string(),
                "w1".into(),
                crate::command::link::ROUTES_ATTESTING.into(),
            ),
            json!({"at": fixture::now().0}),
        );
        let on = Flags::from_iter([Flag::QuotaDispatch]);
        let (assigned, explained) = scheduled(&view, &config, &on);
        assert!(assigned.is_empty(), "{assigned:?}");
        assert_eq!(
            explained,
            vec![("s1".to_string(), "queued.provider_unavailable".to_string())]
        );
        let (assigned, _) = scheduled(&view, &config, &Flags::none());
        assert_eq!(assigned.len(), 1, "off, the route plays no part");
    }

    // O-6: the binding ceiling is one machine's: placements of the same account on other machines in the same pass do
    // not fill it. Before, two placements anywhere refused the account on every further machine for the pass.
    #[test]
    fn placements_on_other_machines_do_not_fill_a_bindings_ceiling() {
        let config = fixture::config(json!({"demo": {"allowed_harnesses": ["claude"]}}));
        let workers: Vec<Value> = ["w1", "w2", "w3"]
            .iter()
            .map(|id| {
                let mut w = fixture::worker(id, &["claude"]);
                w["slots"] = json!({"agent": 1});
                w
            })
            .collect();
        let jobs: Vec<Value> = (1..=3)
            .map(|i| fixture::job(&format!("s{i}"), "implement", Some("claude")))
            .collect();
        let mut view = fixture::view(&json!({"runs": [fixture::run()], "jobs": jobs, "workers": workers}));
        let mut doc = account(
            json!({"five_hour": {"utilization_pct": 10.0, "reset_at": fixture::NOW + 3600, "reservations": {}}}),
        );
        doc.doc["bindings"] = json!(["w1", "w2", "w3"]);
        view.put_doc(doc);
        let (assigned, explained) = scheduled(&view, &config, &Flags::from_iter([Flag::QuotaDispatch]));
        assert_eq!(assigned.len(), 3, "{assigned:?} {explained:?}");
        let machines: BTreeSet<&str> = assigned.iter().map(|(_, w)| w.as_str()).collect();
        assert_eq!(machines.len(), 3);
    }

    #[test]
    fn two_placements_in_one_pass_never_both_take_the_last_headroom() {
        let config = fixture::config(json!({"demo": {"allowed_harnesses": ["claude"]}}));
        let mut w = fixture::worker("w1", &["claude"]);
        w["slots"] = json!({"agent": 4});
        let mut view = fixture::view(&json!({"runs": [fixture::run()], "jobs": [
            fixture::job("s1", "implement", Some("claude")), fixture::job("s2", "implement", Some("claude"))],
            "workers": [w]}));
        // 74% used of the 80% Kordlet may spend: room for one implement step (5%), not two.
        view.put_doc(account(
            json!({"five_hour": {"utilization_pct": 74.0, "reset_at": fixture::NOW + 3600, "reservations": {}}}),
        ));
        let on = Flags::from_iter([Flag::QuotaDispatch]);
        let (assigned, explained) = scheduled(&view, &config, &on);
        assert_eq!(assigned.len(), 1, "{assigned:?}");
        assert_eq!(explained.len(), 1, "{explained:?}");
        assert_eq!(explained[0].1, "queued.quota");
        // Each step alone would fit: the free admission, which forgets the pass, admits both.
        let worker = view.worker("w1").unwrap();
        for s in view.queued_steps() {
            assert_eq!(admit(&view, &s, &worker, &config, fixture::now()), Admission::Admit);
        }
    }

    #[test]
    fn turning_the_flag_off_after_accounts_exist_removes_every_quota_wait() {
        let config = fixture::config(json!({"demo": {"allowed_harnesses": ["claude"]}}));
        let mut w = fixture::worker("w1", &["claude"]);
        w["slots"] = json!({"agent": 2});
        let state = json!({"runs": [fixture::run()], "jobs": [fixture::job("s1", "implement", Some("claude")),
            fixture::job("s2", "review", Some("claude"))], "workers": [w]});
        let v1 = scheduled(&fixture::view(&state), &config, &Flags::none());
        assert_eq!(v1.0.len(), 2, "{v1:?}");
        // An exhausted account defined while the flag was on stays in the journal.
        let mut left = fixture::view(&state);
        left.put_doc(account(
            json!({"five_hour": {"utilization_pct": 100.0, "reset_at": fixture::NOW + 1800, "reservations": {}}}),
        ));
        let on = scheduled(&left, &config, &Flags::from_iter([Flag::QuotaDispatch]));
        assert!(
            on.0.is_empty() && on.1.iter().all(|(_, code)| code == "queued.quota"),
            "{on:?}"
        );
        assert_eq!(
            scheduled(&left, &config, &Flags::none()),
            v1,
            "off, quota plays no part"
        );
    }

    #[test]
    fn subscriptions_count_nothing_toward_the_dollar_caps() {
        assert_eq!(cost_toward_caps(&json!({"cost_basis": "subscription"}), 4.2), 0.0);
        assert_eq!(cost_toward_caps(&json!({"cost_basis": "local"}), 4.2), 0.0);
        assert_eq!(cost_toward_caps(&json!({"cost_basis": "metered"}), 4.2), 4.2);
        assert_eq!(cost_toward_caps(&json!({"cost_basis": "metered"}), f64::NAN), 0.0);
    }
}
