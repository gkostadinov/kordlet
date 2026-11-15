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

/// The step key that holds a routed step's decision and the outcomes of its attempts.
pub const STEP_KEY: &str = "role_route";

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

/// A card's or run's tier: an integer or `T<n>`; anything else counts as tier 3, so it is never explored.
fn tier_of(doc: &Value) -> Option<i64> {
    match doc.get("tier")? {
        Value::Null => None,
        Value::Number(n) => Some(n.as_i64().unwrap_or(3)),
        Value::String(t) => Some(t.strip_prefix('T').and_then(|n| n.parse().ok()).unwrap_or(3)),
        _ => Some(3),
    }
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

/// The harnesses a role step of `run` may take: the project's allowed harnesses that an enabled worker enrolled for
/// the project offers (all of them when none does, so the claim's own fallback decides as in v1), and for a reviewer
/// not one an implementation of the current cycle ran on, when another remains (reviewer independence, 4.3).
fn eligible(
    ctx: &crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, Value>,
    role: &str,
    allowed: &[String],
) -> Vec<String> {
    use crate::entities::run::V1Entity;
    let project = run.get("project").cloned().unwrap_or(Value::Null);
    let mut offered: Vec<String> = Vec::new();
    for worker in ctx.view.workers().iter().map(V1Entity::to_v1) {
        let enrolled = worker
            .get("projects")
            .and_then(Value::as_array)
            .is_some_and(|p| p.contains(&project));
        if worker.get("enabled") == Some(&Value::Bool(false)) || !enrolled {
            continue;
        }
        let harnesses = worker.get("harnesses").and_then(Value::as_array);
        offered.extend(
            harnesses
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string),
        );
    }
    let mut harnesses: Vec<String> = Vec::new();
    for h in allowed {
        if offered.contains(h) && !harnesses.contains(h) {
            harnesses.push(h.clone());
        }
    }
    if harnesses.is_empty() {
        for h in allowed {
            if !harnesses.contains(h) {
                harnesses.push(h.clone());
            }
        }
    }
    if role == "reviewer" {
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

/// The draw an earlier routed step of the run recorded, so every role step of one card explores together or not at
/// all: exploration then touches at most the table's share of Auto cards, not that share of each of their steps.
fn recorded_draw(ctx: &crate::engine::Ctx<'_>, run_id: &str) -> Option<f64> {
    ctx.view
        .steps_of_run(run_id)
        .iter()
        .filter_map(|s| s.to_v1().get(STEP_KEY)?.get("draw")?.as_f64())
        .find(|u| (0.0..1.0).contains(u))
}

/// `RoleRouting`: the harness a new role step of `run` takes and the record to store under [`STEP_KEY`], or `None`
/// to leave the step exactly as v1 queues it (the flag off, a stage that is not a role, a run that is not a lane run
/// of a card, no candidate).
///
/// An Auto card's step takes the route [`route`] decides among the eligible harnesses, by the card's kit table
/// ([`for_run`]). A card whose owner chose its agent (`assignment_explicit`) or pinned a machine keeps `v1_harness`:
/// the decision is recorded with that one candidate and never explored. The draw comes from the domain's entropy,
/// once per run.
pub fn route_step(
    ctx: &mut crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, Value>,
    stage: &str,
    v1_harness: Option<&str>,
    allowed: &[String],
) -> Option<(String, Value)> {
    if !ctx.flags.on(kordlet_types::Flag::RoleRouting) {
        return None;
    }
    let role = role_of(stage)?;
    if run.get("execution_mode").and_then(Value::as_str) != Some("lane") {
        return None;
    }
    let card_id = run.get("card_id").and_then(Value::as_str).filter(|c| !c.is_empty())?;
    let card = ctx.view.card(card_id)?.to_v1();
    let pinned =
        truthy_at(&card, "assignment_explicit") || card.get("assignee").is_some_and(|a| truthy_at(a, "worker_id"));
    let run_doc = Value::Object(run.clone());
    let tier = tier_of(&card).or_else(|| tier_of(&run_doc)).unwrap_or(0);
    let mut routed = serde_json::json!({"tier": tier});
    if pinned {
        let provider = provider_of(v1_harness.filter(|h| !h.is_empty())?);
        routed["assignee"] = serde_json::json!({"pinned": true, "provider": provider});
    }
    let candidates: Vec<RouteCandidate> = eligible(ctx, run, role, allowed).iter().map(|h| candidate(h)).collect();
    let (policy, _) = for_run(ctx, run);
    let run_id = run.get("id").and_then(Value::as_str).unwrap_or_default();
    let draw = match (pinned, recorded_draw(ctx, run_id)) {
        (true, _) => None,
        (false, Some(u)) => Some(u),
        (false, None) => Some(uniform(&mut *ctx.entropy)),
    };
    let decision = route(role, &routed, &candidates, &policy, draw.unwrap_or(1.0))?;
    let share = exploration_share(role, &routed, decision.candidates.len(), &policy);
    let chosen = decision.candidates.get(decision.chosen)?;
    let harness = harness_of(known(&chosen.provider)?).to_string();
    let record = serde_json::json!({
        "role": role,
        "decision": decision,
        "explored": draw.is_some_and(|u| u < share),
        "pinned": pinned,
        "draw": draw,
        "v1_harness": v1_harness,
        "harness": harness,
    });
    Some((harness, record))
}

/// `RoleRouting`: the outcome of a routed step's finished attempt, appended to its record under [`STEP_KEY`] as
/// `outcomes: [{attempt, status, harness, route, findings, category}]`, so the eval's off-policy estimate can join
/// each logged decision to what its chosen route earned. `route` is the candidate the attempt ran on (`null` when the
/// claim's availability fallback moved it off every candidate); `findings` marks a review that asked for changes,
/// which is never a failure of the route (`ARCHITECTURE.md` 7.5). `None` with the flag off, for a step without a
/// record, an unfinished step, or an attempt already recorded. The event sets only [`STEP_KEY`].
pub fn outcome_event(
    ctx: &crate::engine::Ctx<'_>,
    step: &crate::entities::step::Step,
) -> Option<kordlet_types::NewEvent> {
    if !ctx.flags.on(kordlet_types::Flag::RoleRouting) {
        return None;
    }
    let doc = step.to_v1();
    let mut record = doc.get(STEP_KEY)?.as_object()?.clone();
    let status = doc.get("status").and_then(Value::as_str)?;
    if !matches!(status, "succeeded" | "failed") {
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
    let result = doc.get("result").cloned().unwrap_or(Value::Null);
    let verdict = result
        .get("summary")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("approved").and_then(Value::as_bool));
    let findings = step.stage() == "review" && verdict == Some(false);
    let category = result
        .get("data")
        .and_then(|d| d.get("failure"))
        .and_then(|f| f.get("category"))
        .cloned()
        .unwrap_or(Value::Null);
    outcomes.push(serde_json::json!({
        "attempt": attempt, "status": status, "harness": harness, "route": route, "findings": findings,
        "category": category,
    }));
    record.insert("outcomes".into(), Value::Array(outcomes));
    let mut set = serde_json::Map::new();
    set.insert(STEP_KEY.into(), Value::Object(record));
    Some(crate::view::fields_set(
        crate::entities::step::KIND,
        step.id(),
        set,
        Vec::new(),
    ))
}

/// The subagent definitions a session installs: one per role, with the model the table assigns.
pub fn subagent_files(policy: &RoutingPolicy) -> BTreeMap<String, String> {
    policy
        .models
        .iter()
        .map(|(role, model)| {
            (
                format!("{role}.md"),
                format!("---\nname: {role}\nmodel: {model}\n---\nThe {role} role of this card.\n"),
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

    /// Entropy whose every 8-byte draw is `u`.
    struct Draw(f64);

    impl kordlet_types::Entropy for Draw {
        fn fill(&mut self, buf: &mut [u8]) {
            let bytes = (((self.0 * (1u64 << 53) as f64) as u64) << 11).to_le_bytes();
            for (i, b) in buf.iter_mut().enumerate() {
                *b = bytes[i % 8];
            }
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

    /// `route_step` for a `stage` of run `run-1` of `card`, with `steps` already queued, `pointers` moved and every
    /// draw `u`.
    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        flags: &kordlet_types::Flags,
        kit: &RoutingKit,
        pointers: &[kordlet_types::NewEvent],
        card: &Value,
        steps: &[Value],
        stage: &str,
        v1: Option<&str>,
        u: f64,
    ) -> Option<(String, Value)> {
        let mut view = crate::view::MemView::new();
        view.apply_events(pointers);
        view.put(&crate::entities::card::Card::from_v1(card).unwrap());
        for s in steps {
            view.put(&crate::entities::step::Step::from_v1(s).unwrap());
        }
        let config = crate::config::Config::from_v1(&json!({"projects": {"demo": {"managed": true}}}));
        let mut entropy = Draw(u);
        let mut ctx = crate::engine::Ctx {
            view: &view,
            now: kordlet_types::TsUs(1_700_000_010_000_000),
            config: &config,
            flags,
            prompts: kit,
            entropy: &mut entropy,
        };
        let run = json!({"id": "run-1", "project": "demo", "created_at": START, "execution_mode": "lane",
            "card_id": card["id"], "cycle": 0});
        let allowed = ["codex".to_string(), "claude".to_string()];
        route_step(&mut ctx, run.as_object().unwrap(), stage, v1, &allowed)
    }

    fn builtin_kit() -> RoutingKit {
        RoutingKit(Vec::new())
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

    // P5-07 at dispatch: an Auto card's role steps take the table's route (the brain and the lead Claude Code first,
    // the reviewer a provider no implementation of the cycle ran on), and each step records the decision under one
    // key: candidates, propensities summing to 1, the chosen route, the policy version, the draw and whether it
    // explored. Without the flag, for a stage that is not a role, or for a run that is not a card's, nothing is routed.
    #[test]
    fn dispatch_routes_an_auto_cards_role_steps_and_records_the_decision() {
        let (flags, kit, card) = (role_routing(), builtin_kit(), lane_card(json!({})));
        let (harness, record) = dispatch(&flags, &kit, &[], &card, &[], "implement", Some("codex"), 0.5).unwrap();
        assert_eq!(
            harness, "claude",
            "the lead prefers Claude Code over the planner's pick"
        );
        let d = decision_of(&record);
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
        let (harness, record) = dispatch(&flags, &kit, &[], &card, &[], "plan", Some("codex"), 0.5).unwrap();
        assert_eq!((harness.as_str(), &record["role"]), ("claude", &json!("brain")));
        // The reviewer leaves out the harness the cycle's implementation ran on.
        let lead = json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "cycle": 0, "harness": "claude",
            "status": "succeeded", STEP_KEY: {"draw": 0.5}});
        let (harness, record) = dispatch(&flags, &kit, &[], &card, &[lead], "review", Some("codex"), 0.5).unwrap();
        let d = decision_of(&record);
        assert_eq!(
            (harness.as_str(), ids(&d), &d.propensities),
            ("codex", vec!["codex"], &vec![1.0])
        );
        for (stage, flags) in [("implement", kordlet_types::Flags::none()), ("test", flags.clone())] {
            assert_eq!(dispatch(&flags, &kit, &[], &card, &[], stage, Some("codex"), 0.5), None);
        }
        let mut view = crate::view::MemView::new();
        view.put(&crate::entities::card::Card::from_v1(&card).unwrap());
        let config = crate::config::Config::default();
        let mut entropy = Draw(0.5);
        let mut ctx = crate::engine::Ctx {
            view: &view,
            now: kordlet_types::TsUs(1_700_000_010_000_000),
            config: &config,
            flags: &flags,
            prompts: &kit,
            entropy: &mut entropy,
        };
        let plain = json!({"id": "run-2", "project": "demo", "created_at": START, "card_id": "card-1"});
        let allowed = ["codex".to_string(), "claude".to_string()];
        assert_eq!(
            route_step(
                &mut ctx,
                plain.as_object().unwrap(),
                "implement",
                Some("codex"),
                &allowed
            ),
            None,
            "a run that is not a card's lane run is not routed"
        );
    }

    // A card whose owner chose its agent, or pinned it to a machine, keeps the harness v1 gives each step, whatever
    // the draw: the decision records that one candidate with propensity 1, no draw, never explored.
    #[test]
    fn dispatch_never_reroutes_or_explores_a_pinned_card() {
        let (flags, kit) = (role_routing(), builtin_kit());
        let chosen = lane_card(json!({"assignment_explicit": true}));
        let machine = lane_card(json!({"assignee": {"harness": "codex", "worker_id": "worker"}}));
        for card in [&chosen, &machine] {
            for u in [0.0, 0.001, 0.02, 0.049, 0.5, 0.99] {
                for (stage, v1) in [("plan", "codex"), ("implement", "codex"), ("review", "claude")] {
                    let (harness, record) = dispatch(&flags, &kit, &[], card, &[], stage, Some(v1), u).unwrap();
                    let d = decision_of(&record);
                    assert_eq!((harness.as_str(), ids(&d), &d.propensities), (v1, vec![v1], &vec![1.0]));
                    assert_eq!(
                        (&record["pinned"], &record["explored"], &record["draw"]),
                        (&json!(true), &json!(false), &Value::Null)
                    );
                }
            }
        }
        assert_eq!(dispatch(&flags, &kit, &[], &chosen, &[], "implement", None, 0.5), None);
    }

    // Exploration takes a draw below the table's share (5%) and picks uniformly; a card of tier 2 or more is never
    // explored. Every role step of a run reuses the run's first draw, so a card explores together or not at all.
    #[test]
    fn dispatch_explores_only_below_the_share_never_on_tier_2_and_once_per_run() {
        let (flags, kit) = (role_routing(), builtin_kit());
        let auto = lane_card(json!({}));
        let (harness, record) = dispatch(&flags, &kit, &[], &auto, &[], "implement", Some("codex"), 0.04).unwrap();
        assert_eq!((harness.as_str(), &record["explored"]), ("codex", &json!(true)));
        let d = decision_of(&record);
        assert_eq!(d.chosen, 1);
        assert!((d.propensities.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        for tier in [json!(2), json!("T2"), json!("T3"), json!("unknown")] {
            let card = lane_card(json!({ "tier": tier }));
            let (harness, record) = dispatch(&flags, &kit, &[], &card, &[], "implement", Some("codex"), 0.04).unwrap();
            assert_eq!(
                (harness.as_str(), &record["explored"]),
                ("claude", &json!(false)),
                "{tier}"
            );
            assert_eq!(decision_of(&record).propensities, vec![1.0, 0.0]);
        }
        let earlier = json!({"id": "job-0", "run_id": "run-1", "stage": "plan", "cycle": 0, "harness": "claude",
            "status": "succeeded", STEP_KEY: {"draw": 0.9}});
        let (harness, record) =
            dispatch(&flags, &kit, &[], &auto, &[earlier], "implement", Some("codex"), 0.04).unwrap();
        assert_eq!(
            (harness.as_str(), &record["draw"]),
            ("claude", &json!(0.9)),
            "the run's draw"
        );
    }

    // P7-01 at dispatch: a card's kit routing table, narrowed to the builtin's, decides its route and names itself in
    // the decision's policy version; a pinned card keeps its pin on any kit.
    #[test]
    fn dispatch_routes_by_the_cards_kit_table_narrowed() {
        let codex_first = "c".repeat(64);
        let kit = RoutingKit(vec![(
            codex_first.clone(),
            Some(
                "version = \"v2\"\nexploration_pct = 9.0\n[[role]]\nrole = \"lead\"\nproviders = [\"local-model\", \
                 \"codex\"]\n",
            ),
        )]);
        let pointers = [champion("project:demo", &codex_first, EARLY)];
        let flags = role_routing();
        let (harness, record) = dispatch(
            &flags,
            &kit,
            &pointers,
            &lane_card(json!({})),
            &[],
            "implement",
            Some("claude"),
            0.5,
        )
        .unwrap();
        let d = decision_of(&record);
        assert_eq!((harness.as_str(), ids(&d)), ("codex", vec!["codex", "claude"]));
        assert_eq!(d.policy_version, "v2@kit-c");
        assert!(
            close(&d.propensities, &[0.975, 0.025]),
            "the share stays at the builtin's cap"
        );
        let pinned = lane_card(json!({"assignment_explicit": true}));
        let (harness, _) = dispatch(&flags, &kit, &pointers, &pinned, &[], "implement", Some("claude"), 0.5).unwrap();
        assert_eq!(harness, "claude");
    }

    // The outcome of each finished attempt of a routed step is appended to its record once, with the route it ran
    // on, so the eval can join decisions to outcomes; a review that asked for changes is marked as findings. Without
    // the flag or a record nothing is written.
    #[test]
    fn an_outcome_is_recorded_once_per_attempt_with_its_route() {
        let (flags, kit) = (role_routing(), builtin_kit());
        let (_, record) = dispatch(
            &flags,
            &kit,
            &[],
            &lane_card(json!({})),
            &[],
            "review",
            Some("codex"),
            0.5,
        )
        .unwrap();
        let step = |status: &str, attempt: i64, harness: &str, summary: &str| {
            crate::entities::step::Step::from_v1(&json!({"id": "job-r", "run_id": "run-1", "stage": "review",
                "status": status, "attempt": attempt, "harness": harness, STEP_KEY: record.clone(),
                "result": {"ok": status == "succeeded", "summary": summary}}))
            .unwrap()
        };
        let view = crate::view::MemView::new();
        let config = crate::config::Config::default();
        let mut entropy = Draw(0.5);
        let ctx = crate::engine::Ctx {
            view: &view,
            now: kordlet_types::TsUs(1_700_000_010_000_000),
            config: &config,
            flags: &flags,
            prompts: &kit,
            entropy: &mut entropy,
        };
        let rejected = step(
            "succeeded",
            1,
            "codex",
            "{\"approved\": false, \"summary\": \"[P1] crash\"}",
        );
        let event = outcome_event(&ctx, &rejected).expect("an outcome");
        let kordlet_types::Event::Fields(fields) = &event.event else {
            panic!("a field change");
        };
        assert_eq!(
            fields.set.keys().collect::<Vec<_>>(),
            [STEP_KEY],
            "only the record changes"
        );
        let outcomes = &fields.set[STEP_KEY]["outcomes"];
        assert_eq!(
            outcomes,
            &json!([{"attempt": 1, "status": "succeeded", "harness": "codex", "route": "codex", "findings": true,
                "category": null}])
        );
        let mut recorded = rejected.to_v1();
        recorded[STEP_KEY] = fields.set[STEP_KEY].clone();
        let recorded = crate::entities::step::Step::from_v1(&recorded).unwrap();
        assert_eq!(outcome_event(&ctx, &recorded), None, "once per attempt");
        let moved = step("failed", 2, "omp", "lost");
        let kordlet_types::Event::Fields(fields) = outcome_event(&ctx, &moved).unwrap().event else {
            panic!("a field change");
        };
        assert_eq!(
            fields.set[STEP_KEY]["outcomes"][0]["route"],
            Value::Null,
            "off every candidate"
        );
        assert_eq!(outcome_event(&ctx, &step("running", 1, "codex", "")), None);
        let off = kordlet_types::Flags::none();
        let ctx = crate::engine::Ctx { flags: &off, ..ctx };
        assert_eq!(outcome_event(&ctx, &rejected), None);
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
