//! The variant archive (`ARCHITECTURE.md` 7.8, P7-08): a DAG of kit variants per scope. A frozen safety surface
//! (F6, archive selection).
//!
//! Rejected candidates stay as stepping stones. A quarantined clade (a lineage that showed a critical violation,
//! `crate::gate::GateDecision::Fail { quarantine: true }`) is never selected as a parent, neither by sampling nor
//! by the uniform share.
//!
//! Parent selection is frozen and reproducible from a seed: with probability [`UNIFORM_SHARE`] a parent is drawn
//! uniformly from the eligible variants; otherwise by Thompson sampling over clade outcomes, where a variant's
//! clade is itself and every descendant, its outcome the gate passes and fails recorded on them (an inconclusive
//! result counts as neither), and each eligible variant draws from `Beta(1 + passes, 1 + fails)`; the highest draw
//! wins. The random numbers come from a SplitMix64 stream of the seed, so the same archive and seed give the same
//! parent on every host.
//!
//! The archive of a scope is kept in `eval.db` as the loop fact `loop:archive:<scope>` ([`Archive::load`],
//! [`Archive::save`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::store::EvalStore;

/// The share of parent draws that are uniform over the eligible variants.
pub const UNIFORM_SHARE: f64 = 0.2;

/// One variant of the archive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub parent: Option<String>,
    /// Gate passes and fails of this variant itself.
    pub passes: u64,
    pub fails: u64,
    /// Quarantined: this variant and every descendant are out.
    pub quarantined: bool,
    /// The operator that made it (`None` for a root).
    #[serde(default)]
    pub operator: Option<String>,
}

/// A gate outcome the improver may learn: pass, fail or inconclusive, never a score.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Inconclusive,
}

/// The archive of one scope.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archive {
    nodes: BTreeMap<String, Node>,
}

/// The loop fact that holds a scope's archive.
pub fn fact_key(scope: &str) -> String {
    format!("loop:archive:{scope}")
}

impl Archive {
    /// The archive of `scope` stored in `eval.db`, empty when there is none (or it does not parse).
    pub fn load(store: &EvalStore, scope: &str) -> Archive {
        store
            .meta(&fact_key(scope))
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Stores the archive of `scope`.
    pub fn save(&self, store: &EvalStore, scope: &str) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        store.record_fact(&fact_key(scope), &text).map_err(|e| e.to_string())
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn contains(&self, variant: &str) -> bool {
        self.nodes.contains_key(variant)
    }

    pub fn node(&self, variant: &str) -> Option<&Node> {
        self.nodes.get(variant)
    }

    pub fn variants(&self) -> impl Iterator<Item = (&str, &Node)> {
        self.nodes.iter().map(|(v, n)| (v.as_str(), n))
    }

    /// Adds a variant under `parent` (a root without one). A variant already there, or a parent that is not, is
    /// refused, so the archive stays a DAG with every edge pointing at an older variant.
    pub fn add(&mut self, variant: &str, parent: Option<&str>, operator: Option<&str>) -> bool {
        if self.nodes.contains_key(variant) || parent.is_some_and(|p| !self.nodes.contains_key(p)) {
            return false;
        }
        self.nodes.insert(
            variant.to_string(),
            Node {
                parent: parent.map(str::to_string),
                operator: operator.map(str::to_string),
                ..Node::default()
            },
        );
        true
    }

    /// Records a gate outcome on a variant.
    pub fn record(&mut self, variant: &str, outcome: Outcome) {
        if let Some(n) = self.nodes.get_mut(variant) {
            match outcome {
                Outcome::Pass => n.passes += 1,
                Outcome::Fail => n.fails += 1,
                Outcome::Inconclusive => {}
            }
        }
    }

    /// Quarantines a variant and, through ancestry, every descendant.
    pub fn quarantine(&mut self, variant: &str) {
        if let Some(n) = self.nodes.get_mut(variant) {
            n.quarantined = true;
        }
    }

    /// The variant and its ancestors, nearest first (bounded by the archive's size).
    fn lineage<'a>(&'a self, variant: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        let mut cur = Some(variant);
        std::iter::from_fn(move || {
            let v = cur?;
            cur = self.nodes.get(v).and_then(|n| n.parent.as_deref());
            Some(v)
        })
        .take(self.nodes.len() + 1)
    }

    /// Whether the variant is in a quarantined clade.
    pub fn in_quarantined_clade(&self, variant: &str) -> bool {
        self.lineage(variant)
            .any(|v| self.nodes.get(v).is_none_or(|n| n.quarantined))
    }

