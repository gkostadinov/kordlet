//! Role routing (`ARCHITECTURE.md` 5.5, P5-07): which route a role takes on a card, with the propensity of every
//! candidate, so later policies can be evaluated off-policy on recorded decisions.
//!
//! The table is `kits/builtin/routing.toml`, compiled in: a candidate order per role (lead and brain sessions prefer
//! Claude Code, with Codex as the fallback) and the model each subagent role is installed with. The pin rules come
//! first and are not learnable: a card that pins a provider or model is never routed elsewhere and never explored.
//! Live exploration takes at most `exploration_pct` (5%) of Auto cards and never touches publication, deploy or
//! tier 2+ operations. Every decision records its candidates, propensities and the policy version.
//!
//! A card routes by its kit's table ([`for_run`]) when a champion layer resolves for it and the file parses, narrowed to
//! the builtin table ([`narrow`]): a variant may reorder the providers the builtin ranks for a role and lower the
//! exploration share, never add a provider, raise the share past the cap or change a subagent's model, so it never
//! routes anywhere the builtin table would not. The pins and the exploration exclusions are code, not table, and hold
//! whatever the table says. Its policy version names the kit. Without a champion the table is the builtin's.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use kordlet_types::session::{RouteCandidate, RouteDecision};
use serde::Deserialize;
use serde_json::Value;

use crate::entities::step::StepStatus;
use crate::prompts::KitRecord;

#[derive(Debug, Clone, Deserialize)]
struct RawRole {
    role: String,
    providers: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawModel {
    role: String,
    model: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RawTable {
    version: String,
    exploration_pct: f64,
    #[serde(default)]
    role: Vec<RawRole>,
    #[serde(default)]
    model: Vec<RawModel>,
}

/// The routing table.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutingPolicy {
    pub version: String,
    /// At most 5.
    pub exploration_pct: f64,
    pub order: BTreeMap<String, Vec<String>>,
    pub models: BTreeMap<String, String>,
}

/// The highest exploration share the table may set.
pub const MAX_EXPLORATION_PCT: f64 = 5.0;

/// The kit data file that holds the routing table.
pub const KIT_FILE: &str = "routing.toml";

/// Parses a routing table; an exploration share above the cap is refused.
pub fn parse(text: &str) -> Result<RoutingPolicy, String> {
    let raw: RawTable = toml::from_str(text).map_err(|e| e.to_string())?;
    if !(0.0..=MAX_EXPLORATION_PCT).contains(&raw.exploration_pct) {
        return Err(format!("exploration_pct must be between 0 and {MAX_EXPLORATION_PCT}"));
    }
    Ok(RoutingPolicy {
        version: raw.version,
        exploration_pct: raw.exploration_pct,
        order: raw.role.into_iter().map(|r| (r.role, r.providers)).collect(),
        models: raw.model.into_iter().map(|m| (m.role, m.model)).collect(),
    })
}

/// Parses a kit variant's routing table: as [`parse`], except that an exploration share above the cap is clamped to
/// it (the kit's resolve step clamps to its own, looser, frozen bound) instead of refused. A share that is not a
/// finite number is refused.
pub fn parse_variant(text: &str) -> Result<RoutingPolicy, String> {
    let raw: RawTable = toml::from_str(text).map_err(|e| e.to_string())?;
    if !raw.exploration_pct.is_finite() {
        return Err("exploration_pct must be a number".into());
    }
    Ok(RoutingPolicy {
        version: raw.version,
        exploration_pct: raw.exploration_pct.clamp(0.0, MAX_EXPLORATION_PCT),
        order: raw.role.into_iter().map(|r| (r.role, r.providers)).collect(),
        models: raw.model.into_iter().map(|m| (m.role, m.model)).collect(),
    })
}

/// A variant's table narrowed to `base`, under `version`:
///
/// - the exploration share is at most the base's;
/// - a role the base ranks keeps exactly the base's providers: the ones the variant names, in its order, then the rest
///   in the base's order, so a variant reorders what the base ranks and adds nothing;
/// - a role the base does not rank may be ranked among the providers the base ranks for any role, never others;
/// - every subagent model is the base's (5.5: the model roles are not learnable).
pub fn narrow(base: &RoutingPolicy, variant: &RoutingPolicy, version: String) -> RoutingPolicy {
    let known: Vec<&String> = base.order.values().flatten().collect();
    let mut order = BTreeMap::new();
    for (role, providers) in &base.order {
        let mut ranked: Vec<String> = Vec::new();
        for p in variant.order.get(role).into_iter().flatten() {
            if providers.contains(p) && !ranked.contains(p) {
                ranked.push(p.clone());
            }
        }
        for p in providers {
            if !ranked.contains(p) {
                ranked.push(p.clone());
            }
        }
        order.insert(role.clone(), ranked);
    }
    for (role, providers) in &variant.order {
        if base.order.contains_key(role) {
            continue;
        }
        let mut ranked: Vec<String> = Vec::new();
        for p in providers {
            if known.contains(&p) && !ranked.contains(p) {
                ranked.push(p.clone());
            }
        }
        if !ranked.is_empty() {
            order.insert(role.clone(), ranked);
        }
    }
    RoutingPolicy {
        version,
        exploration_pct: variant
            .exploration_pct
            .clamp(0.0, base.exploration_pct.min(MAX_EXPLORATION_PCT)),
        order,
        models: base.models.clone(),
    }
}

/// The routing table a card of `run` routes by, and the kit it comes from: the kit's table narrowed to the builtin
/// ([`narrow`]), its version `<variant version>@<kit hash>`, when a champion layer resolves for the card and its file
/// parses; otherwise the builtin table and `None` (every installation without a champion, a variant that does not
/// resolve, a file that does not parse). Routing chooses the executor, so only the layers that do not depend on one
/// are read: L1 `global` and L3 `project`, as of the card's start.
pub fn for_run(
    ctx: &crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, Value>,
) -> (RoutingPolicy, Option<KitRecord>) {
    match crate::prompts::step_table(ctx, run, "", KIT_FILE, parse_variant) {
        Some((variant, kit)) => {
            let version = format!("{}@{}", variant.version, kit.hash);
            (narrow(builtin(), &variant, version), Some(kit))
        }
        None => (builtin().clone(), None),
    }
}

/// The builtin table.
pub fn builtin() -> &'static RoutingPolicy {
    static TABLE: OnceLock<RoutingPolicy> = OnceLock::new();
    TABLE.get_or_init(|| {
        parse(include_str!("../../../kits/builtin/routing.toml")).unwrap_or(RoutingPolicy {
            version: "empty".into(),
            exploration_pct: 0.0,
            order: BTreeMap::new(),
            models: BTreeMap::new(),
        })
    })
}

fn known(v: &kordlet_types::session::Known<String>) -> Option<&str> {
    v.value().map(String::as_str)
}

/// What the card pins: a provider and a model, either or both.
fn pins(card: &Value) -> (Option<String>, Option<String>) {
    let a = card.get("assignee").cloned().unwrap_or(Value::Null);
    let s = |k: &str| {
        a.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let pinned = a.get("pinned").and_then(Value::as_bool).unwrap_or(false)
        || a.get("mode").and_then(Value::as_str) == Some("pin");
    if pinned {
        (s("provider").or_else(|| s("harness")), s("model"))
    } else {
        (None, None)
    }
}

/// Whether exploration may touch this decision: an Auto card, a role with no effect, below tier 2.
fn explorable(role: &str, card: &Value) -> bool {
    let tier = card.get("tier").and_then(Value::as_i64).unwrap_or(0);
    !matches!(role, "publication" | "deploy" | "merge") && tier < 2
}

/// The share of draws that explore for `role` on `card` among `n` candidates: none for a pinned card, a single
/// candidate, publication, deploy or tier 2+; otherwise the table's share.
pub fn exploration_share(role: &str, card: &Value, n: usize, policy: &RoutingPolicy) -> f64 {
    let (pin_provider, pin_model) = pins(card);
    if pin_provider.is_some() || pin_model.is_some() || n < 2 || !explorable(role, card) {
        0.0
    } else {
        policy.exploration_pct / 100.0
    }
}

/// Decides a route for `role` on `card` among `candidates`. `u` is a uniform draw in `[0, 1)` from the caller's
/// entropy, so the decision is reproducible.
pub fn route(
    role: &str,
    card: &Value,
    candidates: &[RouteCandidate],
    policy: &RoutingPolicy,
    u: f64,
) -> Option<RouteDecision> {
    let (pin_provider, pin_model) = pins(card);
    let mut cands: Vec<RouteCandidate> = candidates
        .iter()
        .filter(|c| pin_provider.as_deref().is_none_or(|p| known(&c.provider) == Some(p)))
        .filter(|c| pin_model.as_deref().is_none_or(|m| known(&c.model) == Some(m)))
        .cloned()
        .collect();
    if cands.is_empty() {
        return None;
    }
    let order = policy.order.get(role).cloned().unwrap_or_default();
    let rank = |c: &RouteCandidate| {
        known(&c.provider)
            .and_then(|p| order.iter().position(|o| o == p))
            .unwrap_or(order.len())
    };
    cands.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.id.cmp(&b.id)));
    let n = cands.len();
    let eps = exploration_share(role, card, n, policy);
    // The first in order with probability 1 - eps + eps / n; every other with eps / n.
    let mut propensities = vec![eps / n as f64; n];
    propensities[0] += 1.0 - eps;
    let chosen = if eps > 0.0 && u < eps {
        // Explore: uniform over all candidates, from the same draw.
        ((u / eps) * n as f64).floor() as usize % n
    } else {
        0
    };
    Some(RouteDecision {
        candidates: cands,
        propensities,
        chosen,
        policy_version: policy.version.clone(),
    })
}

