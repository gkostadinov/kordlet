//! Events of the `effect` family, and the read-back types the decider and the probes share (`ARCHITECTURE.md` 4.8).
//!
//! Kinds: `effect.intended`, `effect.state_changed`, `effect.observed`. Every payload is version 1.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `effect` payload.
pub const EFFECT_VER: u32 = 1;

/// An effect was written down before anything was sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectIntended {
    pub effect_id: String,
    /// `push`, `merge`, `deploy`, ...
    pub kind: String,
    pub target: String,
    pub payload_sha256: String,
    pub idem_key: String,
    pub expect: Expect,
    #[serde(default)]
    pub run_id: Option<String>,
}

/// An effect moved to another state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectStateChanged {
    pub effect_id: String,
    /// The new state's name (`permitted`, `executing`, `unknown`, `reconciling`, ...).
    pub to: String,
    #[serde(default)]
    pub reason: String,
}

/// A read-back probe saw something; the verdict and the state it leads to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectObserved {
    pub effect_id: String,
    pub observation: Observation,
    /// `confirmed`, `absent` or `unverifiable`.
    pub verdict: String,
    #[serde(default)]
    pub cause: Option<String>,
}

/// Events of the `effect` family.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectEvent {
    Intended(Box<EffectIntended>),
    StateChanged(EffectStateChanged),
    Observed(Box<EffectObserved>),
}

const KINDS: &[(&str, u32)] = &[
    ("effect.intended", EFFECT_VER),
    ("effect.state_changed", EFFECT_VER),
    ("effect.observed", EFFECT_VER),
];

impl EventFamily for EffectEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            EffectEvent::Intended(_) => KINDS[0].0,
            EffectEvent::StateChanged(_) => KINDS[1].0,
            EffectEvent::Observed(_) => KINDS[2].0,
        }
    }

    fn ver(&self) -> u32 {
        EFFECT_VER
    }

    fn payload(&self) -> Value {
        let v = match self {
            EffectEvent::Intended(p) => serde_json::to_value(p),
            EffectEvent::StateChanged(p) => serde_json::to_value(p),
            EffectEvent::Observed(p) => serde_json::to_value(p),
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
            "effect.intended" => EffectEvent::Intended(Box::new(parse(kind, payload)?)),
            "effect.state_changed" => EffectEvent::StateChanged(parse(kind, payload)?),
            "effect.observed" => EffectEvent::Observed(Box::new(parse(kind, payload)?)),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

/// What a confirmed effect must look like when read back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expect {
    /// A remote ref pointing at `head` whose tree is `tree`; `before` is what it pointed at before.
    Ref {
        remote: String,
        name: String,
        head: String,
        tree: String,
        before: Option<String>,
    },
    /// A merged pull request with that merge commit.
    Pr {
        repo: String,
        number: u64,
        merge_commit: String,
    },
    /// The health URL reports `revision`; `previous` is the revision that served before.
    Health {
        url: String,
        revision: String,
        previous: Option<String>,
    },
}

/// What a probe saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Observation {
    Ref {
        head: Option<String>,
        tree: Option<String>,
    },
    Pr {
        found: bool,
        merged: bool,
        merge_commit: Option<String>,
    },
    Health {
        status: u16,
        revision: Option<String>,
    },
    /// The connection was refused or the probe could not run.
    Unreachable {
        detail: String,
    },
    /// The node the probe must run on could not be asked: it was not on the worker link, or it never answered, for
    /// the whole read-back schedule. Nothing was learned about the address.
    NodeUnreachable {
        node: String,
        detail: String,
    },
    /// The node the probe must run on refused it on every read it was asked (it enrolls no such health address, or it
    /// has no health probe). Nothing was learned about the address.
    NodeRefused {
        node: String,
        detail: String,
    },
    /// No node may run the probe: the environment's `health_from` names no usable origin (no enrolled environment, or
    /// more than one, has this health address; the worker that deployed is not known; the origin is invalid).
    OriginUnresolved {
        detail: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_effect_event_round_trips() {
        let expect = Expect::Health {
            url: "https://staging.example.com/health".into(),
            revision: "r2".into(),
            previous: None,
        };
        for e in [
            EffectEvent::Intended(Box::new(EffectIntended {
                effect_id: "effect-1".into(),
                kind: "deploy".into(),
                target: "staging".into(),
                payload_sha256: "00".repeat(32),
                idem_key: "deploy:run-1:r2".into(),
                expect,
                run_id: Some("run-1".into()),
            })),
            EffectEvent::StateChanged(EffectStateChanged {
                effect_id: "effect-1".into(),
                to: "unknown".into(),
                reason: "the worker was lost".into(),
            }),
            EffectEvent::Observed(Box::new(EffectObserved {
                effect_id: "effect-1".into(),
                observation: Observation::Health {
                    status: 403,
                    revision: None,
                },
                verdict: "unverifiable".into(),
                cause: Some("address_not_allowlisted".into()),
            })),
        ] {
            assert_eq!(EffectEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
        }
    }
}