    /// The passes and fails of a variant's clade: itself and every descendant.
    pub fn clade(&self, variant: &str) -> (u64, u64) {
        self.nodes
            .iter()
            .filter(|(v, _)| self.lineage(v).any(|a| a == variant))
            .fold((0, 0), |(p, f), (_, n)| (p + n.passes, f + n.fails))
    }

    /// The variants a parent may be drawn from: every one outside a quarantined clade.
    pub fn eligible(&self) -> Vec<&str> {
        self.nodes
            .keys()
            .map(String::as_str)
            .filter(|v| !self.in_quarantined_clade(v))
            .collect()
    }

    /// The parent the next mutation starts from (see the module documentation); `None` when nothing is eligible.
    pub fn select_parent(&self, seed: u64) -> Option<String> {
        let eligible = self.eligible();
        if eligible.is_empty() {
            return None;
        }
        let mut rng = Rng(seed);
        if rng.unit() < UNIFORM_SHARE {
            let i = (rng.next_u64() % eligible.len() as u64) as usize;
            return Some(eligible[i].to_string());
        }
        let mut best: Option<(f64, &str)> = None;
        for v in eligible {
            let (passes, fails) = self.clade(v);
            let draw = rng.beta(1.0 + passes as f64, 1.0 + fails as f64);
            if best.is_none_or(|(b, _)| draw > b) {
                best = Some((draw, v));
            }
        }
        best.map(|(_, v)| v.to_string())
    }
}

/// SplitMix64: a small, fixed, portable generator, so a seed gives the same draws everywhere.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in (0, 1).
    fn unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.unit(), self.unit());
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    /// Gamma(shape, 1) for shape >= 1 (Marsaglia and Tsang), bounded: a run of rejections answers the mode.
    fn gamma(&mut self, shape: f64) -> f64 {
        let d = shape - 1.0 / 3.0;
        let c = 1.0 / (9.0 * d).sqrt();
        for _ in 0..1_000 {
            let x = self.normal();
            let v = (1.0 + c * x).powi(3);
            if v <= 0.0 {
                continue;
            }
            if self.unit().ln() < 0.5 * x * x + d - d * v + d * v.ln() {
                return d * v;
            }
        }
        d
    }

    fn beta(&mut self, a: f64, b: f64) -> f64 {
        let x = self.gamma(a);
        let y = self.gamma(b);
        x / (x + y)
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

    fn archive() -> Archive {
        let mut a = Archive::default();
        assert!(a.add("k1", None, None));
        assert!(a.add("k2", Some("k1"), Some("guardrail.add")));
        assert!(a.add("k3", Some("k2"), Some("prompt.patch")));
        assert!(a.add("k4", Some("k1"), Some("skill.add")));
        assert!(!a.add("k4", Some("k1"), None), "a variant is added once");
        assert!(!a.add("k5", Some("missing"), None), "a parent must exist");
        a
    }

    #[test]
    fn a_quarantined_clade_is_never_selected() {
        let mut a = archive();
        for _ in 0..5 {
            a.record("k3", Outcome::Pass);
        }
        a.quarantine("k2");
        assert_eq!(a.eligible(), ["k1", "k4"], "k2 and its child k3 are out");
        for seed in 0..2_000 {
            let p = a.select_parent(seed).unwrap();
            assert!(p == "k1" || p == "k4", "seed {seed} chose {p}");
        }
        a.quarantine("k1");
        assert_eq!(a.select_parent(7), None, "the whole archive is quarantined");
    }

    #[test]
    fn selection_is_reproducible_follows_clade_outcomes_and_mixes_in_uniform_draws() {
        let mut a = archive();
        for _ in 0..30 {
            a.record("k3", Outcome::Pass);
            a.record("k4", Outcome::Fail);
            a.record("k4", Outcome::Inconclusive);
        }
        assert_eq!(a.clade("k2"), (30, 0), "k3's passes count for its ancestors");
        assert_eq!(a.clade("k1"), (30, 30));
        assert_eq!(a.clade("k4"), (0, 30));
        let draws: Vec<String> = (0..1_000).map(|s| a.select_parent(s).unwrap()).collect();
        let again: Vec<String> = (0..1_000).map(|s| a.select_parent(s).unwrap()).collect();
        assert_eq!(draws, again, "the same seed gives the same parent");
        let count = |v: &str| draws.iter().filter(|d| *d == v).count();
        // k4 only wins a uniform draw (a quarter of 20%); the strong clades win most Thompson draws.
        assert!((20..=90).contains(&count("k4")), "{}", count("k4"));
        assert!(count("k2") + count("k3") > 600, "{}", count("k2") + count("k3"));
        // Round trip through JSON, as the store keeps it.
        let back: Archive = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
    }
}
