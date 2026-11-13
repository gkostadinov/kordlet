//! The score of a (step, node) placement and the stable tie-break (`ARCHITECTURE.md` 4.3).
//!
//! Higher is better: a warm worktree or live session of the card, prompt-cache affinity (the card's last node),
//! minus node pressure and concentration. Weights are policy (`Weights`), tuned by the improvement loop. Ties break
//! on a stable hash of (step id, node id), never on name order (v1 ordered by name, `routing.py:136`).

use serde_json::Value;

/// The policy weights of the score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Weights {
    pub warm_worktree: f64,
    pub cache_affinity: f64,
    pub pressure: f64,
    pub concentration: f64,
}

impl Default for Weights {
    fn default() -> Weights {
        Weights {
            warm_worktree: 3.0,
            cache_affinity: 1.0,
            pressure: 2.0,
            concentration: 1.0,
        }
    }
}

/// What the score reads about a node beyond its document.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NodeLoad {
    /// Steps running on it now.
    pub running: usize,
    /// Its slots of every class but interactive.
    pub slots: usize,
    /// Memory pressure, 0 to 1, from its gauges.
    pub pressure: f64,
    /// It has not confirmed the end of an expired attempt on the card's worktree: warm affinity does not count.
    pub unconfirmed_worktree: bool,
}

fn has(list: Option<&Value>, item: &str) -> bool {
    list.and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(item)))
}

/// The score of placing a step of `card_id` on `node` (its v1 document).
pub fn score(card_id: &str, node: &Value, load: NodeLoad, weights: &Weights) -> f64 {
    let warm = !load.unconfirmed_worktree && !card_id.is_empty() && has(node.get("warm_worktrees"), card_id);
    let cached = !card_id.is_empty() && has(node.get("recent_cards"), card_id);
    let concentration = if load.slots == 0 {
        1.0
    } else {
        load.running as f64 / load.slots as f64
    };
    f64::from(u8::from(warm)) * weights.warm_worktree + f64::from(u8::from(cached)) * weights.cache_affinity
        - load.pressure.clamp(0.0, 1.0) * weights.pressure
        - concentration * weights.concentration
}

/// A stable hash of (step, node): FNV-1a 64, the same on every machine and release.
pub fn stable_hash(step_id: &str, node_id: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in step_id.bytes().chain([0u8]).chain(node_id.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn warmth_and_cache_raise_the_score_and_pressure_and_crowding_lower_it() {
        let w = Weights::default();
        let idle = NodeLoad {
            running: 0,
            slots: 4,
            ..NodeLoad::default()
        };
        let warm = json!({"warm_worktrees": ["card-1"], "recent_cards": ["card-1"]});
        let cold = json!({});
        assert!(score("card-1", &warm, idle, &w) > score("card-1", &cold, idle, &w));
        let unconfirmed = NodeLoad {
            unconfirmed_worktree: true,
            ..idle
        };
        assert!(
            score("card-1", &warm, unconfirmed, &w) < score("card-1", &warm, idle, &w),
            "warmth does not count on a node that has not confirmed the end of an expired attempt"
        );
        let busy = NodeLoad {
            running: 3,
            pressure: 0.9,
            ..idle
        };
        assert!(score("card-1", &cold, busy, &w) < score("card-1", &cold, idle, &w));
    }

    #[test]
    fn the_tie_break_is_stable_and_not_name_order() {
        assert_eq!(stable_hash("s1", "a"), stable_hash("s1", "a"));
        assert_ne!(stable_hash("s1", "a"), stable_hash("s1", "b"));
        assert_ne!(
            stable_hash("s1a", ""),
            stable_hash("s1", "a"),
            "the separator keeps the pair apart"
        );
        // Known value: FNV-1a 64 is fixed by its constants.
        assert_eq!(stable_hash("", ""), 0xaf63_bd4c_8601_b7df);
    }
}
