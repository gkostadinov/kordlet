//! Command family `resource`: resources and leases (`ARCHITECTURE.md` 8.3, P8-03). A frozen safety surface (F9).
//!
//! `Define` adds a resource. `Acquire` grants a lease when `crate::resource::may_acquire` allows it and hands out the
//! next fence. `Renew` needs the lease's current fence. `Release` by the holder needs the fence too. `MarkExpired`
//! (the controller's sweep) turns an active lease past its time into `expired_unreleased`, which still holds the
//! resource. `AutoRelease` frees an `expired_unreleased` Kordlet lease only with the end-of-attempt evidence;
//! `ReleaseExternal` frees an external holder's lease only on the owner's consumed T3 approval. `Hold` starts a hold
//! budget with the safe-release steps; `Stop` and `Restore` take a resource out of service after a failed provider
//! release and back.

use kordlet_types::events::resource::{LeaseAcquired, LeaseReleased, ResourceDefined, ResourceEvent};
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexArg, IndexSpec, NewEvent, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::resource::{HOLDER_INDEX, KIND};
use crate::resource::{EndEvidence, Kind, auto_release_allowed, leases_of, may_acquire};
use crate::view::View;

/// The longest a lease's time-to-live may be.
pub const MAX_TTL_S: i64 = 24 * 3600;

/// Commands of the `resource` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Define {
        id: String,
        kind: String,
        capacity: f64,
    },
    Acquire(Box<AcquireArgs>),
    Renew {
        resource: String,
        lease_id: String,
        fence: u64,
        ttl_s: i64,
    },
    Release {
        resource: String,
        lease_id: String,
        fence: u64,
        receipt: Option<String>,
    },
    MarkExpired {
        resource: String,
        lease_id: String,
    },
    AutoRelease {
        resource: String,
        lease_id: String,
        evidence: EndEvidence,
    },
    ReleaseExternal {
        resource: String,
        lease_id: String,
        /// The consumed T3 approval of the owner's release.
        approval_id: String,
    },
    Hold {
        resource: String,
        lease_id: String,
        budget_s: i64,
        safe_release: Vec<String>,
    },
    Stop {
        resource: String,
        reason: String,
    },
    Restore {
        resource: String,
        by: String,
    },
}

/// What a lease request carries.
#[derive(Debug, Clone, PartialEq)]
pub struct AcquireArgs {
    pub resource: String,
    /// `kordlet:<step>:<attempt>` or `external:<session>`.
    pub holder: String,
    pub mode: String,
    pub amount: f64,
    pub ttl_s: i64,
    pub proof_sha256: Option<String>,
    pub epoch: u64,
}

/// Replies of the `resource` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Lease { lease_id: String, fence: u64 },
    Done { resource: String },
}

fn event(resource: &str, e: ResourceEvent, actor: &str) -> NewEvent {
    NewEvent {
        stream: format!("{}:{resource}", KIND.as_str()),
        event: Event::Resource(e),
        actor: actor.to_string(),
        cause: None,
        corr: None,
    }
}

fn done(events: Vec<NewEvent>, resource: String) -> Decision {
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Resource(Reply::Done { resource });
    d
}

fn lease_doc<'a>(doc: &'a Value, lease_id: &str) -> Option<&'a Value> {
    doc.get("leases").and_then(|l| l.get(lease_id))
}

