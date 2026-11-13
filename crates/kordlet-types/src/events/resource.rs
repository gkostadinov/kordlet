//! Events of the `resource` family: resources and their leases (`ARCHITECTURE.md` 8.3, P8-03). A frozen safety
//! surface (F9).
//!
//! Kinds, version 1, all on `resource:<id>` so a resource's fence counter and leases change in one stream:
//! `resource.defined`, `resource.acquired`, `resource.renewed`, `resource.expired` (the lease is now
//! `expired_unreleased`: still held), `resource.released` (with the evidence or the owner's decision),
//! `resource.held` (a hold budget started), `resource.hold_ended`, `resource.stopped` and `resource.restored` (a slot
//! stopped after a failed provider release). None is v1-visible.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `resource` payload.
pub const RESOURCE_VER: u32 = 1;

/// A resource as defined.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceDefined {
    pub id: String,
    /// `exclusive`, `counted`, `capacity`, `provider_proved`, `landing`.
    pub kind: String,
    /// Holders for `counted`, the quantity for `capacity`; 1 otherwise.
    pub capacity: f64,
}

/// A lease taken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseAcquired {
    pub resource: String,
    pub lease_id: String,
    /// `kordlet:<step>:<attempt>` or `external:<session>`.
    pub holder: String,
    pub mode: String,
    /// The quantity for a capacity ledger, 1 otherwise.
    pub amount: f64,
    pub fence: u64,
    pub acquired_at_us: i64,
    pub ttl_s: i64,
    /// The provider's proof for a provider-proved reservation (its hash, never the token).
    pub proof_sha256: Option<String>,
    pub epoch: u64,
}

/// A lease let go.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseReleased {
    pub resource: String,
    pub lease_id: String,
    /// `holder`, `auto` (with evidence), `owner` (an external holder's lease, with the approval).
    pub by: String,
    /// What allowed it: the evidence of an auto release, the approval id of an owner release.
    pub basis: Value,
    /// The receipt of the release (its content hash).
    pub receipt: Option<String>,
    pub at_us: i64,
}

/// Events of the `resource` family.
#[derive(Debug, Clone, PartialEq)]
pub enum ResourceEvent {
    Defined(ResourceDefined),
    Acquired(Box<LeaseAcquired>),
    Renewed {
        resource: String,
        lease_id: String,
        until_us: i64,
    },
    Expired {
        resource: String,
        lease_id: String,
        at_us: i64,
    },
    Released(Box<LeaseReleased>),
    Held {
        resource: String,
        lease_id: String,
        until_us: i64,
        safe_release: Vec<String>,
    },
    HoldEnded {
        resource: String,
        lease_id: String,
    },
    Stopped {
        resource: String,
        reason: String,
    },
    Restored {
        resource: String,
        by: String,
    },
}

const KINDS: &[(&str, u32)] = &[
    ("resource.defined", RESOURCE_VER),
    ("resource.acquired", RESOURCE_VER),
    ("resource.renewed", RESOURCE_VER),
    ("resource.expired", RESOURCE_VER),
    ("resource.released", RESOURCE_VER),
    ("resource.held", RESOURCE_VER),
    ("resource.stopped", RESOURCE_VER),
    ("resource.restored", RESOURCE_VER),
    ("resource.hold_ended", RESOURCE_VER),
];

