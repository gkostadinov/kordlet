//! Flip and handback at every step boundary (BUILD_PLAN P3-05, `ARCHITECTURE.md` 11.4 and 11.5).
//!
//! Authority moves between controllers through what the v1 database and the journal both hold: the documents, the
//! live leases with their deadlines, each worker's last contact and the idempotency receipts
//! ([`crate::world::World::handed_over`]). A flip imports that state into the Rust controller; a handback mirrors it
//! back for v1. In parity mode both controllers decide alike, so the simulator models either direction as the same
//! move of state into a fresh controller that then starts, and the property is the same: **a flow handed over at
//! any step boundary ends exactly as it ends without the handover**, with every invariant and the journal replay
//! holding. A job running across the move keeps its lease and its one completion is accepted.
//!
//! The database side of both procedures (the mirror built with the SQLite backup API, the manifest check, the swap
//! budget, the read-only original) is tested where it lives, in `kordlet-compat-v1` (`flip::`, `handback::`).
//! Flags whose state v1 cannot hold are the mirror maps' business (`kordlet-compat-v1/src/mirror_map`); these seeds
//! run in parity mode.

use serde_json::{Value, json};

use super::incidents::{
    EngineFlow, card_to_merge, expired_login, full_disk_on_one_node, happy_path, lease_expiry, release_branch_race,
    repair_round, restart_with_running_jobs, with_handovers_at, worker_cancel_is_not_owner_cancel,
};
use kordlet_domain::entities::{card, run};

/// A flow of `seeds::incidents`, made for one seed.
pub type Flow = fn(u64) -> EngineFlow;

/// Every incident and whole-flow seed, by name.
pub const FLOWS: [(&str, Flow); 9] = [
    ("happy_path", |s| happy_path(s).0),
    ("repair_round", |s| repair_round(s).0),
    ("lease_expiry", |s| lease_expiry(s).0),
    ("card_to_merge", |s| card_to_merge(s).0),
    ("worker_cancel_is_not_owner_cancel", |s| {
        worker_cancel_is_not_owner_cancel(s).flow
    }),
    ("expired_login", |s| expired_login(s).flow),
    ("full_disk_on_one_node", |s| full_disk_on_one_node(s).flow),
    ("restart_with_running_jobs", |s| restart_with_running_jobs(s).flow),
    ("release_branch_race", |s| release_branch_race(s).0),
];

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// How a flow ended, in terms that do not depend on generated ids: every run's request, status, summary and
/// verified commit, the stage, status, attempt and result of each of its steps, and every card's title, where the
/// title came from (AUTO-TITLE-01: a card field v1 keeps for the Rust controller) and lane, each list sorted.
pub fn outcome(flow: &EngineFlow) -> Value {
    let world = flow.sim.world();
    let mut runs: Vec<Value> = world
        .docs_of(&run::KIND)
        .map(|d| {
            let steps: Vec<Value> = flow
                .steps(&d.id)
                .iter()
                .map(|s| {
                    json!([
                        text(s, "stage"),
                        text(s, "status"),
                        s.get("attempt"),
                        s.get("result").and_then(|r| r.get("ok")),
                        s.get("result").and_then(|r| r.get("summary"))
                    ])
                })
                .collect();
            json!({"idea": text(&d.doc, "idea"), "status": text(&d.doc, "status"), "summary": text(&d.doc, "summary"),
                "verified_commit": text(&d.doc, "verified_commit"), "steps": steps})
        })
        .collect();
    runs.sort_by_key(Value::to_string);
    let mut cards: Vec<Value> = world
        .docs_of(&card::KIND)
        .map(|d| {
            json!({"title": text(&d.doc, "title"), "title_source": text(&d.doc, "title_source"),
                "lane": text(&d.doc, "lane")})
        })
        .collect();
    cards.sort_by_key(Value::to_string);
    json!({"runs": runs, "cards": cards})
}

/// Runs `flow` for `seed` once without a handover and once with authority handed over before each submission in
/// `at`; answers both outcomes and the handed-over flow, whose invariants and replay were checked.
pub fn compare(flow: Flow, seed: u64, at: &[usize]) -> (Value, Value, EngineFlow) {
    let plain = flow(seed);
    let moved = with_handovers_at(at, || flow(seed));
    moved.check_all();
    (outcome(&plain), outcome(&moved), moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: u64 = 7;

    /// The boundaries tried: every one of the first [`EVERY_UNTIL`], where a flow does its work, then every seventh
    /// through the idle clock passes at its end.
    const EVERY_UNTIL: usize = 60;

    fn boundary(k: usize) -> bool {
        k < EVERY_UNTIL || k.is_multiple_of(7)
    }

    #[test]
    fn every_flow_ends_the_same_after_a_flip_or_handback_at_any_step_boundary() {
        for (name, flow) in FLOWS {
            let plain = flow(SEED);
            let want = outcome(&plain);
            assert!(plain.submissions > 0, "{name} submits nothing");
            for k in (0..plain.submissions).filter(|&k| boundary(k)) {
                let (_, got, moved) = compare(flow, SEED, &[k]);
                assert_eq!(moved.handovers, 1, "{name}: no handover before submission {k}");
                assert_eq!(got, want, "{name}: handed over before submission {k}");
            }
        }
    }

    #[test]
    fn a_flip_then_a_handback_later_in_the_same_flow_ends_the_same() {
        for (name, flow) in FLOWS {
            let n = flow(SEED).submissions;
            for k in (0..n).step_by(5) {
                let back = k + 1 + (k * 7 + 3) % (n - k).max(1);
                let (want, got, moved) = compare(flow, SEED, &[k, back]);
                assert_eq!(
                    moved.handovers,
                    if back < n { 2 } else { 1 },
                    "{name} at {k} and {back}"
                );
                assert_eq!(got, want, "{name}: flipped before {k}, handed back before {back}");
            }
        }
    }

    #[test]
    fn a_job_running_across_the_move_keeps_its_lease_and_completes_once() {
        let mut across = 0;
        for (name, flow) in FLOWS {
            let n = flow(SEED).submissions;
            for k in (0..n).filter(|&k| boundary(k)) {
                let (want, got, moved) = compare(flow, SEED, &[k]);
                if moved.leases_at_handover.first().is_some_and(|&live| live > 0) {
                    across += 1;
                    assert_eq!(got, want, "{name}: a job ran across the handover before submission {k}");
                    // One completion per step: no step finished twice, none was lost.
                    for r in moved.sim.world().docs_of(&run::KIND) {
                        let mut seen = std::collections::BTreeSet::new();
                        for s in moved.steps(&r.id) {
                            if text(&s, "status") == "succeeded" {
                                assert!(seen.insert(text(&s, "id")), "{name}: step completed twice");
                            }
                        }
                    }
                }
            }
        }
        assert!(across > 0, "no handover fell while a job was running");
    }

    #[test]
    fn many_seeds_survive_a_handover_halfway() {
        for seed in 1..=8 {
            for (name, flow) in FLOWS {
                let n = flow(seed).submissions;
                let (want, got, _) = compare(flow, seed, &[n / 2]);
                assert_eq!(got, want, "{name} seed {seed}");
            }
        }
    }
}
