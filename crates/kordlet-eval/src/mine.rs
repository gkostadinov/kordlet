//! The weakness miner (`ARCHITECTURE.md` 7.8, P7-08): what goes wrong most, weighted by what it costs.
//!
//! Signals: failure fingerprints, repair-round causes, owner touches, parked time by reason, retrieval misses and
//! tool-error patterns. Each becomes a weakness ranked by frequency times cost; a weakness no kit can address (a
//! code defect, a missing capability) files a source card on the Kordlet project instead of a kit proposal.

use std::collections::BTreeMap;

/// One observed signal.
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    /// `failure:code.tests_failed`, `owner_touch:approval`, `parked:destination.churn`, ...
    pub key: String,
    /// What it cost: minutes lost, or USD.
    pub cost: f64,
    /// Whether a kit change can address it.
    pub kit_addressable: bool,
}

/// A ranked weakness.
#[derive(Debug, Clone, PartialEq)]
pub struct Weakness {
    pub key: String,
    pub count: usize,
    pub cost: f64,
    pub score: f64,
    /// Not kit-addressable: a source card is filed for it.
    pub source_card: bool,
}

/// Ranks the signals of a window, best target first.
pub fn mine(signals: &[Signal]) -> Vec<Weakness> {
    let mut by: BTreeMap<&str, (usize, f64, bool)> = BTreeMap::new();
    for s in signals {
        let e = by.entry(s.key.as_str()).or_insert((0, 0.0, true));
        e.0 += 1;
        e.1 += s.cost.max(0.0);
        e.2 &= s.kit_addressable;
    }
    let mut out: Vec<Weakness> = by
        .into_iter()
        .map(|(k, (count, cost, kit))| Weakness {
            key: k.to_string(),
            count,
            cost,
            score: count as f64 * (cost / count as f64),
            source_card: !kit,
        })
        .collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
    out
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
    fn a_planted_weakness_ranks_first_and_a_code_defect_files_a_source_card() {
        let mut signals: Vec<Signal> = (0..12)
            .map(|_| Signal {
                key: "failure:env.tool_missing".into(),
                cost: 20.0,
                kit_addressable: true,
            })
            .collect();
        signals.extend((0..30).map(|_| Signal {
            key: "owner_touch:approval".into(),
            cost: 1.0,
            kit_addressable: true,
        }));
        signals.push(Signal {
            key: "failure:code.controller_panic".into(),
            cost: 5.0,
            kit_addressable: false,
        });
        let w = mine(&signals);
        assert_eq!(w[0].key, "failure:env.tool_missing");
        assert!(
            w.iter()
                .any(|x| x.key == "failure:code.controller_panic" && x.source_card)
        );
    }
}
