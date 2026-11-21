//! Off-policy evaluation of routing decisions (P7-06): what a candidate policy would have earned on the recorded
//! decisions, from their logged propensities, without running anything.
//!
//! [`ope`] answers the inverse-propensity estimate and the doubly robust one (with a reward model per action). A
//! decision without a logged propensity for its chosen action is excluded and counted, never assumed uniform.
//!
//! Decision-policy replay of the routing table (`ARCHITECTURE.md` 7.5, 7.6): [`routed_entry`] reads one routed step
//! of the redacted journal view (its `role_route` record, `kordlet_domain::routing_policy::STEP_KEY`) into a
//! [`RoutedDecision`] whose reward is [`utility`], and [`replay`] estimates what a candidate routing table (the builtin
//! or a kit variant narrowed to it, [`candidate_table`]) would have earned on those decisions with [`ope`], with a
//! confidence interval and the effective sample size, or answers inconclusive when the log does not support it. It
//! runs nothing, writes nothing to the journal and promotes nothing: the eval role records its answer as a loop fact.

use std::collections::BTreeMap;

use kordlet_domain::routing_policy::RoutingPolicy;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One recorded decision.
#[derive(Debug, Clone, PartialEq)]
pub struct Logged {
    /// The candidates' ids, as the decision listed them.
    pub actions: Vec<String>,
    /// The logging policy's propensity per candidate; empty when none was logged.
    pub propensities: Vec<f64>,
    pub chosen: usize,
    pub reward: f64,
}

/// The estimates.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    pub ips: f64,
    pub doubly_robust: f64,
    pub used: usize,
    /// Decisions without logged propensities.
    pub excluded: usize,
}

/// Evaluates `policy` (the probability it gives each action of a decision) on logged decisions; `model` predicts
/// the reward of an action in a decision for the doubly robust estimate.
pub fn ope(
    decisions: &[Logged],
    policy: &dyn Fn(&Logged, usize) -> f64,
    model: &dyn Fn(&Logged, usize) -> f64,
) -> Estimate {
    let (mut ips, mut dr, mut used, mut excluded) = (0.0, 0.0, 0usize, 0usize);
    for d in decisions {
        let logged = d.propensities.get(d.chosen).copied().filter(|p| *p > 0.0);
        let Some(mu) = logged.filter(|_| d.propensities.len() == d.actions.len()) else {
            excluded += 1;
            continue;
        };
        let pi = policy(d, d.chosen);
        let w = pi / mu;
        ips += w * d.reward;
        let direct: f64 = (0..d.actions.len()).map(|a| policy(d, a) * model(d, a)).sum();
        dr += direct + w * (d.reward - model(d, d.chosen));
        used += 1;
    }
    let n = used.max(1) as f64;
    Estimate {
        ips: ips / n,
        doubly_robust: dr / n,
        used,
        excluded,
    }
}

// ---- The effect of a candidate decision policy (the recovery, review and retrieval evaluators). ----

/// What a candidate decision policy would have earned on logged decisions, against what the logging policy earned
/// on the same decisions (`crate::decision::{recovery, review, retrieval}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyEffect {
    /// Decisions the estimator used.
    pub used: usize,
    /// Decisions without a usable logged propensity for their chosen action: excluded and counted, never assumed
    /// uniform.
    pub excluded: usize,
    /// Decisions whose outcome gives no reward (the evaluator says when): left out and counted.
    pub unscored: usize,
    /// Used decisions on which the candidate weighs an action the logging policy gave no propensity: the log cannot
    /// say what that action earns there, so the estimate leans on the reward model.
    pub unsupported: usize,
    /// Kish effective sample size of the (clipped) importance weights: `(sum w)^2 / sum w^2`.
    pub ess: f64,
    /// The cap each importance weight was clipped to ([`DEFAULT_WEIGHT_CLIP`] unless the caller set one).
    #[serde(default)]
    pub weight_clip: f64,
    /// Used decisions whose importance weight was past the cap and clipped to it.
    #[serde(default)]
    pub clipped: usize,
    /// Decisions on which the candidate's probabilities are not a distribution (not finite and non-negative, or not
    /// summing to 1 within [`DISTRIBUTION_TOLERANCE`]): refused, left out and counted.
    #[serde(default)]
    pub refused: usize,
    /// The mean reward the logging policies earned on the used decisions; `None` when none was used.
    pub logged_value: Option<f64>,
    /// The inverse-propensity estimate of the candidate's value.
    pub ips: Option<f64>,
    /// The doubly robust estimate of the candidate's value (the reward model is the mean logged reward per action).
    pub value: Option<f64>,
    /// `value - logged_value`: what the candidate would change.
    pub effect: Option<f64>,
}

/// The default cap of one importance weight (`pi / mu`): a candidate that weighs an action the logging policy rarely
/// took cannot let that one decision outweigh the rest.
pub const DEFAULT_WEIGHT_CLIP: f64 = 20.0;
/// How far a candidate's probabilities on one decision may sum from 1.
pub const DISTRIBUTION_TOLERANCE: f64 = 1e-6;