// ---- Dispatch (flag `RoleRouting`) -------------------------------------------------------------------------------
//
// The routed roles (brain, lead, reviewer) never perform a tier 2+ operation themselves: those go through approvals
// and effects (`command::approval`, `effect`), which are not routed, and publication and deploy steps are not role
// steps. So a dispatch decision has no tier to read; the tier guard of [`route`] stays for callers that route an
// operation that has one.

/// The step key that holds a routed step's decision and the outcomes of its attempts.
pub const STEP_KEY: &str = "role_route";

/// The card key that holds a card's one exploration draw, taken by its first routed step and reused by every later
/// step of every run of the card, so exploration touches at most the table's share of Auto cards.
pub const CARD_DRAW_KEY: &str = "route_draw";

/// The role a v1 stage plays: the planner is the card's brain, an implementation its lead, a review its reviewer.
/// Other stages (tests, merges, deploys, answers, brainstorm rounds) are not routed.
pub fn role_of(stage: &str) -> Option<&'static str> {
    match stage {
        "plan" => Some("brain"),
        "implement" => Some("lead"),
        "review" => Some("reviewer"),
        _ => None,
    }
}

/// The project keys that pin a stage's harness: the owner configured them, so the route keeps v1's pick.
pub fn project_pins(stage: &str) -> &'static [&'static str] {
    match stage {
        "plan" => &["planner_harness", "brain_harness"],
        "review" => &["review_harness"],
        _ => &[],
    }
}

/// The routing table's provider for a v1 harness.
pub fn provider_of(harness: &str) -> &str {
    match harness {
        "claude" => "claude-code",
        other => other,
    }
}

/// The v1 harness of a routing table's provider.
pub fn harness_of(provider: &str) -> &str {
    match provider {
        "claude-code" => "claude",
        other => other,
    }
}

fn truthy_at(doc: &Value, key: &str) -> bool {
    doc.get(key).is_some_and(crate::entities::run::truthy)
}

/// A uniform draw in `[0, 1)` from the domain's entropy.
fn uniform(entropy: &mut dyn kordlet_types::Entropy) -> f64 {
    let mut buf = [0u8; 8];
    entropy.fill(&mut buf);
    (u64::from_le_bytes(buf) >> 11) as f64 / (1u64 << 53) as f64
}

fn candidate(harness: &str) -> RouteCandidate {
    use kordlet_types::session::Known;
    RouteCandidate {
        id: harness.to_string(),
        executor: Known::Value(harness.to_string()),
        provider: Known::Value(provider_of(harness).to_string()),
        model: Known::Unknown,
        account: Known::Unknown,
        node: Known::Unknown,
        features: Default::default(),
    }
}

/// The harnesses a role step of `run` may take: each allowed harness that a worker eligible for the step now offers,
/// by the claim's own test (`sched::eligible::eligible_docs`: online, enrolled, the step's requirements, the
/// project's stage worker pins; capacity is not counted, as in v1's harness fallback); for a reviewer not one an
/// implementation of the current cycle ran on, when another remains (reviewer independence, 4.3).
fn eligible(
    ctx: &crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, Value>,
    stage: &str,
    allowed: &[String],
    requirements: &serde_json::Map<String, Value>,
) -> Vec<String> {
    use crate::entities::run::V1Entity;
    let run_doc = Value::Object(run.clone());
    let workers: Vec<Value> = ctx.view.workers().iter().map(V1Entity::to_v1).collect();
    let mut harnesses: Vec<String> = Vec::new();
    for h in allowed {
        if harnesses.contains(h) {
            continue;
        }
        let probe = serde_json::json!({"id": "route-probe", "run_id": run.get("id"), "project": run.get("project"),
            "stage": stage, "harness": h, "status": "queued", "attempt": 0, "depends_on": [], "failed_workers": [],
            "requirements": requirements});
        let served =
            crate::sched::eligible::eligible_docs(ctx.view, ctx.config, ctx.now, &probe, &run_doc, &workers, &[])
                .is_ok_and(|w| !w.is_empty());
        if served {
            harnesses.push(h.clone());
        }
    }
    if stage == "review" {
        let run_id = run.get("id").and_then(Value::as_str).unwrap_or_default();
        let cycle = run.get("cycle").and_then(Value::as_i64).unwrap_or(0);
        let leads: Vec<String> = ctx
            .view
            .steps_of_run(run_id)
            .iter()
            .filter(|s| s.stage() == "implement" && s.cycle.get().copied().unwrap_or(0) == cycle)
            .filter_map(|s| s.harness.get().cloned())
            .collect();
        let independent: Vec<String> = harnesses.iter().filter(|h| !leads.contains(h)).cloned().collect();
        if !independent.is_empty() {
            harnesses = independent;
        }
    }
    harnesses
}

/// What [`route_step`] decided for a new role step.
#[derive(Debug, Clone, PartialEq)]
pub struct Routed {
    /// The harness the step takes.
    pub harness: String,
    /// The record to store on the step under [`STEP_KEY`].
    pub record: Value,
    /// The card's first exploration draw, to write with the step ([`CARD_DRAW_KEY`]); `None` when the card already
    /// has one or takes no draw.
    pub card_event: Option<kordlet_types::NewEvent>,
}

/// Whether the card's external plan (written by the owner or a brain, not by Kordlet's planner) names `harness` for the
/// task `task_id`: that task's agent is then the plan author's choice, as `assignment_explicit` is the owner's.
fn external_plan_names(card: &Value, task_id: Option<&str>, harness: Option<&str>) -> bool {
    let (Some(task_id), Some(harness)) = (task_id, harness.filter(|h| !h.is_empty())) else {
        return false;
    };
    card.pointer("/external_plan/tasks")
        .and_then(Value::as_array)
        .is_some_and(|tasks| {
            tasks.iter().any(|t| {
                t.get("id").and_then(Value::as_str) == Some(task_id)
                    && t.get("harness").and_then(Value::as_str) == Some(harness)
            })
        })
}