impl EventFamily for ResourceEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        let i = match self {
            ResourceEvent::Defined(_) => 0,
            ResourceEvent::Acquired(_) => 1,
            ResourceEvent::Renewed { .. } => 2,
            ResourceEvent::Expired { .. } => 3,
            ResourceEvent::Released(_) => 4,
            ResourceEvent::Held { .. } => 5,
            ResourceEvent::Stopped { .. } => 6,
            ResourceEvent::Restored { .. } => 7,
            ResourceEvent::HoldEnded { .. } => 8,
        };
        KINDS[i].0
    }

    fn ver(&self) -> u32 {
        RESOURCE_VER
    }

    fn payload(&self) -> Value {
        use serde_json::json;
        match self {
            ResourceEvent::Defined(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            ResourceEvent::Acquired(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            ResourceEvent::Renewed {
                resource,
                lease_id,
                until_us,
            } => json!({"resource": resource, "lease_id": lease_id, "until_us": until_us}),
            ResourceEvent::Expired {
                resource,
                lease_id,
                at_us,
            } => {
                json!({"resource": resource, "lease_id": lease_id, "at_us": at_us})
            }
            ResourceEvent::Released(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            ResourceEvent::Held {
                resource,
                lease_id,
                until_us,
                safe_release,
            } => {
                json!({"resource": resource, "lease_id": lease_id, "until_us": until_us, "safe_release": safe_release})
            }
            ResourceEvent::HoldEnded { resource, lease_id } => json!({"resource": resource, "lease_id": lease_id}),
            ResourceEvent::Stopped { resource, reason } => json!({"resource": resource, "reason": reason}),
            ResourceEvent::Restored { resource, by } => json!({"resource": resource, "by": by}),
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
        let n = |k: &str| payload.get(k).and_then(Value::as_i64).unwrap_or(0);
        Ok(match kind {
            "resource.defined" => ResourceEvent::Defined(parse(kind, payload)?),
            "resource.acquired" => ResourceEvent::Acquired(Box::new(parse(kind, payload)?)),
            "resource.renewed" => ResourceEvent::Renewed {
                resource: s("resource")?,
                lease_id: s("lease_id")?,
                until_us: n("until_us"),
            },
            "resource.expired" => ResourceEvent::Expired {
                resource: s("resource")?,
                lease_id: s("lease_id")?,
                at_us: n("at_us"),
            },
            "resource.released" => ResourceEvent::Released(Box::new(parse(kind, payload)?)),
            "resource.held" => ResourceEvent::Held {
                resource: s("resource")?,
                lease_id: s("lease_id")?,
                until_us: n("until_us"),
                safe_release: parse(kind, payload.get("safe_release").unwrap_or(&Value::Null))?,
            },
            "resource.hold_ended" => ResourceEvent::HoldEnded {
                resource: s("resource")?,
                lease_id: s("lease_id")?,
            },
            "resource.stopped" => ResourceEvent::Stopped {
                resource: s("resource")?,
                reason: s("reason")?,
            },
            "resource.restored" => ResourceEvent::Restored {
                resource: s("resource")?,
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
    fn resource_events_round_trip_and_are_not_v1_visible() {
        let events = vec![
            ResourceEvent::Defined(ResourceDefined {
                id: "gpu:lab".into(),
                kind: "exclusive".into(),
                capacity: 1.0,
            }),
            ResourceEvent::Acquired(Box::new(LeaseAcquired {
                resource: "gpu:lab".into(),
                lease_id: "l1".into(),
                holder: "kordlet:s1:1".into(),
                mode: "exclusive".into(),
                amount: 1.0,
                fence: 3,
                acquired_at_us: 1,
                ttl_s: 60,
                proof_sha256: None,
                epoch: 1,
            })),
            ResourceEvent::Renewed {
                resource: "gpu:lab".into(),
                lease_id: "l1".into(),
                until_us: 9,
            },
            ResourceEvent::Expired {
                resource: "gpu:lab".into(),
                lease_id: "l1".into(),
                at_us: 9,
            },
            ResourceEvent::Released(Box::new(LeaseReleased {
                resource: "gpu:lab".into(),
                lease_id: "l1".into(),
                by: "auto".into(),
                basis: serde_json::json!({"fenced": true}),
                receipt: None,
                at_us: 10,
            })),
            ResourceEvent::Held {
                resource: "gpu:lab".into(),
                lease_id: "l1".into(),
                until_us: 11,
                safe_release: vec!["restore last healthy image".into()],
            },
            ResourceEvent::HoldEnded {
                resource: "gpu:lab".into(),
                lease_id: "l1".into(),
            },
            ResourceEvent::Stopped {
                resource: "pc:shared".into(),
                reason: "release failed".into(),
            },
            ResourceEvent::Restored {
                resource: "pc:shared".into(),
                by: "owner".into(),
            },
        ];
        for e in events {
            assert_eq!(ResourceEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
            assert!(!e.v1_visible());
        }
    }
}
