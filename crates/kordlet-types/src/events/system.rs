//! Events of the `system` family: the controller's own life, authority, flags, redaction and degraded modes.
//!
//! Kinds: `system.started`, `system.authority_acquired`, `system.authority_released`, `system.import_manifest`,
//! `system.flag_changed`, `system.invariant_violation`, `system.event_redacted`, `system.degraded`. Every payload
//! is version 1. Fields added later are additive: a reader ignores fields it does not know.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::event::{DecodeError, EventFamily};
use crate::flags::Flag;

/// The version of every `system` payload.
pub const SYSTEM_VER: u32 = 1;

/// The controller took the write authority for an epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthorityAcquired {
    pub epoch: i64,
    pub holder: String,
    /// The epoch this one supersedes, if any.
    #[serde(default)]
    pub previous_epoch: Option<i64>,
    #[serde(default)]
    pub note: Option<String>,
}

/// The controller gave up the write authority of an epoch (a clean stop, a handback).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthorityReleased {
    pub epoch: i64,
    pub holder: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// What an import of a v1 database copied: the source's identity and the counts per table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportManifest {
    /// SHA-256 of the source database file, lower-case hex.
    pub source_sha256: String,
    /// The highest v1 `events.id` imported; v1 cursors continue after it.
    pub v1_max_event_id: i64,
    /// Rows imported per v1 table.
    pub counts: Map<String, Value>,
    /// Redaction-pattern and canary hits found while copying, per pattern name.
    #[serde(default)]
    pub redaction_hits: Map<String, Value>,
}

/// A feature flag was turned on or off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlagChanged {
    pub flag: Flag,
    pub on: bool,
    pub by: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// A rule that must always hold did not (for example the liveness invariant). Files a defect on Kordlet itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvariantViolation {
    /// The invariant's stable name, for example `liveness`.
    pub invariant: String,
    /// The entity it was found on, as `<kind>:<id>`, if any.
    #[serde(default)]
    pub subject: Option<String>,
    /// Structured facts; never secrets or private text.
    #[serde(default)]
    pub detail: Map<String, Value>,
}

/// One event's payload was replaced by a tombstone; the chain still verifies because it covers the kept hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRedacted {
    pub seq: i64,
    /// SHA-256 of the original payload, lower-case hex, as kept in the redacted row.
    pub payload_sha256: String,
    pub reason: String,
    pub by: String,
}

/// The controller entered or left a degraded mode (for example `disk_full`, read-only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Degraded {
    /// The mode, for example `disk_full`.
    pub mode: String,
    /// True when entering the mode, false when leaving it.
    pub active: bool,
    #[serde(default)]
    pub detail: Map<String, Value>,
}

/// The controller started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Started {
    /// The binary's version.
    pub version: String,
    pub epoch: i64,
    /// `parity` while no flag is on, otherwise `flagged`.
    pub mode: String,
}

/// Events of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum SystemEvent {
    AuthorityAcquired(AuthorityAcquired),
    AuthorityReleased(AuthorityReleased),
    ImportManifest(ImportManifest),
    FlagChanged(FlagChanged),
    InvariantViolation(InvariantViolation),
    EventRedacted(EventRedacted),
    Degraded(Degraded),
    Started(Started),
}

const KINDS: &[(&str, u32)] = &[
    ("system.authority_acquired", SYSTEM_VER),
    ("system.authority_released", SYSTEM_VER),
    ("system.import_manifest", SYSTEM_VER),
    ("system.flag_changed", SYSTEM_VER),
    ("system.invariant_violation", SYSTEM_VER),
    ("system.event_redacted", SYSTEM_VER),
    ("system.degraded", SYSTEM_VER),
    ("system.started", SYSTEM_VER),
];

fn to_value<T: Serialize>(v: &T) -> Value {
    // These payload structs hold only strings, integers, booleans and JSON maps, which always serialise.
    serde_json::to_value(v).unwrap_or(Value::Null)
}

