//! Canary assignment (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! A variant serves 20% of live cards in its scope, chosen by hash of the card id, and a card keeps the kit it started
//! with: the assignment is made once, at the card's first step, and recorded.

use std::collections::BTreeMap;

/// The canary's share, in percent.
pub const CANARY_PCT: u32 = 20;

/// Which kit a new card of `scope` gets: the candidate for 20% of cards by hash, the champion otherwise.
pub fn assign(card_id: &str, scope: &str, champion: &str, candidate: Option<&str>) -> String {
    let Some(candidate) = candidate else {
        return champion.to_string();
    };
    let h = kordlet_types::sha256(format!("{scope}:{card_id}").as_bytes());
    let bucket = u32::from(u16::from_be_bytes([h[0], h[1]])) % 100;
    if bucket < CANARY_PCT {
        candidate.to_string()
    } else {
        champion.to_string()
    }
}

/// The kits cards started with; a card never switches mid-flight.
#[derive(Debug, Default, Clone)]
pub struct Assignments(BTreeMap<String, String>);

impl Assignments {
    /// The card's kit: the one recorded at its start, or a new assignment recorded now.
    pub fn kit_for(&mut self, card_id: &str, scope: &str, champion: &str, candidate: Option<&str>) -> String {
        self.0
            .entry(card_id.to_string())
            .or_insert_with(|| assign(card_id, scope, champion, candidate))
            .clone()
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
    fn about_a_fifth_of_cards_take_the_canary_and_a_card_never_switches() {
        let canary = (0..1000)
            .filter(|n| assign(&format!("card-{n}"), "demo", "champ", Some("cand")) == "cand")
            .count();
        assert!((140..=260).contains(&canary), "{canary}");
        let mut a = Assignments::default();
        let first = a.kit_for("card-7", "demo", "champ", Some("cand"));
        // The candidate is promoted mid-flight; the card keeps what it started with.
        assert_eq!(a.kit_for("card-7", "demo", "cand", None), first);
        assert_eq!(assign("x", "demo", "champ", None), "champ");
    }
}