/// Whether `pi` is a distribution over `actions` actions: as many entries (a missing one is 0), each finite and
/// non-negative, summing to 1 within [`DISTRIBUTION_TOLERANCE`].
fn is_distribution(pi: &[f64], actions: usize) -> bool {
    pi.len() <= actions
        && pi.iter().all(|p| p.is_finite() && *p >= 0.0)
        && (pi.iter().sum::<f64>() - 1.0).abs() <= DISTRIBUTION_TOLERANCE
}

/// Estimates a candidate policy's effect with [`policy_effect_clipped`] at [`DEFAULT_WEIGHT_CLIP`].
pub fn policy_effect(decisions: &[(Logged, Vec<f64>)], unscored: usize) -> PolicyEffect {
    policy_effect_clipped(decisions, unscored, DEFAULT_WEIGHT_CLIP)
}

/// Estimates a candidate policy's effect (inverse-propensity and doubly robust, as [`ope`]): each decision is a
/// logged decision with the candidate's probability of each of its actions (in the logged order; a missing entry is
/// 0). A decision whose candidate probabilities are not a distribution is refused and counted. Each importance weight
/// is clipped to `clip` (a cap that is not a positive number is [`DEFAULT_WEIGHT_CLIP`]) and the clipped ones are
/// counted; the effective sample size is of the clipped weights. `unscored` is passed through.
pub fn policy_effect_clipped(decisions: &[(Logged, Vec<f64>)], unscored: usize, clip: f64) -> PolicyEffect {
    let clip = if clip.is_finite() && clip > 0.0 {
        clip
    } else {
        DEFAULT_WEIGHT_CLIP
    };
    let refused = decisions
        .iter()
        .filter(|(l, pi)| !is_distribution(pi, l.actions.len()))
        .count();
    let decisions: Vec<&(Logged, Vec<f64>)> = decisions
        .iter()
        .filter(|(l, pi)| is_distribution(pi, l.actions.len()))
        .collect();
    let usable =
        |l: &Logged| l.propensities.len() == l.actions.len() && l.propensities.get(l.chosen).is_some_and(|p| *p > 0.0);
    let mut sums: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
    let (mut total, mut count) = (0.0, 0.0);
    for (l, _) in decisions.iter().filter(|(l, _)| usable(l)) {
        let e = sums.entry(l.actions[l.chosen].as_str()).or_default();
        e.0 += l.reward;
        e.1 += 1.0;
        total += l.reward;
        count += 1.0;
    }
    let overall = if count > 0.0 { total / count } else { 0.0 };
    let model = |l: &Logged, a: usize| {
        l.actions
            .get(a)
            .and_then(|id| sums.get(id.as_str()))
            .map_or(overall, |(s, n)| s / n)
    };
    let (mut ips, mut dr, mut used, mut excluded, mut unsupported) = (0.0, 0.0, 0usize, 0usize, 0usize);
    let (mut sw, mut sw2, mut clipped) = (0.0, 0.0, 0usize);
    for (l, pi) in decisions {
        if !usable(l) {
            excluded += 1;
            continue;
        }
        let p = |a: usize| pi.get(a).copied().filter(|p| p.is_finite() && *p > 0.0).unwrap_or(0.0);
        if (0..l.actions.len()).any(|a| p(a) > 0.0 && l.propensities[a] <= 0.0) {
            unsupported += 1;
        }
        let raw = p(l.chosen) / l.propensities[l.chosen];
        if raw > clip {
            clipped += 1;
        }
        let w = raw.min(clip);
        sw += w;
        sw2 += w * w;
        ips += w * l.reward;
        let direct: f64 = (0..l.actions.len()).map(|a| p(a) * model(l, a)).sum();
        dr += direct + w * (l.reward - model(l, l.chosen));
        used += 1;
    }
    let n = used as f64;
    let logged_value = (used > 0).then_some(total / count.max(1.0));
    let value = (used > 0).then(|| dr / n);
    PolicyEffect {
        used,
        excluded,
        unscored,
        unsupported,
        ess: if sw2 > 0.0 { sw * sw / sw2 } else { 0.0 },
        weight_clip: clip,
        clipped,
        refused,
        logged_value,
        ips: (used > 0).then(|| ips / n),
        value,
        effect: value.zip(logged_value).map(|(v, l)| v - l),
    }
}

// ---- Decision-policy replay of the routing table. ----

/// The utility inputs of one routed decision: what its chosen route earned on the attempts that count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteUtility {
    /// The route's last counted attempt succeeded; a review that asked for changes (`findings`) succeeded.
    pub succeeded: bool,
    /// Counted attempts of the route that failed (each one a repair round of the step).
    pub repairs: u32,
    /// Owner actions on the card (`retry`, `repair`).
    pub touches: u32,
    /// Minutes the step's last attempt ran, when recorded.
    pub minutes: Option<f64>,
}

/// What a repair round costs a success.
pub const REPAIR_COST: f64 = 0.1;
/// What an owner touch costs a success.
pub const TOUCH_COST: f64 = 0.15;
/// The most repairs and touches together may cost a success.
pub const FRICTION_CAP: f64 = 0.5;
/// What a step that ran [`SLOW_MINUTES`] or longer costs a success.
pub const TIME_COST: f64 = 0.25;
/// The step duration at which [`TIME_COST`] is spent in full.
pub const SLOW_MINUTES: f64 = 240.0;

