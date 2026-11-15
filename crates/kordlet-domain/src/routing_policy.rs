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
    let pinned = pin_provider.is_some() || pin_model.is_some();
    let eps = if pinned || n < 2 || !explorable(role, card) {
        0.0
    } else {
        policy.exploration_pct / 100.0
    };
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
