//! Events of the `session` family: one warm lead session per card (`ARCHITECTURE.md` 4.6). Flag `LeadSession`.
//!
//! Kinds: `session.started`, `session.turned`, `session.ended`. Every payload is version 1. `session.started` carries
//! the mandatory learning fields ([`crate::session::SessionStart`]). None is v1-visible: v1 sees the gate and repair
//! steps the session's turns run, as jobs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};
use crate::session::SessionStart;

/// The version of every `session` payload.
pub const SESSION_VER: u32 = 1;

/// A session opened for a card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStarted {
    pub session_id: String,
    pub card_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    /// A read-only session (the plan, when the executor cannot hold per-turn permissions) is not the lead.
    pub read_only: bool,
    pub start: SessionStart,
}

/// Where the session's provider conversation can be continued: the CLI, its session id, and the worker and working
/// directory it lives in (a CLI keeps its sessions per local user and keys them to the directory). The id is no
/// credential: it resumes nothing outside that user's account on that machine, and v1 shows the same id to the owner
/// as the copyable resume command of the job's result (`data.session`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumePoint {
    /// v1's harness name (`claude`, `codex`, `omp`).
    pub harness: String,
    /// The provider's session id.
    pub session_id: String,
    /// The worker that ran the turn.
    pub worker_id: String,
    /// The worker's machine.
    #[serde(default)]
    pub machine: String,
    /// The worker's actual working directory of the turn.
    pub cwd: String,
}

/// A turn ran in the session: `plan`, `implement`, `repair`, `integrate`, `review`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurned {
    pub session_id: String,
    pub turn: String,
    #[serde(default)]
    pub step_id: Option<String>,
    /// Where the resume token is kept (a secret slot name), never the token.
    #[serde(default)]
    pub resume_ref: Option<String>,
    /// Where the next turn resumes the conversation, when the turn's CLI saved it; `None` when it cannot be resumed
    /// (a CLI that keeps no session, or one that turned saving off). Left out of a payload that has none, so an
    /// earlier payload reads back and re-serialises unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Box<ResumePoint>>,
    /// The step's attempt the turn ran: a task repaired in place by recovery keeps its step id, and each of its
    /// attempts is a turn. Left out of a payload that has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<i64>,
}

/// The session ended; `reason` is short (`card_done`, `not_resumable`, `owner`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnded {
    pub session_id: String,
    pub reason: String,
}

/// Events of the `session` family.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    Started(Box<SessionStarted>),
    Turned(SessionTurned),
    Ended(SessionEnded),
}

const KINDS: &[(&str, u32)] = &[
    ("session.started", SESSION_VER),
    ("session.turned", SESSION_VER),
    ("session.ended", SESSION_VER),
];

impl EventFamily for SessionEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            SessionEvent::Started(_) => KINDS[0].0,
            SessionEvent::Turned(_) => KINDS[1].0,
            SessionEvent::Ended(_) => KINDS[2].0,
        }
    }

    fn ver(&self) -> u32 {
        SESSION_VER
    }

    fn payload(&self) -> Value {
        let v = match self {
            SessionEvent::Started(p) => serde_json::to_value(p),
            SessionEvent::Turned(p) => serde_json::to_value(p),
            SessionEvent::Ended(p) => serde_json::to_value(p),
        };
        v.unwrap_or(Value::Null)
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        fn parse<T: serde::de::DeserializeOwned>(kind: &str, payload: &Value) -> Result<T, DecodeError> {
            T::deserialize(payload).map_err(|e| DecodeError::BadPayload {
                kind: kind.to_string(),
                reason: e.to_string(),
            })
        }
        Ok(match kind {
            "session.started" => SessionEvent::Started(Box::new(parse(kind, payload)?)),
            "session.turned" => SessionEvent::Turned(parse(kind, payload)?),
            "session.ended" => SessionEvent::Ended(parse(kind, payload)?),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn session_events_round_trip_and_the_start_keeps_every_learning_field() {
        let start: SessionStart = serde_json::from_value(json!({"executor": "claude-cli", "provider": "anthropic",
            "model": "unknown", "effort": "unknown", "account": "unknown", "kit_hash": "unknown", "kit_layers": [],
            "retrieval_id": "unknown", "route": "unknown", "sandbox_profile": "unknown", "role": "lead",
            "parent_session": null}))
        .expect("a start");
        let events = [
            SessionEvent::Started(Box::new(SessionStarted {
                session_id: "sess-1".into(),
                card_id: "card-1".into(),
                run_id: Some("run-1".into()),
                read_only: false,
                start,
            })),
            SessionEvent::Turned(SessionTurned {
                session_id: "sess-1".into(),
                turn: "repair".into(),
                step_id: Some("s2".into()),
                resume_ref: Some("slot:sess-1".into()),
                resume: None,
                attempt: None,
            }),
            SessionEvent::Turned(SessionTurned {
                session_id: "sess-1".into(),
                turn: "implement".into(),
                step_id: Some("s1".into()),
                resume_ref: None,
                resume: Some(Box::new(ResumePoint {
                    harness: "claude".into(),
                    session_id: ["0a1b2c3d", "0000", "4000", "8000", "00000000abcd"].join("-"),
                    worker_id: "worker-a".into(),
                    machine: "host-a".into(),
                    cwd: "/work/acme/run-1/job-1-attempt-1".into(),
                })),
                attempt: Some(2),
            }),
            SessionEvent::Ended(SessionEnded {
                session_id: "sess-1".into(),
                reason: "card_done".into(),
            }),
        ];
        for event in events {
            let back = SessionEvent::decode(event.kind(), event.ver(), &event.payload()).expect("decodes");
            assert_eq!(back, event);
            assert!(!event.v1_visible());
        }
    }

    // A turn that records no resume point writes exactly the payload it wrote before the field existed.
    #[test]
    fn a_turn_without_a_resume_point_keeps_its_earlier_payload() {
        let turned = SessionEvent::Turned(SessionTurned {
            session_id: "sess-1".into(),
            turn: "repair".into(),
            step_id: None,
            resume_ref: None,
            resume: None,
            attempt: None,
        });
        assert_eq!(
            turned.payload(),
            json!({"session_id": "sess-1", "turn": "repair", "step_id": null, "resume_ref": null})
        );
    }
}