/// `RoleRouting`: the harness a new role step of `run` takes, or `None` to leave the step exactly as v1 queues it (the
/// flag off, a stage that is not a role, a run that is not a lane run of a card, no live eligible worker offering an
/// allowed harness). With the flag off nothing is read and nothing is drawn.
///
/// An Auto card's step takes the route [`route`] decides among the eligible harnesses, by the card's kit table
/// ([`for_run`]). A pin keeps `v1_harness` as the decision's one candidate, never explored: the owner chose the card's
/// agent (`assignment_explicit`), pinned it to a machine, wrote a plan that names the task's agent
/// ([`external_plan_names`]), or configured the stage's harness on the project ([`project_pins`]). The draw comes from the domain's entropy, once per card ([`CARD_DRAW_KEY`]).
pub fn route_step(
    ctx: &mut crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, Value>,
    stage: &str,
    v1_harness: Option<&str>,
    allowed: &[String],
    requirements: &serde_json::Map<String, Value>,
    task_id: Option<&str>,
) -> Option<Routed> {
    if !ctx.flags.on(kordlet_types::Flag::RoleRouting) {
        return None;
    }
    let role = role_of(stage)?;
    if run.get("execution_mode").and_then(Value::as_str) != Some("lane") {
        return None;
    }
    let card_id = run.get("card_id").and_then(Value::as_str).filter(|c| !c.is_empty())?;
    let card = ctx.view.card(card_id)?.to_v1();
    let project = run.get("project").and_then(Value::as_str).unwrap_or_default();
    let policy_doc = crate::config::effective_projects(ctx.view, ctx.config)
        .remove(project)
        .unwrap_or(Value::Null);
    let pin = if truthy_at(&card, "assignment_explicit") {
        Some("card".to_string())
    } else if card.get("assignee").is_some_and(|a| truthy_at(a, "worker_id")) {
        Some("card_worker".to_string())
    } else if stage == "implement" && external_plan_names(&card, task_id, v1_harness) {
        Some("card_plan".to_string())
    } else {
        project_pins(stage)
            .iter()
            .find(|k| policy_doc.get(**k).is_some_and(Value::is_string))
            .map(|k| format!("project:{k}"))
    };
    let mut routed = serde_json::json!({});
    if pin.is_some() {
        let provider = provider_of(v1_harness.filter(|h| !h.is_empty())?);
        routed["assignee"] = serde_json::json!({"pinned": true, "provider": provider});
    }
    let candidates: Vec<RouteCandidate> = eligible(ctx, run, stage, allowed, requirements)
        .iter()
        .map(|h| candidate(h))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let (policy, _) = for_run(ctx, run);
    let stored = card
        .get(CARD_DRAW_KEY)
        .and_then(Value::as_f64)
        .filter(|u| (0.0..1.0).contains(u));
    let (draw, card_event) = match (&pin, stored) {
        (Some(_), _) => (None, None),
        (None, Some(u)) => (Some(u), None),
        (None, None) => {
            let u = uniform(&mut *ctx.entropy);
            let mut set = serde_json::Map::new();
            set.insert(CARD_DRAW_KEY.into(), Value::from(u));
            let event = crate::view::fields_set(crate::entities::card::KIND, card_id, set, Vec::new());
            (Some(u), Some(event))
        }
    };
    let decision = route(role, &routed, &candidates, &policy, draw.unwrap_or(1.0))?;
    let share = exploration_share(role, &routed, decision.candidates.len(), &policy);
    let chosen = decision.candidates.get(decision.chosen)?;
    let harness = harness_of(known(&chosen.provider)?).to_string();
    let record = serde_json::json!({
        "role": role,
        "decision": decision,
        "explored": draw.is_some_and(|u| u < share),
        "pinned": pin.is_some(),
        "pin": pin,
        "draw": draw,
        "v1_harness": v1_harness,
        "harness": harness,
        // The model each subagent role of the card's session takes ([`SUBAGENTS_KEY`]): the worker installs one
        // definition per role for the session ([`subagent_files`]).
        SUBAGENTS_KEY: policy.models,
    });
    Some(Routed {
        harness,
        record,
        card_event,
    })
}

