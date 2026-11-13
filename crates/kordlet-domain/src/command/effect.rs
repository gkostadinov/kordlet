//! Command family `effect`: the ledger of effects outside a workspace (`crate::effect`). Flag `EffectReconcile`.
//!
//! `Intend` writes an effect down before anything is sent and is refused when its idempotency key already executed
//! or has an uncertain outcome. `Mark` moves it along the transition table (never from `unknown` back to
//! `executing`). `Observe` applies a read-back's verdict to an unknown or reconciling effect. `Reconcile` (the owner's
//! "check again", or the probe service's next read) puts an unknown or unverifiable effect into `reconciling`.

use kordlet_types::events::effect::{
    EffectEvent, EffectIntended, EffectObserved, EffectStateChanged, Expect, Observation,
};
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexArg, NewEvent, TsUs, new_id};
use serde_json::{Value, json};

use crate::config::Config;
use crate::effect::{EffectState, Verdict, may_execute, reconcile, state_of};
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::effect::{KEY_INDEX, KIND};
use crate::view::View;

/// Commands of the `effect` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// Boxed: far larger than the other commands.
    Intend(Box<Intent>),
    Mark {
        effect_id: String,
        to: EffectState,
        reason: String,
    },
    Observe {
        effect_id: String,
        observation: Observation,
    },
    Reconcile {
        effect_id: String,
    },
}

/// What `Cmd::Intend` writes down.
#[derive(Debug, Clone, PartialEq)]
pub struct Intent {
    pub kind: String,
    pub target: String,
    pub payload_sha256: String,
    pub idem_key: String,
    pub expect: Expect,
    pub run_id: Option<String>,
}

/// Replies of the `effect` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Intended { effect_id: String },
    State { effect_id: String, state: EffectState },
}

fn parse_state(text: &str) -> Option<EffectState> {
    EffectState::ALL.into_iter().find(|s| {
        serde_json::to_value(s)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .as_deref()
            == Some(text)
    })
}

