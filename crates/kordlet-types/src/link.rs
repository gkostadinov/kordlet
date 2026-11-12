//! Frame types of the v2 worker link (`ARCHITECTURE.md` 2.2, 4.9; behaviour in the worker link package, flag
//! `LinkV2`).
//!
//! Down the link (controller to worker, over SSE or long-poll): [`Offer`], [`Steer`], [`Cancel`], [`PermitFrame`],
//! [`KeyLease`], [`Probe`] and `UseV1`. Up the link (worker to controller, over POST): [`Accept`], [`Beat`], [`Frame`]
//! (journaled, spooled on the worker's disk until acknowledged), [`Delta`] (ephemeral, never written to SQLite)
//! and [`Report`]. Every frame is tagged on the wire by `"type"` in lower snake case.
//!
//! Lease values in parity: 90 s leases, a beat every 5 s, freshness 45 s. Every deadline on the worker is measured
//! on a clock that keeps counting while the machine sleeps.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The lease length of parity mode, in seconds.
pub const LEASE_S: u64 = 90;
/// How often a worker beats, in seconds.
pub const BEAT_S: u64 = 5;
/// How long a worker's last contact stays fresh, in seconds.
pub const FRESHNESS_S: u64 = 45;

/// One attempt of one step: what most frames are about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AttemptRef {
    pub step_id: String,
    pub attempt: i64,
}

/// Work offered to a worker. Withdrawn if not accepted before `expires_at_us`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub offer_id: String,
    pub attempt: AttemptRef,
    /// The job as the worker runs it.
    pub job: Value,
    pub lease_s: u64,
    /// Seconds a workspace-confined phase may keep working without a beat (`partition_grace`); `None` without
    /// the flag.
    #[serde(default)]
    pub partition_grace_s: Option<u64>,
    pub expires_at_us: i64,
}

/// The worker takes an offer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Accept {
    pub offer_id: String,
    pub attempt: AttemptRef,
    pub boot_id: String,
}

/// The worker's heartbeat: renews every lease it holds. A regressed `sequence` or `boot_id` is refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Beat {
    pub worker_id: String,
    pub boot_id: String,
    pub sequence: u64,
    /// The attempts the worker holds and renews with this beat.
    pub attempts: Vec<AttemptRef>,
    /// Continuous (sleep-counting) microseconds on the worker when the beat was sent.
    pub continuous_us: u64,
    /// Awake-only microseconds on the worker when the beat was sent; the gap to `continuous_us` grows by time
    /// asleep.
    pub awake_us: u64,
    /// Free-form telemetry snapshot (load, disk, slots).
    #[serde(default)]
    pub telemetry: Map<String, Value>,
}

/// A steer message for a running session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Steer {
    pub attempt: AttemptRef,
    pub steer_id: String,
    /// `queue` (after the current turn) or `interrupt`.
    pub mode: String,
    pub text: String,
}

/// Stop an attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cancel {
    pub attempt: AttemptRef,
    pub reason: String,
    /// The fence the attempt is cancelled under; a worker that learns of a higher fence kills the older tree.
    pub fence: i64,
}

/// A signed, single-use permit for one effect. The permit body is opaque here; the custody process checks it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermitFrame {
    pub attempt: AttemptRef,
    pub effect_id: String,
    /// SHA-256 of the canonical effect payload, lower-case hex; the permit is bound to it.
    pub payload_sha256: String,
    pub permit: Value,
}

/// A short lease on a sealed key for one attempt. The key never travels in clear.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyLease {
    pub attempt: AttemptRef,
    pub slot: String,
    pub sealed: String,
    pub expires_at_us: i64,
}

/// A journaled frame from the worker (attempt started, checkpoint, tool summary, receipts). Idempotent on
/// (worker, boot, sequence, payload hash).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub boot_id: String,
    pub sequence: u64,
    pub attempt: AttemptRef,
    pub kind: String,
    pub payload: Value,
    /// SHA-256 of the canonical payload, lower-case hex.
    pub payload_sha256: String,
}