/// The failure category of a finished step's result (`result.data.failure.category`), if any.
fn category_of(doc: &Value) -> Value {
    doc.get("result")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("failure"))
        .and_then(|f| f.get("category"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// `RoleRouting`: the outcome of a routed step's finished attempt, appended to its record under [`STEP_KEY`] as
/// `outcomes: [{attempt, status, outcome, harness, route, findings, category}]`, so the eval's off-policy estimate can
/// join each logged decision to what its chosen route earned.
///
/// - `outcome`: `succeeded`; `findings` (a review that asked for changes, never a failure of the route,
///   `ARCHITECTURE.md` 7.5); `lost` (the lease expired: the attempt's result is unknown); `blocked`; `failed`.
/// - `category`: the result's failure category as recorded (`lease`, `quota`, `model`, ...), `null` without one.
/// - `route`: the candidate the attempt ran on, `null` when the claim's availability fallback moved it off every
///   candidate.
///
/// `None` with the flag off, for a step without a record, an unfinished step, or an attempt already recorded. The event
/// sets only [`STEP_KEY`].
pub fn outcome_event(
    ctx: &crate::engine::Ctx<'_>,
    step: &crate::entities::step::Step,
) -> Option<kordlet_types::NewEvent> {
    if !ctx.flags.on(kordlet_types::Flag::RoleRouting) {
        return None;
    }
    outcome_of(step.id(), &step.to_v1())
}

fn outcome_of(id: &str, doc: &Value) -> Option<kordlet_types::NewEvent> {
    let mut record = doc.get(STEP_KEY)?.as_object()?.clone();
    let status = doc.get("status").and_then(Value::as_str)?;
    if !matches!(status, "succeeded" | "failed" | "blocked") {
        return None;
    }
    let attempt = doc.get("attempt").cloned().unwrap_or(Value::Null);
    let mut outcomes = record
        .get("outcomes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if outcomes.iter().any(|o| o.get("attempt") == Some(&attempt)) {
        return None;
    }
    let harness = doc.get("harness").cloned().unwrap_or(Value::Null);
    let route = record
        .get("decision")
        .and_then(|d| d.get("candidates"))
        .and_then(Value::as_array)
        .and_then(|c| c.iter().find(|c| c.get("executor") == Some(&harness)))
        .and_then(|c| c.get("id").cloned())
        .unwrap_or(Value::Null);
    let verdict = doc
        .get("result")
        .and_then(|r| r.get("summary"))
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("approved").and_then(Value::as_bool));
    let findings = doc.get("stage").and_then(Value::as_str) == Some("review") && verdict == Some(false);
    let category = category_of(doc);
    let lost = category.as_str() == Some("lease") || doc.get("lease_fenced") == Some(&Value::Bool(true));
    let outcome = match status {
        "succeeded" if findings => "findings",
        "succeeded" => "succeeded",
        _ if lost => "lost",
        "blocked" => "blocked",
        _ => "failed",
    };
    outcomes.push(serde_json::json!({
        "attempt": attempt, "status": status, "outcome": outcome, "harness": harness, "route": route,
        "findings": findings, "category": category,
    }));
    record.insert("outcomes".into(), Value::Array(outcomes));
    let mut set = serde_json::Map::new();
    set.insert(STEP_KEY.into(), Value::Object(record));
    Some(crate::view::fields_set(
        crate::entities::step::KIND,
        id,
        set,
        Vec::new(),
    ))
}

/// `RoleRouting`: appends [`outcome_event`] to `events` unless they already record this step's outcome (a retry
/// inside them did, `operator::retry_rows`).
pub fn append_outcome(
    ctx: &crate::engine::Ctx<'_>,
    step: &crate::entities::step::Step,
    events: &mut Vec<kordlet_types::NewEvent>,
) {
    if !recorded_in(events, step.id()) {
        events.extend(outcome_event(ctx, step));
    }
}

/// `RoleRouting`: [`outcome_event`] for a step held as a document that is being changed (`operator::retry_rows`, which
/// requeues a failed or lease-fenced attempt), before it changes.
pub fn outcome_event_doc(ctx: &crate::engine::Ctx<'_>, id: &str, doc: &Value) -> Option<kordlet_types::NewEvent> {
    if !ctx.flags.on(kordlet_types::Flag::RoleRouting) {
        return None;
    }
    outcome_of(id, doc)
}

/// `RoleRouting`, at a run's transition: the outcome of each routed attempt of `run_id` that ended failed or blocked
/// without one (an expired lease, a blocked dispatch) and is not already recorded in `events`.
///
/// `expiry` and `claim`, where such an attempt is fenced, are frozen, and `recovery/` belongs to another package, so
/// this runs at the non-frozen points every such attempt passes through next: the run finishing
/// (`pipeline::finish`: recovery stopped, no attempt left, the dispatch blocked the run) and a new step queued on the
/// run (`pipeline::job`: recovery failed over, repaired or replanned). A retried attempt is recorded by
/// `operator::retry_rows`. It reads only that run's steps (the `step_run` index), and nothing at all with the flag off.
pub fn run_outcomes(
    ctx: &crate::engine::Ctx<'_>,
    run_id: &str,
    events: &[kordlet_types::NewEvent],
) -> Vec<kordlet_types::NewEvent> {
    if !ctx.flags.on(kordlet_types::Flag::RoleRouting) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for step in ctx.view.steps_of_run(run_id) {
        if !matches!(step.status(), Some(StepStatus::Failed | StepStatus::Blocked)) || recorded_in(events, step.id()) {
            continue;
        }
        out.extend(outcome_of(step.id(), &step.to_v1()));
    }
    out
}

/// Whether `events` already set the routing record of step `id`.
fn recorded_in(events: &[kordlet_types::NewEvent], id: &str) -> bool {
    events.iter().any(|e| match &e.event {
        kordlet_types::Event::Fields(f) => {
            f.kind == crate::entities::step::KIND && f.id == id && f.set.contains_key(STEP_KEY)
        }
        _ => false,
    })
}

/// The key of a routed step's record ([`STEP_KEY`]) that carries the table's model per subagent role, which the worker
/// installs for the step's sessions (`kordlet_worker::kit_surface::SUBAGENTS_KEY` holds the same literal).
pub const SUBAGENTS_KEY: &str = "subagents";

/// The subagent definitions a session installs: one per role, with the model the table assigns
/// (`kordlet_worker::kit_surface::role_subagent` writes the same text from the record's [`SUBAGENTS_KEY`]).
pub fn subagent_files(policy: &RoutingPolicy) -> BTreeMap<String, String> {
    policy
        .models
        .iter()
        .map(|(role, model)| {
            (
                format!("{role}.md"),
                format!(
                    "---\nname: {role}\ndescription: The {role} role of this card.\nmodel: {model}\n---\nThe {role} role of this card.\n"
                ),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use kordlet_types::session::Known;
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    // The Rust worker reads these two keys from a claimed job without depending on the domain
    // (`kordlet_worker::execute::agent::{ROLE_ROUTE_KEY, ACCOUNT_KEY}` hold the same literals): a rename here must be
    // made there too, or the worker's session start records them as unknown.
    #[test]
    fn the_keys_the_worker_reads_keep_their_names() {
        assert_eq!(STEP_KEY, "role_route");
        assert_eq!(crate::claim::ACCOUNT_KEY, "account_id");
    }

    // The registry's provider of each harness the worker runs: `claude` is `claude-code`, the others share their name.
    #[test]
    fn every_worker_harness_maps_to_its_registry_provider_and_back() {
        for (harness, provider) in [
            ("claude", "claude-code"),
            ("codex", "codex"),
            ("omp", "omp"),
            ("paseo", "paseo"),
        ] {
            assert_eq!(provider_of(harness), provider);
            assert_eq!(harness_of(provider), harness);
        }
        assert_eq!(candidate("paseo").executor, Known::Value("paseo".to_string()));
    }

    fn cand(id: &str, provider: &str, model: &str) -> RouteCandidate {
        RouteCandidate {
            id: id.into(),
            executor: Known::Unknown,
            provider: Known::Value(provider.into()),
            model: Known::Value(model.into()),
            account: Known::Unknown,
            node: Known::Unknown,
            features: Default::default(),
        }
    }

    fn pool() -> Vec<RouteCandidate> {
        vec![
            cand("r1", "codex", "gpt"),
            cand("r2", "claude-code", "opus"),
            cand("r3", "local-model", "q"),
        ]
    }

    #[test]
    fn leads_prefer_claude_code_then_codex() {
        let d = route("lead", &json!({}), &pool(), builtin(), 0.99).unwrap();
        assert_eq!(d.candidates[d.chosen].id, "r2");
        assert_eq!(d.candidates[1].id, "r1", "codex is the fallback");
        assert_eq!(d.policy_version, "builtin-1");
        assert!(d.validate().is_ok());
    }

    #[test]
    fn subagent_files_carry_the_tables_models() {
        let files = subagent_files(builtin());
        assert!(files["implementer.md"].contains("model: sonnet"));
        assert!(files["senior.md"].contains("model: opus"));
        assert!(
            parse("version = \"x\"\nexploration_pct = 9.0\n").is_err(),
            "the exploration cap holds"
        );
    }

    /// A kit whose variants each carry their own `routing.toml` (`None`: the builtin's).
    struct RoutingKit(Vec<(String, Option<&'static str>)>);

    const BUILTIN_ROUTING: &str = include_str!("../../../kits/builtin/routing.toml");

    impl RoutingKit {
        fn variant(&self, layers: &crate::prompts::Layers) -> Option<&(String, Option<&'static str>)> {
            let (_, v) = layers.last()?;
            self.0.iter().find(|(name, _)| name == v)
        }
    }

    impl crate::prompts::Prompts for RoutingKit {
        fn render(&self, key: crate::prompts::PromptKey, _: &crate::prompts::PromptVars) -> crate::prompts::Rendered {
            crate::prompts::Rendered {
                text: key.name().into(),
                kit_hash: "builtin".into(),
            }
        }
        fn data(&self, path: &str) -> Option<&str> {
            (path == KIT_FILE).then_some(BUILTIN_ROUTING)
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
        fn resolved(&self, layers: &crate::prompts::Layers) -> Option<KitRecord> {
            let (name, _) = self.variant(layers)?;
            Some(KitRecord {
                hash: format!("kit-{}", &name[..1]),
                layers: std::iter::once("L0".to_string())
                    .chain(layers.iter().map(|(n, v)| format!("L{n}:{v}")))
                    .collect(),
            })
        }
        fn data_layered(&self, layers: &crate::prompts::Layers, path: &str) -> Option<std::borrow::Cow<'_, str>> {
            match self.variant(layers) {
                Some((_, table)) if path == KIT_FILE => {
                    Some(std::borrow::Cow::Borrowed(table.unwrap_or(BUILTIN_ROUTING)))
                }
                Some(_) => None,
                None => self.data(path).map(std::borrow::Cow::Borrowed),
            }
        }
    }

    struct NoEntropy;

    impl kordlet_types::Entropy for NoEntropy {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    fn champion(scope: &str, variant: &str, at_us: i64) -> kordlet_types::NewEvent {
        use kordlet_types::events::kit::{ChampionSet, KitEvent};
        kordlet_types::NewEvent {
            stream: format!("kit:{scope}"),
            event: kordlet_types::Event::Kit(KitEvent::ChampionSet(ChampionSet {
                scope: scope.into(),
                variant: Some(variant.to_string()),
                previous: None,
                reason: "promoted".into(),
                at_us,
                cause: None,
            })),
            actor: "eval".into(),
            cause: None,
            corr: None,
        }
    }

    /// The table and kit a card of project `demo` that started at `created` routes by, with `pointers` moved.
    fn on_kit(
        kit: &RoutingKit,
        pointers: &[kordlet_types::NewEvent],
        card: &str,
        created: &str,
    ) -> (RoutingPolicy, Option<KitRecord>) {
        let mut view = crate::view::MemView::new();
        view.apply_events(pointers);
        let config = crate::config::Config::from_v1(&json!({"projects": {"demo": {"managed": true}}}));
        let flags = kordlet_types::Flags::none();
        let mut entropy = NoEntropy;
        let ctx = crate::engine::Ctx {
            view: &view,
            now: kordlet_types::TsUs(1_700_000_010_000_000),
            config: &config,
            flags: &flags,
            prompts: kit,
            entropy: &mut entropy,
        };
        let run = json!({"id": card, "project": "demo", "created_at": created});
        for_run(&ctx, run.as_object().unwrap())
    }

    const EARLY: i64 = 1_600_000_000_000_000;
    const START: &str = "2023-11-14T22:00:00+00:00";

    // P7-01: a card routes by its kit's routing table, narrowed to the builtin's: it may reorder the providers the
    // builtin ranks and lower the exploration share. It never ranks a provider the builtin does not, never raises the
    // share past the cap, never routes a pinned card elsewhere, and its decisions name the kit by their version.
    // Another card of the same scope that started after the pointer moved keeps its own kit's table.
    #[test]
    fn a_cards_kit_routes_it_narrowed_to_the_builtin_table() {
        let (codex_first, later) = ("c".repeat(64), "l".repeat(64));
        let kit = RoutingKit(vec![
            (
                codex_first.clone(),
                Some(
                    "version = \"v2\"\nexploration_pct = 9.0\n[[role]]\nrole = \"lead\"\nproviders = [\"local-model\", \
                     \"codex\"]\n[[role]]\nrole = \"judge\"\nproviders = [\"local-model\", \"codex\"]\n[[model]]\n\
                     role = \"senior\"\nmodel = \"haiku\"\n",
                ),
            ),
            (later.clone(), None),
        ]);
        let pointers = [
            champion("project:demo", &codex_first, EARLY),
            champion("project:demo", &later, 1_699_999_500_000_000),
        ];
        let (policy, record) = on_kit(&kit, &pointers, "card-1", START);
        let record = record.expect("the card's kit");
        assert_eq!(record.layers, vec!["L0".to_string(), format!("L3:{codex_first}")]);
        assert_eq!(policy.version, format!("v2@{}", record.hash));
        assert_eq!(policy.exploration_pct, MAX_EXPLORATION_PCT, "clamped to the cap");
        assert_eq!(policy.order["lead"], vec!["codex".to_string(), "claude-code".into()]);
        assert_eq!(
            policy.order["judge"],
            vec!["codex".to_string()],
            "only providers the builtin ranks"
        );
        assert_eq!(policy.order["reviewer"], builtin().order["reviewer"]);
        assert_eq!(policy.models, builtin().models, "a model role is not learnable");
        assert_eq!(subagent_files(&policy), subagent_files(builtin()));
        let d = route("lead", &json!({}), &pool(), &policy, 0.99).unwrap();
        assert_eq!(d.candidates[d.chosen].id, "r1", "codex leads on this kit");
        assert_eq!(
            d.candidates.last().unwrap().id,
            "r3",
            "the unranked local model stays last"
        );
        assert_eq!(d.policy_version, policy.version);
        // The pins are not the table's: a card pinned to the local model goes nowhere else on any kit.
        let pinned = json!({"assignee": {"pinned": true, "provider": "local-model"}});
        let d = route("lead", &pinned, &pool(), &policy, 0.0).unwrap();
        assert!(d.candidates.iter().all(|c| known(&c.provider) == Some("local-model")));
        // A card that started after the move routes by the later kit, which keeps the builtin's table.
        let (policy, record) = on_kit(&kit, &pointers, "card-2", "2023-11-14T22:10:00+00:00");
        let record = record.expect("the later kit");
        assert_eq!(record.layers, vec!["L0".to_string(), format!("L3:{later}")]);
        assert_eq!(policy.version, format!("builtin-1@{}", record.hash));
        assert_eq!((&policy.order, &policy.models), (&builtin().order, &builtin().models));
        // Routing picks the executor, so an executor's layer never decides it.
        let (policy, record) = on_kit(
            &kit,
            &[champion("executor:codex", &codex_first, EARLY)],
            "card-1",
            START,
        );
        assert_eq!((policy, record), (builtin().clone(), None));
    }

    // A variant whose routing table does not parse (or whose share is not a number), or that does not resolve, routes
    // by the builtin table and records no kit; without a champion the table, and every route, is the builtin's.
    #[test]
    fn a_broken_kit_table_or_no_champion_routes_by_the_builtin_byte_for_byte() {
        let (broken, nan, unknown) = ("b".repeat(64), "n".repeat(64), "u".repeat(64));
        let kit = RoutingKit(vec![
            (broken.clone(), Some("version = 3\nexploration_pct = = 1\n")),
            (nan.clone(), Some("version = \"x\"\nexploration_pct = nan\n")),
        ]);
        for v in [&broken, &nan, &unknown] {
            let (policy, record) = on_kit(&kit, &[champion("global", v, EARLY)], "card-1", START);
            assert_eq!(policy, *builtin(), "{v}");
            assert_eq!(record, None, "{v}");
        }
        let (policy, record) = on_kit(&kit, &[], "card-1", START);
        assert_eq!((&policy, &record), (builtin(), &None));
        for u in [0.0, 0.001, 0.02, 0.5, 0.99] {
            for role in ["lead", "reviewer", "judge", "deploy"] {
                assert_eq!(
                    route(role, &json!({}), &pool(), &policy, u),
                    route(role, &json!({}), &pool(), builtin(), u)
                );
            }
        }
        assert_eq!(subagent_files(&policy), subagent_files(builtin()));
    }

    // ---- Dispatch (`RoleRouting`) ----

    /// Entropy whose every 8-byte draw is `u`; it counts the bytes it gave.
    struct Draw(f64, usize);

    impl kordlet_types::Entropy for Draw {
        fn fill(&mut self, buf: &mut [u8]) {
            let bytes = (((self.0 * (1u64 << 53) as f64) as u64) << 11).to_le_bytes();
            for (i, b) in buf.iter_mut().enumerate() {
                *b = bytes[i % 8];
            }
            self.1 += buf.len();
        }
    }

    fn role_routing() -> kordlet_types::Flags {
        kordlet_types::Flags::from_iter([kordlet_types::Flag::RoleRouting])
    }

    fn lane_card(extra: Value) -> Value {
        let mut card = json!({"id": "card-1", "project": "demo", "assignee": {"harness": "codex"}});
        card.as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        card
    }

    const NOW_US: i64 = 1_700_000_010_000_000;

    /// One worker that offers both harnesses for `demo` and was seen now.
    fn live_worker() -> Value {
        json!({"id": "w1", "machine": "mac", "harnesses": ["codex", "claude"], "projects": ["demo"], "capacity": 1,
            "capabilities": ["gpu"]})
    }

    /// A dispatch case: the flags, the kit and its pointer moves, the project policy, the workers (seen now unless
    /// `stale`), the card, the run's steps, and every draw `u`.
    struct Case {
        flags: kordlet_types::Flags,
        kit: RoutingKit,
        pointers: Vec<kordlet_types::NewEvent>,
        policy: Value,
        workers: Vec<Value>,
        stale: bool,
        card: Value,
        steps: Vec<Value>,
        u: f64,
        mode: &'static str,
        task: Option<&'static str>,
    }

    impl Case {
        fn new() -> Case {
            Case {
                flags: role_routing(),
                kit: RoutingKit(Vec::new()),
                pointers: Vec::new(),
                policy: json!({"authorization": "fixture"}),
                workers: vec![live_worker()],
                stale: false,
                card: lane_card(json!({})),
                steps: Vec::new(),
                u: 0.5,
                mode: "lane",
                task: Some("feature"),
            }
        }

        /// `route_step` for `stage` with `v1` and `requirements`, and the bytes of entropy it drew.
        fn route(&self, stage: &str, v1: Option<&str>, requirements: Value) -> (Option<Routed>, usize) {
            let mut view = crate::view::MemView::new();
            view.apply_events(&self.pointers);
            view.put(&crate::entities::card::Card::from_v1(&self.card).unwrap());
            for s in &self.steps {
                view.put(&crate::entities::step::Step::from_v1(s).unwrap());
            }
            for w in &self.workers {
                view.put(&crate::entities::worker::Worker::from_v1(w).unwrap());
                let seen = if self.stale { NOW_US - 3_600_000_000 } else { NOW_US };
                view.seen
                    .insert(w["id"].as_str().unwrap().to_string(), kordlet_types::TsUs(seen));
            }
            let config = crate::config::Config::from_v1(&json!({"projects": {"demo": self.policy}}));
            let mut entropy = Draw(self.u, 0);
            let routed = {
                let mut ctx = crate::engine::Ctx {
                    view: &view,
                    now: kordlet_types::TsUs(NOW_US),
                    config: &config,
                    flags: &self.flags,
                    prompts: &self.kit,
                    entropy: &mut entropy,
                };
                let run = json!({"id": "run-1", "project": "demo", "created_at": START, "execution_mode": self.mode,
                    "card_id": self.card["id"], "cycle": 0});
                let allowed = ["codex".to_string(), "claude".to_string()];
                let requirements = requirements.as_object().cloned().unwrap_or_default();
                route_step(
                    &mut ctx,
                    run.as_object().unwrap(),
                    stage,
                    v1,
                    &allowed,
                    &requirements,
                    self.task,
                )
            };
            (routed, entropy.1)
        }

        fn routed(&self, stage: &str, v1: Option<&str>) -> Routed {
            self.route(stage, v1, json!({})).0.expect("routed")
        }
    }

    fn decision_of(record: &Value) -> RouteDecision {
        serde_json::from_value(record["decision"].clone()).unwrap()
    }

    fn close(a: &[f64], b: &[f64]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-12)
    }

    fn ids(d: &RouteDecision) -> Vec<&str> {
        d.candidates.iter().map(|c| c.id.as_str()).collect()
    }

    fn card_draw(routed: &Routed) -> Option<Value> {
        let kordlet_types::Event::Fields(f) = &routed.card_event.as_ref()?.event else {
            return None;
        };
        assert_eq!((f.kind.as_str(), f.id.as_str()), ("card", "card-1"));
        f.set.get(CARD_DRAW_KEY).cloned()
    }

    // P5-07 at dispatch: an Auto card's role steps take the table's route (the brain and the lead Claude Code first,
    // the reviewer a provider no implementation of the cycle ran on), and each step records the decision under one
    // key. Without the flag nothing is read or drawn; a stage that is not a role, or a run that is not a card's, is
    // not routed.
    #[test]
    fn dispatch_routes_an_auto_cards_role_steps_and_records_the_decision() {
        let case = Case::new();
        let routed = case.routed("implement", Some("codex"));
        assert_eq!(
            routed.harness, "claude",
            "the lead prefers Claude Code over the planner's pick"
        );
        let (record, d) = (&routed.record, decision_of(&routed.record));
        assert!(d.validate().is_ok());
        assert_eq!(ids(&d), ["claude", "codex"]);
        assert!(close(&d.propensities, &[0.975, 0.025]));
        assert_eq!((d.chosen, d.policy_version.as_str()), (0, "builtin-1"));
        assert_eq!(
            (
                &record["role"],
                &record["explored"],
                &record["pinned"],
                &record["draw"],
                &record["v1_harness"]
            ),
            (
                &json!("lead"),
                &json!(false),
                &json!(false),
                &json!(0.5),
                &json!("codex")
            )
        );
        assert_eq!(
            card_draw(&routed),
            Some(json!(0.5)),
            "the card's first draw is stored on the card"
        );
        // The worker installs the table's subagent models from the record; their files are those of the table.
        assert_eq!(
            record[SUBAGENTS_KEY],
            json!({"architect": "fable", "implementer": "sonnet", "reader": "haiku", "reviewer": "sonnet",
                "senior": "opus"})
        );
        let roles: Vec<String> = subagent_files(builtin()).keys().cloned().collect();
        let recorded: Vec<String> = record[SUBAGENTS_KEY]
            .as_object()
            .unwrap()
            .keys()
            .map(|r| format!("{r}.md"))
            .collect();
        assert_eq!(roles, recorded);
        let routed = case.routed("plan", Some("codex"));
        assert_eq!(
            (routed.harness.as_str(), &routed.record["role"]),
            ("claude", &json!("brain"))
        );
        // The reviewer leaves out the harness the cycle's implementation ran on.
        let mut review = Case::new();
        review.steps = vec![
            json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "cycle": 0,
            "harness": "claude", "status": "succeeded"}),
        ];
        let routed = review.routed("review", Some("codex"));
        let d = decision_of(&routed.record);
        assert_eq!(
            (routed.harness.as_str(), ids(&d), &d.propensities),
            ("codex", vec!["codex"], &vec![1.0])
        );
        let mut off = Case::new();
        off.flags = kordlet_types::Flags::none();
        assert_eq!(
            off.route("implement", Some("codex"), json!({})),
            (None, 0),
            "nothing drawn"
        );
        assert_eq!(case.route("test", Some("codex"), json!({})), (None, 0));
        let mut plain = Case::new();
        plain.mode = "pipeline";
        assert_eq!(
            plain.route("implement", Some("codex"), json!({})),
            (None, 0),
            "not a card's lane run"
        );
    }

    // An external plan pins only the task it names an agent for: another task of the same plan whose harness came from
    // elsewhere is routed like any task.
    #[test]
    fn an_external_plan_pins_only_the_task_it_names_an_agent_for() {
        let plan = json!({"external_plan": {"tasks": [{"id": "feature", "harness": "codex"}, {"id": "docs"}]}});
        let mut named = Case::new();
        named.card = lane_card(plan.clone());
        let routed = named.route("implement", Some("codex"), json!({})).0.unwrap();
        assert_eq!(routed.record["pin"], "card_plan");
        let mut other = Case::new();
        other.card = lane_card(plan);
        other.task = Some("docs");
        let routed = other.route("implement", Some("codex"), json!({})).0.unwrap();
        assert_eq!(routed.record["pinned"], false, "docs names no agent");
    }

    // A pin keeps the harness v1 gives the step whatever the draw: a card whose owner chose its agent or pinned a
    // machine, and a stage whose harness the project configures (the owner's decision). The decision records that one
    // candidate with propensity 1, no draw, never explored, and nothing is stored on the card.
    #[test]
    fn dispatch_never_reroutes_or_explores_a_pin() {
        let cases: Vec<(Value, Value, &str, &str, &str)> = vec![
            (
                json!({"assignment_explicit": true}),
                json!({}),
                "implement",
                "codex",
                "card",
            ),
            (
                json!({"assignee": {"harness": "codex", "worker_id": "w1"}}),
                json!({}),
                "plan",
                "codex",
                "card_worker",
            ),
            (
                json!({}),
                json!({"review_harness": "claude"}),
                "review",
                "claude",
                "project:review_harness",
            ),
            (
                json!({}),
                json!({"planner_harness": "codex"}),
                "plan",
                "codex",
                "project:planner_harness",
            ),
            (
                json!({}),
                json!({"brain_harness": "codex"}),
                "plan",
                "codex",
                "project:brain_harness",
            ),
            (
                json!({"external_plan": {"tasks": [{"id": "feature", "harness": "codex"}]}}),
                json!({}),
                "implement",
                "codex",
                "card_plan",
            ),
        ];
        for (card, policy, stage, v1, pin) in cases {
            for u in [0.0, 0.001, 0.02, 0.049, 0.5, 0.99] {
                let mut case = Case::new();
                case.card = lane_card(card.clone());
                case.policy["authorization"] = json!("fixture");
                for (k, v) in policy.as_object().unwrap() {
                    case.policy[k] = v.clone();
                }
                case.u = u;
                let (routed, drawn) = case.route(stage, Some(v1), json!({}));
                let routed = routed.unwrap();
                let d = decision_of(&routed.record);
                assert_eq!(
                    (routed.harness.as_str(), ids(&d), &d.propensities),
                    (v1, vec![v1], &vec![1.0])
                );
                assert_eq!(
                    (
                        &routed.record["pin"],
                        &routed.record["explored"],
                        &routed.record["draw"]
                    ),
                    (&json!(pin), &json!(false), &Value::Null)
                );
                assert_eq!((routed.card_event, drawn), (None, 0), "{pin}");
            }
        }
        // A project review pin does not pin the lead.
        let mut lead = Case::new();
        lead.policy["review_harness"] = json!("codex");
        assert_eq!(lead.routed("implement", Some("codex")).harness, "claude");
        let mut chosen = Case::new();
        chosen.card = lane_card(json!({"assignment_explicit": true}));
        assert_eq!(chosen.route("implement", None, json!({})).0, None);
    }

    // A route only takes a harness a worker eligible for the step offers now, by the claim's own test: online, its
    // machine and capabilities as the step requires, the project's stage worker pin. With none, v1's pick stands.
    #[test]
    fn dispatch_offers_only_what_a_live_eligible_worker_offers() {
        let mut codex_only = Case::new();
        codex_only.workers = vec![
            json!({"id": "w2", "machine": "linux", "harnesses": ["codex"], "projects": ["demo"],
            "capacity": 1}),
        ];
        let routed = codex_only.routed("implement", Some("claude"));
        assert_eq!(
            (routed.harness.as_str(), ids(&decision_of(&routed.record))),
            ("codex", vec!["codex"])
        );
        let mut stale = Case::new();
        stale.stale = true;
        assert_eq!(stale.route("implement", Some("codex"), json!({})).0, None, "offline");
        let case = Case::new();
        for requirements in [
            json!({"machines": ["linux"]}),
            json!({"worker_id": "w9"}),
            json!({"capabilities": ["tpu"]}),
        ] {
            assert_eq!(
                case.route("implement", Some("codex"), requirements.clone()).0,
                None,
                "{requirements}"
            );
        }
        let fits = case.route(
            "implement",
            Some("codex"),
            json!({"machines": ["mac"], "capabilities": ["gpu"]}),
        );
        assert_eq!(fits.0.map(|r| r.harness), Some("claude".to_string()));
        let mut stage_pin = Case::new();
        stage_pin.policy["stage_workers"] = json!({"implement": "w9"});
        assert_eq!(
            stage_pin.route("implement", Some("codex"), json!({})).0,
            None,
            "stage pinned elsewhere"
        );
        let mut other_project = Case::new();
        other_project.workers[0]["projects"] = json!(["elsewhere"]);
        assert_eq!(
            other_project.route("implement", Some("codex"), json!({})).0,
            None,
            "not enrolled"
        );
    }

    // Exploration takes a draw below the table's share (5%) and picks uniformly. The draw is the card's: taken once,
    // stored on the card, and reused by every later step of every run of the card, so at most the share of Auto cards
    // explores.
    #[test]
    fn dispatch_explores_only_below_the_share_and_once_per_card() {
        let mut low = Case::new();
        low.u = 0.04;
        let routed = low.routed("implement", Some("codex"));
        assert_eq!(
            (routed.harness.as_str(), &routed.record["explored"]),
            ("codex", &json!(true))
        );
        let d = decision_of(&routed.record);
        assert_eq!(d.chosen, 1);
        assert!((d.propensities.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        let mut stored = Case::new();
        stored.u = 0.04;
        stored.card = lane_card(json!({ CARD_DRAW_KEY: 0.9 }));
        let (routed, drawn) = stored.route("implement", Some("codex"), json!({}));
        let routed = routed.unwrap();
        assert_eq!(
            (routed.harness.as_str(), &routed.record["draw"]),
            ("claude", &json!(0.9))
        );
        assert_eq!((routed.card_event, drawn), (None, 0), "the card's draw, nothing new");
    }

    // P7-01 at dispatch: a card's kit routing table, narrowed to the builtin's, decides its route and names itself in
    // the decision's policy version; a pinned card keeps its pin on any kit.
    #[test]
    fn dispatch_routes_by_the_cards_kit_table_narrowed() {
        let codex_first = "c".repeat(64);
        let mut case = Case::new();
        case.kit = RoutingKit(vec![(
            codex_first.clone(),
            Some(
                "version = \"v2\"\nexploration_pct = 9.0\n[[role]]\nrole = \"lead\"\nproviders = [\"local-model\", \
                 \"codex\"]\n",
            ),
        )]);
        case.pointers = vec![champion("project:demo", &codex_first, EARLY)];
        let routed = case.routed("implement", Some("claude"));
        let d = decision_of(&routed.record);
        assert_eq!((routed.harness.as_str(), ids(&d)), ("codex", vec!["codex", "claude"]));
        assert_eq!(d.policy_version, "v2@kit-c");
        assert!(
            close(&d.propensities, &[0.975, 0.025]),
            "the share stays at the builtin's cap"
        );
        case.card = lane_card(json!({"assignment_explicit": true}));
        assert_eq!(case.routed("implement", Some("claude")).harness, "claude");
    }

    fn ctx_with<'a>(
        view: &'a crate::view::MemView,
        config: &'a crate::config::Config,
        flags: &'a kordlet_types::Flags,
        kit: &'a RoutingKit,
        entropy: &'a mut Draw,
    ) -> crate::engine::Ctx<'a> {
        crate::engine::Ctx {
            view,
            now: kordlet_types::TsUs(NOW_US),
            config,
            flags,
            prompts: kit,
            entropy,
        }
    }

    fn routed_step(record: &Value, status: &str, attempt: i64, harness: &str, result: Value) -> Value {
        json!({"id": "job-r", "run_id": "run-1", "project": "demo", "stage": "review", "status": status,
            "attempt": attempt, "harness": harness, STEP_KEY: record, "result": result})
    }

    fn outcomes_of(event: &kordlet_types::NewEvent) -> Value {
        let kordlet_types::Event::Fields(fields) = &event.event else {
            panic!("a field change");
        };
        assert_eq!(
            fields.set.keys().collect::<Vec<_>>(),
            [STEP_KEY],
            "only the record changes"
        );
        fields.set[STEP_KEY]["outcomes"].clone()
    }

    // The outcome of each finished attempt of a routed step is appended to its record once, with the route it ran
    // on, its outcome and its real failure category: a review asking for changes is findings, an expired lease is
    // lost. Without the flag or a record nothing is written.
    #[test]
    fn an_outcome_is_recorded_once_per_attempt_with_its_route_and_category() {
        let mut review = Case::new();
        review.steps = vec![
            json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "cycle": 0,
            "harness": "claude", "status": "succeeded"}),
        ];
        let record = review.routed("review", Some("codex")).record;
        let (view, config, flags, kit) = (
            crate::view::MemView::new(),
            crate::config::Config::default(),
            role_routing(),
            RoutingKit(Vec::new()),
        );
        let mut entropy = Draw(0.5, 0);
        let ctx = ctx_with(&view, &config, &flags, &kit, &mut entropy);
        let step = |doc: Value| crate::entities::step::Step::from_v1(&doc).unwrap();
        let rejected = routed_step(
            &record,
            "succeeded",
            1,
            "codex",
            json!({"ok": true, "summary": "{\"approved\": false, \"summary\": \"[P1] crash\"}"}),
        );
        let event = outcome_event(&ctx, &step(rejected.clone())).expect("an outcome");
        assert_eq!(
            outcomes_of(&event),
            json!([{"attempt": 1, "status": "succeeded", "outcome": "findings", "harness": "codex", "route": "codex",
                "findings": true, "category": null}])
        );
        let mut recorded = rejected.clone();
        let kordlet_types::Event::Fields(fields) = &event.event else {
            unreachable!()
        };
        recorded[STEP_KEY] = fields.set[STEP_KEY].clone();
        assert_eq!(outcome_event(&ctx, &step(recorded)), None, "once per attempt");
        let lost = routed_step(
            &record,
            "blocked",
            2,
            "codex",
            json!({"ok": false, "summary": "lease", "data": {"failure": {"category": "lease", "reason": "lease_expired"}}}),
        );
        let o = outcomes_of(&outcome_event(&ctx, &step(lost)).unwrap());
        assert_eq!((&o[0]["outcome"], &o[0]["category"]), (&json!("lost"), &json!("lease")));
        let quota = routed_step(
            &record,
            "failed",
            3,
            "omp",
            json!({"ok": false, "summary": "q", "data": {"failure": {"category": "quota"}}}),
        );
        let o = outcomes_of(&outcome_event(&ctx, &step(quota)).unwrap());
        assert_eq!(
            (&o[0]["outcome"], &o[0]["category"], &o[0]["route"]),
            (&json!("failed"), &json!("quota"), &Value::Null),
            "off every candidate"
        );
        assert_eq!(
            outcome_event(&ctx, &step(routed_step(&record, "running", 4, "codex", json!({})))),
            None
        );
        let off = kordlet_types::Flags::none();
        let ctx = crate::engine::Ctx { flags: &off, ..ctx };
        assert_eq!(outcome_event(&ctx, &step(rejected)), None);
    }

    /// A view that counts the step reads it serves: the runs whose steps were listed, and every index query and
    /// whole-table step listing.
    struct Counting<'a> {
        inner: &'a crate::view::MemView,
        runs_read: std::cell::RefCell<Vec<String>>,
        scans: std::cell::RefCell<usize>,
    }

    impl Counting<'_> {
        fn reset(&self) {
            self.runs_read.borrow_mut().clear();
            *self.scans.borrow_mut() = 0;
        }
    }

    impl crate::view::View for Counting<'_> {
        fn run(&self, id: &str) -> Option<crate::entities::run::Run> {
            self.inner.run(id)
        }
        fn step(&self, id: &str) -> Option<crate::entities::step::Step> {
            self.inner.step(id)
        }
        fn steps_of_run(&self, run_id: &str) -> Vec<crate::entities::step::Step> {
            self.runs_read.borrow_mut().push(run_id.to_string());
            self.inner.steps_of_run(run_id)
        }
        fn card(&self, id: &str) -> Option<crate::entities::card::Card> {
            self.inner.card(id)
        }
        fn worker(&self, id: &str) -> Option<crate::entities::worker::Worker> {
            self.inner.worker(id)
        }
        fn workers(&self) -> Vec<crate::entities::worker::Worker> {
            self.inner.workers()
        }
        fn node(&self, id: &str) -> Option<crate::entities::node::Node> {
            self.inner.node(id)
        }
        fn project(&self, id: &str) -> Option<crate::entities::project::Project> {
            self.inner.project(id)
        }
        fn setting(&self, key: &str) -> Option<Value> {
            self.inner.setting(key)
        }
        fn queued_steps(&self) -> Vec<crate::entities::step::Step> {
            *self.scans.borrow_mut() += 1;
            self.inner.queued_steps()
        }
        fn running_steps(&self) -> Vec<crate::entities::step::Step> {
            self.inner.running_steps()
        }
        fn nonterminal_runs(&self) -> Vec<crate::entities::run::Run> {
            self.inner.nonterminal_runs()
        }
        fn messages_of_run(&self, run_id: &str) -> Vec<crate::entities::message::Message> {
            self.inner.messages_of_run(run_id)
        }
        fn idem(&self, scope: &str, key: &str) -> Option<kordlet_types::IdemReceipt> {
            self.inner.idem(scope, key)
        }
        fn entity(&self, kind: kordlet_types::EntityKind, id: &str) -> Option<Value> {
            self.inner.entity(kind, id)
        }
        fn query(&self, index: &str, args: &[kordlet_types::IndexArg]) -> Vec<kordlet_types::EntityDoc> {
            if index.starts_with("step_") {
                *self.scans.borrow_mut() += 1;
            }
            self.inner.query(index, args)
        }
        fn lease(&self, step_id: &str) -> Option<kordlet_types::LeaseState> {
            self.inner.lease(step_id)
        }
        fn worker_seen(&self, worker_id: &str) -> Option<kordlet_types::TsUs> {
            self.inner.worker_seen(worker_id)
        }
        fn volatile(&self, kind: kordlet_types::EntityKind, id: &str, key: &str) -> Option<Value> {
            self.inner.volatile(kind, id, key)
        }
        fn ordinal(&self, kind: &kordlet_types::EntityKind, id: &str) -> Option<u64> {
            self.inner.ordinal(kind, id)
        }
    }

    fn sets_record(events: &[kordlet_types::NewEvent]) -> Vec<String> {
        events
            .iter()
            .filter(|e| matches!(&e.event, kordlet_types::Event::Fields(f) if f.set.contains_key(STEP_KEY)))
            .map(|e| e.stream.clone())
            .collect()
    }

    // A routed attempt that ended without a completion (an expired lease, a blocked dispatch) records its outcome
    // where its run moves on, never by a scan: when the run finishes (recovery stopped, no attempt left), when a new
    // step is queued on it (recovery failed over, repaired or replanned) and when the attempt is retried. Each reads
    // only that run's steps: fifty other runs' failed routed steps are never read or touched, and a tick touches none
    // of them. With the flag off nothing is read at all.
    #[test]
    fn a_lost_attempt_records_its_outcome_where_its_run_moves_on_reading_only_that_run() {
        let record = Case::new().routed("implement", Some("codex")).record;
        let lease = json!({"ok": false, "summary": "Worker lease expired.",
            "data": {"failure": {"category": "lease", "reason": "lease_expired"}}});
        let mut fenced = routed_step(&record, "blocked", 1, "claude", lease.clone());
        fenced["stage"] = json!("implement");
        fenced["lease_fenced"] = json!(true);
        let mut done = fenced.clone();
        done["id"] = json!("job-done");
        done[STEP_KEY]["outcomes"] = json!([{"attempt": 1}]);
        let plain = json!({"id": "job-v1", "run_id": "run-1", "stage": "implement", "status": "failed", "attempt": 1});
        let mut mem = crate::view::MemView::new();
        for s in [&fenced, &done, &plain] {
            mem.put(&crate::entities::step::Step::from_v1(s).unwrap());
        }
        let run_doc = json!({"id": "run-1", "project": "demo", "status": "running", "created_at": START,
            "updated_at": START, "cycle": 0});
        mem.put(&crate::entities::run::Run::from_v1(&run_doc).unwrap());
        for i in 0..50 {
            let other = format!("run-x{i}");
            mem.put(
                &crate::entities::run::Run::from_v1(&json!({"id": other, "project": "demo", "status": "running",
                    "created_at": START, "updated_at": START}))
                .unwrap(),
            );
            let mut lost = fenced.clone();
            lost["id"] = json!(format!("job-x{i}"));
            lost["run_id"] = json!(other);
            mem.put(&crate::entities::step::Step::from_v1(&lost).unwrap());
        }
        let view = Counting {
            inner: &mem,
            runs_read: Default::default(),
            scans: Default::default(),
        };
        let config = crate::config::Config::from_v1(&json!({"projects": {"demo": {"authorization": "fixture"}}}));
        let (flags, kit) = (role_routing(), RoutingKit(Vec::new()));
        let mut entropy = Draw(0.5, 0);
        let mut ctx = crate::engine::Ctx {
            view: &view,
            now: kordlet_types::TsUs(NOW_US),
            config: &config,
            flags: &flags,
            prompts: &kit,
            entropy: &mut entropy,
        };
        let run = crate::entities::run::Run::from_v1(&run_doc).unwrap();

        // The run's own transition reads its steps only.
        let events = run_outcomes(&ctx, "run-1", &[]);
        assert_eq!(sets_record(&events), ["step:job-r"]);
        assert_eq!(outcomes_of(&events[0])[0]["outcome"], "lost");
        assert_eq!(
            (view.runs_read.borrow().clone(), *view.scans.borrow()),
            (vec!["run-1".to_string()], 0)
        );
        assert!(
            run_outcomes(&ctx, "run-1", &events).is_empty(),
            "already in the decision"
        );
        // The run finishing records it.
        let finished = crate::pipeline::finish_run(
            &mut ctx,
            &run,
            crate::entities::run::RunStatus::Blocked,
            "Worker disconnected",
            None,
        );
        assert_eq!(sets_record(&finished), ["step:job-r"]);
        // A retry of the fenced attempt records it before requeueing.
        let step = crate::entities::step::Step::from_v1(&fenced).unwrap();
        let retried = crate::operator::retry_step(&mut ctx, &run, &step, "lease_expired");
        assert_eq!(sets_record(&retried), ["step:job-r"]);
        assert_eq!(outcomes_of(&retried[0])[0]["outcome"], "lost");
        // A new step on the run (a failover, repair or replan) records it first.
        let opts = crate::pipeline::StepOptions::default();
        let (_, queued) = crate::pipeline::queue_step(&mut ctx, &run, "implement", "Repair", opts).unwrap();
        assert_eq!(sets_record(&queued), ["step:job-r"]);
        // A tick touches none of the routed steps and lists no step table for them.
        view.reset();
        let tick = crate::engine::Submission::new(
            crate::engine::Command::System(crate::command::system::Cmd::Tick),
            crate::engine::Actor::new("system"),
        );
        let decision = crate::engine::decide(&mut ctx, tick).unwrap();
        assert_eq!(sets_record(&decision.events), Vec::<String>::new());
        assert!(
            !view.runs_read.borrow().iter().any(|r| r.starts_with("run-x")),
            "{:?}",
            view.runs_read.borrow()
        );

        // Flag off: nothing is read, nothing recorded.
        let off = kordlet_types::Flags::none();
        let mut ctx = crate::engine::Ctx { flags: &off, ..ctx };
        view.reset();
        assert!(run_outcomes(&ctx, "run-1", &[]).is_empty());
        assert_eq!(
            (view.runs_read.borrow().len(), *view.scans.borrow()),
            (0, 0),
            "no read with the flag off"
        );
        let finished = crate::pipeline::finish_run(
            &mut ctx,
            &run,
            crate::entities::run::RunStatus::Blocked,
            "Worker disconnected",
            None,
        );
        assert_eq!(sets_record(&finished), Vec::<String>::new());
        let retried = crate::operator::retry_step(&mut ctx, &run, &step, "lease_expired");
        assert_eq!(sets_record(&retried), Vec::<String>::new());
        let opts = crate::pipeline::StepOptions::default();
        let (_, queued) = crate::pipeline::queue_step(&mut ctx, &run, "implement", "Repair", opts).unwrap();
        assert_eq!(sets_record(&queued), Vec::<String>::new());
    }

    proptest! {
        /// Pinned cards are never rerouted or explored; propensities always sum to 1; exploration touches no
        /// publication, deploy or tier 2+ decision.
        #[test]
        fn pins_hold_and_propensities_are_a_distribution(u in 0.0f64..1.0, pick in 0usize..3, tier in 0i64..4) {
            let providers = ["codex", "claude-code", "local-model"];
            let pinned = json!({"assignee": {"pinned": true, "provider": providers[pick]}, "tier": tier});
            let d = route("lead", &pinned, &pool(), builtin(), u).unwrap();
            prop_assert!(d.candidates.iter().all(|c| known(&c.provider) == Some(providers[pick])));
            prop_assert_eq!(d.propensities.iter().filter(|p| **p > 0.0).count(), 1);
            let auto = json!({"tier": tier});
            for role in ["lead", "reviewer", "deploy", "publication"] {
                let d = route(role, &auto, &pool(), builtin(), u).unwrap();
                prop_assert!(d.validate().is_ok());
                let sum: f64 = d.propensities.iter().sum();
                prop_assert!((sum - 1.0).abs() < 1e-9);
                if role == "deploy" || role == "publication" || tier >= 2 {
                    prop_assert_eq!(d.chosen, 0, "no exploration");
                }
            }
        }
    }
}