/// The reward of a routed decision: job outcome utility (`ARCHITECTURE.md` 7.5), in `[0, 1]`.
///
/// - A route that did not succeed earns 0. A review that asked for changes (`findings`) succeeded: finding problems is
///   the reviewer's job, never a failure of its route.
/// - A success earns 1, less [`REPAIR_COST`] per repair round and [`TOUCH_COST`] per owner touch (together at most
///   [`FRICTION_CAP`]), less up to [`TIME_COST`] in proportion to its duration up to [`SLOW_MINUTES`]. So every
///   success earns at least 0.25 and beats every failure, and among successes fewer repairs, fewer owner touches and
///   less time are better. An unknown duration costs nothing.
/// - Infrastructure is not the route's doing: `lost` and `blocked` attempts never reach this function
///   ([`routed_entry`] leaves them out, not zero, `ARCHITECTURE.md` 7.4).
pub fn utility(u: &RouteUtility) -> f64 {
    if !u.succeeded {
        return 0.0;
    }
    let friction = (REPAIR_COST * f64::from(u.repairs) + TOUCH_COST * f64::from(u.touches)).min(FRICTION_CAP);
    let slow = u
        .minutes
        .filter(|m| m.is_finite() && *m > 0.0)
        .map_or(0.0, |m| TIME_COST * (m / SLOW_MINUTES).min(1.0));
    1.0 - friction - slow
}

/// One routed decision as the replay keeps it: the logged candidates (ids and providers, in the logged order), their
/// logged propensities, the chosen one and what it earned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutedDecision {
    pub step: String,
    pub at_us: i64,
    pub role: String,
    pub ids: Vec<String>,
    pub providers: Vec<Option<String>>,
    pub propensities: Vec<f64>,
    pub chosen: usize,
    pub policy_version: String,
    pub explored: bool,
    pub utility: RouteUtility,
}

impl RoutedDecision {
    /// The decision as the estimator takes it, rewarded by [`utility`].
    pub fn logged(&self) -> Logged {
        Logged {
            actions: self.ids.clone(),
            propensities: self.propensities.clone(),
            chosen: self.chosen,
            reward: utility(&self.utility),
        }
    }

    fn candidates(&self) -> Vec<kordlet_types::session::RouteCandidate> {
        use kordlet_types::session::{Known, RouteCandidate};
        self.ids
            .iter()
            .zip(&self.providers)
            .map(|(id, provider)| RouteCandidate {
                id: id.clone(),
                executor: Known::Unknown,
                provider: provider.clone().into(),
                model: Known::Unknown,
                account: Known::Unknown,
                node: Known::Unknown,
                features: Default::default(),
            })
            .collect()
    }
}

/// Why a routed step is left out of the replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSkip {
    /// The owner pinned the route: no table chooses it, so no table is evaluated on it.
    Pinned,
    /// The record has no usable decision or propensities.
    Unlogged,
    /// No attempt of the chosen route ended with a result of its own: every attempt was `lost` or `blocked`, or ran
    /// off the route. Infrastructure, left out, not zero.
    Infrastructure,
    /// No attempt has finished.
    Unfinished,
}

/// One routed step of a finished card: its decision, or why it is left out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutedEntry {
    pub step: String,
    pub at_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<RoutedDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<RouteSkip>,
}

/// The routed decision of a step document of the redacted view (`None` for a step that was not routed). `touches` is
/// the card's owner touches, `fallback_us` the time used when the step records none.
///
/// Only the chosen route's own attempts count: `succeeded`, `findings` and `failed` outcomes whose `route` is the
/// chosen candidate. `lost` and `blocked` attempts, and attempts the claim's fallback moved off the route, are left
/// out; a step with none left is [`RouteSkip::Infrastructure`].
pub fn routed_entry(step: &str, doc: &Map<String, Value>, touches: usize, fallback_us: i64) -> Option<RoutedEntry> {
    let record = doc.get(kordlet_domain::routing_policy::STEP_KEY)?.as_object()?;
    let at_us = crate::corpus::v1::time_us(doc.get("created_at"))
        .or_else(|| crate::corpus::v1::time_us(doc.get("started_at")))
        .unwrap_or(fallback_us);
    let entry = |decision: Option<RoutedDecision>, skip: Option<RouteSkip>| {
        Some(RoutedEntry {
            step: step.to_string(),
            at_us,
            decision,
            skip,
        })
    };
    let skip = |why: RouteSkip| entry(None, Some(why));
    if record.get("pinned").and_then(Value::as_bool).unwrap_or(false) {
        return skip(RouteSkip::Pinned);
    }
    let decision = record
        .get("decision")
        .cloned()
        .and_then(|d| serde_json::from_value::<kordlet_types::session::RouteDecision>(d).ok())
        .filter(|d| d.validate().is_ok());
    let (Some(decision), Some(role)) = (decision, record.get("role").and_then(Value::as_str)) else {
        return skip(RouteSkip::Unlogged);
    };
    let chosen_id = decision.candidates[decision.chosen].id.clone();
    let outcomes = record
        .get("outcomes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if outcomes.is_empty() {
        return skip(RouteSkip::Unfinished);
    }
    let counted: Vec<&str> = outcomes
        .iter()
        .filter(|o| o.get("route").and_then(Value::as_str) == Some(chosen_id.as_str()))
        .filter_map(|o| o.get("outcome").and_then(Value::as_str))
        .filter(|o| matches!(*o, "succeeded" | "findings" | "failed"))
        .collect();
    let Some(last) = counted.last() else {
        return skip(RouteSkip::Infrastructure);
    };
    let repairs = counted.iter().filter(|o| **o == "failed").count();
    // The card's owner touches are not attributed to a step, so they are charged only to a route that itself failed
    // an attempt: a retry after an infrastructure loss, or a repair on another role's step, is not this route's cost.
    let touches = if repairs > 0 { touches } else { 0 };
    let utility = RouteUtility {
        succeeded: matches!(*last, "succeeded" | "findings"),
        repairs: u32::try_from(repairs).unwrap_or(u32::MAX),
        touches: u32::try_from(touches).unwrap_or(u32::MAX),
        minutes: crate::corpus::v1::step_record(step, doc).minutes,
    };
    entry(
        Some(RoutedDecision {
            step: step.to_string(),
            at_us,
            role: role.to_string(),
            ids: decision.candidates.iter().map(|c| c.id.clone()).collect(),
            providers: decision
                .candidates
                .iter()
                .map(|c| c.provider.value().cloned())
                .collect(),
            propensities: decision.propensities.clone(),
            chosen: decision.chosen,
            policy_version: decision.policy_version.clone(),
            explored: record.get("explored").and_then(Value::as_bool).unwrap_or(false),
            utility,
        }),
        None,
    )
}

