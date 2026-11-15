//! Events of the `kit` family: champion pointers of kit scopes (`ARCHITECTURE.md` 7.2, 7.8, P7-01, P7-07).
//!
//! Version 1 kinds, on the stream `kit:<scope key>`:
//!
//! - `kit.champion_set`: the scope's champion variant moved (promoted by the gate, rolled back by a monitor, the
//!   sealed audit or the owner). A move may carry its `cause` in plain words ("first-pass test failures rose above
//!   the champion's 20% after 9 cards"), which the Learning view shows; a payload without one decodes as `None`.
//! - `kit.canary_set`: the scope's rollout moved: a promoted candidate serves `pct` percent of new cards, chosen by
//!   hash of the card id (`canary`), then every new card (`probation`), then is done (`settled`). The controller
//!   resolves each card's kit from it as of the card's start, with the same function the eval plane uses.
//! - `kit.promotions_set`: the scope's promotions were paused (the sealed audit failed; `needs_you` says so in plain
//!   words, and the owner's inbox shows it) or resumed by the owner.
//!
//! The variants themselves live in the content store, addressed by their hash; only the pointers are journaled. Not
//! v1-visible.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `kit` payload.
pub const KIT_VER: u32 = 1;

/// A scope's champion moved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChampionSet {
    /// `global`, `executor:<family>`, `project:<id>` or `project:<id>/executor:<family>`.
    pub scope: String,
    /// The variant hash (64 lower hex), or `None` to fall back to the less specific layers.
    pub variant: Option<String>,
    /// The champion before, if any.
    pub previous: Option<String>,
    /// `promoted`, `rolled_back`, `owner`.
    pub reason: String,
    /// When it took effect, microseconds.
    pub at_us: i64,
    /// Why, in plain words, when the mover said (a rollback always does).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// A scope's rollout moved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanarySet {
    pub scope: String,
    /// The promoted variant on its way to champion.
    pub candidate: String,
    /// The champion before the promotion, which cards outside the slice keep during the canary (`None`: the less
    /// specific layers).
    pub baseline: Option<String>,
    /// `canary`, `probation` or `settled`.
    pub phase: String,
    /// The canary slice, in percent of new cards.
    pub pct: u32,
    pub at_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// A scope's promotions were paused or resumed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionsSet {
    pub scope: String,
    pub paused: bool,
    /// Why, in plain words, when paused: the needs-you item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_you: Option<String>,
    pub by: String,
    pub at_us: i64,
}

/// Events of the `kit` family.
#[derive(Debug, Clone, PartialEq)]
pub enum KitEvent {
    ChampionSet(ChampionSet),
    CanarySet(CanarySet),
    PromotionsSet(PromotionsSet),
}

const KINDS: &[(&str, u32)] = &[
    ("kit.champion_set", KIT_VER),
    ("kit.canary_set", KIT_VER),
    ("kit.promotions_set", KIT_VER),
];

fn bad(kind: &str, e: serde_json::Error) -> DecodeError {
    DecodeError::BadPayload {
        kind: kind.to_string(),
        reason: e.to_string(),
    }
}

impl EventFamily for KitEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            KitEvent::ChampionSet(_) => KINDS[0].0,
            KitEvent::CanarySet(_) => KINDS[1].0,
            KitEvent::PromotionsSet(_) => KINDS[2].0,
        }
    }

    fn ver(&self) -> u32 {
        KIT_VER
    }

    fn payload(&self) -> Value {
        match self {
            KitEvent::ChampionSet(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            KitEvent::CanarySet(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            KitEvent::PromotionsSet(p) => serde_json::to_value(p).unwrap_or(Value::Null),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        match kind {
            "kit.champion_set" => ChampionSet::deserialize(payload)
                .map(KitEvent::ChampionSet)
                .map_err(|e| bad(kind, e)),
            "kit.canary_set" => CanarySet::deserialize(payload)
                .map(KitEvent::CanarySet)
                .map_err(|e| bad(kind, e)),
            "kit.promotions_set" => PromotionsSet::deserialize(payload)
                .map(KitEvent::PromotionsSet)
                .map_err(|e| bad(kind, e)),
            _ => Err(DecodeError::UnknownKind(kind.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kit_events_round_trip_and_are_not_v1_visible() {
        let e = KitEvent::ChampionSet(ChampionSet {
            scope: "project:demo".into(),
            variant: Some("a".repeat(64)),
            previous: None,
            reason: "promoted".into(),
            at_us: 1,
            cause: None,
        });
        assert_eq!(KitEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
        assert!(!e.v1_visible());
        assert!(e.payload().get("cause").is_none(), "an absent cause is not written");
        let back = KitEvent::ChampionSet(ChampionSet {
            scope: "project:demo".into(),
            variant: None,
            previous: Some("a".repeat(64)),
            reason: "rolled_back".into(),
            at_us: 2,
            cause: Some("first-pass test failures rose after 9 cards".into()),
        });
        assert_eq!(
            KitEvent::decode(back.kind(), back.ver(), &back.payload()).unwrap(),
            back
        );
    }

    #[test]
    fn canary_and_promotion_events_round_trip_and_are_not_v1_visible() {
        let c = KitEvent::CanarySet(CanarySet {
            scope: "project:demo".into(),
            candidate: "b".repeat(64),
            baseline: Some("a".repeat(64)),
            phase: "canary".into(),
            pct: 20,
            at_us: 3,
            cause: None,
        });
        assert_eq!(c.kind(), "kit.canary_set");
        assert_eq!(KitEvent::decode(c.kind(), c.ver(), &c.payload()).unwrap(), c);
        assert!(!c.v1_visible());
        let p = KitEvent::PromotionsSet(PromotionsSet {
            scope: "project:demo".into(),
            paused: true,
            needs_you: Some("The monthly sealed audit found kit bbbbbbbb worse.".into()),
            by: "eval".into(),
            at_us: 4,
        });
        assert_eq!(p.kind(), "kit.promotions_set");
        assert_eq!(KitEvent::decode(p.kind(), p.ver(), &p.payload()).unwrap(), p);
        assert!(KitEvent::decode("kit.canary_set", 1, &serde_json::json!({"scope": 1})).is_err());
    }
}
