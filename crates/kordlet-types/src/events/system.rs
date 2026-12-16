//! Events of the `system` family: the controller's own life, authority, flags, redaction and degraded modes.
//!
//! Kinds: `system.started`, `system.authority_acquired`, `system.authority_released`, `system.import_manifest`,
//! `system.flag_changed`, `system.invariant_violation`, `system.event_redacted`, `system.degraded`,
//! `system.compat_window_closed`, `system.transcript_compaction`, `system.machine_run_mode`,
//! `system.machine_screen`. Every payload is version 1. Fields added later are additive: a reader ignores fields it
//! does not know.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::event::{DecodeError, EventFamily};
use crate::flags::{Flag, UnknownFlag};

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

/// One v1 table an import copied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportTable {
    /// The v1 table name.
    pub name: String,
    /// Rows copied.
    pub rows: i64,
    /// The hash root over the table's copied rows, lower-case hex.
    pub hash_root: String,
}

/// What an import of a v1 database copied: the snapshot's identity and, per table, its row count and hash root.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportManifest {
    /// SHA-256 of the source database snapshot, lower-case hex.
    pub snapshot_sha256: String,
    /// Every table copied, in the order the import read them.
    pub tables: Vec<ImportTable>,
    /// The highest v1 `events.id` imported; v1 cursors continue after it.
    pub v1_max_event_id: i64,
    /// Redaction-pattern and canary hits found while copying, per pattern name.
    #[serde(default)]
    pub redaction_hits: Map<String, Value>,
}

/// A feature flag was turned on or off.
///
/// `flag` is the flag's name as text, not a [`Flag`], so an older release reads a newer release's flag change
/// instead of refusing the journal; [`FlagChanged::known_flag`] gives the flag when this release knows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlagChanged {
    pub flag: String,
    pub on: bool,
    pub by: String,
    #[serde(default)]
    pub reason: Option<String>,
}

impl FlagChanged {
    /// A change of a flag this release knows.
    pub fn new(flag: Flag, on: bool, by: &str, reason: Option<String>) -> Self {
        FlagChanged {
            flag: flag.as_str().to_string(),
            on,
            by: by.to_string(),
            reason,
        }
    }

    /// The flag, or the unknown name when a newer release wrote it.
    pub fn known_flag(&self) -> Result<Flag, UnknownFlag> {
        self.flag.parse()
    }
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

/// The owner closed the compatibility window (`ARCHITECTURE.md` 11, "Close"): from this event on there is no handback,
/// no v1 mirror and no plaintext lease token, and retention may prune. Written once, in the transaction that sets the
/// setting `compat_window_open` to `false`; nothing reopens the window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompatWindowClosed {
    /// Who closed it: always the owner, through an accepted approval.
    pub by: String,
    /// The owner's reason, as given to the command.
    pub reason: String,
    /// What authorized it: `approval:<id>`.
    pub approval: String,
    /// The authority epoch it was closed in.
    pub epoch: i64,
    /// The chain head `<seq>:<hex>` of the backup checked before closing, if one was named.
    #[serde(default)]
    pub backup_head: Option<String>,
    /// Each precondition by name with what it found.
    #[serde(default)]
    pub checks: Map<String, Value>,
}

/// Transcript entries of a run went into a gzip JSONL blob of the content-addressed store (`compacted`), or came back
/// in full from one (`restored`), under the owner's `retention.transcripts` (`ARCHITECTURE.md` 3.6). Journaled by the
/// retention service from the transcript store's own log, written in the transaction that changed the rows, so each
/// change is journaled once even across a crash. Nothing is deleted: a compacted entry reads as before.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptCompaction {
    /// `compacted` or `restored`.
    pub action: String,
    pub run_id: String,
    /// The blob's SHA-256, lower-case hex.
    pub blob: String,
    /// Entries changed.
    pub entries: i64,
    /// The entries' JSONL bytes, and the blob's own size.
    pub raw_bytes: i64,
    pub stored_bytes: i64,
    /// Why: the owner's setting for a compaction, the eval case reference for a restoration.
    #[serde(default)]
    pub reason: String,
}

/// The owner set (or, with `mode` null, cleared) how one machine runs its sessions (RUN-MODE-01): `bypass` (the whole
/// machine unconfined, every CLI in its bypass permission mode) or `system` (each enrollment's sandbox and the
/// permission profiles). The worker gets the owner's mode with its next claim; without one it keeps its configured
/// default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineRunMode {
    pub worker_id: String,
    /// `bypass`, `system`, or null when the owner cleared the override.
    #[serde(default)]
    pub mode: Option<String>,
    /// The override it replaced, if any.
    #[serde(default)]
    pub previous: Option<String>,
    pub by: String,
}