/// A kit variant's routing table as a candidate: parsed as the router parses it and narrowed to the builtin
/// (`kordlet_domain::routing_policy::narrow`), so it is evaluated exactly as it would route.
pub fn candidate_table(text: &str, version: String) -> Result<RoutingPolicy, String> {
    let variant = kordlet_domain::routing_policy::parse_variant(text)?;
    Ok(kordlet_domain::routing_policy::narrow(
        kordlet_domain::routing_policy::builtin(),
        &variant,
        version,
    ))
}

/// The least effective sample size an estimate is given at. Below it the importance weights rest on too few
/// decisions for the normal interval to mean anything (the usual n >= 30 rule for the central limit theorem, applied
/// to the effective, not the nominal, count), so the replay answers inconclusive.
pub const MIN_ESS: f64 = 30.0;
/// The confidence of the replay's interval.
pub const CONFIDENCE: f64 = 0.95;

/// What a replay concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayVerdict {
    Estimated,
    Inconclusive,
}

/// A candidate table's estimated value on the logged routing decisions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Replay {
    /// The candidate table's version.
    pub policy: String,
    pub verdict: ReplayVerdict,
    /// Why the replay is inconclusive.
    pub reason: Option<String>,
    /// Decisions the estimator used.
    pub n: usize,
    /// Decisions without a usable logged propensity for their chosen route (excluded and counted, [`ope`]).
    pub excluded: usize,
    /// Decisions on which the candidate puts weight on a route the logging policy could not have taken.
    pub unsupported: usize,
    /// Kish effective sample size of the importance weights: `(sum w)^2 / sum w^2`.
    pub ess: f64,
    /// The mean reward the logging policies earned on the same decisions.
    pub logged_value: Option<f64>,
    /// The doubly robust estimate of the candidate's value; `None` when inconclusive.
    pub value: Option<f64>,
    /// The inverse-propensity estimate; `None` when inconclusive.
    pub ips: Option<f64>,
    /// The [`CONFIDENCE`] interval of `value` (normal, over the per-decision doubly robust terms).
    pub interval: Option<(f64, f64)>,
}

/// The candidate's probability of each logged route of `d`, in the logged order: the table routes the decision's
/// candidates as the router would for an unpinned card (`kordlet_domain::routing_policy::route`), exploration share
/// included.
pub(crate) fn target(d: &RoutedDecision, policy: &RoutingPolicy) -> Vec<f64> {
    let mut pi = vec![0.0; d.ids.len()];
    let card = Value::Object(Map::new());
    if let Some(r) = kordlet_domain::routing_policy::route(&d.role, &card, &d.candidates(), policy, 1.0) {
        for (c, p) in r.candidates.iter().zip(&r.propensities) {
            if let Some(i) = d.ids.iter().position(|id| *id == c.id) {
                pi[i] += *p;
            }
        }
    }
    pi
}

