//! Events of the `memory` family (P6-01).
//!
//! Kind: `memory.episodes_skipped`, version 1, on the stream `memory:episodes`: the controller's episode writer could
//! not write a batch of the journal into `memory.db` after repeated attempts and moved past it, so the episodes of
//! those events are missing; the event says which sequences and why. Memory is v2's own; no event of this family is
//! v1-visible, and none changes a document.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `memory` payload.
pub const MEMORY_VER: u32 = 1;

/// The stream of the episode writer's events.
pub const EPISODES_STREAM: &str = "memory:episodes";

/// A batch of the journal the episode writer moved past without its episodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodesSkipped {
    /// The first and the last journal sequence of the batch.
    pub from: i64,
    pub to: i64,
    /// Why it could not be written (the last error), bounded.
    pub reason: String,
}

/// Events of the `memory` family.
#[derive(Debug, Clone, PartialEq)]
pub enum MemoryEvent {
    EpisodesSkipped(EpisodesSkipped),
}

const KINDS: &[(&str, u32)] = &[("memory.episodes_skipped", MEMORY_VER)];

impl EventFamily for MemoryEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            MemoryEvent::EpisodesSkipped(_) => KINDS[0].0,
        }
    }

    fn ver(&self) -> u32 {
        MEMORY_VER
    }

    fn payload(&self) -> Value {
        match self {
            MemoryEvent::EpisodesSkipped(p) => serde_json::to_value(p).unwrap_or(Value::Null),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        match kind {
            "memory.episodes_skipped" => EpisodesSkipped::deserialize(payload)
                .map(MemoryEvent::EpisodesSkipped)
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
    fn a_skipped_batch_round_trips_and_is_not_v1_visible() {
        let e = MemoryEvent::EpisodesSkipped(EpisodesSkipped {
            from: 10,
            to: 42,
            reason: "disk I/O error".into(),
        });
        assert_eq!(MemoryEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
        assert!(!e.v1_visible());
    }
}
