//! Role routing (`ARCHITECTURE.md` 5.5, P5-07): which route a role takes on a card, with the propensity of every
//! candidate, so later policies can be evaluated off-policy on recorded decisions.
//!
//! The table is `kits/builtin/routing.toml`, compiled in: a candidate order per role (lead and brain sessions prefer
//! Claude Code, with Codex as the fallback) and the model each subagent role is installed with. The pin rules come
//! first and are not learnable: a card that pins a provider or model is never routed elsewhere and never explored.
//! Live exploration takes at most `exploration_pct` (5%) of Auto cards and never touches publication, deploy or
//! tier 2+ operations. Every decision records its candidates, propensities and the policy version.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use kordlet_types::session::{RouteCandidate, RouteDecision};
use serde::Deserialize;
use serde_json::Value;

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
