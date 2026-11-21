//! Events of the `landing` family: the landing train's entries (`ARCHITECTURE.md` 4.7). Flag `LandingTrain`.
//!
//! Kinds: `landing.enqueued`, `landing.advanced`. Every payload is version 1. The entry itself
//! (`kordlet_domain::landing::LandingEntry`) is a frozen domain type, so the payloads carry it as its JSON; the domain
//! decodes it. Neither kind is v1-visible: the v1 facade sees an entry through the mirror map (a verified run with a
//! queued merge job).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::TsUs;
use crate::event::{DecodeError, EventFamily};

/// The version of every `landing` payload.
pub const LANDING_VER: u32 = 1;

/// A verified card joined its target's train.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingEnqueued {
    /// The entry as `kordlet_domain::landing::LandingEntry` serialises it.
    pub entry: Value,
    /// Queue order: the train admits entries by this instant, then by id.
    pub queued_at: TsUs,
    /// The ref on the target's remote that holds the verified delta (the card's branch), when it is not the target.
    #[serde(default)]
    pub delta_ref: Option<String>,
    /// The controller-side form of the train (P4-05): the v1 merge step the entry holds until it may enter its
    /// target's critical section. Absent for an entry the landing service integrates and pushes itself, and left out
    /// of the payload then, so such an entry's payload is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_step_id: Option<String>,
    /// The run of that merge step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// An entry advanced by one observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingAdvanced {
    pub entry_id: String,
    /// The observation as `kordlet_domain::landing::LandingObservation` serialises it.
    pub observation: Value,
    /// The entry after it.
    pub entry: Value,
    /// What the service must do next, as `kordlet_domain::landing::LandingAction`s serialise.
    pub actions: Value,
}

/// Events of the `landing` family.
#[derive(Debug, Clone, PartialEq)]
pub enum LandingEvent {
    Enqueued(LandingEnqueued),
    Advanced(LandingAdvanced),
}

const KINDS: &[(&str, u32)] = &[("landing.enqueued", LANDING_VER), ("landing.advanced", LANDING_VER)];

impl EventFamily for LandingEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            LandingEvent::Enqueued(_) => KINDS[0].0,
            LandingEvent::Advanced(_) => KINDS[1].0,
        }
    }

    fn ver(&self) -> u32 {
        LANDING_VER
    }

    fn payload(&self) -> Value {
        let v = match self {
            LandingEvent::Enqueued(p) => serde_json::to_value(p),
            LandingEvent::Advanced(p) => serde_json::to_value(p),
        };
        v.unwrap_or(Value::Null)
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        fn parse<T: serde::de::DeserializeOwned>(kind: &str, payload: &Value) -> Result<T, DecodeError> {
            T::deserialize(payload).map_err(|e| DecodeError::BadPayload {
                kind: kind.to_string(),
                reason: e.to_string(),
            })
        }
        Ok(match kind {
            "landing.enqueued" => LandingEvent::Enqueued(parse(kind, payload)?),
            "landing.advanced" => LandingEvent::Advanced(parse(kind, payload)?),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn landing_events_round_trip_and_are_not_v1_visible() {
        let events = [
            LandingEvent::Enqueued(LandingEnqueued {
                entry: json!({"id": "land-1", "state": "queued"}),
                queued_at: TsUs(5),
                delta_ref: Some("refs/heads/kordlet/card-1".into()),
                merge_step_id: None,
                run_id: None,
            }),
            LandingEvent::Enqueued(LandingEnqueued {
                entry: json!({"id": "land-2", "state": "queued"}),
                queued_at: TsUs(6),
                delta_ref: None,
                merge_step_id: Some("job-merge".into()),
                run_id: Some("run-1".into()),
            }),
            LandingEvent::Advanced(LandingAdvanced {
                entry_id: "land-1".into(),
                observation: json!({"kind": "tests_passed"}),
                entry: json!({"id": "land-1", "state": "ready"}),
                actions: json!([{"action": "observe"}]),
            }),
        ];
        for event in events {
            let back = LandingEvent::decode(event.kind(), event.ver(), &event.payload()).expect("decodes");
            assert_eq!(back, event);
            assert!(!event.v1_visible());
        }
    }
}