/// The owner lent a machine's screen, took it back, or set its idle threshold (SCREEN-GUARD-01). The worker gets the
/// setting with its next beat's answer; a computer-use session starts there only while the console is unlocked and
/// the owner has been idle past the threshold or has lent the screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineScreen {
    pub worker_id: String,
    /// `lend`, `take_back` or `idle_threshold`.
    pub change: String,
    /// A lend's end, wall-clock microseconds; absent for a lend until taken back and for the other changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_us: Option<i64>,
    /// The idle threshold set, in seconds; absent when it went back to the default and for the other changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_threshold_s: Option<u64>,
    pub by: String,
}

/// COMPUTER-USE-REQUEST-01: the owner changed the apps agents may drive on one machine (its app allow-list): added
/// apps, removed them or set the whole list. `apps` is what the change named; the list after it is the setting
/// `machine_apps`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineApps {
    pub worker_id: String,
    /// `add`, `remove` or `set`.
    pub change: String,
    #[serde(default)]
    pub apps: Vec<String>,
    pub by: String,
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
    CompatWindowClosed(CompatWindowClosed),
    TranscriptCompaction(TranscriptCompaction),
    MachineRunMode(MachineRunMode),
    MachineScreen(MachineScreen),
    MachineApps(MachineApps),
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
    ("system.compat_window_closed", SYSTEM_VER),
    ("system.transcript_compaction", SYSTEM_VER),
    ("system.machine_run_mode", SYSTEM_VER),
    ("system.machine_screen", SYSTEM_VER),
    ("system.machine_apps", SYSTEM_VER),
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
            SystemEvent::CompatWindowClosed(_) => KINDS[8].0,
            SystemEvent::TranscriptCompaction(_) => KINDS[9].0,
            SystemEvent::MachineRunMode(_) => KINDS[10].0,
            SystemEvent::MachineScreen(_) => KINDS[11].0,
            SystemEvent::MachineApps(_) => KINDS[12].0,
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
            SystemEvent::CompatWindowClosed(p) => to_value(p),
            SystemEvent::TranscriptCompaction(p) => to_value(p),
            SystemEvent::MachineRunMode(p) => to_value(p),
            SystemEvent::MachineScreen(p) => to_value(p),
            SystemEvent::MachineApps(p) => to_value(p),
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
            "system.compat_window_closed" => SystemEvent::CompatWindowClosed(parse(kind, payload)?),
            "system.transcript_compaction" => SystemEvent::TranscriptCompaction(parse(kind, payload)?),
            "system.machine_run_mode" => SystemEvent::MachineRunMode(parse(kind, payload)?),
            "system.machine_screen" => SystemEvent::MachineScreen(parse(kind, payload)?),
            "system.machine_apps" => SystemEvent::MachineApps(parse(kind, payload)?),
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
                snapshot_sha256: "ab".repeat(32),
                tables: vec![
                    ImportTable {
                        name: "runs".into(),
                        rows: 3,
                        hash_root: "01".repeat(32),
                    },
                    ImportTable {
                        name: "jobs".into(),
                        rows: 9,
                        hash_root: "02".repeat(32),
                    },
                ],
                v1_max_event_id: 41_000,
                redaction_hits: json!({"provider_key": 1}).as_object().cloned().unwrap(),
            }),
            SystemEvent::FlagChanged(FlagChanged::new(Flag::TimeLedger, true, "owner", None)),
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
            SystemEvent::CompatWindowClosed(CompatWindowClosed {
                by: "owner".into(),
                reason: "every worker speaks v2".into(),
                approval: "approval:ap-1".into(),
                epoch: 2,
                backup_head: Some(format!("40:{}", "ef".repeat(32))),
                checks: json!({"backup": {"ok": true}}).as_object().cloned().unwrap(),
            }),
            SystemEvent::TranscriptCompaction(TranscriptCompaction {
                action: "compacted".into(),
                run_id: "run-1".into(),
                blob: "ab".repeat(32),
                entries: 40,
                raw_bytes: 90_000,
                stored_bytes: 12_000,
                reason: "compact_after_days:30".into(),
            }),
            SystemEvent::MachineRunMode(MachineRunMode {
                worker_id: "worker-1".into(),
                mode: Some("bypass".into()),
                previous: None,
                by: "owner".into(),
            }),
            SystemEvent::MachineScreen(MachineScreen {
                worker_id: "worker-1".into(),
                change: "lend".into(),
                until_us: Some(1_800_000_000_000_000),
                idle_threshold_s: None,
                by: "owner".into(),
            }),
            SystemEvent::MachineApps(MachineApps {
                worker_id: "worker-1".into(),
                change: "add".into(),
                apps: vec!["Safari".into()],
                by: "owner".into(),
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
        assert!(SystemEvent::decode("system.flag_changed", 1, &json!({"flag": 3, "on": true, "by": "x"})).is_err());
    }

    #[test]
    fn import_manifest_payload_shape() {
        let e = &samples()[2];
        assert_eq!(
            e.payload(),
            json!({
                "snapshot_sha256": "ab".repeat(32),
                "tables": [
                    {"name": "runs", "rows": 3, "hash_root": "01".repeat(32)},
                    {"name": "jobs", "rows": 9, "hash_root": "02".repeat(32)},
                ],
                "v1_max_event_id": 41_000,
                "redaction_hits": {"provider_key": 1},
            })
        );
    }

    /// The closing of the compat window keeps its payload shape, and an older payload without the optional fields
    /// still reads.
    #[test]
    fn the_compat_window_closing_payload_shape() {
        let e = &samples()[8];
        assert_eq!(e.kind(), "system.compat_window_closed");
        assert_eq!(
            e.payload(),
            json!({"by": "owner", "reason": "every worker speaks v2", "approval": "approval:ap-1", "epoch": 2,
                   "backup_head": format!("40:{}", "ef".repeat(32)), "checks": {"backup": {"ok": true}}})
        );
        let minimal = json!({"by": "owner", "reason": "r", "approval": "approval:ap-2", "epoch": 1});
        let SystemEvent::CompatWindowClosed(c) = SystemEvent::decode(e.kind(), 1, &minimal).unwrap() else {
            panic!("another kind");
        };
        assert_eq!((c.backup_head, c.checks.len()), (None, 0));
        assert!(SystemEvent::decode(e.kind(), 1, &json!({"by": "owner"})).is_err());
    }

    /// A transcript compaction keeps its payload shape; a payload without a reason still reads.
    #[test]
    fn the_transcript_compaction_payload_shape() {
        let e = &samples()[9];
        assert_eq!(e.kind(), "system.transcript_compaction");
        assert_eq!(
            e.payload(),
            json!({"action": "compacted", "run_id": "run-1", "blob": "ab".repeat(32), "entries": 40,
                   "raw_bytes": 90_000, "stored_bytes": 12_000, "reason": "compact_after_days:30"})
        );
        let minimal = json!({"action": "restored", "run_id": "r", "blob": "cd".repeat(32), "entries": 1,
                             "raw_bytes": 2, "stored_bytes": 3});
        let SystemEvent::TranscriptCompaction(c) = SystemEvent::decode(e.kind(), 1, &minimal).unwrap() else {
            panic!("another kind");
        };
        assert_eq!((c.action.as_str(), c.reason.as_str()), ("restored", ""));
        assert!(SystemEvent::decode(e.kind(), 1, &json!({"action": "compacted"})).is_err());
    }

    /// A screen change keeps its payload shape: a lend until taken back and a threshold back to the default carry no
    /// optional field, and such a payload still reads.
    #[test]
    fn the_machine_apps_payload_shape() {
        let e = &samples()[12];
        assert_eq!(e.kind(), "system.machine_apps");
        assert_eq!(
            e.payload(),
            json!({"worker_id": "worker-1", "change": "add", "apps": ["Safari"], "by": "owner"})
        );
        assert!(SystemEvent::decode(e.kind(), 1, &json!({"worker_id": "worker-1"})).is_err());
    }

    #[test]
    fn the_machine_screen_payload_shape() {
        let e = &samples()[11];
        assert_eq!(e.kind(), "system.machine_screen");
        assert_eq!(
            e.payload(),
            json!({"worker_id": "worker-1", "change": "lend", "until_us": 1_800_000_000_000_000_i64, "by": "owner"})
        );
        let back = json!({"worker_id": "worker-1", "change": "take_back", "by": "owner"});
        let SystemEvent::MachineScreen(s) = SystemEvent::decode(e.kind(), 1, &back).unwrap() else {
            panic!("another kind");
        };
        assert_eq!(
            (s.change.as_str(), s.until_us, s.idle_threshold_s),
            ("take_back", None, None)
        );
        assert_eq!(SystemEvent::MachineScreen(s).payload(), back);
        assert!(SystemEvent::decode(e.kind(), 1, &json!({"worker_id": "worker-1"})).is_err());
    }

    /// A newer release's flag is read, not refused, and re-encodes to the same payload.
    #[test]
    fn a_flag_change_of_an_unknown_flag_round_trips() {
        let payload = json!({"flag": "flag_from_a_later_release", "on": true, "by": "owner", "reason": null});
        let e = SystemEvent::decode("system.flag_changed", 1, &payload).unwrap();
        let SystemEvent::FlagChanged(change) = &e else {
            panic!("decoded as {e:?}");
        };
        assert_eq!(
            change.known_flag(),
            Err(UnknownFlag("flag_from_a_later_release".into()))
        );
        assert_eq!(e.payload(), payload);
        let known = FlagChanged::new(Flag::Slots, false, "owner", None);
        assert_eq!(known.known_flag(), Ok(Flag::Slots));
        assert_eq!(known.flag, "slots");
    }
}
