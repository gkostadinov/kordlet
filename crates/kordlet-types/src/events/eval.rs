//! Events of the `eval` family (`ARCHITECTURE.md` 7.4, 7.8, P7-02).
//!
//! Version 1 kinds: `eval.mode_set` on the stream `eval:mode:<scope>` (a scope's learning mode moved: `off`,
//! `observe`, `shadow`, `auto`) and `eval.audit_failed` on `eval:audit:<scope>` (the monthly sealed audit found the
//! champion lineage worse than its ancestor of 30 days earlier, reverted it and paused the scope's promotions: the
//! one needs-you item of the learning loop). Not v1-visible.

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

/// The sealed audit failed: the scope was reverted and its promotions paused until the owner looks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditFailed {
    pub scope: String,
    /// The champion the audit found worse.
    pub champion: String,
    /// The ancestor of 30 days earlier it was compared with.
    pub ancestor: String,
    /// The best sealed-scored ancestor the scope was reverted to, or none when the revert could not be made (the
    /// pointer had moved, or that kit is the champion already). Sealed scores never travel in this event: they stay
    /// where sealed material lives.
    #[serde(default)]
    pub reverted_to: Option<String>,
    /// The needs-you item, in plain words.
    pub needs_you: String,
    pub at_us: i64,
}

/// Events of the `eval` family.
#[derive(Debug, Clone, PartialEq)]
pub enum EvalEvent {
    ModeSet(ModeSet),
    AuditFailed(AuditFailed),
}

const KINDS: &[(&str, u32)] = &[("eval.mode_set", EVAL_VER), ("eval.audit_failed", EVAL_VER)];

impl EventFamily for EvalEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            EvalEvent::ModeSet(_) => KINDS[0].0,
            EvalEvent::AuditFailed(_) => KINDS[1].0,
        }
    }

    fn ver(&self) -> u32 {
        EVAL_VER
    }

    fn payload(&self) -> Value {
        match self {
            EvalEvent::ModeSet(p) => serde_json::to_value(p).unwrap_or(Value::Null),
            EvalEvent::AuditFailed(p) => serde_json::to_value(p).unwrap_or(Value::Null),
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
            "eval.audit_failed" => AuditFailed::deserialize(payload)
                .map(EvalEvent::AuditFailed)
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
        let a = EvalEvent::AuditFailed(AuditFailed {
            scope: "project:demo".into(),
            champion: "c".repeat(64),
            ancestor: "a".repeat(64),
            reverted_to: Some("b".repeat(64)),
            needs_you: "reverted".into(),
            at_us: 2,
        });
        assert_eq!(a.kind(), "eval.audit_failed");
        assert_eq!(EvalEvent::decode(a.kind(), a.ver(), &a.payload()).unwrap(), a);
        assert!(!a.v1_visible());
        // An event written with the old shape (sealed scores, a plain reverted_to) still decodes, scores dropped.
        let old = serde_json::json!({"scope": "s", "champion": "c", "ancestor": "a", "reverted_to": "b",
            "champion_score": 0.5, "ancestor_score": 0.6, "needs_you": "x", "at_us": 3});
        let EvalEvent::AuditFailed(decoded) = EvalEvent::decode("eval.audit_failed", a.ver(), &old).unwrap() else {
            panic!("an audit event")
        };
        assert_eq!(decoded.reverted_to.as_deref(), Some("b"));
    }
}
