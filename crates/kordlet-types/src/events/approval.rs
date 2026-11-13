//! Events of the `approval` family: approvals and standing grants (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety
//! surface (F1).
//!
//! Kinds, version 1. On `approval:<id>`: `approval.opened` (v1 already owns `approval.requested`), `approval.decided`, `approval.superseded`,
//! `approval.expired`, `approval.consumed`. On `grant:<id>`: `grant.created`, `grant.used`, `grant.revoked`. None is
//! v1-visible.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `approval` payload.
pub const APPROVAL_VER: u32 = 1;

/// An approval as requested.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequested {
    pub id: String,
    /// `effect`, `enrollment`, `lease_release`, ...
    pub kind: String,
    /// `T0` to `T3`; T4 is never an approval.
    pub tier: String,
    /// What it is about: `run:<id>/step:<id>`, a target URI.
    pub subject: String,
    /// The canonical JSON of effect type, target URIs, parameters, artifact hashes, preconditions and the run.
    pub payload: Value,
    pub payload_sha256: String,
    pub preview: String,
    pub targets: Vec<String>,
    pub blast_radius: String,
    pub requested_by: String,
    pub expires_at_us: i64,
}

/// The owner's decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalDecided {
    pub id: String,
    pub accepted: bool,
    /// `web`, `mobile` or `cli`.
    pub channel: String,
    pub by: String,
    /// For T3: the assertion was verified against the challenge derived from the payload hash.
    pub assertion: bool,
    pub at_us: i64,
}

/// A grant as created.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrantCreated {
    pub id: String,
    /// Never above T2.
    pub tier_ceiling: String,
    pub effect_types: Vec<String>,
    pub targets: Vec<String>,
    /// Parameter name to the exact value it must have.
    pub constraints: serde_json::Map<String, Value>,
    pub invariants: Vec<String>,
    /// At most this many uses per window.
    pub rate: u32,
    pub window_s: i64,
    pub expires_at_us: i64,
    pub by: String,
}

/// Events of the `approval` family.
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalEvent {
    Requested(Box<ApprovalRequested>),
    Decided(ApprovalDecided),
    Superseded {
        id: String,
        by_id: String,
    },
    Expired {
        id: String,
    },
    Consumed {
        id: String,
        nonce: String,
        at_us: i64,
    },
    GrantCreated(Box<GrantCreated>),
    GrantUsed {
        id: String,
        effect_type: String,
        target: String,
        payload_sha256: String,
        at_us: i64,
    },
    GrantRevoked {
        id: String,
        by: String,
    },
}

const KINDS: &[(&str, u32)] = &[
    ("approval.opened", APPROVAL_VER),
    ("approval.decided", APPROVAL_VER),
    ("approval.superseded", APPROVAL_VER),
    ("approval.expired", APPROVAL_VER),
    ("approval.consumed", APPROVAL_VER),
    ("grant.created", APPROVAL_VER),
    ("grant.used", APPROVAL_VER),
    ("grant.revoked", APPROVAL_VER),
];

