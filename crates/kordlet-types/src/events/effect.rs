//! Events of the `effect` family, and the read-back types the decider and the probes share (`ARCHITECTURE.md` 4.8).
//!
//! Kinds: `effect.intended`, `effect.state_changed`, `effect.observed`. Every payload is version 1.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `effect` payload.
pub const EFFECT_VER: u32 = 1;

/// The capability a worker registers when its deploy stage has a health-only check ([`HEALTH_CHECK_KEY`]): it runs
/// only the environment's enrolled health check and never the deploy commands. A Rust worker registers it; a Python
/// worker does not (its deploy stage always runs the deploy commands), so the controller never sends it a health check.
pub const HEALTH_CHECK_CAPABILITY: &str = "deploy-health-check-v1";
/// The field of a deploy step, and of the job a claim hands out for it, that makes the attempt a health-only check:
/// `{effect_id, read, last}`, the uncertain deploy effect it reads back and its place in the read-back schedule. The
/// worker reads only that the field is an object.
pub const HEALTH_CHECK_KEY: &str = "health_check";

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
    /// The step whose attempt performs the effect (a merge step), when a step does. Added later: an older effect has
    /// none, and an effect without one leaves its payload as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    /// That step's attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<i64>,
    /// Whether the worker the attempt was leased to had registered [`HEALTH_CHECK_CAPABILITY`] when it was claimed:
    /// the worker that answers the attempt, recorded then rather than read from its registration later. Added later:
    /// an older effect has none, and an effect without one leaves its payload as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_checks_health: Option<bool>,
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
    /// A merged pull request with that merge commit. An effect written before the merge ran knows neither the number
    /// nor the merge commit: `number` is 0 and `merge_commit` empty, and the pull request is found by its exact
    /// source branch, target branch and head instead (the fields below; an older effect has none of them).
    Pr {
        repo: String,
        number: u64,
        merge_commit: String,
        /// The verified head the pull request must carry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
        /// The source branch the pull request is opened from, in `repo`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_branch: Option<String>,
        /// The branch it merges into.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_branch: Option<String>,
    },
    /// The health URL reports `revision`; `previous` is the revision that served before.
    Health {
        url: String,
        revision: String,
        previous: Option<String>,
    },
    /// An effect the custody process performs under the permit with `nonce` (P8-02): confirmed by its passed receipt,
    /// or by an observation of `target` in which every one of `rules` holds; provably absent only when the permit
    /// expired (at `expires_at_us`) without its intent record ever being made.
    Custody {
        nonce: String,
        effect_type: String,
        target: String,
        #[serde(default)]
        rules: Vec<CustodyRule>,
        expires_at_us: i64,
    },
}

/// A fact that proves a custody effect: `key` equals `equals`, or merely exists when `equals` is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustodyRule {
    pub key: String,
    #[serde(default)]
    pub equals: Option<String>,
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
        /// The pull request's number, when one was found (a probe that looked it up by its source branch reports it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        number: Option<u64>,
        /// The head commit the pull request carries.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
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
    /// What the custody process answered about a custody effect: whether its permit's intent record exists, whether
    /// the permit has expired by now, its outcome receipt's status when it finished, and, when it was read back by a
    /// custody observation, whether every expect rule held. `receipt` is the sealed receipt the verdict rests on (the
    /// outcome receipt, or the observation's).
    Custody {
        intent: bool,
        permit_expired: bool,
        #[serde(default)]
        receipt_status: Option<String>,
        #[serde(default)]
        rules_hold: Option<bool>,
        #[serde(default)]
        receipt: Option<Value>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    // A custody effect's expectation and observation round-trip, and an observation without the optional fields
    // still reads.
    #[test]
    fn a_custody_expectation_and_observation_round_trip() {
        let expect = Expect::Custody {
            nonce: "n1".into(),
            effect_type: "vm.start".into(),
            target: "hv:lab:node:n1".into(),
            rules: vec![CustodyRule {
                key: "vm:101".into(),
                equals: Some("running".into()),
            }],
            expires_at_us: 9,
        };
        let text = serde_json::to_value(&expect).unwrap();
        assert_eq!(text["kind"], "custody");
        assert_eq!(serde_json::from_value::<Expect>(text).unwrap(), expect);
        let seen: Observation =
            serde_json::from_value(serde_json::json!({"kind": "custody", "intent": false, "permit_expired": true}))
                .unwrap();
        assert_eq!(
            seen,
            Observation::Custody {
                intent: false,
                permit_expired: true,
                receipt_status: None,
                rules_hold: None,
                receipt: None
            }
        );
    }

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
                step_id: Some("job-1".into()),
                attempt: Some(2),
                worker_checks_health: Some(true),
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

    // The read-back fields are left out when empty, so an older effect's payload is unchanged, and a payload written
    // with them still decodes where they are not known (a reader ignores fields it does not know).
    #[test]
    fn the_read_back_fields_are_additive() {
        let old = Expect::Pr {
            repo: "acme/demo".into(),
            number: 7,
            merge_commit: "m".into(),
            head: None,
            source_branch: None,
            target_branch: None,
        };
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            serde_json::json!({"kind": "pr", "repo": "acme/demo", "number": 7, "merge_commit": "m"})
        );
        let new: Expect = serde_json::from_value(serde_json::json!({"kind": "pr", "repo": "acme/demo", "number": 0,
            "merge_commit": "", "head": "h", "source_branch": "s", "target_branch": "main"}))
        .unwrap();
        assert!(matches!(new, Expect::Pr { head: Some(ref h), .. } if h == "h"));
        let seen: Observation = serde_json::from_value(
            serde_json::json!({"kind": "pr", "found": true, "merged": true, "merge_commit": "m", "number": 9}),
        )
        .unwrap();
        assert!(matches!(
            seen,
            Observation::Pr {
                number: Some(9),
                head: None,
                ..
            }
        ));
        let intended: EffectIntended = serde_json::from_value(serde_json::json!({"effect_id": "e", "kind": "merge",
            "target": "t", "payload_sha256": "00", "idem_key": "k", "expect": serde_json::to_value(&old).unwrap()}))
        .unwrap();
        // EFFECT-REFUSAL-01 (R13): the worker's kind recorded at claim is left out when unknown, so an older effect's
        // payload keeps its bytes.
        assert!(
            serde_json::to_value(&intended)
                .unwrap()
                .get("worker_checks_health")
                .is_none()
        );
        assert_eq!(
            (
                intended.step_id,
                intended.attempt,
                intended.run_id,
                intended.worker_checks_health
            ),
            (None, None, None, None)
        );
    }
}