impl EventFamily for SystemEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            SystemEvent::AuthorityAcquired(_) => KINDS[0].0,
            SystemEvent::AuthorityReleased(_) => KINDS[1].0,
            SystemEvent::ImportManifest(_) => KINDS[2].0,
            SystemEvent::FlagChanged(_) => KINDS[3].0,
            SystemEvent::InvariantViolation(_) => KINDS[4].0,
            SystemEvent::EventRedacted(_) => KINDS[5].0,
            SystemEvent::Degraded(_) => KINDS[6].0,
            SystemEvent::Started(_) => KINDS[7].0,
        }
    }

    fn ver(&self) -> u32 {
        SYSTEM_VER
    }

    fn payload(&self) -> Value {
        match self {
            SystemEvent::AuthorityAcquired(p) => to_value(p),
            SystemEvent::AuthorityReleased(p) => to_value(p),
            SystemEvent::ImportManifest(p) => to_value(p),
            SystemEvent::FlagChanged(p) => to_value(p),
            SystemEvent::InvariantViolation(p) => to_value(p),
            SystemEvent::EventRedacted(p) => to_value(p),
            SystemEvent::Degraded(p) => to_value(p),
            SystemEvent::Started(p) => to_value(p),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        fn parse<T: serde::de::DeserializeOwned>(kind: &str, payload: &Value) -> Result<T, DecodeError> {
            T::deserialize(payload).map_err(|e| DecodeError::BadPayload {
                kind: kind.to_string(),
                reason: e.to_string(),
            })
        }
        Ok(match kind {
            "system.authority_acquired" => SystemEvent::AuthorityAcquired(parse(kind, payload)?),
            "system.authority_released" => SystemEvent::AuthorityReleased(parse(kind, payload)?),
            "system.import_manifest" => SystemEvent::ImportManifest(parse(kind, payload)?),
            "system.flag_changed" => SystemEvent::FlagChanged(parse(kind, payload)?),
            "system.invariant_violation" => SystemEvent::InvariantViolation(parse(kind, payload)?),
            "system.event_redacted" => SystemEvent::EventRedacted(parse(kind, payload)?),
            "system.degraded" => SystemEvent::Degraded(parse(kind, payload)?),
            "system.started" => SystemEvent::Started(parse(kind, payload)?),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn samples() -> Vec<SystemEvent> {
        vec![
            SystemEvent::AuthorityAcquired(AuthorityAcquired {
                epoch: 2,
                holder: "controller:host-a".into(),
                previous_epoch: Some(1),
                note: None,
            }),
            SystemEvent::AuthorityReleased(AuthorityReleased {
                epoch: 2,
                holder: "controller:host-a".into(),
                note: None,
            }),
            SystemEvent::ImportManifest(ImportManifest {
                source_sha256: "ab".repeat(32),
                v1_max_event_id: 41_000,
                counts: json!({"runs": 3, "jobs": 9}).as_object().cloned().unwrap(),
                redaction_hits: Map::new(),
            }),
            SystemEvent::FlagChanged(FlagChanged {
                flag: Flag::TimeLedger,
                on: true,
                by: "owner".into(),
                reason: None,
            }),
            SystemEvent::InvariantViolation(InvariantViolation {
                invariant: "liveness".into(),
                subject: Some("run:run-1".into()),
                detail: Map::new(),
            }),
            SystemEvent::EventRedacted(EventRedacted {
                seq: 17,
                payload_sha256: "cd".repeat(32),
                reason: "secret".into(),
                by: "owner".into(),
            }),
            SystemEvent::Degraded(Degraded {
                mode: "disk_full".into(),
                active: true,
                detail: Map::new(),
            }),
            SystemEvent::Started(Started {
                version: "0.2.0".into(),
                epoch: 2,
                mode: "parity".into(),
            }),
        ]
    }

    #[test]
    fn every_variant_round_trips() {
        let samples = samples();
        assert_eq!(samples.len(), KINDS.len());
        for e in samples {
            assert_eq!(SystemEvent::decode(e.kind(), 1, &e.payload()).unwrap(), e);
        }
    }

    #[test]
    fn unknown_fields_are_ignored_and_bad_payloads_refused() {
        let ok = SystemEvent::decode(
            "system.started",
            1,
            &json!({"version": "1", "epoch": 1, "mode": "parity", "later": true}),
        );
        assert!(ok.is_ok());
        assert!(SystemEvent::decode("system.started", 1, &json!({"version": "1"})).is_err());
        assert!(
            SystemEvent::decode(
                "system.flag_changed",
                1,
                &json!({"flag": "nope", "on": true, "by": "x"})
            )
            .is_err()
        );
    }
}
