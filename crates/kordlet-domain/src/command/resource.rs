//! Command family `resource`: resources and leases (`ARCHITECTURE.md` 8.3, P8-03). A frozen safety surface (F9).
//!
//! Every command names who submits it (`by`), set by the controller or the API from the authenticated identity: a
//! `kordlet:` holder only from `system` (the controller acting for its own attempt), an external holder for itself,
//! `owner` for owner decisions.
//!
//! `Define` adds a resource. `Acquire` grants a lease when `crate::resource::may_acquire` allows it and hands out the
//! next fence; a provider-proved slot needs the provider's proof. `Renew` and `Release` are the holder's own, with
//! the lease's fence, and only while the lease is active (renewing ends any hold); a provider-proved release carries
//! the provider's release receipt. `MarkExpired` (the controller's sweep) turns an active lease past its time into
//! `expired_unreleased`, which still holds the resource and can leave only through `AutoRelease` (the controller,
//! with end-of-attempt evidence naming the lease's own holder; never a provider-proved lease) or `ReleaseExternal`
//! (an external holder's lease, on the owner's recently consumed T3 approval whose payload is exactly that release).
//! A hub lock's lease (`crate::command::hub::is_lock_resource`) is never marked: it follows the hub's lock rules.
//! `Hold` starts one hold budget with safe-release steps and `EndHold` ends it; `Stop` takes a resource out of
//! service (and ends its holds); `Restore` is the owner's, only once nothing holds it.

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
        by: String,
    },
    Release {
        resource: String,
        lease_id: String,
        fence: u64,
        receipt: Option<String>,
        by: String,
    },
    MarkExpired {
        resource: String,
        lease_id: String,
    },
    AutoRelease {
        resource: String,
        lease_id: String,
        /// The holder the evidence was gathered for: must be the lease's own.
        holder: String,
        evidence: EndEvidence,
        by: String,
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
    EndHold {
        resource: String,
        lease_id: String,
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
    /// Who submits: `system` for a `kordlet:` holder, the holder itself for an external one.
    pub by: String,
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

fn lease_state(doc: &Value, lease_id: &str) -> String {
    lease_doc(doc, lease_id)
        .and_then(|l| l.get("state").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

fn holder_submits(lease: &Value, by: &str) -> bool {
    let holder = lease.get("holder").and_then(Value::as_str).unwrap_or_default();
    (holder.starts_with("kordlet:") && by == "system") || (holder.starts_with("external:") && by == holder)
}

/// The resources whose live leases `holder` holds: a run ends with none of them.
pub fn owned_by(view: &dyn View, holder: &str) -> Vec<String> {
    let mut out: Vec<String> = view
        .query(HOLDER_INDEX, &[IndexArg::from(holder)])
        .into_iter()
        .map(|d| d.id)
        .collect();
    out.sort();
    out.dedup();
    out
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
            if kind != "capacity" && (capacity.fract() != 0.0 || capacity < 1.0) {
                return Err(Rejection::BadRequest(
                    "a counted resource has a whole number of slots".into(),
                ));
            }
            if ctx.view.entity(KIND, &id).is_some() {
                return Err(Rejection::Conflict("The resource exists".into()));
            }
            let e = ResourceEvent::Defined(ResourceDefined {
                id: id.clone(),
                kind,
                capacity,
            });
            Ok(done(vec![event(&id, e, "owner")], id))
        }
        Cmd::Acquire(args) => {
            let a = *args;
            let doc = doc_of(ctx.view, &a.resource)?;
            let kind = Kind::parse(doc.get("kind").and_then(Value::as_str).unwrap_or(""))
                .ok_or(Rejection::Conflict("unknown resource kind".into()))?;
            let holder_ok = (a.holder.starts_with("kordlet:") && a.by == "system")
                || (a.holder.starts_with("external:") && a.by == a.holder);
            if !holder_ok {
                return Err(Rejection::Forbidden(
                    "a kordlet: holder is the controller's; an external holder names itself".into(),
                ));
            }
            if kind == Kind::ProviderProved && a.proof_sha256.as_deref().is_none_or(|p| p.trim().is_empty()) {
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
            if lease_doc(&doc, &lease_id).is_some() {
                return Err(Rejection::Conflict("lease id collision; retry".into()));
            }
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
            let mut d = Decision::events(vec![event(&a.resource, e, &a.by)]);
            d.reply = crate::Reply::Resource(Reply::Lease { lease_id, fence });
            Ok(d)
        }
        Cmd::Renew {
            resource,
            lease_id,
            fence,
            ttl_s,
            by,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            let l = lease_doc(&doc, &lease_id).ok_or(Rejection::NotFound)?;
            if l.get("state").and_then(Value::as_str) != Some("active") {
                return Err(Rejection::Conflict("Only an active lease is renewed".into()));
            }
            if !holder_submits(l, &by) {
                return Err(Rejection::Forbidden("only the lease's holder renews it".into()));
            }
            if l.get("fence").and_then(Value::as_u64) != Some(fence) {
                return Err(Rejection::Conflict("The lease's fence has moved on".into()));
            }
            let until = now + ttl_s.clamp(1, MAX_TTL_S) * 1_000_000;
            let e = ResourceEvent::Renewed {
                resource: resource.clone(),
                lease_id,
                until_us: until,
            };
            Ok(done(vec![event(&resource, e, &by)], resource))
        }
        Cmd::Release {
            resource,
            lease_id,
            fence,
            receipt,
            by,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            let l = lease_doc(&doc, &lease_id).ok_or(Rejection::NotFound)?;
            if l.get("state").and_then(Value::as_str) != Some("active") {
                return Err(Rejection::Conflict(
                    "Only an active lease is released by its holder; an expired one needs evidence or the owner".into(),
                ));
            }
            if !holder_submits(l, &by) {
                return Err(Rejection::Forbidden("only the lease's holder releases it".into()));
            }
            if l.get("fence").and_then(Value::as_u64) != Some(fence) {
                return Err(Rejection::Conflict("The lease's fence has moved on".into()));
            }
            let provider = doc.get("kind").and_then(Value::as_str) == Some("provider_proved");
            if provider && receipt.as_deref().is_none_or(|r| r.trim().is_empty()) {
                return Err(Rejection::Conflict(
                    "A provider-proved lease is released only with the provider's release receipt".into(),
                ));
            }
            let e = released(&resource, &lease_id, "holder", json!({"fence": fence}), receipt, now);
            Ok(done(vec![event(&resource, e, &by)], resource))
        }
        Cmd::MarkExpired { resource, lease_id } => {
            if crate::command::hub::is_lock_resource(&resource) {
                return Err(Rejection::Forbidden(
                    "A hub lock's lease follows the hub's lock rules, never the resources sweep".into(),
                ));
            }
            let doc = doc_of(ctx.view, &resource)?;
            let l = lease_doc(&doc, &lease_id).ok_or(Rejection::NotFound)?;
            if l.get("state").and_then(Value::as_str) != Some("active")
                || l.get("until_us").and_then(Value::as_i64).is_none_or(|t| t > now)
            {
                return Err(Rejection::Conflict("The lease is not past its time".into()));
            }
            let e = ResourceEvent::Expired {
                resource: resource.clone(),
                lease_id,
                at_us: now,
            };
            Ok(done(vec![event(&resource, e, "system")], resource))
        }
        Cmd::AutoRelease {
            resource,
            lease_id,
            holder,
            evidence,
            by,
        } => {
            if by != "system" {
                return Err(Rejection::Forbidden(
                    "only the controller releases a lease on evidence".into(),
                ));
            }
            let doc = doc_of(ctx.view, &resource)?;
            let lease = leases_of(&doc)
                .into_iter()
                .find(|l| l.id == lease_id)
                .ok_or(Rejection::NotFound)?;
            if lease.holder != holder {
                return Err(Rejection::Conflict(
                    "The evidence was gathered for another holder".into(),
                ));
            }
            if doc.get("kind").and_then(Value::as_str) == Some("provider_proved") {
                return Err(Rejection::Conflict(
                    "A provider-proved lease is released through its provider, never on evidence alone".into(),
                ));
            }
            if !auto_release_allowed(&lease, evidence) {
                return Err(Rejection::Conflict(
                    "Only an expired Kordlet lease with proof that its attempt ended is released automatically".into(),
                ));
            }
            let basis = json!({"holder": holder, "attempt_fenced": evidence.attempt_fenced,
                "new_boot_id": evidence.new_boot_id, "process_tree_gone": evidence.process_tree_gone});
            let e = released(&resource, &lease_id, "auto", basis, None, now);
            Ok(done(vec![event(&resource, e, "system")], resource))
        }
        Cmd::ReleaseExternal {
            resource,
            lease_id,
            approval_id,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            if !matches!(lease_state(&doc, &lease_id).as_str(), "active" | "expired_unreleased") {
                return Err(Rejection::Conflict("The lease is already released".into()));
            }
            let external = lease_doc(&doc, &lease_id)
                .and_then(|l| l.get("holder").and_then(Value::as_str))
                .is_some_and(|h| h.starts_with("external:"));
            if !external {
                return Err(Rejection::Conflict(
                    "Only an external holder's lease is released by the owner".into(),
                ));
            }
            // The owner's release of an external holder's lease is T3: an approval whose payload is exactly this
            // release, consumed within the last 15 minutes.
            let approval = ctx
                .view
                .entity(crate::entities::approval::KIND, &approval_id)
                .ok_or_else(|| {
                    Rejection::Forbidden("an external lease is released only on the owner's approval".into())
                })?;
            let lease_uri = format!("lease:{resource}:{lease_id}");
            let payload = approval.get("payload").cloned().unwrap_or(Value::Null);
            let effect_ok = payload.get("effect_type").and_then(Value::as_str) == Some("lease.release_external");
            let targets_ok = payload.get("targets") == Some(&json!([lease_uri]));
            let consumed_at = approval.pointer("/consumed/at_us").and_then(Value::as_i64).unwrap_or(0);
            let recent = now - consumed_at <= crate::approval::T3_VALID_S * 1_000_000;
            if approval.get("status").and_then(Value::as_str) != Some("consumed")
                || approval.get("tier").and_then(Value::as_str) != Some("T3")
                || !effect_ok
                || !targets_ok
                || !recent
            {
                return Err(Rejection::Forbidden(
                    "the approval does not cover releasing this lease".into(),
                ));
            }
            let e = released(
                &resource,
                &lease_id,
                "owner",
                json!({"approval": approval_id}),
                None,
                now,
            );
            Ok(done(vec![event(&resource, e, "owner")], resource))
        }
        Cmd::Hold {
            resource,
            lease_id,
            budget_s,
            safe_release,
        } => {
            let doc = doc_of(ctx.view, &resource)?;
            if lease_state(&doc, &lease_id) != "active" {
                return Err(Rejection::Conflict("Only an active lease gets a hold budget".into()));
            }
            if budget_s <= 0 || budget_s > MAX_TTL_S || safe_release.is_empty() {
                return Err(Rejection::BadRequest(
                    "a hold budget has a bounded time and safe-release steps".into(),
                ));
            }
            if lease_doc(&doc, &lease_id)
                .and_then(|l| l.get("hold"))
                .is_some_and(|h| !h.is_null())
            {
                return Err(Rejection::Conflict("The lease already has a hold budget".into()));
            }
            let until = now + budget_s * 1_000_000;
            let e = ResourceEvent::Held {
                resource: resource.clone(),
                lease_id,
                until_us: until,
                safe_release,
            };
            Ok(done(vec![event(&resource, e, "system")], resource))
        }
        Cmd::EndHold { resource, lease_id } => {
            let doc = doc_of(ctx.view, &resource)?;
            if lease_doc(&doc, &lease_id)
                .and_then(|l| l.get("hold"))
                .is_none_or(Value::is_null)
            {
                return Err(Rejection::Conflict("The lease has no hold budget".into()));
            }
            let e = ResourceEvent::HoldEnded {
                resource: resource.clone(),
                lease_id,
            };
            Ok(done(vec![event(&resource, e, "system")], resource))
        }
        Cmd::Stop { resource, reason } => {
            doc_of(ctx.view, &resource)?;
            let e = ResourceEvent::Stopped {
                resource: resource.clone(),
                reason,
            };
            Ok(done(vec![event(&resource, e, "system")], resource))
        }
        Cmd::Restore { resource, by } => {
            if by != "owner" {
                return Err(Rejection::Forbidden(
                    "only the owner restores a stopped resource".into(),
                ));
            }
            let doc = doc_of(ctx.view, &resource)?;
            if doc.get("stopped").is_none_or(Value::is_null) {
                return Err(Rejection::Conflict("The resource is not stopped".into()));
            }
            if leases_of(&doc).iter().any(|l| l.holds()) {
                return Err(Rejection::Conflict(
                    "A lease still holds the resource: inspect it and release it first".into(),
                ));
            }
            let e = ResourceEvent::Restored {
                resource: resource.clone(),
                by: by.clone(),
            };
            Ok(done(vec![event(&resource, e, &by)], resource))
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
            let leases = map.entry("leases").or_insert_with(|| json!({}));
            let Some(m) = leases.as_object_mut() else {
                doc.doc = Value::Object(map);
                return;
            };
            // A lease id is never reused: a second acquisition under it changes nothing.
            if m.contains_key(&a.lease_id) {
                doc.doc = Value::Object(map);
                return;
            }
            // Released leases are kept for the history, at most 100; a live lease is never dropped.
            let released: Vec<String> = m
                .iter()
                .filter(|(_, l)| l.get("state").and_then(Value::as_str) == Some("released"))
                .map(|(k, _)| k.clone())
                .collect();
            if released.len() >= 100 {
                for k in released.iter().take(released.len() + 1 - 100) {
                    m.remove(k);
                }
            }
            m.insert(
                a.lease_id.clone(),
                json!({"holder": a.holder, "mode": a.mode, "amount": a.amount, "fence": a.fence,
                    "acquired_at_us": a.acquired_at_us, "until_us": a.acquired_at_us + a.ttl_s * 1_000_000,
                    "state": "active", "proof_sha256": a.proof_sha256, "epoch": a.epoch, "hold": null}),
            );
            let fence = map.get("fence").and_then(Value::as_u64).unwrap_or(0).max(a.fence);
            map.insert("fence".into(), json!(fence));
        }
        ResourceEvent::Renewed { lease_id, until_us, .. } => {
            set_lease(&mut map, lease_id, &|l| {
                if l.get("state").and_then(Value::as_str) == Some("active") {
                    l.insert("until_us".into(), json!(until_us));
                    // Work goes on: a hold is no longer needed.
                    l.insert("hold".into(), Value::Null);
                }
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
                l.insert("hold".into(), Value::Null);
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
        ResourceEvent::HoldEnded { lease_id, .. } => {
            set_lease(&mut map, lease_id, &|l| {
                l.insert("hold".into(), Value::Null);
            });
        }
        ResourceEvent::Stopped { reason, .. } => {
            map.insert("stopped".into(), json!(reason));
            // A stopped resource runs no more automatic steps: its holds end.
            if let Some(m) = map.get_mut("leases").and_then(Value::as_object_mut) {
                for l in m.values_mut() {
                    if let Some(l) = l.as_object_mut() {
                        l.insert("hold".into(), Value::Null);
                    }
                }
            }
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
            self.acquire_on("vm:lab", holder, None)
        }

        fn acquire_on(
            &mut self,
            resource: &str,
            holder: &str,
            proof: Option<&str>,
        ) -> Result<(String, u64), Rejection> {
            let by = if holder.starts_with("kordlet:") {
                "system"
            } else {
                holder
            };
            match self.run(Cmd::Acquire(Box::new(AcquireArgs {
                resource: resource.into(),
                holder: holder.into(),
                mode: "exclusive".into(),
                amount: 1.0,
                ttl_s: 60,
                proof_sha256: proof.map(str::to_string),
                epoch: 1,
                by: by.into(),
            })))? {
                crate::Reply::Resource(Reply::Lease { lease_id, fence }) => Ok((lease_id, fence)),
                other => panic!("{other:?}"),
            }
        }
    }

    fn all() -> EndEvidence {
        EndEvidence {
            attempt_fenced: true,
            new_boot_id: true,
            process_tree_gone: true,
        }
    }

    fn define(w: &mut World, id: &str, kind: &str) {
        w.run(Cmd::Define {
            id: id.into(),
            kind: kind.into(),
            capacity: 1.0,
        })
        .unwrap();
    }

    #[test]
    fn a_hub_locks_lease_is_never_marked_expired() {
        let mut w = World::new();
        let hub = format!("hub.{}", "ab".repeat(32));
        define(&mut w, &hub, "exclusive");
        let (lease, _) = w.acquire_on(&hub, "external:agent-1", None).unwrap();
        w.now += 61_000_000;
        assert!(matches!(
            w.run(Cmd::MarkExpired {
                resource: hub.clone(),
                lease_id: lease.clone(),
            }),
            Err(Rejection::Forbidden(_))
        ));
        // A resource merely named like one is not a hub lock.
        assert!(!crate::command::hub::is_lock_resource("hub.demo"));
        assert!(!crate::command::hub::is_lock_resource(&format!(
            "hub.{}",
            "AB".repeat(32)
        )));
        assert!(crate::command::hub::is_lock_resource(&hub));
    }

    #[test]
    fn an_expired_lease_reaches_no_other_holder_without_a_release_event() {
        let mut w = World::new();
        define(&mut w, "vm:lab", "exclusive");
        let (lease, fence) = w.acquire("kordlet:s1:1").unwrap();
        assert_eq!(fence, 1);
        assert!(matches!(w.acquire("kordlet:s2:1"), Err(Rejection::Conflict(_))), "held");
        w.now += 61_000_000;
        w.run(Cmd::MarkExpired {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
        })
        .unwrap();
        assert!(
            matches!(w.acquire("kordlet:s2:1"), Err(Rejection::Conflict(_))),
            "expired is not free"
        );
        assert!(
            matches!(
                w.run(Cmd::Release {
                    resource: "vm:lab".into(),
                    lease_id: lease.clone(),
                    fence,
                    receipt: None,
                    by: "system".into()
                }),
                Err(Rejection::Conflict(_))
            ),
            "an expired lease does not leave by a plain release"
        );
        let partial = EndEvidence {
            new_boot_id: false,
            ..all()
        };
        let auto = |holder: &str, evidence, by: &str| Cmd::AutoRelease {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
            holder: holder.into(),
            evidence,
            by: by.into(),
        };
        assert!(matches!(
            w.run(auto("kordlet:s1:1", partial, "system")),
            Err(Rejection::Conflict(_))
        ));
        assert!(
            matches!(
                w.run(auto("kordlet:s9:1", all(), "system")),
                Err(Rejection::Conflict(_))
            ),
            "another holder"
        );
        assert!(matches!(
            w.run(auto("kordlet:s1:1", all(), "agent")),
            Err(Rejection::Forbidden(_))
        ));
        w.run(auto("kordlet:s1:1", all(), "system")).unwrap();
        let (_, fence2) = w.acquire("kordlet:s2:1").unwrap();
        assert_eq!(fence2, 2, "the fence moves on");
        assert_eq!(owned_by(&w.view, "kordlet:s2:1"), ["vm:lab"]);
        assert!(owned_by(&w.view, "kordlet:s1:1").is_empty());
    }

    #[test]
    fn a_holder_is_who_it_says_only_through_its_own_channel() {
        let mut w = World::new();
        define(&mut w, "vm:lab", "exclusive");
        let forged = w.run(Cmd::Acquire(Box::new(AcquireArgs {
            resource: "vm:lab".into(),
            holder: "kordlet:x:1".into(),
            mode: "exclusive".into(),
            amount: 1.0,
            ttl_s: 60,
            proof_sha256: None,
            epoch: 1,
            by: "external:session-7".into(),
        })));
        assert!(
            matches!(forged, Err(Rejection::Forbidden(_))),
            "an external session cannot pose as Kordlet"
        );
        let (lease, fence) = w.acquire("external:session-7").unwrap();
        assert!(
            matches!(
                w.run(Cmd::Release {
                    resource: "vm:lab".into(),
                    lease_id: lease.clone(),
                    fence,
                    receipt: None,
                    by: "system".into()
                }),
                Err(Rejection::Forbidden(_))
            ),
            "only the holder releases"
        );
        assert!(matches!(
            w.run(Cmd::Renew {
                resource: "vm:lab".into(),
                lease_id: lease,
                fence,
                ttl_s: 60,
                by: "system".into()
            }),
            Err(Rejection::Forbidden(_))
        ));
    }

    #[test]
    fn a_stale_external_lease_is_released_only_on_an_approval_for_exactly_that_release() {
        let mut w = World::new();
        define(&mut w, "vm:lab", "exclusive");
        let (lease, _) = w.acquire("external:session-7").unwrap();
        w.now += 61_000_000;
        w.run(Cmd::MarkExpired {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
        })
        .unwrap();
        assert!(matches!(
            w.run(Cmd::AutoRelease {
                resource: "vm:lab".into(),
                lease_id: lease.clone(),
                holder: "external:session-7".into(),
                evidence: all(),
                by: "system".into()
            }),
            Err(Rejection::Conflict(_))
        ));
        let approval =
            |id: &str, effect: &str, target: &str, status: &str, consumed_at: i64| kordlet_types::EntityDoc {
                kind: crate::entities::approval::KIND,
                id: id.into(),
                rev: 1,
                status: Some(status.into()),
                doc: json!({"status": status, "tier": "T3",
                    "payload": {"effect_type": effect, "targets": [target]},
                    "consumed": {"at_us": consumed_at}}),
            };
        let uri = format!("lease:vm:lab:{lease}");
        w.view
            .put_doc(approval("ap-other", "host.reboot", &uri, "consumed", w.now));
        w.view.put_doc(approval(
            "ap-old",
            "lease.release_external",
            &uri,
            "consumed",
            w.now - 3_600_000_000,
        ));
        w.view
            .put_doc(approval("ap-ok", "lease.release_external", &uri, "consumed", w.now));
        for wrong in ["ap-none", "ap-other", "ap-old"] {
            let r = w.run(Cmd::ReleaseExternal {
                resource: "vm:lab".into(),
                lease_id: lease.clone(),
                approval_id: wrong.into(),
            });
            assert!(matches!(r, Err(Rejection::Forbidden(_))), "{wrong}");
        }
        w.run(Cmd::ReleaseExternal {
            resource: "vm:lab".into(),
            lease_id: lease,
            approval_id: "ap-ok".into(),
        })
        .unwrap();
        assert!(w.acquire("kordlet:s2:1").is_ok());
    }

    #[test]
    fn provider_slots_fail_closed_and_only_the_owner_restores_an_empty_slot() {
        let mut w = World::new();
        define(&mut w, "pc:shared", "provider_proved");
        assert!(matches!(
            w.acquire_on("pc:shared", "kordlet:s1:1", None),
            Err(Rejection::BadRequest(_))
        ));
        assert!(matches!(
            w.acquire_on("pc:shared", "kordlet:s1:1", Some(" ")),
            Err(Rejection::BadRequest(_))
        ));
        let (lease, fence) = w.acquire_on("pc:shared", "kordlet:s1:1", Some("proof")).unwrap();
        let release = |receipt: Option<&str>| Cmd::Release {
            resource: "pc:shared".into(),
            lease_id: lease.clone(),
            fence,
            receipt: receipt.map(str::to_string),
            by: "system".into(),
        };
        assert!(
            matches!(w.run(release(None)), Err(Rejection::Conflict(_))),
            "the provider's receipt is required"
        );
        w.run(Cmd::Stop {
            resource: "pc:shared".into(),
            reason: "provider release failed".into(),
        })
        .unwrap();
        assert!(
            matches!(
                w.run(Cmd::Restore {
                    resource: "pc:shared".into(),
                    by: "owner".into()
                }),
                Err(Rejection::Conflict(_))
            ),
            "a lease still holds it"
        );
        w.run(release(Some("provider-receipt"))).unwrap();
        assert!(matches!(
            w.run(Cmd::Restore {
                resource: "pc:shared".into(),
                by: "agent".into()
            }),
            Err(Rejection::Forbidden(_))
        ));
        w.run(Cmd::Restore {
            resource: "pc:shared".into(),
            by: "owner".into(),
        })
        .unwrap();
        assert!(matches!(
            w.run(Cmd::Define {
                id: "slots".into(),
                kind: "counted".into(),
                capacity: 0.5
            }),
            Err(Rejection::BadRequest(_))
        ));
    }

    #[test]
    fn a_hold_is_one_per_lease_and_ends_on_renewal() {
        let mut w = World::new();
        define(&mut w, "vm:lab", "exclusive");
        let (lease, fence) = w.acquire("kordlet:s1:1").unwrap();
        let hold = || Cmd::Hold {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
            budget_s: 600,
            safe_release: vec!["restore".into()],
        };
        w.run(hold()).unwrap();
        assert!(
            matches!(w.run(hold()), Err(Rejection::Conflict(_))),
            "one hold at a time"
        );
        w.run(Cmd::Renew {
            resource: "vm:lab".into(),
            lease_id: lease.clone(),
            fence,
            ttl_s: 60,
            by: "system".into(),
        })
        .unwrap();
        let doc = w.view.entity(KIND, "vm:lab").unwrap();
        assert!(doc["leases"][&lease]["hold"].is_null(), "renewal ends the hold");
    }
}
