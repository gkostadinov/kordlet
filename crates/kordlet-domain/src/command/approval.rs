//! Command family `approval`: approvals and standing grants (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety surface
//! (F1).
//!
//! `Request` records an approval for a payload (T0 to T3; T4 is a human action, never an approval); a request for the
//! same subject with another payload supersedes the pending one, and the same payload again answers the pending id.
//! `Decide` is accepted only from the owner and, for an accepting T3 decision, only with a passkey assertion bound to
//! the approval's id and payload (`crate::approval::check_decision`). `Consume` spends an accepted approval once, when
//! a permit is issued for it. `Expire` closes a pending approval past its time. Grants: `CreateGrant` (owner only, at
//! most T2, effect types whose declared class is at most T2), `UseGrant` (journals each use; refused when the grant
//! does not cover the use) and `RevokeGrant`.

use kordlet_types::events::approval::{ApprovalDecided, ApprovalEvent, ApprovalRequested, GrantCreated};
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexArg, IndexSpec, NewEvent, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::approval::{AssertionProof, Grant, Principal, check_decision, grant_covers, payload_sha256};
use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::approval::{GRANT_KIND, KIND, STATUS_INDEX};
use crate::tier::{EffectClasses, Tier};
use crate::view::View;

/// The longest an approval stays pending.
pub const MAX_TTL_S: i64 = 7 * 86_400;

/// Commands of the `approval` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Request(Box<RequestArgs>),
    Decide {
        id: String,
        accepted: bool,
        principal: Principal,
        assertion: Option<AssertionProof>,
    },
    Consume {
        id: String,
        nonce: String,
    },
    Expire {
        id: String,
    },
    CreateGrant {
        grant: Box<GrantCreated>,
        principal: Principal,
    },
    UseGrant(Box<GrantUse>),
    RevokeGrant {
        id: String,
        principal: Principal,
    },
}

/// What an approval request carries.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestArgs {
    pub kind: String,
    pub tier: Tier,
    pub subject: String,
    pub payload: Value,
    pub preview: String,
    pub targets: Vec<String>,
    pub blast_radius: String,
    pub requested_by: String,
    pub ttl_s: i64,
}

/// One use of a grant.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantUse {
    pub id: String,
    pub effect_type: String,
    pub target: String,
    pub params: Value,
    pub tier: Tier,
    pub payload_sha256: String,
}

/// Replies of the `approval` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Requested { id: String, superseded: Vec<String> },
    Decided { id: String, status: String },
    Consumed { id: String },
    Expired { id: String },
    Grant { id: String },
}

fn event(kind: &kordlet_types::EntityKind, id: &str, e: ApprovalEvent, actor: &str) -> NewEvent {
    NewEvent {
        stream: format!("{}:{id}", kind.as_str()),
        event: Event::Approval(e),
        actor: actor.to_string(),
        cause: None,
        corr: None,
    }
}

fn reply(events: Vec<NewEvent>, r: Reply) -> Decision {
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Approval(r);
    d
}

fn s<'v>(doc: &'v Value, k: &str) -> &'v str {
    doc.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn principal_name(p: Principal) -> String {
    match p {
        Principal::Owner(c) => format!("owner:{}", c.as_str()),
        Principal::Agent => "agent".into(),
        Principal::Brain => "brain".into(),
        Principal::Participant => "participant".into(),
    }
}

/// The pending approvals.
pub fn pending(view: &dyn View) -> Vec<kordlet_types::EntityDoc> {
    view.query(STATUS_INDEX, &[IndexArg::from("pending")])
}

/// Pending approvals past their expiry at `now`.
pub fn due_expiries(view: &dyn View, now: TsUs) -> Vec<String> {
    pending(view)
        .into_iter()
        .filter(|d| {
            d.doc
                .get("expires_at_us")
                .and_then(Value::as_i64)
                .is_some_and(|t| t <= now.0)
        })
        .map(|d| d.id)
        .collect()
}