fn state_of(doc: &Value, lease_id: &str) -> String {
    lease_doc(doc, lease_id)
        .and_then(|l| l.get("state").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

/// The resources whose live leases `holder` holds: a run ends with none of them.
pub fn owned_by(view: &dyn View, holder: &str) -> Vec<String> {
    view.query(HOLDER_INDEX, &[IndexArg::from(holder)])
        .into_iter()
        .map(|d| d.id)
        .collect()
}

/// Active leases past their time at `now`: `(resource, lease)` pairs the controller marks `expired_unreleased`.
pub fn due_expiries(docs: &[EntityDoc], now: TsUs) -> Vec<(String, String)> {
    docs.iter()
        .flat_map(|d| {
            leases_of(&d.doc)
                .into_iter()
                .filter(|l| l.state == "active" && l.until_us <= now.0)
                .map(|l| (d.id.clone(), l.id))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn released(
    resource: &str,
    lease_id: &str,
    by: &str,
    basis: Value,
    receipt: Option<String>,
    now: i64,
) -> ResourceEvent {
    ResourceEvent::Released(Box::new(LeaseReleased {
        resource: resource.to_string(),
        lease_id: lease_id.to_string(),
        by: by.to_string(),
        basis,
        receipt,
        at_us: now,
    }))
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let now = ctx.now.0;
    let doc_of = |view: &dyn View, id: &str| view.entity(KIND, id).ok_or(Rejection::NotFound);
    match cmd {
        Cmd::Define { id, kind, capacity } => {
            if Kind::parse(&kind).is_none() || !capacity.is_finite() || capacity <= 0.0 || id.trim().is_empty() {
                return Err(Rejection::BadRequest(
                    "a resource needs an id, a known kind and a positive capacity".into(),
                ));
            }
            if ctx.view.entity(KIND, &id).is_some() {
                return Err(Rejection::Conflict("The resource exists".into()));
            }
            Ok(done(
                vec![event(
                    &id,
                    ResourceEvent::Defined(ResourceDefined {
                        id: id.clone(),
                        kind,
                        capacity,
                    }),
                    "owner",
                )],
                id,
            ))
        }
        Cmd::Acquire(args) => {
            let a = *args;
            let doc = doc_of(ctx.view, &a.resource)?;
            let kind = Kind::parse(doc.get("kind").and_then(Value::as_str).unwrap_or(""))
                .ok_or(Rejection::Conflict("unknown resource kind".into()))?;
            if !(a.holder.starts_with("kordlet:") || a.holder.starts_with("external:")) {
                return Err(Rejection::BadRequest(
                    "a holder is kordlet:<step>:<attempt> or external:<session>".into(),
                ));
            }
            if kind == Kind::ProviderProved && a.proof_sha256.is_none() {
                return Err(Rejection::BadRequest(
                    "a provider-proved resource needs the provider's proof".into(),
                ));
            }
            let capacity = doc.get("capacity").and_then(Value::as_f64).unwrap_or(1.0);
            let stopped = doc.get("stopped").and_then(Value::as_str);
            let amount = if kind == Kind::Capacity { a.amount } else { 1.0 };
            may_acquire(kind, capacity, &leases_of(&doc), amount, stopped)
                .map_err(|e| Rejection::Conflict(e.to_string()))?;
            let fence = doc.get("fence").and_then(Value::as_u64).unwrap_or(0) + 1;
            let lease_id = new_id("lease", ctx.now, ctx.entropy);
            let e = ResourceEvent::Acquired(Box::new(LeaseAcquired {
                resource: a.resource.clone(),
                lease_id: lease_id.clone(),
                holder: a.holder.clone(),
                mode: a.mode,
                amount,
                fence,
                acquired_at_us: now,
                ttl_s: a.ttl_s.clamp(1, MAX_TTL_S),
                proof_sha256: a.proof_sha256,
                epoch: a.epoch,
            }));
            let mut d = Decision::events(vec![event(&a.resource, e, &a.holder)]);
            d.reply = crate::Reply::Resource(Reply::Lease { lease_id, fence });
            Ok(d)
        }
        Cmd::Renew {
            resource,
            lease_id,
            fence,
            ttl_s,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            let l = lease_doc(&doc, &lease_id).ok_or(Rejection::NotFound)?;
            if l.get("state").and_then(Value::as_str) != Some("active") {
                return Err(Rejection::Conflict("Only an active lease is renewed".into()));
            }
            if l.get("fence").and_then(Value::as_u64) != Some(fence) {
                return Err(Rejection::Conflict("The lease's fence has moved on".into()));
            }
            let until = now + ttl_s.clamp(1, MAX_TTL_S) * 1_000_000;
            Ok(done(
                vec![event(
                    &resource,
                    ResourceEvent::Renewed {
                        resource: resource.clone(),
                        lease_id,
                        until_us: until,
                    },
                    "system",
                )],
                resource,
            ))
        }
        Cmd::Release {
            resource,
            lease_id,
            fence,
            receipt,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            let l = lease_doc(&doc, &lease_id).ok_or(Rejection::NotFound)?;
            if !matches!(
                l.get("state").and_then(Value::as_str),
                Some("active" | "expired_unreleased")
            ) {
                return Err(Rejection::Conflict("The lease is already released".into()));
            }
            if l.get("fence").and_then(Value::as_u64) != Some(fence) {
                return Err(Rejection::Conflict("The lease's fence has moved on".into()));
            }
            let holder = l.get("holder").and_then(Value::as_str).unwrap_or_default().to_string();
            Ok(done(
                vec![event(
                    &resource,
                    released(&resource, &lease_id, "holder", json!({"fence": fence}), receipt, now),
                    &holder,
                )],
                resource,
            ))
        }
        Cmd::MarkExpired { resource, lease_id } => {
            let doc = doc_of(ctx.view, &resource)?;
            let l = lease_doc(&doc, &lease_id).ok_or(Rejection::NotFound)?;
            if l.get("state").and_then(Value::as_str) != Some("active")
                || l.get("until_us").and_then(Value::as_i64).is_none_or(|t| t > now)
            {
                return Err(Rejection::Conflict("The lease is not past its time".into()));
            }
            Ok(done(
                vec![event(
                    &resource,
                    ResourceEvent::Expired {
                        resource: resource.clone(),
                        lease_id,
                        at_us: now,
                    },
                    "system",
                )],
                resource,
            ))
        }
        Cmd::AutoRelease {
            resource,
            lease_id,
            evidence,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            let lease = leases_of(&doc)
                .into_iter()
                .find(|l| l.id == lease_id)
                .ok_or(Rejection::NotFound)?;
            if !auto_release_allowed(&lease, evidence) {
                return Err(Rejection::Conflict(
                    "Only an expired Kordlet lease with proof that its attempt ended is released automatically".into(),
                ));
            }
            let basis = json!({"attempt_fenced": evidence.attempt_fenced, "new_boot_id": evidence.new_boot_id,
                "process_tree_gone": evidence.process_tree_gone});
            Ok(done(
                vec![event(
                    &resource,
                    released(&resource, &lease_id, "auto", basis, None, now),
                    "system",
                )],
                resource,
            ))
        }
        Cmd::ReleaseExternal {
            resource,
            lease_id,
            approval_id,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            if !matches!(state_of(&doc, &lease_id).as_str(), "active" | "expired_unreleased") {
                return Err(Rejection::Conflict("The lease is already released".into()));
            }
            // The owner's release of an external holder's lease is T3: its approval must be consumed, for this lease.
            let approval = ctx
                .view
                .entity(crate::entities::approval::KIND, &approval_id)
                .ok_or_else(|| {
                    Rejection::Forbidden("an external lease is released only on the owner's approval".into())
                })?;
            let subject_ok =
                approval.get("subject").and_then(Value::as_str) == Some(&format!("lease:{resource}:{lease_id}"));
            if approval.get("status").and_then(Value::as_str) != Some("consumed")
                || approval.get("tier").and_then(Value::as_str) != Some("T3")
                || !subject_ok
            {
                return Err(Rejection::Forbidden(
                    "the approval does not cover releasing this lease".into(),
                ));
            }
            Ok(done(
                vec![event(
                    &resource,
                    released(
                        &resource,
                        &lease_id,
                        "owner",
                        json!({"approval": approval_id}),
                        None,
                        now,
                    ),
                    "owner",
                )],
                resource,
            ))
        }
        Cmd::Hold {
            resource,
            lease_id,
            budget_s,
            safe_release,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            if !matches!(state_of(&doc, &lease_id).as_str(), "active" | "expired_unreleased") {
                return Err(Rejection::Conflict("Only a held lease gets a hold budget".into()));
            }
            if budget_s <= 0 || budget_s > MAX_TTL_S || safe_release.is_empty() {
                return Err(Rejection::BadRequest(
                    "a hold budget has a bounded time and safe-release steps".into(),
                ));
            }
            let until = now + budget_s * 1_000_000;
            Ok(done(
                vec![event(
                    &resource,
                    ResourceEvent::Held {
                        resource: resource.clone(),
                        lease_id,
                        until_us: until,
                        safe_release,
                    },
                    "system",
                )],
                resource,
            ))
        }
        Cmd::Stop { resource, reason } => {
            doc_of(ctx.view, &resource)?;
            Ok(done(
                vec![event(
                    &resource,
                    ResourceEvent::Stopped {
                        resource: resource.clone(),
                        reason,
                    },
                    "system",
                )],
                resource,
            ))
        }
        Cmd::Restore { resource, by } => {
            let doc = doc_of(ctx.view, &resource)?;
            if doc.get("stopped").is_none_or(Value::is_null) {
                return Err(Rejection::Conflict("The resource is not stopped".into()));
            }
            Ok(done(
                vec![event(
                    &resource,
                    ResourceEvent::Restored {
                        resource: resource.clone(),
                        by: by.clone(),
                    },
                    &by,
                )],
                resource,
            ))
        }
    }
}

/// Registration point: folds one event of the `ResourceEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &ResourceEvent) {
    let mut map: Map<String, Value> = doc.doc.as_object().cloned().unwrap_or_default();
    let set_lease = |map: &mut Map<String, Value>, lease_id: &str, f: &dyn Fn(&mut Map<String, Value>)| {
        let leases = map.entry("leases").or_insert_with(|| json!({}));
        if let Some(l) = leases.get_mut(lease_id).and_then(Value::as_object_mut) {
            f(l);
        }
    };
    match event {
        ResourceEvent::Defined(d) => {
            map.insert("id".into(), json!(d.id));
            map.insert("kind".into(), json!(d.kind));
            map.insert("capacity".into(), json!(d.capacity));
            map.entry("fence").or_insert(json!(0));
            map.entry("stopped").or_insert(Value::Null);
            map.entry("leases").or_insert_with(|| json!({}));
        }
        ResourceEvent::Acquired(a) => {
            let fence = map.get("fence").and_then(Value::as_u64).unwrap_or(0).max(a.fence);
            map.insert("fence".into(), json!(fence));
            let leases = map.entry("leases").or_insert_with(|| json!({}));
            if let Some(m) = leases.as_object_mut() {
                // Released leases are kept for the history, at most 100.
                if m.len() >= 100 {
                    let gone: Vec<String> = m
                        .iter()
                        .filter(|(_, l)| l.get("state").and_then(Value::as_str) == Some("released"))
                        .map(|(k, _)| k.clone())
                        .take(m.len() + 1 - 100)
                        .collect();
                    for k in gone {
                        m.remove(&k);
                    }
                }
                m.insert(
                    a.lease_id.clone(),
                    json!({"holder": a.holder, "mode": a.mode, "amount": a.amount, "fence": a.fence,
                        "acquired_at_us": a.acquired_at_us, "until_us": a.acquired_at_us + a.ttl_s * 1_000_000,
                        "state": "active", "proof_sha256": a.proof_sha256, "epoch": a.epoch, "hold": null}),
                );
            }
        }
        ResourceEvent::Renewed { lease_id, until_us, .. } => {
            set_lease(&mut map, lease_id, &|l| {
                l.insert("until_us".into(), json!(until_us));
            });
        }
        ResourceEvent::Expired { lease_id, .. } => {
            set_lease(&mut map, lease_id, &|l| {
                if l.get("state").and_then(Value::as_str) == Some("active") {
                    l.insert("state".into(), json!("expired_unreleased"));
                }
            });
        }
        ResourceEvent::Released(r) => {
            set_lease(&mut map, &r.lease_id, &|l| {
                l.insert("state".into(), json!("released"));
                l.insert(
                    "released".into(),
                    json!({"by": r.by, "basis": r.basis, "receipt": r.receipt, "at_us": r.at_us}),
                );
            });
        }
        ResourceEvent::Held {
            lease_id,
            until_us,
            safe_release,
            ..
        } => {
            set_lease(&mut map, lease_id, &|l| {
                l.insert(
                    "hold".into(),
                    json!({"until_us": until_us, "safe_release": safe_release}),
                );
            });
        }
        ResourceEvent::Stopped { reason, .. } => {
            map.insert("stopped".into(), json!(reason));
        }
        ResourceEvent::Restored { .. } => {
            map.insert("stopped".into(), Value::Null);
        }
    }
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
        fn new() -> World {
            World {
                view: MemView::new(),
                now: 1_000_000,
                entropy: Counter(0),
            }
        }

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
            let d = crate::engine::decide(&mut ctx, Submission::new(Command::Resource(cmd), Actor::new("test")))?;
            self.view.apply_events(&d.events);
            Ok(d.reply)
        }

        fn acquire(&mut self, holder: &str) -> Result<(String, u64), Rejection> {
            match self.run(Cmd::Acquire(Box::new(AcquireArgs {
                resource: "vm:lab".into(),
                holder: holder.into(),
                mode: "exclusive".into(),
                amount: 1.0,
                ttl_s: 60,
                proof_sha256: None,
                epoch: 1,
            })))? {
                crate::Reply::Resource(Reply::Lease { lease_id, fence }) => Ok((lease_id, fence)),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn an_expired_lease_reaches_no_other_holder_without_a_release_event() {
        let mut w = World::new();
        w.run(Cmd::Define {
            id: "vm:lab".into(),
            kind: "exclusive".into(),
            capacity: 1.0,
        })
        .unwrap();
        let (lease, fence) = w.acquire("kordlet:s1:1").unwrap();
        assert_eq!(fence, 1);
        assert!(w.acquire("kordlet:s2:1").is_err(), "held");
        w.now += 61_000_000;
        w.run(Cmd::MarkExpired {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
        })
        .unwrap();
        assert!(w.acquire("kordlet:s2:1").is_err(), "expired is not free");
        assert!(
            w.run(Cmd::AutoRelease {
                resource: "vm:lab".into(),
                lease_id: lease.clone(),
                evidence: EndEvidence {
                    attempt_fenced: true,
                    new_boot_id: false,
                    process_tree_gone: true
                },
            })
            .is_err(),
            "partial evidence"
        );
        w.run(Cmd::AutoRelease {
            resource: "vm:lab".into(),
            lease_id: lease,
            evidence: EndEvidence {
                attempt_fenced: true,
                new_boot_id: true,
                process_tree_gone: true,
            },
        })
        .unwrap();
        let (_, fence2) = w.acquire("kordlet:s2:1").unwrap();
        assert_eq!(fence2, 2, "the fence moves on");
        assert_eq!(owned_by(&w.view, "kordlet:s2:1"), ["vm:lab"]);
        assert!(owned_by(&w.view, "kordlet:s1:1").is_empty());
    }

    #[test]
    fn a_stale_external_lease_is_reported_and_never_taken() {
        let mut w = World::new();
        w.run(Cmd::Define {
            id: "vm:lab".into(),
            kind: "exclusive".into(),
            capacity: 1.0,
        })
        .unwrap();
        let (lease, _) = w.acquire("external:session-7").unwrap();
        w.now += 61_000_000;
        w.run(Cmd::MarkExpired {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
        })
        .unwrap();
        let all = EndEvidence {
            attempt_fenced: true,
            new_boot_id: true,
            process_tree_gone: true,
        };
        assert!(
            w.run(Cmd::AutoRelease {
                resource: "vm:lab".into(),
                lease_id: lease.clone(),
                evidence: all
            })
            .is_err()
        );
        assert!(
            w.run(Cmd::ReleaseExternal {
                resource: "vm:lab".into(),
                lease_id: lease,
                approval_id: "ap-none".into()
            })
            .is_err(),
            "only on the owner's consumed T3 approval"
        );
        assert!(w.acquire("kordlet:s2:1").is_err());
    }

    #[test]
    fn a_stopped_slot_takes_no_lease_and_a_stale_fence_cannot_renew_or_release() {
        let mut w = World::new();
        w.run(Cmd::Define {
            id: "vm:lab".into(),
            kind: "exclusive".into(),
            capacity: 1.0,
        })
        .unwrap();
        let (lease, fence) = w.acquire("kordlet:s1:1").unwrap();
        assert!(
            w.run(Cmd::Renew {
                resource: "vm:lab".into(),
                lease_id: lease.clone(),
                fence: fence + 1,
                ttl_s: 60
            })
            .is_err()
        );
        w.run(Cmd::Renew {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
            fence,
            ttl_s: 60,
        })
        .unwrap();
        assert!(
            w.run(Cmd::Release {
                resource: "vm:lab".into(),
                lease_id: lease.clone(),
                fence: 0,
                receipt: None
            })
            .is_err()
        );
        w.run(Cmd::Release {
            resource: "vm:lab".into(),
            lease_id: lease,
            fence,
            receipt: Some("r1".into()),
        })
        .unwrap();
        w.run(Cmd::Stop {
            resource: "vm:lab".into(),
            reason: "provider release failed".into(),
        })
        .unwrap();
        assert!(w.acquire("kordlet:s2:1").is_err(), "stopped for inspection");
        w.run(Cmd::Restore {
            resource: "vm:lab".into(),
            by: "owner".into(),
        })
        .unwrap();
        assert!(w.acquire("kordlet:s2:1").is_ok());
    }
}
