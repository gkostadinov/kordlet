//! Events of the `hub` family: what the read-only indexer of the hub share saw (`BUILD_PLAN` P9-02, stage H0).
//!
//! Kinds, version 1, on `hub:share`: `hub.indexed` (a summary of a pass, journaled when it differs from the last
//! one) and `hub.unavailable` / `hub.available` (the share stopped or started answering; retries are spaced out by
//! the indexer). The snapshot itself is served from memory; the journal keeps only what changed. None is
//! v1-visible.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `hub` payload.
pub const HUB_VER: u32 = 1;

/// The summary of one indexing pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexSummary {
    pub agents: u32,
    pub present: u32,
    pub tasks: u32,
    pub active_tasks: u32,
    pub locks: u32,
    pub stale_locks: u32,
    pub leftover_mutations: u32,
    pub old_registrations: u32,
    pub unreadable: u32,
    pub at_us: i64,
}

impl IndexSummary {
    /// Whether two summaries say the same apart from when they were taken.
    pub fn same_counts(&self, other: &IndexSummary) -> bool {
        IndexSummary {
            at_us: 0,
            ..self.clone()
        } == IndexSummary {
            at_us: 0,
            ..other.clone()
        }
    }
}

/// Events of the `hub` family.
#[derive(Debug, Clone, PartialEq)]
pub enum HubEvent {
    Indexed(Box<IndexSummary>),
    Unavailable {
        reason: String,
        failures: u32,
        next_at_us: i64,
    },
    Available {
        at_us: i64,
    },
}

const KINDS: &[(&str, u32)] = &[
    ("hub.indexed", HUB_VER),
    ("hub.unavailable", HUB_VER),
    ("hub.available", HUB_VER),
];

impl EventFamily for HubEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        let i = match self {
            HubEvent::Indexed(_) => 0,
            HubEvent::Unavailable { .. } => 1,
            HubEvent::Available { .. } => 2,
        };
        KINDS[i].0
    }

    fn ver(&self) -> u32 {
        HUB_VER
    }

    fn payload(&self) -> Value {
        use serde_json::json;
        match self {
            HubEvent::Indexed(s) => serde_json::to_value(s).unwrap_or(Value::Null),
            HubEvent::Unavailable {
                reason,
                failures,
                next_at_us,
            } => json!({"reason": reason, "failures": failures, "next_at_us": next_at_us}),
            HubEvent::Available { at_us } => json!({"at_us": at_us}),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        let bad = |reason: String| DecodeError::BadPayload {
            kind: kind.to_string(),
            reason,
        };
        let n = |k: &str| payload.get(k).and_then(Value::as_i64).unwrap_or(0);
        Ok(match kind {
            "hub.indexed" => HubEvent::Indexed(Box::new(
                IndexSummary::deserialize(payload).map_err(|e| bad(e.to_string()))?,
            )),
            "hub.unavailable" => HubEvent::Unavailable {
                reason: payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad("missing reason".into()))?
                    .to_string(),
                failures: u32::try_from(n("failures")).unwrap_or(0),
                next_at_us: n("next_at_us"),
            },
            "hub.available" => HubEvent::Available { at_us: n("at_us") },
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_events_round_trip_and_are_not_v1_visible() {
        let summary = IndexSummary {
            agents: 3,
            present: 1,
            tasks: 4,
            active_tasks: 1,
            locks: 2,
            stale_locks: 1,
            leftover_mutations: 5,
            old_registrations: 2,
            unreadable: 1,
            at_us: 7,
        };
        assert!(summary.same_counts(&IndexSummary {
            at_us: 9,
            ..summary.clone()
        }));
        for e in [
            HubEvent::Indexed(Box::new(summary)),
            HubEvent::Unavailable {
                reason: "the share did not answer".into(),
                failures: 2,
                next_at_us: 99,
            },
            HubEvent::Available { at_us: 100 },
        ] {
            assert_eq!(HubEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
            assert!(!e.v1_visible());
        }
    }
}