/// A grant document as the rules see it.
pub fn grant_of(doc: &Value) -> Grant {
    let strs = |k: &str| -> Vec<String> {
        doc.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    Grant {
        id: s(doc, "id").to_string(),
        tier_ceiling: Tier::parse(s(doc, "tier_ceiling")).unwrap_or(Tier::T0),
        effect_types: strs("effect_types"),
        targets: strs("targets"),
        constraints: doc
            .get("constraints")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        rate: doc.get("rate").and_then(Value::as_u64).unwrap_or(0) as u32,
        window_s: doc.get("window_s").and_then(Value::as_i64).unwrap_or(0),
        expires_at_us: doc.get("expires_at_us").and_then(Value::as_i64).unwrap_or(0),
        revoked: doc.get("revoked").and_then(Value::as_bool).unwrap_or(false),
        uses: doc
            .get("uses")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default(),
    }
}

/// Whether the owner has accepted at least two identical tier 2 approvals (same effect type and targets) outside a
/// grant: the second tap offers "always allow this on this target" as a grant.
pub fn suggests_grant(view: &dyn View, approval: &Value) -> bool {
    let effect = approval.get("payload").and_then(|p| p.get("effect_type")).cloned();
    let targets = approval.get("targets").cloned();
    s(approval, "tier") == "T2"
        && view
            .query(STATUS_INDEX, &[IndexArg::from("accepted")])
            .into_iter()
            .chain(view.query(STATUS_INDEX, &[IndexArg::from("consumed")]))
            .filter(|d| {
                s(&d.doc, "tier") == "T2"
                    && d.doc.get("payload").and_then(|p| p.get("effect_type")).cloned() == effect
                    && d.doc.get("targets").cloned() == targets
            })
            .count()
            >= 2
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let now = ctx.now.0;
    match cmd {
        Cmd::Request(args) => {
            let RequestArgs {
                kind,
                tier,
                subject,
                payload,
                preview,
                targets,
                blast_radius,
                requested_by,
                ttl_s,
            } = *args;
            if tier == Tier::T4 {
                return Err(Rejection::BadRequest("T4 is a human action, never an approval".into()));
            }
            if subject.trim().is_empty() || !payload.is_object() {
                return Err(Rejection::BadRequest(
                    "an approval needs a subject and a payload object".into(),
                ));
            }
            let hash = payload_sha256(&payload);
            let open: Vec<_> = pending(ctx.view)
                .into_iter()
                .filter(|d| s(&d.doc, "subject") == subject)
                .collect();
            if let Some(same) = open.iter().find(|d| s(&d.doc, "payload_sha256") == hash) {
                return Ok(reply(
                    Vec::new(),
                    Reply::Requested {
                        id: same.id.clone(),
                        superseded: Vec::new(),
                    },
                ));
            }
            let id = new_id("ap", ctx.now, ctx.entropy);
            let mut events: Vec<NewEvent> = open
                .iter()
                .map(|d| {
                    event(
                        &KIND,
                        &d.id,
                        ApprovalEvent::Superseded {
                            id: d.id.clone(),
                            by_id: id.clone(),
                        },
                        &requested_by,
                    )
                })
                .collect();
            let superseded = open.iter().map(|d| d.id.clone()).collect();
            events.push(event(
                &KIND,
                &id,
                ApprovalEvent::Requested(Box::new(ApprovalRequested {
                    id: id.clone(),
                    kind,
                    tier: tier.as_str().into(),
                    subject,
                    payload,
                    payload_sha256: hash,
                    preview: preview.chars().take(2_000).collect(),
                    targets,
                    blast_radius,
                    requested_by: requested_by.clone(),
                    expires_at_us: now + ttl_s.clamp(60, MAX_TTL_S) * 1_000_000,
                })),
                &requested_by,
            ));
            Ok(reply(events, Reply::Requested { id, superseded }))
        }
        Cmd::Decide {
            id,
            accepted,
            principal,
            assertion,
        } => {
            let doc = ctx.view.entity(KIND, &id).ok_or(Rejection::NotFound)?;
            if s(&doc, "status") != "pending" {
                return Err(Rejection::Conflict("The approval is no longer pending".into()));
            }
            if doc
                .get("expires_at_us")
                .and_then(Value::as_i64)
                .is_some_and(|t| t <= now)
            {
                return Err(Rejection::Conflict("The approval has expired".into()));
            }
            let tier = Tier::parse(s(&doc, "tier")).unwrap_or(Tier::T3);
            check_decision(
                principal,
                accepted,
                tier,
                &id,
                s(&doc, "payload_sha256"),
                assertion.as_ref(),
                now,
            )
            .map_err(|e| match principal {
                Principal::Owner(_) => Rejection::BadRequest(e.to_string()),
                _ => Rejection::Forbidden(e.to_string()),
            })?;
            let channel = match principal {
                Principal::Owner(c) => c.as_str().to_string(),
                _ => String::new(),
            };
            let status = if accepted { "accepted" } else { "declined" };
            let by = principal_name(principal);
            Ok(reply(
                vec![event(
                    &KIND,
                    &id,
                    ApprovalEvent::Decided(ApprovalDecided {
                        id: id.clone(),
                        accepted,
                        channel,
                        by: by.clone(),
                        assertion: assertion.is_some(),
                        at_us: now,
                    }),
                    &by,
                )],
                Reply::Decided {
                    id,
                    status: status.into(),
                },
            ))
        }
        Cmd::Consume { id, nonce } => {
            let doc = ctx.view.entity(KIND, &id).ok_or(Rejection::NotFound)?;
            if s(&doc, "status") != "accepted" {
                return Err(Rejection::Conflict(
                    "Only an accepted approval is consumed, once".into(),
                ));
            }
            if doc
                .get("expires_at_us")
                .and_then(Value::as_i64)
                .is_some_and(|t| t <= now)
            {
                return Err(Rejection::Conflict("The approval has expired".into()));
            }
            Ok(reply(
                vec![event(
                    &KIND,
                    &id,
                    ApprovalEvent::Consumed {
                        id: id.clone(),
                        nonce,
                        at_us: now,
                    },
                    "system",
                )],
                Reply::Consumed { id },
            ))
        }
        Cmd::Expire { id } => {
            let doc = ctx.view.entity(KIND, &id).ok_or(Rejection::NotFound)?;
            if s(&doc, "status") != "pending" {
                return Err(Rejection::Conflict("The approval is no longer pending".into()));
            }
            Ok(reply(
                vec![event(&KIND, &id, ApprovalEvent::Expired { id: id.clone() }, "system")],
                Reply::Expired { id },
            ))
        }
        Cmd::CreateGrant { grant, principal } => {
            if !matches!(principal, Principal::Owner(_)) {
                return Err(Rejection::Forbidden("only the owner creates grants".into()));
            }
            let ceiling = Tier::parse(&grant.tier_ceiling).unwrap_or(Tier::T3);
            if ceiling >= Tier::T3 {
                return Err(Rejection::BadRequest("grants never cover T3 or above".into()));
            }
            let classes = EffectClasses::builtin();
            if grant.effect_types.is_empty()
                || grant.targets.is_empty()
                || grant.rate == 0
                || grant.window_s <= 0
                || grant.expires_at_us <= now
            {
                return Err(Rejection::BadRequest(
                    "a grant names effect types, targets, a rate, a window and a future expiry".into(),
                ));
            }
            if grant
                .effect_types
                .iter()
                .any(|e| classes.classes.get(e).is_none_or(|t| *t >= Tier::T3) && !classes.exec.contains(e))
            {
                return Err(Rejection::BadRequest(
                    "a grant covers only effect types declared at T2 or below".into(),
                ));
            }
            let id = if grant.id.is_empty() {
                new_id("grant", ctx.now, ctx.entropy)
            } else {
                grant.id.clone()
            };
            if ctx.view.entity(GRANT_KIND, &id).is_some() {
                return Err(Rejection::Conflict("The grant exists".into()));
            }
            let mut g = *grant;
            g.id = id.clone();
            g.by = principal_name(principal);
            let by = g.by.clone();
            Ok(reply(
                vec![event(&GRANT_KIND, &id, ApprovalEvent::GrantCreated(Box::new(g)), &by)],
                Reply::Grant { id },
            ))
        }
        Cmd::UseGrant(u) => {
            let GrantUse {
                id,
                effect_type,
                target,
                params,
                tier,
                payload_sha256,
            } = *u;
            let doc = ctx.view.entity(GRANT_KIND, &id).ok_or(Rejection::NotFound)?;
            grant_covers(&grant_of(&doc), tier, &effect_type, &target, &params, now)
                .map_err(|e| Rejection::Conflict(e.to_string()))?;
            Ok(reply(
                vec![event(
                    &GRANT_KIND,
                    &id,
                    ApprovalEvent::GrantUsed {
                        id: id.clone(),
                        effect_type,
                        target,
                        payload_sha256,
                        at_us: now,
                    },
                    "system",
                )],
                Reply::Grant { id },
            ))
        }
        Cmd::RevokeGrant { id, principal } => {
            if !matches!(principal, Principal::Owner(_)) {
                return Err(Rejection::Forbidden("only the owner revokes grants".into()));
            }
            ctx.view.entity(GRANT_KIND, &id).ok_or(Rejection::NotFound)?;
            let by = principal_name(principal);
            Ok(reply(
                vec![event(
                    &GRANT_KIND,
                    &id,
                    ApprovalEvent::GrantRevoked {
                        id: id.clone(),
                        by: by.clone(),
                    },
                    &by,
                )],
                Reply::Grant { id },
            ))
        }
    }
}

/// Registration point: folds one event of the `ApprovalEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &ApprovalEvent) {
    let mut map: Map<String, Value> = doc.doc.as_object().cloned().unwrap_or_default();
    let set_status = |map: &mut Map<String, Value>, s: &str| {
        map.insert("status".into(), json!(s));
    };
    match event {
        ApprovalEvent::Requested(r) => {
            if let Value::Object(fields) = serde_json::to_value(r.as_ref()).unwrap_or(Value::Null) {
                map.extend(fields);
            }
            set_status(&mut map, "pending");
        }
        ApprovalEvent::Decided(d) => {
            set_status(&mut map, if d.accepted { "accepted" } else { "declined" });
            map.insert("decision".into(), serde_json::to_value(d).unwrap_or(Value::Null));
        }
        ApprovalEvent::Superseded { by_id, .. } => {
            set_status(&mut map, "superseded");
            map.insert("superseded_by".into(), json!(by_id));
        }
        ApprovalEvent::Expired { .. } => set_status(&mut map, "expired"),
        ApprovalEvent::Consumed { nonce, at_us, .. } => {
            set_status(&mut map, "consumed");
            map.insert("consumed".into(), json!({"nonce": nonce, "at_us": at_us}));
        }
        ApprovalEvent::GrantCreated(g) => {
            if let Value::Object(fields) = serde_json::to_value(g.as_ref()).unwrap_or(Value::Null) {
                map.extend(fields);
            }
            map.insert("revoked".into(), json!(false));
            map.insert("uses".into(), json!([]));
        }
        ApprovalEvent::GrantUsed { at_us, .. } => {
            let uses = map.entry("uses").or_insert_with(|| json!([]));
            if let Some(a) = uses.as_array_mut() {
                a.push(json!(at_us));
                if a.len() > 1_000 {
                    a.drain(..a.len() - 1_000);
                }
            }
        }
        ApprovalEvent::GrantRevoked { .. } => {
            map.insert("revoked".into(), json!(true));
        }
    }
    doc.status = map.get("status").and_then(Value::as_str).map(str::to_string);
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

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::Entropy;

    use super::*;
    use crate::approval::{Channel, t3_challenge};
    use crate::engine::{Actor, Command};
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    struct World {
        view: MemView,
        now: i64,
        entropy: Counter,
    }

    impl World {
        fn run(&mut self, cmd: Cmd) -> Result<crate::Reply, Rejection> {
            let config = Config::default();
            let flags = Flags::none();
            let mut ctx = Ctx {
                view: &self.view,
                now: TsUs(self.now),
                config: &config,
                flags: &flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            };
            let d = crate::engine::decide(&mut ctx, Submission::new(Command::Approval(cmd), Actor::new("test")))?;
            self.view.apply_events(&d.events);
            Ok(d.reply)
        }
    }

    fn request(subject: &str, payload: Value, tier: Tier) -> Cmd {
        Cmd::Request(Box::new(RequestArgs {
            kind: "effect".into(),
            tier,
            subject: subject.into(),
            payload,
            preview: "p".into(),
            targets: vec!["host:lab".into()],
            blast_radius: "host".into(),
            requested_by: "agent".into(),
            ttl_s: 3600,
        }))
    }

    fn id_of(r: crate::Reply) -> String {
        match r {
            crate::Reply::Approval(Reply::Requested { id, .. }) => id,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_changed_payload_supersedes_and_only_the_owner_decides_once() {
        let mut w = World {
            view: MemView::new(),
            now: 1_000_000,
            entropy: Counter(0),
        };
        let a = id_of(
            w.run(request(
                "run:r1",
                json!({"effect_type": "deploy.run", "head": "a"}),
                Tier::T2,
            ))
            .unwrap(),
        );
        let again = id_of(
            w.run(request(
                "run:r1",
                json!({"effect_type": "deploy.run", "head": "a"}),
                Tier::T2,
            ))
            .unwrap(),
        );
        assert_eq!(a, again, "the same payload answers the pending approval");
        let b = id_of(
            w.run(request(
                "run:r1",
                json!({"effect_type": "deploy.run", "head": "b"}),
                Tier::T2,
            ))
            .unwrap(),
        );
        assert_eq!(w.view.entity(KIND, &a).unwrap()["status"], "superseded");
        for who in [Principal::Agent, Principal::Brain, Principal::Participant] {
            let r = w.run(Cmd::Decide {
                id: b.clone(),
                accepted: true,
                principal: who,
                assertion: None,
            });
            assert!(matches!(r, Err(Rejection::Forbidden(_))), "{who:?}");
        }
        w.run(Cmd::Decide {
            id: b.clone(),
            accepted: true,
            principal: Principal::Owner(Channel::Cli),
            assertion: None,
        })
        .unwrap();
        w.run(Cmd::Consume {
            id: b.clone(),
            nonce: "n1".into(),
        })
        .unwrap();
        assert!(
            w.run(Cmd::Consume {
                id: b.clone(),
                nonce: "n2".into()
            })
            .is_err(),
            "consumed once"
        );
        assert!(
            w.run(request("run:r2", json!({"effect_type": "payment.make"}), Tier::T4))
                .is_err()
        );
    }

    #[test]
    fn a_t3_acceptance_needs_its_own_assertion_and_expiry_is_honoured() {
        let mut w = World {
            view: MemView::new(),
            now: 1_000_000,
            entropy: Counter(0),
        };
        let x = id_of(
            w.run(request("host:lab", json!({"effect_type": "host.reboot"}), Tier::T3))
                .unwrap(),
        );
        let y = id_of(
            w.run(request("host:other", json!({"effect_type": "host.reboot"}), Tier::T3))
                .unwrap(),
        );
        let hash_y = w.view.entity(KIND, &y).unwrap()["payload_sha256"]
            .as_str()
            .unwrap()
            .to_string();
        let for_y = AssertionProof {
            challenge: t3_challenge(&y, &hash_y),
            started_us: w.now,
        };
        assert!(
            w.run(Cmd::Decide {
                id: x.clone(),
                accepted: true,
                principal: Principal::Owner(Channel::Web),
                assertion: Some(for_y.clone()),
            })
            .is_err(),
            "an assertion for one approval cannot decide another"
        );
        w.run(Cmd::Decide {
            id: y.clone(),
            accepted: true,
            principal: Principal::Owner(Channel::Web),
            assertion: Some(for_y),
        })
        .unwrap();
        w.now += 3_601_000_000;
        assert_eq!(due_expiries(&w.view, TsUs(w.now)), std::slice::from_ref(&x));
        w.run(Cmd::Expire { id: x.clone() }).unwrap();
        assert_eq!(w.view.entity(KIND, &x).unwrap()["status"], "expired");
        assert!(
            w.run(Cmd::Consume {
                id: y,
                nonce: "n".into()
            })
            .is_err(),
            "an expired acceptance is not consumed"
        );
    }

    #[test]
    fn grants_are_owner_only_at_most_t2_and_journal_each_use() {
        let mut w = World {
            view: MemView::new(),
            now: 1_000_000,
            entropy: Counter(0),
        };
        let g = |ceiling: &str, effects: &[&str]| GrantCreated {
            id: String::new(),
            tier_ceiling: ceiling.into(),
            effect_types: effects.iter().map(|e| e.to_string()).collect(),
            targets: vec!["vm:lab/1".into()],
            constraints: Map::new(),
            invariants: vec![],
            rate: 1,
            window_s: 3600,
            expires_at_us: 10_000_000_000,
            by: String::new(),
        };
        let create = |grant: GrantCreated, principal| Cmd::CreateGrant {
            grant: Box::new(grant),
            principal,
        };
        assert!(w.run(create(g("T2", &["vm.start"]), Principal::Brain)).is_err());
        assert!(
            w.run(create(g("T3", &["vm.start"]), Principal::Owner(Channel::Web)))
                .is_err()
        );
        assert!(
            w.run(create(g("T2", &["host.reboot"]), Principal::Owner(Channel::Web)))
                .is_err()
        );
        let id = match w
            .run(create(g("T2", &["vm.start"]), Principal::Owner(Channel::Web)))
            .unwrap()
        {
            crate::Reply::Approval(Reply::Grant { id }) => id,
            other => panic!("{other:?}"),
        };
        let use_it = |id: &str| {
            Cmd::UseGrant(Box::new(GrantUse {
                id: id.into(),
                effect_type: "vm.start".into(),
                target: "vm:lab/1".into(),
                params: json!({}),
                tier: Tier::T2,
                payload_sha256: "a".repeat(64),
            }))
        };
        w.run(use_it(&id)).unwrap();
        assert!(w.run(use_it(&id)).is_err(), "the rate is one per hour");
        assert_eq!(
            w.view.entity(GRANT_KIND, &id).unwrap()["uses"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        w.run(Cmd::RevokeGrant {
            id: id.clone(),
            principal: Principal::Owner(Channel::Web),
        })
        .unwrap();
        w.now += 3_700_000_000;
        assert!(w.run(use_it(&id)).is_err(), "a revoked grant covers nothing");
    }
}