impl EventFamily for ApprovalEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        let i = match self {
            ApprovalEvent::Requested(_) => 0,
            ApprovalEvent::Decided(_) => 1,
            ApprovalEvent::Superseded { .. } => 2,
            ApprovalEvent::Expired { .. } => 3,
            ApprovalEvent::Consumed { .. } => 4,
            ApprovalEvent::GrantCreated(_) => 5,
            ApprovalEvent::GrantUsed { .. } => 6,
            ApprovalEvent::GrantRevoked { .. } => 7,
        };
        KINDS[i].0
    }

    fn ver(&self) -> u32 {
        APPROVAL_VER
    }

    fn payload(&self) -> Value {
        use serde_json::json;
        match self {
            ApprovalEvent::Requested(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            ApprovalEvent::Decided(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            ApprovalEvent::Superseded { id, by_id } => json!({"id": id, "by_id": by_id}),
            ApprovalEvent::Expired { id } => json!({"id": id}),
            ApprovalEvent::Consumed { id, nonce, at_us } => json!({"id": id, "nonce": nonce, "at_us": at_us}),
            ApprovalEvent::GrantCreated(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            ApprovalEvent::GrantUsed {
                id,
                effect_type,
                target,
                payload_sha256,
                at_us,
            } => json!({"id": id, "effect_type": effect_type, "target": target,
                "payload_sha256": payload_sha256, "at_us": at_us}),
            ApprovalEvent::GrantRevoked { id, by } => json!({"id": id, "by": by}),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        fn parse<T: serde::de::DeserializeOwned>(kind: &str, payload: &Value) -> Result<T, DecodeError> {
            T::deserialize(payload).map_err(|e| DecodeError::BadPayload {
                kind: kind.to_string(),
                reason: e.to_string(),
            })
        }
        let s = |k: &str| -> Result<String, DecodeError> {
            payload
                .get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| DecodeError::BadPayload {
                    kind: kind.to_string(),
                    reason: format!("missing {k}"),
                })
        };
        let at = || payload.get("at_us").and_then(Value::as_i64).unwrap_or(0);
        Ok(match kind {
            "approval.opened" => ApprovalEvent::Requested(Box::new(parse(kind, payload)?)),
            "approval.decided" => ApprovalEvent::Decided(parse(kind, payload)?),
            "approval.superseded" => ApprovalEvent::Superseded {
                id: s("id")?,
                by_id: s("by_id")?,
            },
            "approval.expired" => ApprovalEvent::Expired { id: s("id")? },
            "approval.consumed" => ApprovalEvent::Consumed {
                id: s("id")?,
                nonce: s("nonce")?,
                at_us: at(),
            },
            "grant.created" => ApprovalEvent::GrantCreated(Box::new(parse(kind, payload)?)),
            "grant.used" => ApprovalEvent::GrantUsed {
                id: s("id")?,
                effect_type: s("effect_type")?,
                target: s("target")?,
                payload_sha256: s("payload_sha256")?,
                at_us: at(),
            },
            "grant.revoked" => ApprovalEvent::GrantRevoked {
                id: s("id")?,
                by: s("by")?,
            },
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_events_round_trip_and_are_not_v1_visible() {
        let events = vec![
            ApprovalEvent::Requested(Box::new(ApprovalRequested {
                id: "ap-1".into(),
                kind: "effect".into(),
                tier: "T3".into(),
                subject: "run:r1".into(),
                payload: serde_json::json!({"effect_type": "host.reboot"}),
                payload_sha256: "a".repeat(64),
                preview: "Reboot host".into(),
                targets: vec!["host:lab".into()],
                blast_radius: "host".into(),
                requested_by: "agent".into(),
                expires_at_us: 9,
            })),
            ApprovalEvent::Decided(ApprovalDecided {
                id: "ap-1".into(),
                accepted: true,
                channel: "web".into(),
                by: "owner".into(),
                assertion: true,
                at_us: 2,
            }),
            ApprovalEvent::Superseded {
                id: "ap-1".into(),
                by_id: "ap-2".into(),
            },
            ApprovalEvent::Expired { id: "ap-1".into() },
            ApprovalEvent::Consumed {
                id: "ap-1".into(),
                nonce: "n".into(),
                at_us: 3,
            },
            ApprovalEvent::GrantCreated(Box::new(GrantCreated {
                id: "g-1".into(),
                tier_ceiling: "T2".into(),
                effect_types: vec!["vm.start".into()],
                targets: vec!["vm:lab/1".into()],
                constraints: serde_json::Map::new(),
                invariants: vec![],
                rate: 3,
                window_s: 3600,
                expires_at_us: 10,
                by: "owner".into(),
            })),
            ApprovalEvent::GrantUsed {
                id: "g-1".into(),
                effect_type: "vm.start".into(),
                target: "vm:lab/1".into(),
                payload_sha256: "b".repeat(64),
                at_us: 4,
            },
            ApprovalEvent::GrantRevoked {
                id: "g-1".into(),
                by: "owner".into(),
            },
        ];
        for e in events {
            assert_eq!(ApprovalEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
            assert!(!e.v1_visible());
        }
    }
}
