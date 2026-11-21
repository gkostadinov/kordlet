//! Events of the `wait` family: typed waits and owner stops replace `blocked` (`ARCHITECTURE.md` 4.9, 4.10).
//!
//! Kinds: `wait.opened`, `wait.cleared`, `wait.escalated`, `wait.acted`. Every payload is version 1. A stop is a wait
//! whose clearing party is the owner: its `stop` field carries the record the owner sees.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `wait` payload.
pub const WAIT_VER: u32 = 1;

/// What a run waits for. Every kind names who clears it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    /// A timer re-evaluates the run.
    Timer,
    /// A provider window resets at a known time.
    QuotaReset,
    /// A provider asked to retry after a delay.
    RateLimited,
    /// No node or slot can take the step now.
    Capacity,
    /// A resource lease is held by another holder; the wait has a queue position.
    Resource,
    /// An external check (CI, a deploy health URL) is polled.
    ExternalCheck,
    /// A merge or deploy outcome is read back.
    Publication,
    /// Another card or run must finish first.
    Dependency,
    /// The landing train for the target is busy.
    Landing,
    /// An approval is pending.
    Approval,
    /// The owner must act: the wait carries a stop.
    Owner,
}

impl WaitKind {
    pub const ALL: [WaitKind; 11] = [
        WaitKind::Timer,
        WaitKind::QuotaReset,
        WaitKind::RateLimited,
        WaitKind::Capacity,
        WaitKind::Resource,
        WaitKind::ExternalCheck,
        WaitKind::Publication,
        WaitKind::Dependency,
        WaitKind::Landing,
        WaitKind::Approval,
        WaitKind::Owner,
    ];
}

/// Who or what clears a wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClearingParty {
    /// A durable timer at the deadline.
    Timer,
    /// A quota reset at the deadline.
    QuotaReset,
    /// A resource release, in queue order.
    Resource,
    /// A poll of an external check, with a poll timer.
    Poll,
    /// The owner, notified, with an escalation timer.
    Owner,
}

/// The six stop classes (`ARCHITECTURE.md` 4.10). Closed: a seventh is a frozen-surface change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StopClass {
    #[serde(rename = "owner.approval")]
    Approval,
    #[serde(rename = "owner.decision")]
    Decision,
    #[serde(rename = "owner.login")]
    Login,
    #[serde(rename = "owner.human_action")]
    HumanAction,
    #[serde(rename = "owner.unverifiable")]
    Unverifiable,
    #[serde(rename = "owner.budget")]
    Budget,
}

impl StopClass {
    pub const ALL: [StopClass; 6] = [
        StopClass::Approval,
        StopClass::Decision,
        StopClass::Login,
        StopClass::HumanAction,
        StopClass::Unverifiable,
        StopClass::Budget,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            StopClass::Approval => "owner.approval",
            StopClass::Decision => "owner.decision",
            StopClass::Login => "owner.login",
            StopClass::HumanAction => "owner.human_action",
            StopClass::Unverifiable => "owner.unverifiable",
            StopClass::Budget => "owner.budget",
        }
    }
}

/// One button on a stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopAction {
    /// The action's id (`retry`, `check_again`, `cancel`, ...).
    pub id: String,
    pub label: String,
    /// The approval tier the action needs (0 = none).
    #[serde(default)]
    pub tier: u8,
}

/// What the owner sees: one sentence, one primary button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
    pub class: StopClass,
    pub code: String,
    pub headline: String,
    pub because: String,
    #[serde(default)]
    pub tried: Vec<String>,
    pub kept: String,
    pub primary: StopAction,
    #[serde(default)]
    pub secondary: Vec<StopAction>,
    pub blocks: String,
    #[serde(default)]
    pub does_not_block: String,
    /// What Kordlet does by itself when nobody answers (`recovery_ladders`: a recovery ladder that ends in an owner
    /// decision names a default, taken after a bounded wait and reported). Absent on every other stop, which then
    /// serializes exactly as before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<StopDefault>,
}

/// The default a stop takes by itself at `at_us` when the owner has not answered by then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopDefault {
    /// The recovery remedy taken (`other_provider`, `repair_turn`, `integrate_turn`, ...).
    pub remedy: String,
    /// What it does, in the owner's words ("Try another provider").
    pub label: String,
    /// When it is taken, microseconds since the epoch.
    pub at_us: i64,
}

/// A wait was opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOpened {
    pub wait_id: String,
    pub run_id: String,
    #[serde(default)]
    pub step_id: Option<String>,
    pub kind: WaitKind,
    pub cause: String,
    pub clears_by: ClearingParty,
    /// When it is looked at again (a timer, a reset, a poll, an escalation), microseconds since the epoch.
    #[serde(default)]
    pub deadline_us: Option<i64>,
    #[serde(default)]
    pub stop: Option<Stop>,
    /// The run's status before it parked, restored when the wait clears.
    #[serde(default)]
    pub resume_status: Option<String>,
    /// When the wait opened, microseconds since the epoch: how long a stop went unanswered is said from it. Left out
    /// of a payload that has none, so a payload written before the field existed reads back and re-serialises
    /// unchanged, and a release that does not know the field ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_us: Option<i64>,
}

/// A wait was cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitCleared {
    pub wait_id: String,
    pub run_id: String,
    /// `timer`, `owner`, `poll`, `resource`, `handback`, ...
    pub by: String,
}

/// An owner wait was escalated (a reminder).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitEscalated {
    pub wait_id: String,
    pub run_id: String,
    /// The reminder's number (1 = 15 minutes, 2 = 2 hours, 3 = daily digest).
    pub level: u32,
    #[serde(default)]
    pub next_us: Option<i64>,
}

