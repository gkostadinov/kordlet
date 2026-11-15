//! Events of the `kit` family: champion pointers of kit scopes (`ARCHITECTURE.md` 7.2, 7.8, P7-01).
//!
//! One kind, version 1, on the stream `kit:<scope key>`: `kit.champion_set` (the scope's champion variant moved:
//! promoted by the gate, rolled back by a monitor, the sealed audit or the owner). A move may carry its `cause` in
//! plain words ("first-pass test failures rose above the champion's 20% after 9 cards"), which the Learning view
//! shows; a payload without one decodes as `None`. The variants themselves live in the content store, addressed by
//! their hash; only the pointer is journaled. Not v1-visible.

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

/// Events of the `kit` family.
#[derive(Debug, Clone, PartialEq)]
pub enum KitEvent {
    ChampionSet(ChampionSet),
}

const KINDS: &[(&str, u32)] = &[("kit.champion_set", KIT_VER)];

impl EventFamily for KitEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            KitEvent::ChampionSet(_) => KINDS[0].0,
        }
    }

    fn ver(&self) -> u32 {
        KIT_VER
    }

    fn payload(&self) -> Value {
        match self {
            KitEvent::ChampionSet(p) => serde_json::to_value(p).unwrap_or(Value::Null),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        match kind {
            "kit.champion_set" => ChampionSet::deserialize(payload)
                .map(KitEvent::ChampionSet)
                .map_err(|e| DecodeError::BadPayload {
                    kind: kind.to_string(),
                    reason: e.to_string(),
                }),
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
}
