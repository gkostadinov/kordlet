//! Splits of the corpus, forward in time (`ARCHITECTURE.md` 7.6, P7-03). This file is a frozen safety surface.
//!
//! Sealed: 10% of cards by hash of the card id, forever, used only by the monthly audit. Gate: the other cards closed
//! in the last 28 days, hidden from the improver. Dev: everything older. The gate is queried at most 8 times per
//! scope per 14-day epoch, and each variant hash is evaluated once per epoch.

use std::collections::{BTreeMap, BTreeSet};

/// A split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    Sealed,
    Gate,
    Dev,
}

const DAY_US: i64 = 86_400_000_000;
/// The gate window.
pub const GATE_DAYS: i64 = 28;
/// The gate's epoch.
pub const EPOCH_DAYS: i64 = 14;
/// Gate queries per scope per epoch.
pub const QUERIES_PER_EPOCH: usize = 8;

/// The split of a card closed at `closed_us`, asked at `now_us`. Sealed never changes; a gate card becomes dev as
/// time moves forward, never the other way.
pub fn assign_split(card_id: &str, closed_us: i64, now_us: i64) -> Split {
    let h = kordlet_types::sha256(card_id.as_bytes());
    if h[0] as u32 * 10 / 256 == 0 {
        return Split::Sealed;
    }
    if now_us - closed_us <= GATE_DAYS * DAY_US {
        Split::Gate
    } else {
        Split::Dev
    }
}

/// The gate epoch of a time.
pub fn epoch_of(now_us: i64) -> i64 {
    now_us.div_euclid(EPOCH_DAYS * DAY_US)
}

/// The gate's query budget.
#[derive(Debug, Default, Clone)]
pub struct GateBudget {
    queries: BTreeMap<(String, i64), usize>,
    evaluated: BTreeSet<(String, i64)>,
}

impl GateBudget {
    /// Takes one gate query for `variant` in `scope` at `now_us`; refused past the epoch's budget or for a variant
    /// already evaluated this epoch.
    pub fn take(&mut self, scope: &str, variant: &str, now_us: i64) -> Result<(), String> {
        let epoch = epoch_of(now_us);
        if self.evaluated.contains(&(variant.to_string(), epoch)) {
            return Err(format!("{variant} was already evaluated in epoch {epoch}"));
        }
        let used = self.queries.entry((scope.to_string(), epoch)).or_insert(0);
        if *used >= QUERIES_PER_EPOCH {
            return Err(format!(
                "{scope} used its {QUERIES_PER_EPOCH} gate queries in epoch {epoch}"
            ));
        }
        *used += 1;
        self.evaluated.insert((variant.to_string(), epoch));
        Ok(())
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

    #[test]
    fn splits_are_stable_forward_in_time_and_about_ten_percent_sealed() {
        let now = 1_900_000_000_000_000;
        let sealed = (0..1000)
            .filter(|n| assign_split(&format!("card-{n}"), now, now) == Split::Sealed)
            .count();
        assert!((60..=140).contains(&sealed), "{sealed}");
        for n in 0..100 {
            let id = format!("card-{n}");
            let a = assign_split(&id, now - 5 * DAY_US, now);
            assert_eq!(a, assign_split(&id, now - 5 * DAY_US, now), "stable under re-runs");
            let later = assign_split(&id, now - 5 * DAY_US, now + 60 * DAY_US);
            match a {
                Split::Sealed => assert_eq!(later, Split::Sealed),
                Split::Gate => assert_eq!(later, Split::Dev, "gate cards age into dev"),
                Split::Dev => panic!("five days old is not dev"),
            }
        }
    }

    #[test]
    fn the_gate_takes_eight_queries_per_scope_per_epoch_and_one_evaluation_per_variant() {
        let mut b = GateBudget::default();
        let now = 1_900_000_000_000_000;
        for n in 0..8 {
            b.take("demo", &format!("v{n}"), now).unwrap();
        }
        assert!(b.take("demo", "v8", now).is_err(), "budget spent");
        assert!(b.take("other", "v8", now).is_ok(), "per scope");
        assert!(
            b.take("other", "v8", now).is_err(),
            "one evaluation per variant per epoch"
        );
        assert!(b.take("demo", "v9", now + EPOCH_DAYS * DAY_US).is_ok(), "a new epoch");
    }
}
