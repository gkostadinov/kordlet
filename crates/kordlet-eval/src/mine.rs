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

/// Failure codes that are the machine's fault, not the kit's: never a weakness (a disk-full day mines nothing).
pub const INFRASTRUCTURE: &[&str] = &[
    "lease_expired",
    "worker_lost",
    "worker_offline",
    "disk_full",
    "network",
    "provider_unavailable",
    "rate_limited",
    "cancelled",
];

/// Failure codes that point at Kordlet's own code: a source card, not a kit proposal.
pub const CODE_DEFECTS: &[&str] = &["unclassified", "internal", "panic", "controller_error"];

/// Whether a failure code is one of `list` or in one of its families: the whole code (`disk_full`), a family prefix
/// (`network.dns` for `network`), or a class-qualified code (`infra.disk_full`). Never a substring:
/// `network_policy_denied` is not `network`, and `tests_cancelled_early` is not `cancelled`.
fn matches_any(code: &str, list: &[&str]) -> bool {
    let leaf = code.rsplit('.').next().unwrap_or(code);
    list.iter()
        .any(|w| code == *w || leaf == *w || code.starts_with(&format!("{w}.")))
}

/// The signals of one finished card: failed steps by failure code, review findings, repair rounds and owner
/// touches, each costed in minutes (one when the record has no duration). Infrastructure failures are left out.
pub fn signals(card: &crate::corpus::oracle::CardRecord) -> Vec<Signal> {
    let mut out = Vec::new();
    for s in &card.steps {
        let cost = s.minutes.unwrap_or(1.0).max(1.0);
        if let Some(code) = &s.failure {
            if matches_any(code, INFRASTRUCTURE) {
                continue;
            }
            out.push(Signal {
                key: format!("failure:{}.{code}", s.stage),
                cost,
                kit_addressable: !matches_any(code, CODE_DEFECTS),
            });
        }
        if s.findings {
            out.push(Signal {
                key: format!("findings:{}", s.stage),
                cost,
                kit_addressable: true,
            });
        }
        if s.stage == "implement" && s.cycle > 0 {
            out.push(Signal {
                key: "repair_round:implement".into(),
                cost,
                kit_addressable: true,
            });
        }
    }
    for touch in &card.owner_touches {
        out.push(Signal {
            key: format!("owner_touch:{touch}"),
            cost: 5.0,
            kit_addressable: true,
        });
    }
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

    #[test]
    fn failure_codes_match_whole_codes_and_families_never_substrings() {
        for code in [
            "disk_full",
            "infra.disk_full",
            "network",
            "network.dns",
            "lease_expired",
        ] {
            assert!(matches_any(code, INFRASTRUCTURE), "{code}");
        }
        for code in [
            "network_policy_denied",
            "tests_cancelled_early",
            "disk_fullness",
            "env.networking",
        ] {
            assert!(!matches_any(code, INFRASTRUCTURE), "{code}");
        }
        assert!(matches_any("code.panic", CODE_DEFECTS));
        assert!(!matches_any("controller_panic_test_failed", CODE_DEFECTS));
        assert!(!matches_any("internal_link_broken", CODE_DEFECTS));
    }

    #[test]
    fn card_signals_skip_infrastructure_and_mark_code_defects() {
        use crate::corpus::oracle::{CardRecord, Field, StepRecord};
        let step = |id: &str, stage: &str, failure: Option<&str>, cycle: u64, findings: bool| StepRecord {
            id: id.into(),
            stage: stage.into(),
            status: if failure.is_some() { "failed" } else { "succeeded" }.into(),
            findings,
            approved: false,
            failure: failure.map(str::to_string),
            cycle,
            started_us: None,
            minutes: Some(12.0),
        };
        let card = CardRecord {
            card_id: "c".into(),
            run_id: "c".into(),
            project: Field::Known("demo".into()),
            executor: Field::Unknown,
            status: "completed".into(),
            task: String::new(),
            created_us: Field::Unknown,
            closed_us: 1,
            base: Field::Unknown,
            accepted: Field::Unknown,
            changed_files: Vec::new(),
            accepted_diff: Vec::new(),
            checks: Vec::new(),
            steps: vec![
                step("1", "implement", Some("tests_failed"), 0, false),
                step("2", "implement", Some("lease_expired"), 0, false),
                step("3", "test", Some("unclassified"), 0, false),
                step("4", "review", None, 0, true),
                step("5", "implement", None, 1, false),
            ],
            kit: "v1-builtin".into(),
            imported: true,
            owner_touches: vec!["retry".into()],
        };
        let keys: Vec<(String, bool)> = signals(&card).into_iter().map(|s| (s.key, s.kit_addressable)).collect();
        assert_eq!(
            keys,
            [
                ("failure:implement.tests_failed".to_string(), true),
                ("failure:test.unclassified".to_string(), false),
                ("findings:review".to_string(), true),
                ("repair_round:implement".to_string(), true),
                ("owner_touch:retry".to_string(), true),
            ],
            "the expired lease is infrastructure and mines nothing"
        );
    }
}