/// Estimates `policy` on `decisions` with [`ope`]: the doubly robust value (its reward model is the mean logged reward
/// of each role and route), the inverse-propensity value, the [`CONFIDENCE`] interval and the effective sample size.
///
/// Inconclusive, with no value, when nothing is logged, when the candidate puts weight on a route some decision's
/// logging policy gave no propensity (missing support: the log cannot say what that route would have earned), or when
/// the effective sample size is below [`MIN_ESS`]. Deterministic: the decisions are taken in time order whatever order
/// they come in.
pub fn replay(decisions: &[RoutedDecision], policy: &RoutingPolicy) -> Replay {
    let mut ds: Vec<&RoutedDecision> = decisions.iter().collect();
    ds.sort_by(|a, b| a.at_us.cmp(&b.at_us).then_with(|| a.step.cmp(&b.step)));
    let logged: Vec<Logged> = ds.iter().map(|d| d.logged()).collect();
    // The reward model: the mean logged reward per role and route, else the overall mean.
    let mut sums: BTreeMap<(&str, &str), (f64, f64)> = BTreeMap::new();
    for (d, l) in ds.iter().zip(&logged) {
        let e = sums.entry((d.role.as_str(), d.ids[d.chosen].as_str())).or_default();
        e.0 += l.reward;
        e.1 += 1.0;
    }
    let overall = if logged.is_empty() {
        0.0
    } else {
        logged.iter().map(|l| l.reward).sum::<f64>() / logged.len() as f64
    };
    let (mut ips_terms, mut dr_terms, mut weights, mut rewards) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut excluded, mut unsupported) = (0usize, 0usize);
    for (d, l) in ds.iter().zip(&logged) {
        let pi = target(d, policy);
        let supported = pi
            .iter()
            .enumerate()
            .all(|(a, p)| *p <= 0.0 || l.propensities.get(a).is_some_and(|mu| *mu > 0.0));
        if !supported {
            unsupported += 1;
        }
        let model = |_: &Logged, a: usize| {
            sums.get(&(d.role.as_str(), d.ids[a].as_str()))
                .map_or(overall, |(s, n)| s / n)
        };
        let e = ope(std::slice::from_ref(l), &|_, a| pi[a], &model);
        if e.used == 0 {
            excluded += 1;
            continue;
        }
        ips_terms.push(e.ips);
        dr_terms.push(e.doubly_robust);
        weights.push(pi[l.chosen] / l.propensities[l.chosen]);
        rewards.push(l.reward);
    }
    let n = dr_terms.len();
    let (sw, sw2) = weights.iter().fold((0.0, 0.0), |(s, s2), w| (s + w, s2 + w * w));
    let ess = if sw2 > 0.0 { sw * sw / sw2 } else { 0.0 };
    let finite = ess.is_finite() && ips_terms.iter().chain(&dr_terms).all(|t| t.is_finite());
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    let reason = if n == 0 {
        Some("no routed decision with logged propensities".to_string())
    } else if unsupported > 0 {
        Some(format!(
            "missing support: on {unsupported} decisions the table weighs a route that was never a logged option"
        ))
    } else if !finite {
        Some("the importance weights are not finite (a logged propensity is too small)".to_string())
    } else if ess < MIN_ESS {
        Some(format!("effective sample size {ess:.1} is below {MIN_ESS}"))
    } else {
        None
    };
    let mut out = Replay {
        policy: policy.version.clone(),
        verdict: ReplayVerdict::Inconclusive,
        reason,
        n,
        excluded,
        unsupported,
        ess,
        logged_value: (n > 0).then(|| mean(&rewards)),
        value: None,
        ips: None,
        interval: None,
    };
    if out.reason.is_none() {
        let value = mean(&dr_terms);
        let var = dr_terms.iter().map(|t| (t - value).powi(2)).sum::<f64>() / (n.max(2) - 1) as f64;
        let half = crate::stats::normal_quantile(0.5 + CONFIDENCE / 2.0) * (var / n as f64).sqrt();
        out.verdict = ReplayVerdict::Estimated;
        out.value = Some(value);
        out.ips = Some(mean(&ips_terms));
        out.interval = Some((value - half, value + half));
    }
    out
}

/// The most routed steps a scope's replay log keeps: the newest by time.
pub const LOG_LIMIT: usize = 2_000;

/// Merges `entries` into a scope's replay log (keyed by step, the newest [`LOG_LIMIT`] kept); answers whether it
/// changed.
pub fn merge_log(log: &mut BTreeMap<String, RoutedEntry>, entries: Vec<RoutedEntry>) -> bool {
    if entries.iter().all(|e| log.get(&e.step) == Some(e)) {
        return false;
    }
    // Compared as a whole: an old entry that is inserted and evicted again at the cap changes nothing.
    let before = log.clone();
    for e in entries {
        log.insert(e.step.clone(), e);
    }
    if log.len() > LOG_LIMIT {
        let mut by_time: Vec<(i64, String)> = log.values().map(|e| (e.at_us, e.step.clone())).collect();
        by_time.sort();
        for (_, step) in by_time.into_iter().take(log.len() - LOG_LIMIT) {
            log.remove(&step);
        }
    }
    *log != before
}