/// An ephemeral frame (token delta, progress tick, gauge). Dropped under backpressure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub attempt: AttemptRef,
    pub stream: String,
    pub payload: Value,
}

/// The result of an attempt, sent after its receipts were acknowledged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub attempt: AttemptRef,
    pub boot_id: String,
    pub result: Value,
    /// SHA-256 of the canonical result, lower-case hex.
    pub result_sha256: String,
}

/// A read-only observation the controller asks a worker to make for it (a ref, a PR, a health URL).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub probe_id: String,
    /// What to observe; its typed form lives with the effect family.
    pub expect: Value,
}

/// A frame from the controller to a worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Down {
    Offer(Offer),
    Steer(Steer),
    Cancel(Cancel),
    Permit(PermitFrame),
    KeyLease(KeyLease),
    Probe(Probe),
    /// The controller asks the worker to fall back to the v1 protocol with capacity 1.
    UseV1 {
        #[serde(default)]
        reason: Option<String>,
    },
}

/// A frame from a worker to the controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Up {
    Accept(Accept),
    Beat(Beat),
    Frame(Frame),
    Delta(Delta),
    Report(Report),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn attempt() -> AttemptRef {
        AttemptRef {
            step_id: "job-1".into(),
            attempt: 1,
        }
    }

    #[test]
    fn down_frames_round_trip() {
        let frames = vec![
            Down::Offer(Offer {
                offer_id: "offer-1".into(),
                attempt: attempt(),
                job: json!({"stage": "implement"}),
                lease_s: LEASE_S,
                partition_grace_s: None,
                expires_at_us: 1,
            }),
            Down::Steer(Steer {
                attempt: attempt(),
                steer_id: "s1".into(),
                mode: "queue".into(),
                text: "hi".into(),
            }),
            Down::Cancel(Cancel {
                attempt: attempt(),
                reason: "owner".into(),
                fence: 3,
            }),
            Down::Permit(PermitFrame {
                attempt: attempt(),
                effect_id: "effect-1".into(),
                payload_sha256: "00".repeat(32),
                permit: json!({"sig": "x"}),
            }),
            Down::KeyLease(KeyLease {
                attempt: attempt(),
                slot: "provider/a".into(),
                sealed: "x".into(),
                expires_at_us: 9,
            }),
            Down::Probe(Probe {
                probe_id: "p1".into(),
                expect: json!({"ref": "main"}),
            }),
            Down::UseV1 { reason: None },
        ];
        for f in frames {
            let v = serde_json::to_value(&f).unwrap();
            assert!(v["type"].is_string());
            assert_eq!(serde_json::from_value::<Down>(v).unwrap(), f);
        }
        assert_eq!(
            serde_json::to_value(Down::UseV1 { reason: None }).unwrap()["type"],
            "use_v1"
        );
    }

    #[test]
    fn up_frames_round_trip() {
        let frames = vec![
            Up::Accept(Accept {
                offer_id: "offer-1".into(),
                attempt: attempt(),
                boot_id: "b".into(),
            }),
            Up::Beat(Beat {
                worker_id: "worker-1".into(),
                boot_id: "b".into(),
                sequence: 7,
                attempts: vec![attempt()],
                continuous_us: 10,
                awake_us: 8,
                telemetry: Map::new(),
            }),
            Up::Frame(Frame {
                boot_id: "b".into(),
                sequence: 8,
                attempt: attempt(),
                kind: "checkpoint".into(),
                payload: json!({}),
                payload_sha256: "11".repeat(32),
            }),
            Up::Delta(Delta {
                attempt: attempt(),
                stream: "tokens".into(),
                payload: json!("abc"),
            }),
            Up::Report(Report {
                attempt: attempt(),
                boot_id: "b".into(),
                result: json!({"ok": true}),
                result_sha256: "22".repeat(32),
            }),
        ];
        for f in frames {
            let v = serde_json::to_value(&f).unwrap();
            assert_eq!(serde_json::from_value::<Up>(v).unwrap(), f);
        }
        assert!(serde_json::from_value::<Up>(json!({"type": "offer"})).is_err());
    }
}