fn name(state: EffectState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn event(effect_id: &str, e: EffectEvent) -> NewEvent {
    NewEvent {
        stream: format!("effect:{effect_id}"),
        event: Event::Effect(e),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

fn current(view: &dyn View, id: &str) -> Result<(Value, EffectState), Rejection> {
    let doc = view.entity(KIND, id).ok_or(Rejection::NotFound)?;
    let state = doc
        .get("state")
        .and_then(Value::as_str)
        .and_then(parse_state)
        .ok_or_else(|| Rejection::Conflict("The effect has no state".into()))?;
    Ok((doc, state))
}

fn moved(effect_id: &str, to: EffectState, reason: &str) -> Decision {
    let mut d = Decision::events(vec![event(
        effect_id,
        EffectEvent::StateChanged(EffectStateChanged {
            effect_id: effect_id.to_string(),
            to: name(to),
            reason: reason.to_string(),
        }),
    )]);
    d.reply = crate::Reply::Effect(Reply::State {
        effect_id: effect_id.to_string(),
        state: to,
    });
    d
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Intend(intent) => {
            let Intent {
                kind,
                target,
                payload_sha256,
                idem_key,
                expect,
                run_id,
            } = *intent;
            let earlier: Vec<EffectState> = ctx
                .view
                .query(KEY_INDEX, &[IndexArg::from(idem_key.as_str())])
                .iter()
                .filter_map(|d| d.doc.get("state").and_then(Value::as_str).and_then(parse_state))
                .collect();
            if !may_execute(&earlier) {
                return Err(Rejection::Conflict(
                    "An effect with this idempotency key already ran or has an uncertain outcome".into(),
                ));
            }
            let effect_id = new_id("effect", ctx.now, ctx.entropy);
            let mut d = Decision::events(vec![event(
                &effect_id,
                EffectEvent::Intended(Box::new(EffectIntended {
                    effect_id: effect_id.clone(),
                    kind,
                    target,
                    payload_sha256,
                    idem_key,
                    expect,
                    run_id,
                })),
            )]);
            d.reply = crate::Reply::Effect(Reply::Intended { effect_id });
            Ok(d)
        }
        Cmd::Mark { effect_id, to, reason } => {
            let (_, from) = current(ctx.view, &effect_id)?;
            if !from.may_become(to) {
                return Err(Rejection::Conflict(format!(
                    "An effect cannot go from {} to {}",
                    name(from),
                    name(to)
                )));
            }
            Ok(moved(&effect_id, to, &reason))
        }
        Cmd::Reconcile { effect_id } => {
            let (_, from) = current(ctx.view, &effect_id)?;
            if !from.may_become(EffectState::Reconciling) {
                return Err(Rejection::Conflict(format!(
                    "A {} effect is not reconciled",
                    name(from)
                )));
            }
            Ok(moved(&effect_id, EffectState::Reconciling, "read back"))
        }
        Cmd::Observe { effect_id, observation } => {
            let (doc, from) = current(ctx.view, &effect_id)?;
            if !matches!(from, EffectState::Unknown | EffectState::Reconciling) {
                return Err(Rejection::Conflict("Only an uncertain effect is observed".into()));
            }
            let expect: Expect = doc
                .get("expect")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .ok_or_else(|| Rejection::Conflict("The effect expects nothing readable".into()))?;
            let verdict = reconcile(&expect, &observation);
            let to = state_of(&verdict);
            let (verdict_name, cause) = match &verdict {
                Verdict::Confirmed => ("confirmed", None),
                Verdict::Absent => ("absent", None),
                Verdict::Unverifiable { cause } => ("unverifiable", Some(cause.clone())),
            };
            let mut events = Vec::new();
            if from == EffectState::Unknown {
                events.push(event(
                    &effect_id,
                    EffectEvent::StateChanged(EffectStateChanged {
                        effect_id: effect_id.clone(),
                        to: name(EffectState::Reconciling),
                        reason: "read back".into(),
                    }),
                ));
            }
            events.push(event(
                &effect_id,
                EffectEvent::Observed(Box::new(EffectObserved {
                    effect_id: effect_id.clone(),
                    observation,
                    verdict: verdict_name.into(),
                    cause,
                })),
            ));
            let mut d = Decision::events(events);
            d.reply = crate::Reply::Effect(Reply::State { effect_id, state: to });
            Ok(d)
        }
    }
}

/// Registration point: folds one event of the `EffectEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &EffectEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    match event {
        EffectEvent::Intended(i) => {
            map.insert("id".into(), json!(i.effect_id));
            map.insert("kind".into(), json!(i.kind));
            map.insert("target".into(), json!(i.target));
            map.insert("payload_sha256".into(), json!(i.payload_sha256));
            map.insert("idem_key".into(), json!(i.idem_key));
            map.insert("expect".into(), serde_json::to_value(&i.expect).unwrap_or(Value::Null));
            map.insert("run_id".into(), json!(i.run_id));
            map.insert("state".into(), json!("intended"));
            map.insert("reads".into(), json!(0));
        }
        EffectEvent::StateChanged(c) => {
            map.insert("state".into(), json!(c.to));
            map.insert("reason".into(), json!(c.reason));
        }
        EffectEvent::Observed(o) => {
            map.insert("state".into(), json!(o.verdict));
            map.insert("cause".into(), json!(o.cause));
            map.insert(
                "last_observation".into(),
                serde_json::to_value(&o.observation).unwrap_or(Value::Null),
            );
            let reads = map.get("reads").and_then(Value::as_u64).unwrap_or(0) + 1;
            map.insert("reads".into(), json!(reads));
        }
    }
    doc.status = map.get("state").and_then(Value::as_str).map(str::to_string);
    doc.doc = Value::Object(map);
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Command;
    use crate::pipeline::testing::World;

    fn health() -> Expect {
        Expect::Health {
            url: "https://staging.example.com/health".into(),
            revision: "r2".into(),
            previous: Some("r1".into()),
        }
    }

    fn intend(world: &mut World, key: &str) -> Result<String, Rejection> {
        let d = world.decide(Command::Effect(Cmd::Intend(Box::new(Intent {
            kind: "deploy".into(),
            target: "staging".into(),
            payload_sha256: "00".repeat(32),
            idem_key: key.into(),
            expect: health(),
            run_id: Some("run-1".into()),
        }))))?;
        match d.reply {
            crate::Reply::Effect(Reply::Intended { effect_id }) => Ok(effect_id),
            other => panic!("{other:?}"),
        }
    }

    fn mark(world: &mut World, id: &str, to: EffectState) -> Result<Decision, Rejection> {
        world.decide(Command::Effect(Cmd::Mark {
            effect_id: id.into(),
            to,
            reason: String::new(),
        }))
    }

    #[test]
    fn a_lost_deploy_is_read_back_and_a_key_never_runs_twice() {
        let mut world = World::new();
        let id = intend(&mut world, "deploy:run-1:r2").unwrap();
        for to in [EffectState::Permitted, EffectState::Executing, EffectState::Unknown] {
            mark(&mut world, &id, to).unwrap();
        }
        // Never back to executing, and the same key cannot start again while the outcome is uncertain.
        assert!(mark(&mut world, &id, EffectState::Executing).is_err());
        assert!(intend(&mut world, "deploy:run-1:r2").is_err());
        // A 403: unverifiable, never absent.
        let d = world
            .decide(Command::Effect(Cmd::Observe {
                effect_id: id.clone(),
                observation: Observation::Health {
                    status: 403,
                    revision: None,
                },
            }))
            .unwrap();
        assert_eq!(
            d.reply,
            crate::Reply::Effect(Reply::State {
                effect_id: id.clone(),
                state: EffectState::Unverifiable
            })
        );
        let doc = world.view.entity(KIND, &id).unwrap();
        assert_eq!(doc["state"], "unverifiable");
        assert_eq!(doc["cause"], "address_not_allowlisted");
        // The owner checks again from an allowlisted node: confirmed.
        world
            .decide(Command::Effect(Cmd::Reconcile { effect_id: id.clone() }))
            .unwrap();
        world
            .decide(Command::Effect(Cmd::Observe {
                effect_id: id.clone(),
                observation: Observation::Health {
                    status: 200,
                    revision: Some("r2".into()),
                },
            }))
            .unwrap();
        assert_eq!(world.view.entity(KIND, &id).unwrap()["state"], "confirmed");
        assert!(
            world.decide(Command::Effect(Cmd::Reconcile { effect_id: id })).is_err(),
            "confirmed is final"
        );
    }

    #[test]
    fn an_absent_effect_frees_its_key_for_a_new_effect_only_with_a_new_key() {
        let mut world = World::new();
        let id = intend(&mut world, "deploy:run-1:r2").unwrap();
        for to in [EffectState::Permitted, EffectState::Executing, EffectState::Unknown] {
            mark(&mut world, &id, to).unwrap();
        }
        world
            .decide(Command::Effect(Cmd::Observe {
                effect_id: id,
                observation: Observation::Health {
                    status: 200,
                    revision: Some("r1".into()),
                },
            }))
            .unwrap();
        // Absent: the old key stays spent (no replay under it); a new effect needs a new key.
        assert!(intend(&mut world, "deploy:run-1:r2").is_err());
        assert!(intend(&mut world, "deploy:run-1:r2:again").is_ok());
    }
}