/// What the loop fact `loop:routing_replay:<scope>` records: the builtin table's replay on a scope's log, with the
/// log's counts of decisions and of routed steps left out by reason.
pub fn replay_fact(log: &BTreeMap<String, RoutedEntry>, policy: &RoutingPolicy, at_us: i64) -> Value {
    let decisions: Vec<RoutedDecision> = log.values().filter_map(|e| e.decision.clone()).collect();
    let mut skipped: BTreeMap<RouteSkip, u64> = BTreeMap::new();
    for s in log.values().filter_map(|e| e.skip) {
        *skipped.entry(s).or_default() += 1;
    }
    let r = replay(&decisions, policy);
    serde_json::json!({
        "at_us": at_us,
        "decisions": decisions.len(),
        "skipped": skipped,
        "min_ess": MIN_ESS,
        "confidence": CONFIDENCE,
        "builtin": r,
    })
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

    #[test]
    fn a_planted_better_action_is_recovered_and_unlogged_decisions_are_excluded() {
        let mut rng = crate::stats::Rng::new(5);
        // Action 1 pays 0.8, action 0 pays 0.3; the logger chose uniformly.
        let decisions: Vec<Logged> = (0..4000)
            .map(|_| {
                let chosen = rng.below(2);
                let reward = if chosen == 1 { 0.8 } else { 0.3 };
                Logged {
                    actions: vec!["a".into(), "b".into()],
                    propensities: vec![0.5, 0.5],
                    chosen,
                    reward,
                }
            })
            .chain(std::iter::once(Logged {
                actions: vec!["a".into()],
                propensities: vec![],
                chosen: 0,
                reward: 1.0,
            }))
            .collect();
        let always_b = |_: &Logged, a: usize| if a == 1 { 1.0 } else { 0.0 };
        let model = |_: &Logged, a: usize| if a == 1 { 0.7 } else { 0.4 };
        let e = ope(&decisions, &always_b, &model);
        assert_eq!(e.excluded, 1, "never assumed uniform");
        assert!((e.ips - 0.8).abs() < 0.05, "{e:?}");
        assert!((e.doubly_robust - 0.8).abs() < 0.05, "{e:?}");
    }

    // A candidate that weighs an action the logger never offered is counted as unsupported; nothing used answers no
    // estimate.
    #[test]
    fn a_policy_effect_counts_unsupported_decisions_and_answers_nothing_when_nothing_is_used() {
        let logged = |chosen: usize, reward: f64| Logged {
            actions: vec!["a".into(), "b".into()],
            propensities: vec![1.0, 0.0],
            chosen,
            reward,
        };
        let e = policy_effect(&[(logged(0, 0.5), vec![0.5, 0.5]), (logged(0, 0.7), vec![1.0])], 3);
        assert_eq!((e.used, e.excluded, e.unscored, e.unsupported), (2, 0, 3, 1));
        assert_eq!(e.logged_value, Some(0.6));
        let none = policy_effect(&[(logged(1, 1.0), vec![0.0, 1.0])], 0);
        assert_eq!(
            (none.used, none.excluded, none.value, none.effect, none.ess),
            (0, 1, None, None, 0.0)
        );
    }

    // A candidate whose probabilities on a decision are not a distribution is refused there; each importance weight is
    // clipped to the cap, counted, and the effective sample size is of the clipped weights.
    #[test]
    fn a_policy_effect_refuses_a_non_distribution_and_clips_large_weights() {
        let logged = |p: f64, chosen: usize, reward: f64| Logged {
            actions: vec!["a".into(), "b".into()],
            propensities: vec![1.0 - p, p],
            chosen,
            reward,
        };
        let refused = policy_effect(
            &[
                (logged(0.5, 0, 1.0), vec![0.5, 0.6]),
                (logged(0.5, 0, 1.0), vec![0.3]),
                (logged(0.5, 0, 1.0), vec![f64::NAN, 1.0]),
                (logged(0.5, 0, 1.0), vec![1.0, 0.0, 0.0]),
                (logged(0.5, 0, 1.0), vec![0.5, 0.5 + 1e-9]),
            ],
            0,
        );
        assert_eq!((refused.refused, refused.used), (4, 1), "{refused:?}");
        // The rare action (logged at 1%) taken once with reward 1: its raw weight 100 is clipped to the cap.
        let mut decisions = vec![(logged(0.01, 1, 1.0), vec![0.0, 1.0])];
        decisions.extend((0..9).map(|_| (logged(0.01, 0, 0.0), vec![0.0, 1.0])));
        let e = policy_effect(&decisions, 0);
        assert_eq!((e.used, e.clipped, e.weight_clip), (10, 1, DEFAULT_WEIGHT_CLIP));
        assert!((e.ips.unwrap() - DEFAULT_WEIGHT_CLIP / 10.0).abs() < 1e-9, "{e:?}");
        assert!((e.ess - 1.0).abs() < 1e-9, "one non-zero weight: {e:?}");
        let tight = policy_effect_clipped(&decisions, 0, 5.0);
        assert!((tight.ips.unwrap() - 0.5).abs() < 1e-9, "{tight:?}");
        assert_eq!(
            policy_effect_clipped(&decisions, 0, -1.0).weight_clip,
            DEFAULT_WEIGHT_CLIP
        );
    }

    use serde_json::json;

    const CODEX_FIRST: &str = "version = \"codex-first\"\nexploration_pct = 5.0\n\
                               [[role]]\nrole = \"lead\"\nproviders = [\"codex\", \"claude-code\"]\n";

    fn lead(step: usize, propensities: [f64; 2], chosen: usize, succeeded: bool) -> RoutedDecision {
        RoutedDecision {
            step: format!("s{step:04}"),
            at_us: step as i64,
            role: "lead".into(),
            ids: vec!["claude".into(), "codex".into()],
            providers: vec![Some("claude-code".into()), Some("codex".into())],
            propensities: propensities.to_vec(),
            chosen,
            policy_version: "logger".into(),
            explored: false,
            utility: RouteUtility {
                succeeded,
                repairs: 0,
                touches: 0,
                minutes: None,
            },
        }
    }

    /// A log where codex succeeds 90% of the time and Claude Code 30%, with each logged at one half.
    fn codex_better_log(n: usize) -> Vec<RoutedDecision> {
        let mut rng = crate::stats::Rng::new(11);
        (0..n)
            .map(|i| {
                let chosen = rng.below(2);
                let p = if chosen == 1 { 90 } else { 30 };
                lead(i, [0.5, 0.5], chosen, rng.below(100) < p)
            })
            .collect()
    }

    // The replay ranks a table that routes leads to the better route above the builtin, each with an interval, and
    // the intervals separate.
    #[test]
    fn a_clearly_better_route_lifts_the_variant_estimate_with_an_interval() {
        let log = codex_better_log(600);
        let builtin = replay(&log, kordlet_domain::routing_policy::builtin());
        let variant = replay(&log, &candidate_table(CODEX_FIRST, "codex-first@kit".into()).unwrap());
        for r in [&builtin, &variant] {
            assert_eq!(r.verdict, ReplayVerdict::Estimated, "{r:?}");
            assert_eq!(r.n, 600);
            assert!(r.ess >= MIN_ESS, "{r:?}");
            let (lo, hi) = r.interval.unwrap();
            assert!(lo < r.value.unwrap() && r.value.unwrap() < hi, "{r:?}");
        }
        assert_eq!(variant.policy, "codex-first@kit");
        let (b, v) = (builtin.value.unwrap(), variant.value.unwrap());
        assert!(
            (b - 0.315).abs() < 0.08,
            "the builtin mostly routes to Claude Code: {b}"
        );
        assert!((v - 0.885).abs() < 0.08, "the variant mostly routes to codex: {v}");
        assert!(
            variant.interval.unwrap().0 > builtin.interval.unwrap().1,
            "{builtin:?} {variant:?}"
        );
        assert!((builtin.logged_value.unwrap() - 0.6).abs() < 0.08);
    }

    // A table that puts weight on a route the logger never offered, or a log too thin to weigh, is not estimated.
    #[test]
    fn missing_support_or_a_low_effective_sample_size_is_inconclusive() {
        // The logger never explored: the second route had no propensity, and the builtin explores onto it.
        let greedy: Vec<RoutedDecision> = (0..200).map(|i| lead(i, [1.0, 0.0], 0, true)).collect();
        let r = replay(&greedy, kordlet_domain::routing_policy::builtin());
        assert_eq!(r.verdict, ReplayVerdict::Inconclusive);
        assert_eq!(r.unsupported, 200);
        assert!(r.value.is_none() && r.interval.is_none());
        assert!(r.reason.unwrap().contains("missing support"));
        // Supported, but only a handful of decisions carry weight for the variant.
        let thin = codex_better_log(20);
        let r = replay(&thin, &candidate_table(CODEX_FIRST, "v".into()).unwrap());
        assert_eq!((r.verdict, r.unsupported), (ReplayVerdict::Inconclusive, 0));
        assert!(r.ess < MIN_ESS && r.value.is_none(), "{r:?}");
        assert!(r.reason.unwrap().contains("effective sample size"));
        // Nothing logged at all.
        let r = replay(&[], kordlet_domain::routing_policy::builtin());
        assert_eq!((r.verdict, r.n, r.logged_value), (ReplayVerdict::Inconclusive, 0, None));
    }

    fn step_doc(stage: &str, role: &str, outcomes: Value, pinned: bool) -> Map<String, Value> {
        let cand = |id: &str, provider: &str| {
            json!({"id": id, "executor": id, "provider": provider, "model": "unknown", "account": "unknown",
                "node": "unknown"})
        };
        json!({"run_id": "r1", "stage": stage, "status": "succeeded", "created_at": 1_700_000_000.0,
            "started_at": 1_700_000_000.0, "completed_at": 1_700_003_600.0,
            "role_route": {"role": role, "pinned": pinned, "explored": false,
                "decision": {"candidates": [cand("claude", "claude-code"), cand("codex", "codex")],
                    "propensities": [0.975, 0.025], "chosen": 0, "policy_version": "builtin-1"},
                "outcomes": outcomes}})
        .as_object()
        .unwrap()
        .clone()
    }

    fn attempt(n: u32, outcome: &str, route: &str) -> Value {
        json!({"attempt": n, "outcome": outcome, "route": route})
    }

    // Lost and blocked attempts are infrastructure: left out, never a zero for the route. A step with nothing else
    // is skipped and counted; an attempt moved off the route is not the route's either.
    #[test]
    fn lost_and_blocked_attempts_are_left_out_not_zero() {
        let only_infra = step_doc(
            "implement",
            "lead",
            json!([attempt(0, "lost", "claude"), attempt(1, "blocked", "claude")]),
            false,
        );
        let e = routed_entry("s1", &only_infra, 0, 0).unwrap();
        assert_eq!((e.skip, e.decision), (Some(RouteSkip::Infrastructure), None));
        let after_loss = step_doc(
            "implement",
            "lead",
            json!([
                attempt(0, "lost", "claude"),
                attempt(1, "blocked", "claude"),
                attempt(2, "failed", "codex"),
                attempt(3, "succeeded", "claude")
            ]),
            false,
        );
        let d = routed_entry("s2", &after_loss, 0, 0).unwrap().decision.unwrap();
        assert_eq!(
            d.utility,
            RouteUtility {
                succeeded: true,
                repairs: 0,
                touches: 0,
                minutes: Some(60.0)
            },
            "neither the lost attempt nor the attempt off the route counts against it"
        );
        // The card's owner touches (a retry after the loss) are not charged to a route that failed nothing.
        let touched = routed_entry("s2", &after_loss, 2, 0).unwrap().decision.unwrap();
        assert_eq!(touched.utility.touches, 0);
        let pinned = step_doc("implement", "lead", json!([attempt(0, "succeeded", "claude")]), true);
        assert_eq!(routed_entry("s3", &pinned, 0, 0).unwrap().skip, Some(RouteSkip::Pinned));
        let mut unrouted = pinned.clone();
        unrouted.remove("role_route");
        assert!(routed_entry("s4", &unrouted, 0, 0).is_none());
        let mut log = BTreeMap::new();
        let entries = [("s1", &only_infra), ("s2", &after_loss), ("s3", &pinned)]
            .into_iter()
            .filter_map(|(id, doc)| routed_entry(id, doc, 0, 0))
            .collect();
        assert!(merge_log(&mut log, entries));
        // At the cap, an entry older than every kept one is inserted and evicted again: nothing changed.
        let mut full: BTreeMap<String, RoutedEntry> = (0..LOG_LIMIT as i64)
            .map(|i| {
                let mut e = log.values().next().unwrap().clone();
                e.step = format!("k{i}");
                e.at_us = 1_000 + i;
                (e.step.clone(), e)
            })
            .collect();
        let mut old = log.values().next().unwrap().clone();
        old.step = "ancient".into();
        old.at_us = 1;
        assert!(
            !merge_log(&mut full, vec![old]),
            "an old entry evicted again is no change"
        );
        assert_eq!(full.len(), LOG_LIMIT);
        let fact = replay_fact(&log, kordlet_domain::routing_policy::builtin(), 7);
        assert_eq!(fact["decisions"], 1);
        assert_eq!(fact["skipped"], json!({"pinned": 1, "infrastructure": 1}));
        assert_eq!(fact["builtin"]["n"], 1);
        assert_eq!(fact["builtin"]["verdict"], "inconclusive");
    }

    // A review that asked for changes did its job: `findings` earns what a success earns. Among successes, repairs,
    // owner touches and time cost something, and every success beats every failure.
    #[test]
    fn findings_is_not_a_failure_and_friction_lowers_a_success() {
        let review = step_doc("review", "reviewer", json!([attempt(0, "findings", "claude")]), false);
        let d = routed_entry("s1", &review, 0, 0).unwrap().decision.unwrap();
        assert!(d.utility.succeeded);
        assert!(utility(&d.utility) > 0.5, "{d:?}");
        let failed = step_doc("review", "reviewer", json!([attempt(0, "failed", "claude")]), false);
        let f = routed_entry("s2", &failed, 0, 0).unwrap().decision.unwrap();
        assert_eq!(utility(&f.utility), 0.0);
        let clean = RouteUtility {
            succeeded: true,
            repairs: 0,
            touches: 0,
            minutes: None,
        };
        assert_eq!(utility(&clean), 1.0);
        let repaired = RouteUtility {
            repairs: 1,
            ..clean.clone()
        };
        let touched = RouteUtility {
            touches: 1,
            ..clean.clone()
        };
        let slow = RouteUtility {
            minutes: Some(120.0),
            ..clean.clone()
        };
        let worst = RouteUtility {
            repairs: 40,
            touches: 40,
            minutes: Some(1e9),
            ..clean.clone()
        };
        assert!(utility(&repaired) < utility(&clean));
        assert!(utility(&touched) < utility(&clean));
        assert!(utility(&slow) < utility(&clean));
        assert!(utility(&worst) > 0.0, "every success beats every failure");
        assert!((utility(&worst) - 0.25).abs() < 1e-12);
    }

    // The same log gives the same answer, bit for bit, whatever order the decisions come in.
    #[test]
    fn the_replay_is_deterministic() {
        let log = codex_better_log(300);
        let table = candidate_table(CODEX_FIRST, "v".into()).unwrap();
        let first = replay(&log, &table);
        let mut reversed = log.clone();
        reversed.reverse();
        assert_eq!(replay(&reversed, &table), first);
        assert_eq!(replay(&log, &table), first);
        let as_map = |l: &[RoutedDecision]| -> BTreeMap<String, RoutedEntry> {
            l.iter()
                .map(|d| {
                    let e = RoutedEntry {
                        step: d.step.clone(),
                        at_us: d.at_us,
                        decision: Some(d.clone()),
                        skip: None,
                    };
                    (d.step.clone(), e)
                })
                .collect()
        };
        let builtin = kordlet_domain::routing_policy::builtin();
        assert_eq!(
            replay_fact(&as_map(&log), builtin, 1).to_string(),
            replay_fact(&as_map(&reversed), builtin, 1).to_string()
        );
    }
}
