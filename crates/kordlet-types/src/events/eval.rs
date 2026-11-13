//! Events of the `eval` family (`ARCHITECTURE.md` 7.4, 7.8, P7-02).
//!
//! One kind so far, version 1, on the stream `eval:mode:<scope>`: `eval.mode_set` (a scope's learning mode moved:
//! `off`, `observe`, `shadow`, `auto`). Not v1-visible.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `eval` payload.
pub const EVAL_VER: u32 = 1;

/// A scope's learning mode moved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeSet {
    pub scope: String,
    pub mode: String,
    pub previous: String,
    /// The custody isolation fact the change was decided under (`isolated`, `shared_user`).
    pub custody: String,
    pub by: String,
    pub at_us: i64,
}

/// Events of the `eval` family.
#[derive(Debug, Clone, PartialEq)]
pub enum EvalEvent {
    ModeSet(ModeSet),
}

const KINDS: &[(&str, u32)] = &[("eval.mode_set", EVAL_VER)];

impl EventFamily for EvalEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            EvalEvent::ModeSet(_) => KINDS[0].0,
        }
    }

    fn ver(&self) -> u32 {
        EVAL_VER
    }

    fn payload(&self) -> Value {
        match self {
            EvalEvent::ModeSet(p) => serde_json::to_value(p).unwrap_or(Value::Null),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        match kind {
            "eval.mode_set" => {
                ModeSet::deserialize(payload)
                    .map(EvalEvent::ModeSet)
                    .map_err(|e| DecodeError::BadPayload {
                        kind: kind.to_string(),
                        reason: e.to_string(),
                    })
            }
            _ => Err(DecodeError::UnknownKind(kind.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_events_round_trip_and_are_not_v1_visible() {
        let e = EvalEvent::ModeSet(ModeSet {
            scope: "project:demo".into(),
            mode: "observe".into(),
            previous: "off".into(),
            custody: "shared_user".into(),
            by: "owner".into(),
            at_us: 1,
        });
        assert_eq!(EvalEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
        assert!(!e.v1_visible());
    }
}