/// The owner pressed a stop's button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitActed {
    pub wait_id: String,
    pub run_id: String,
    pub action: String,
    pub by: String,
}

/// Events of the `wait` family.
#[derive(Debug, Clone, PartialEq)]
pub enum WaitEvent {
    /// Boxed: a stop makes it far larger than the other events.
    Opened(Box<WaitOpened>),
    Cleared(WaitCleared),
    Escalated(WaitEscalated),
    Acted(WaitActed),
}

const KINDS: &[(&str, u32)] = &[
    ("wait.opened", WAIT_VER),
    ("wait.cleared", WAIT_VER),
    ("wait.escalated", WAIT_VER),
    ("wait.acted", WAIT_VER),
];

fn to_value<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

impl EventFamily for WaitEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            WaitEvent::Opened(_) => KINDS[0].0,
            WaitEvent::Cleared(_) => KINDS[1].0,
            WaitEvent::Escalated(_) => KINDS[2].0,
            WaitEvent::Acted(_) => KINDS[3].0,
        }
    }

    fn ver(&self) -> u32 {
        WAIT_VER
    }

    fn payload(&self) -> Value {
        match self {
            WaitEvent::Opened(p) => to_value(p),
            WaitEvent::Cleared(p) => to_value(p),
            WaitEvent::Escalated(p) => to_value(p),
            WaitEvent::Acted(p) => to_value(p),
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
            "wait.opened" => WaitEvent::Opened(Box::new(parse(kind, payload)?)),
            "wait.cleared" => WaitEvent::Cleared(parse(kind, payload)?),
            "wait.escalated" => WaitEvent::Escalated(parse(kind, payload)?),
            "wait.acted" => WaitEvent::Acted(parse(kind, payload)?),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_event_round_trips_and_the_stop_classes_are_six() {
        let stop = Stop {
            class: StopClass::Unverifiable,
            code: "outcome_unconfirmed".into(),
            headline: "The merge did not confirm".into(),
            because: "The worker did not report the merge outcome.".into(),
            tried: vec![],
            kept: "All verified work is kept.".into(),
            primary: StopAction {
                id: "check_again".into(),
                label: "Check again".into(),
                tier: 0,
            },
            secondary: vec![],
            blocks: "This card's publication".into(),
            does_not_block: "Other cards".into(),
            default: None,
        };
        // A stop without a default serializes as before the field existed; one with a default round-trips.
        assert!(serde_json::to_value(&stop).unwrap().get("default").is_none());
        let mut with_default = stop.clone();
        with_default.default = Some(StopDefault {
            remedy: "other_provider".into(),
            label: "Try another provider".into(),
            at_us: 7,
        });
        let back: Stop = serde_json::from_value(serde_json::to_value(&with_default).unwrap()).unwrap();
        assert_eq!(back, with_default);
        let samples = vec![
            WaitEvent::Opened(Box::new(WaitOpened {
                wait_id: "wait-1".into(),
                run_id: "run-1".into(),
                step_id: None,
                kind: WaitKind::Owner,
                cause: "outcome_unconfirmed".into(),
                clears_by: ClearingParty::Owner,
                deadline_us: Some(1),
                stop: Some(stop),
                resume_status: Some("merging".into()),
                opened_us: Some(1),
            })),
            WaitEvent::Cleared(WaitCleared {
                wait_id: "wait-1".into(),
                run_id: "run-1".into(),
                by: "owner".into(),
            }),
            WaitEvent::Escalated(WaitEscalated {
                wait_id: "wait-1".into(),
                run_id: "run-1".into(),
                level: 1,
                next_us: None,
            }),
            WaitEvent::Acted(WaitActed {
                wait_id: "wait-1".into(),
                run_id: "run-1".into(),
                action: "check_again".into(),
                by: "owner".into(),
            }),
        ];
        for e in samples {
            assert_eq!(WaitEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
        }
        assert_eq!(StopClass::ALL.len(), 6);
        assert_eq!(WaitKind::ALL.len(), 11);
        assert_eq!(serde_json::to_value(StopClass::Budget).unwrap(), "owner.budget");
    }

    // STOP-REMINDERS-01 (R13): `opened_us` is additive. A payload written before the field existed decodes to `None`
    // and re-serialises to the same bytes; one that has it keeps it; and a decoder that does not know a field (the
    // previous release reading this one's payload, played here by a key this release does not know) still reads it.
    #[test]
    fn the_opened_time_is_additive_and_an_old_payload_keeps_its_bytes() {
        let old = serde_json::json!({"wait_id": "wait-1", "run_id": "run-1", "step_id": null, "kind": "owner",
            "cause": "recovery_stopped", "clears_by": "owner", "deadline_us": 5, "stop": null,
            "resume_status": "running"});
        let decoded = WaitEvent::decode("wait.opened", WAIT_VER, &old).unwrap();
        let WaitEvent::Opened(o) = &decoded else {
            panic!("not an opened wait: {decoded:?}");
        };
        assert_eq!(o.opened_us, None);
        assert_eq!(
            crate::canonical_json(&decoded.payload()),
            crate::canonical_json(&old),
            "an old payload keeps its bytes"
        );
        let mut new = old.clone();
        new["opened_us"] = serde_json::json!(4);
        let WaitEvent::Opened(o) = WaitEvent::decode("wait.opened", WAIT_VER, &new).unwrap() else {
            panic!("not an opened wait");
        };
        assert_eq!(o.opened_us, Some(4));
        let mut newer = new.clone();
        newer["a_later_field"] = serde_json::json!({"x": 1});
        assert!(WaitEvent::decode("wait.opened", WAIT_VER, &newer).is_ok());
    }
}
