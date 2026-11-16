//! Events of the `hub` family: what the read-only indexer of the hub share saw (`BUILD_PLAN` P9-02, stage H0).
//!
//! Kinds, version 1, on `hub:share`: `hub.indexed` (a summary of a pass, journaled when it differs from the last
//! one) and `hub.unavailable` / `hub.available` (the share stopped or started answering; retries are spaced out by
//! the indexer). The snapshot itself is served from memory; the journal keeps only what changed.
//!
//! Once the controller is the hub's authority (stage H4, `BUILD_PLAN` P9-03): `hub.record` puts one hub-v1 record
//! (or releases a lock) on `hub:<kind>/<key>`, with the Kordlet lease a lock holds; `hub.applied` on
//! `hub:authority` counts the authority's revision, one per verb or import; `hub.channel` on `hub:channel` keeps
//! the share's `AGENTS.md` and `machines.json` so the verbs answer while the share is down; `hub.adoption_closed`
//! on `hub:authority` ends the cutover's adoption window (what the records held when it closed); after it the share's
//! exclusive state is never adopted again, until the owner's `hub.adoption_reopened` (a rollback to H3) opens it
//! again. None is v1-visible.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::hub::HubRecordChange;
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

/// What the records held when the cutover's adoption window closed, and what the last adoption scan left out.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdoptionCounts {
    pub tasks: u32,
    /// Active or blocked.
    pub active_tasks: u32,
    pub claims: u32,
    pub locks: u32,
    pub registrations: u32,
    /// Exclusive state on the share the records do not hold.
    pub conflicts: u32,
    pub unreadable: u32,
}

/// The Kordlet resource lease a hub lock holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubLease {
    pub resource: String,
    pub lease_id: String,
    pub fence: u64,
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
    Record {
        change: Box<HubRecordChange>,
        lease: Option<HubLease>,
    },
    Applied {
        rev: u64,
        verb: String,
        machine: String,
    },
    Channel {
        agents_md: Option<String>,
        machines: Option<Value>,
    },
    AdoptionClosed(Box<AdoptionCounts>),
    AdoptionReopened {
        reason: String,
    },
}

const KINDS: &[(&str, u32)] = &[
    ("hub.indexed", HUB_VER),
    ("hub.unavailable", HUB_VER),
    ("hub.available", HUB_VER),
    ("hub.record", HUB_VER),
    ("hub.applied", HUB_VER),
    ("hub.channel", HUB_VER),
    ("hub.adoption_closed", HUB_VER),
    ("hub.adoption_reopened", HUB_VER),
];

impl EventFamily for HubEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        let i = match self {
            HubEvent::Indexed(_) => 0,
            HubEvent::Unavailable { .. } => 1,
            HubEvent::Available { .. } => 2,
            HubEvent::Record { .. } => 3,
            HubEvent::Applied { .. } => 4,
            HubEvent::Channel { .. } => 5,
            HubEvent::AdoptionClosed(_) => 6,
            HubEvent::AdoptionReopened { .. } => 7,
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
            HubEvent::Record { change, lease } => json!({"change": change, "lease": lease}),
            HubEvent::Applied { rev, verb, machine } => json!({"rev": rev, "verb": verb, "machine": machine}),
            HubEvent::Channel { agents_md, machines } => json!({"agents_md": agents_md, "machines": machines}),
            HubEvent::AdoptionClosed(c) => serde_json::to_value(c).unwrap_or(Value::Null),
            HubEvent::AdoptionReopened { reason } => json!({"reason": reason}),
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
            "hub.record" => HubEvent::Record {
                change: Box::new(
                    HubRecordChange::deserialize(payload.get("change").unwrap_or(&Value::Null))
                        .map_err(|e| bad(e.to_string()))?,
                ),
                lease: match payload.get("lease") {
                    None | Some(Value::Null) => None,
                    Some(l) => Some(HubLease::deserialize(l).map_err(|e| bad(e.to_string()))?),
                },
            },
            "hub.applied" => HubEvent::Applied {
                rev: u64::try_from(n("rev")).unwrap_or(0),
                verb: payload
                    .get("verb")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                machine: payload
                    .get("machine")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            },
            "hub.channel" => HubEvent::Channel {
                agents_md: payload.get("agents_md").and_then(Value::as_str).map(str::to_string),
                machines: payload.get("machines").filter(|v| !v.is_null()).cloned(),
            },
            "hub.adoption_closed" => HubEvent::AdoptionClosed(Box::new(
                AdoptionCounts::deserialize(payload).map_err(|e| bad(e.to_string()))?,
            )),
            "hub.adoption_reopened" => HubEvent::AdoptionReopened {
                reason: payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad("missing reason".into()))?
                    .to_string(),
            },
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
            HubEvent::Record {
                change: Box::new(HubRecordChange::Unlock {
                    resource: "demo:main".into(),
                }),
                lease: Some(HubLease {
                    resource: "hub.x".into(),
                    lease_id: "lease-1".into(),
                    fence: 2,
                }),
            },
            HubEvent::Applied {
                rev: 3,
                verb: "claim".into(),
                machine: "m1".into(),
            },
            HubEvent::Channel {
                agents_md: Some("# protocol".into()),
                machines: Some(serde_json::json!({"m1": {"hostname": "h"}})),
            },
            HubEvent::AdoptionClosed(Box::new(AdoptionCounts {
                tasks: 5,
                active_tasks: 2,
                claims: 2,
                locks: 3,
                registrations: 7,
                conflicts: 1,
                unreadable: 4,
            })),
            HubEvent::AdoptionReopened {
                reason: "rollback to H3".into(),
            },
        ] {
            assert_eq!(HubEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
            assert!(!e.v1_visible());
        }
    }
}
