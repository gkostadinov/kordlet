//! Command family `hub`: what the read-only indexer of the hub share journals (`BUILD_PLAN` P9-02, stage H0).
//!
//! The controller's hub service submits these as `system`. Everything lands on one entity, `hub:share`: the last
//! pass's summary (journaled only when a count changed), and whether the share answers (journaled only when that
//! flips, or when the retry schedule moves on). The snapshot itself, the participants, tasks, locks and messages,
//! stays in the service's memory; nothing here writes to the share.
//!
//! **Authority (stage H4, `BUILD_PLAN` P9-03).** Once the controller holds the hub, every verb and every import of
//! a legacy write is one `Apply`: the hub-v1 records it changes, each put whole on `hub:<kind>/<key>`, decided
//! against the revision the caller computed them from (`hub:authority`); a stale revision is a conflict and the
//! caller computes again. A lock is a lease of the Kordlet resource `hub.<sha256(name)>` (exclusive, defined on its
//! first use) held by `external:<agent>` for at most a day and renewed by that agent's heartbeat, so a Kordlet run
//! and a hub session never hold the same lock; a lock the lease refuses is not taken. Releasing the lock releases an
//! active lease; an expired one stays for the owner's release. `Channel` keeps the share's `AGENTS.md` and
//! `machines.json` for the verbs that read them.
//!
//! **Cutover adoption.** From the moment the authority starts until it serves its first exclusive verb
//! ([`EXCLUSIVE_VERBS`]), the share's exclusive state (active and blocked tasks with their claims, resource locks)
//! is adopted as it is, as `Apply`s of the verb [`ADOPT_VERB`]. `CloseAdoption` ends that window for good
//! (`hub.adoption_closed` on `hub:authority`, with what the records then held); an `adopt` after it is refused. A
//! journal that recorded an exclusive verb before this rule existed counts as closed.

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;
use kordlet_types::api::hub::{HubRecordChange, HubState};
use kordlet_types::events::hub::{AdoptionCounts, HubEvent, HubLease, IndexSummary};
use kordlet_types::events::resource::{ResourceDefined, ResourceEvent};
use kordlet_types::{EntityDoc, EntityKind, Envelope, Event, Flags, IndexArg, IndexSpec, NewEvent, TsUs};
use serde_json::{Map, Value, json};

/// The entity kind of the share's record.
pub const KIND: EntityKind = EntityKind::new("hub");
/// The one record's id.
pub const SHARE: &str = "share";
/// The longest reason kept.
pub const REASON_MAX: usize = 500;
/// The authority's revision record.
pub const AUTHORITY: &str = "authority";
/// The record of the share's own files.
pub const CHANNEL: &str = "channel";
/// The index of the hub-v1 records by kind (released locks are not in it).
pub const RECORDS_INDEX: &str = "hub_records";
/// The longest a hub lock's lease runs before its holder's heartbeat renews it.
pub const LOCK_TTL_S: i64 = 24 * 3600;
/// The conflict of an `Apply` computed from an older revision.
pub const STALE_REVISION: &str = "the hub changed since this was computed";
/// The start of the conflict of a lock whose Kordlet resource is held.
pub const LOCK_HELD: &str = "the lock's resource is held";
/// The longest `AGENTS.md` kept.
pub const AGENTS_MD_MAX: usize = 256 * 1024;
/// The verb of an `Apply` that adopts the share's state during the cutover's adoption window.
pub const ADOPT_VERB: &str = "adopt";
/// The conflict of an adoption after the window closed.
pub const ADOPTION_CLOSED: &str = "the adoption window is closed";
/// The verbs that change exclusive state: the first one served closes the adoption window.
pub const EXCLUSIVE_VERBS: &[&str] = &[
    "claim",
    "task-update",
    "complete",
    "release",
    "resource-acquire",
    "resource-release",
];

/// What the authority applies: the records one verb (or one import) changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Apply {
    /// The revision the changes were computed from.
    pub base_rev: u64,
    /// The verb (`import` for legacy writes taken from the share).
    pub verb: String,
    pub machine: String,
    /// The calling agent, when the verb names one.
    pub agent: Option<String>,
    pub changes: Vec<HubRecordChange>,
    /// Who sent it (`worker:<name>`, `owner`, or `system` for an import), recorded as the events' actor.
    pub by: String,
}

/// Commands of the `hub` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// A pass completed.
    Indexed(Box<IndexSummary>),
    /// A pass failed: the share did not answer; the next try is at `next_at_us`.
    Unavailable {
        reason: String,
        failures: u32,
        next_at_us: i64,
    },
    /// The share answers again.
    Available { at_us: i64 },
    /// The authority applies one verb's or one import's records.
    Apply(Box<Apply>),
    /// The share's `AGENTS.md` and `machines.json` as last read (journaled only when they changed).
    Channel {
        agents_md: Option<String>,
        machines: Option<Value>,
    },
    /// Ends the cutover's adoption window (nothing new when it is already closed).
    CloseAdoption(Box<AdoptionCounts>),
    /// Opens the adoption window again: the owner's rollback to H3, so the share's state is adopted as it is when
    /// the controller holds the hub again. Only the owner submits it.
    ReopenAdoption { reason: String },
}

/// Replies of the `hub` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Recorded (`changed` false when nothing new was journaled).
    Done { changed: bool },
    /// Applied; the authority is now at `rev`.
    Applied { rev: u64 },
}

fn event(e: HubEvent) -> NewEvent {
    event_on(SHARE, e)
}

fn event_on(id: &str, e: HubEvent) -> NewEvent {
    event_by(id, e, "system")
}

fn event_by(id: &str, e: HubEvent, by: &str) -> NewEvent {
    NewEvent {
        stream: format!("{}:{id}", KIND.as_str()),
        event: Event::Hub(e),
        actor: by.to_string(),
        cause: None,
        corr: None,
    }
}

fn reply(events: Vec<NewEvent>) -> Decision {
    let changed = !events.is_empty();
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Hub(Reply::Done { changed });
    d
}

/// The authority's revision.
pub fn revision(view: &dyn View) -> u64 {
    view.entity(KIND, AUTHORITY)
        .and_then(|d| d.get("rev").and_then(Value::as_u64))
        .unwrap_or(0)
}

/// Whether the cutover's adoption window is still open: no `hub.adoption_closed` and no exclusive verb recorded.
pub fn adoption_open(view: &dyn View) -> bool {
    view.entity(KIND, AUTHORITY)
        .and_then(|d| d.get("adoption_closed").and_then(Value::as_bool))
        != Some(true)
}

/// Every record the authority holds, in id order.
pub fn hub_state(view: &dyn View) -> HubState {
    let mut state = HubState::default();
    let docs = ["registration", "task", "message", "ack", "lock"]
        .into_iter()
        .flat_map(|kind| view.query(RECORDS_INDEX, &[IndexArg::from(kind)]));
    for doc in docs {
        if let Some(change) = doc
            .doc
            .get("change")
            .and_then(|c| serde_json::from_value::<HubRecordChange>(c.clone()).ok())
        {
            state.apply(&change);
        }
    }
    state.sort();
    state
}

/// Whether a Kordlet resource id is a hub lock's (`hub.<sha256 of the lock's name>`, as [`take_lease`] defines it).
/// Such a lease belongs to the hub's own lock rules: the resources sweep never expires or releases it (while the
/// share is authoritative, before stage H4, its holder renews it there; from H4 on the hub service does).
pub fn is_lock_resource(id: &str) -> bool {
    id.strip_prefix("hub.")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The lease a held lock holds, by the lock's resource name.
pub fn lock_lease(view: &dyn View, resource: &str) -> Option<HubLease> {
    let id = format!("lock/{}", kordlet_types::api::hub::lock_key(resource));
    let doc = view.entity(KIND, &id)?;
    serde_json::from_value(doc.get("lease")?.clone()).ok()
}

/// The `share`, `authority` and `channel` records are not hub-v1 records.
fn record_kind(doc: &Value) -> Vec<IndexArg> {
    match (doc.get("record").and_then(Value::as_str), doc.get("removed")) {
        (Some(kind), Some(Value::Bool(false)) | None) => vec![IndexArg::from(kind)],
        _ => Vec::new(),
    }
}

fn rejection_text(r: &Rejection) -> String {
    match r {
        Rejection::BadRequest(t) | Rejection::Forbidden(t) | Rejection::Conflict(t) => t.clone(),
        Rejection::NotFound => "no such resource".into(),
        Rejection::RateLimited => "rate limited".into(),
    }
}

/// The lease a new lock takes: the resource defined on first use, then an exclusive lease for the agent.
fn take_lease(
    ctx: &mut Ctx<'_>,
    before: &[NewEvent],
    agent: &str,
    name: &str,
) -> Result<(Vec<NewEvent>, HubLease), Rejection> {
    use crate::command::resource::{AcquireArgs, Cmd as R, Reply as RR};
    let id = format!("hub.{}", kordlet_types::api::hub::lock_key(name));
    let holder = format!("external:{agent}");
    let rkind = crate::entities::resource::KIND;
    let mut out = Vec::new();
    if crate::engine::on_top(ctx, before, |c| c.view.entity(rkind.clone(), &id).is_none()) {
        out.push(NewEvent {
            stream: format!("{}:{id}", rkind.as_str()),
            event: Event::Resource(ResourceEvent::Defined(ResourceDefined {
                id: id.clone(),
                kind: "exclusive".into(),
                capacity: 1.0,
            })),
            actor: "system".into(),
            cause: None,
            corr: None,
        });
    }
    let all: Vec<NewEvent> = before.iter().chain(&out).cloned().collect();
    let args = AcquireArgs {
        resource: id.clone(),
        holder: holder.clone(),
        mode: "exclusive".into(),
        amount: 1.0,
        ttl_s: LOCK_TTL_S,
        proof_sha256: None,
        epoch: 1,
        by: holder,
    };
    let d = crate::engine::on_top(ctx, &all, |c| {
        crate::command::resource::handle(c, R::Acquire(Box::new(args)))
    })
    .map_err(|r| Rejection::Conflict(format!("{LOCK_HELD}: {}", rejection_text(&r))))?;
    let crate::Reply::Resource(RR::Lease { lease_id, fence }) = d.reply else {
        return Err(Rejection::Conflict(LOCK_HELD.into()));
    };
    out.extend(d.events);
    Ok((
        out,
        HubLease {
            resource: id,
            lease_id,
            fence,
        },
    ))
}

/// Releases or renews a lock's lease as its holder; a lease that is no longer active is left as it is.
fn lease_step(ctx: &mut Ctx<'_>, before: &[NewEvent], agent: &str, lease: &HubLease, renew: bool) -> Vec<NewEvent> {
    use crate::command::resource::Cmd as R;
    let by = format!("external:{agent}");
    let cmd = if renew {
        R::Renew {
            resource: lease.resource.clone(),
            lease_id: lease.lease_id.clone(),
            fence: lease.fence,
            ttl_s: LOCK_TTL_S,
            by,
        }
    } else {
        R::Release {
            resource: lease.resource.clone(),
            lease_id: lease.lease_id.clone(),
            fence: lease.fence,
            receipt: None,
            by,
        }
    };
    crate::engine::on_top(ctx, before, |c| crate::command::resource::handle(c, cmd))
        .map(|d| d.events)
        .unwrap_or_default()
}

fn apply_records(ctx: &mut Ctx<'_>, a: Apply) -> Result<Decision, Rejection> {
    let rev = revision(ctx.view);
    if a.base_rev != rev {
        return Err(Rejection::Conflict(STALE_REVISION.into()));
    }
    if a.verb.trim().is_empty() || a.machine.trim().is_empty() || a.by.trim().is_empty() {
        return Err(Rejection::BadRequest(
            "an applied change names its verb, machine and sender".into(),
        ));
    }
    if a.verb == ADOPT_VERB && !adoption_open(ctx.view) {
        return Err(Rejection::Conflict(ADOPTION_CLOSED.into()));
    }
    let mut events: Vec<NewEvent> = Vec::new();
    // What this batch already put, by record id (its lease and holder): an adoption journals thousands of records,
    // so a record's state is kept here instead of folding the whole batch onto the view for every change.
    let mut batch: std::collections::HashMap<String, (Option<HubLease>, Option<String>)> =
        std::collections::HashMap::new();
    // A lease decision sees the batch's own events of that lock's Kordlet resource (the only ones that change it).
    let resources = |events: &[NewEvent], name: &str| -> Vec<NewEvent> {
        let stream = format!(
            "{}:hub.{}",
            crate::entities::resource::KIND.as_str(),
            kordlet_types::api::hub::lock_key(name)
        );
        events.iter().filter(|e| e.stream == stream).cloned().collect()
    };
    for change in a.changes {
        let id = format!("{}/{}", change.kind(), change.key());
        let (held_lease, held_agent) = match batch.get(&id) {
            Some(held) => held.clone(),
            None => {
                let held = ctx.view.entity(KIND, &id);
                let lease: Option<HubLease> = held
                    .as_ref()
                    .filter(|d| d.get("removed") == Some(&Value::Bool(false)))
                    .and_then(|d| serde_json::from_value(d.get("lease")?.clone()).ok());
                let agent = held
                    .as_ref()
                    .and_then(|d| d.pointer("/change/agent"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                (lease, agent)
            }
        };
        let lease = match &change {
            HubRecordChange::Lock(l) => match held_lease {
                // The same holder's lock written again keeps its lease.
                Some(lease) if held_agent.as_deref() == Some(l.agent.as_str()) => Some(lease),
                _ => {
                    let (more, lease) = take_lease(ctx, &resources(&events, &l.resource), &l.agent, &l.resource)?;
                    events.extend(more);
                    Some(lease)
                }
            },
            HubRecordChange::Unlock { resource } => {
                if let (Some(lease), Some(agent)) = (&held_lease, &held_agent) {
                    let more = lease_step(ctx, &resources(&events, resource), agent, lease, false);
                    events.extend(more);
                }
                None
            }
            _ => None,
        };
        let agent = match &change {
            HubRecordChange::Lock(l) => Some(l.agent.clone()),
            _ => None,
        };
        batch.insert(id.clone(), (lease.clone(), agent));
        let change = Box::new(change);
        events.push(event_by(&id, HubEvent::Record { change, lease }, &a.by));
    }
    // A heartbeat renews the leases of the agent's locks: a lock lives as long as its holder does.
    if let (true, Some(agent)) = (a.verb == "heartbeat", a.agent.as_deref()) {
        let held: Vec<HubLease> = crate::engine::on_top(ctx, &events, |c| {
            c.view
                .query(RECORDS_INDEX, &[IndexArg::from("lock")])
                .into_iter()
                .filter(|d| d.doc.pointer("/change/agent").and_then(Value::as_str) == Some(agent))
                .filter_map(|d| serde_json::from_value(d.doc.get("lease")?.clone()).ok())
                .collect()
        });
        for lease in held {
            let more = lease_step(ctx, &events, agent, &lease, true);
            events.extend(more);
        }
    }
    // An adoption renews every lock's lease: while the window is open the share is the truth, and a lock adopted
    // from it lives until it is released there, however long its holder stays silent.
    if a.verb == ADOPT_VERB {
        let held: Vec<(String, String, HubLease)> = ctx
            .view
            .query(RECORDS_INDEX, &[IndexArg::from("lock")])
            .into_iter()
            .filter_map(|d| {
                let resource = d.doc.pointer("/change/resource")?.as_str()?.to_string();
                let agent = d.doc.pointer("/change/agent")?.as_str()?.to_string();
                Some((
                    resource,
                    agent,
                    serde_json::from_value(d.doc.get("lease")?.clone()).ok()?,
                ))
            })
            .collect();
        for (resource, agent, lease) in held {
            // A lock this batch took or released already has its lease as it should be.
            if batch.contains_key(&format!("lock/{}", kordlet_types::api::hub::lock_key(&resource))) {
                continue;
            }
            let more = lease_step(ctx, &resources(&events, &resource), &agent, &lease, true);
            events.extend(more);
        }
    }
    events.push(event_by(
        AUTHORITY,
        HubEvent::Applied {
            rev: rev + 1,
            verb: a.verb,
            machine: a.machine,
        },
        &a.by,
    ));
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Hub(Reply::Applied { rev: rev + 1 });
    Ok(d)
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let doc = ctx.view.entity(KIND, SHARE).unwrap_or(Value::Null);
    match cmd {
        Cmd::Apply(a) => apply_records(ctx, *a),
        Cmd::Channel { agents_md, machines } => {
            if agents_md.as_ref().is_some_and(|t| t.len() > AGENTS_MD_MAX) {
                return Err(Rejection::BadRequest(
                    "AGENTS.md is longer than the controller keeps".into(),
                ));
            }
            let held = ctx.view.entity(KIND, CHANNEL).unwrap_or(Value::Null);
            let same = held.get("agents_md").and_then(Value::as_str) == agents_md.as_deref()
                && held.get("machines").filter(|v| !v.is_null()) == machines.as_ref();
            if same {
                return Ok(reply(Vec::new()));
            }
            Ok(reply(vec![event_on(
                CHANNEL,
                HubEvent::Channel { agents_md, machines },
            )]))
        }
        Cmd::CloseAdoption(counts) => {
            if !adoption_open(ctx.view) {
                return Ok(reply(Vec::new()));
            }
            Ok(reply(vec![event_on(AUTHORITY, HubEvent::AdoptionClosed(counts))]))
        }
        Cmd::ReopenAdoption { reason } => {
            let reason = reason.trim().to_string();
            if reason.is_empty() || reason.chars().count() > REASON_MAX {
                return Err(Rejection::BadRequest(
                    "reopening the adoption window takes a reason of at most 500 characters".into(),
                ));
            }
            if adoption_open(ctx.view) {
                return Ok(reply(Vec::new()));
            }
            Ok(reply(vec![event_by(
                AUTHORITY,
                HubEvent::AdoptionReopened { reason },
                crate::command::system::OWNER_ACTOR,
            )]))
        }
        Cmd::Indexed(summary) => {
            let mut events = Vec::new();
            // A pass completed: the share answers, whatever the record said before (a restart during an outage).
            if doc.get("available") == Some(&json!(false)) {
                events.push(event(HubEvent::Available { at_us: summary.at_us }));
            }
            let last: Option<IndexSummary> = doc
                .get("summary")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            if !last.is_some_and(|l| l.same_counts(&summary)) {
                events.push(event(HubEvent::Indexed(summary)));
            }
            Ok(reply(events))
        }
        Cmd::Unavailable {
            reason,
            failures,
            next_at_us,
        } => {
            if reason.trim().is_empty() || reason.chars().count() > REASON_MAX || failures == 0 {
                return Err(Rejection::BadRequest(
                    "an unavailable share has a reason of at most 500 characters and a failure count".into(),
                ));
            }
            let same = doc.get("available") == Some(&json!(false))
                && doc.get("failures") == Some(&json!(failures))
                && doc.get("next_at_us") == Some(&json!(next_at_us));
            if same {
                return Ok(reply(Vec::new()));
            }
            Ok(reply(vec![event(HubEvent::Unavailable {
                reason,
                failures,
                next_at_us,
            })]))
        }
        Cmd::Available { at_us } => {
            if doc.get("available") != Some(&json!(false)) {
                return Ok(reply(Vec::new()));
            }
            Ok(reply(vec![event(HubEvent::Available { at_us })]))
        }
    }
}

/// Registration point: folds one event of the `HubEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &HubEvent) {
    let mut map: Map<String, Value> = doc.doc.as_object().cloned().unwrap_or_default();
    map.insert("id".into(), json!(doc.id));
    match event {
        HubEvent::Record { change, lease } => {
            let removed = matches!(change.as_ref(), HubRecordChange::Unlock { .. });
            map.insert("record".into(), json!(change.kind()));
            map.insert("removed".into(), json!(removed));
            map.insert(
                "change".into(),
                if removed {
                    Value::Null
                } else {
                    serde_json::to_value(change).unwrap_or(Value::Null)
                },
            );
            map.insert(
                "lease".into(),
                lease
                    .as_ref()
                    .and_then(|l| serde_json::to_value(l).ok())
                    .unwrap_or(Value::Null),
            );
        }
        HubEvent::Applied { rev, verb, machine } => {
            if EXCLUSIVE_VERBS.contains(&verb.as_str()) {
                map.insert("adoption_closed".into(), json!(true));
            }
            map.insert("rev".into(), json!(rev));
            map.insert("verb".into(), json!(verb));
            map.insert("machine".into(), json!(machine));
        }
        HubEvent::Channel { agents_md, machines } => {
            map.insert("agents_md".into(), json!(agents_md));
            map.insert("machines".into(), machines.clone().unwrap_or(Value::Null));
        }
        HubEvent::AdoptionReopened { reason } => {
            map.insert("adoption_closed".into(), json!(false));
            map.insert("reopened_because".into(), json!(reason));
        }
        HubEvent::AdoptionClosed(counts) => {
            map.insert("adoption_closed".into(), json!(true));
            map.insert(
                "adoption".into(),
                serde_json::to_value(counts.as_ref()).unwrap_or(Value::Null),
            );
        }
        HubEvent::Indexed(s) => {
            map.insert(
                "summary".into(),
                serde_json::to_value(s.as_ref()).unwrap_or(Value::Null),
            );
            map.insert("available".into(), json!(true));
            map.insert("failures".into(), json!(0));
            map.insert("next_at_us".into(), Value::Null);
            map.insert("reason".into(), Value::Null);
        }
        HubEvent::Unavailable {
            reason,
            failures,
            next_at_us,
        } => {
            map.insert("available".into(), json!(false));
            map.insert("failures".into(), json!(failures));
            map.insert("next_at_us".into(), json!(next_at_us));
            map.insert("reason".into(), json!(reason));
        }
        HubEvent::Available { at_us } => {
            map.insert("available".into(), json!(true));
            map.insert("failures".into(), json!(0));
            map.insert("next_at_us".into(), Value::Null);
            map.insert("reason".into(), Value::Null);
            map.insert("available_since_us".into(), json!(at_us));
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
    vec![IndexSpec {
        name: RECORDS_INDEX,
        kind: KIND,
        columns: &["record"],
        extract: record_kind,
    }]
}

#[cfg(test)]
mod tests {
    use kordlet_types::Entropy;

    use super::*;
    use crate::engine::{Actor, Command, Submission};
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

    struct Seq(u8);

    impl Entropy for Seq {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    fn run(view: &mut MemView, cmd: Cmd) -> Result<bool, Rejection> {
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Seq(0);
        let mut ctx = Ctx {
            view,
            now: TsUs(1),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(Command::Hub(cmd), Actor::new("system")))?;
        view.apply_events(&d.events);
        match d.reply {
            crate::Reply::Hub(Reply::Done { changed }) => Ok(changed),
            other => panic!("{other:?}"),
        }
    }

    fn decide(view: &mut MemView, cmd: Command, now: i64) -> Result<crate::Reply, Rejection> {
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Seq(u8::try_from(now % 200).unwrap_or(0));
        let mut ctx = Ctx {
            view,
            now: TsUs(now),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(cmd, Actor::new("system")))?;
        view.apply_events(&d.events);
        Ok(d.reply)
    }

    fn lock(agent: &str, name: &str) -> HubRecordChange {
        HubRecordChange::Lock(kordlet_types::api::hub::HubResourceLock {
            resource: name.into(),
            agent: agent.into(),
            machine: "m1".into(),
            at: "2026-11-14T10:00:00+00:00".into(),
            task: None,
        })
    }

    fn apply(
        view: &mut MemView,
        base_rev: u64,
        verb: &str,
        agent: &str,
        changes: Vec<HubRecordChange>,
        now: i64,
    ) -> Result<u64, Rejection> {
        let cmd = Command::Hub(Cmd::Apply(Box::new(Apply {
            base_rev,
            verb: verb.into(),
            machine: "m1".into(),
            agent: Some(agent.into()),
            changes,
            by: "worker:w1".into(),
        })));
        match decide(view, cmd, now)? {
            crate::Reply::Hub(Reply::Applied { rev }) => Ok(rev),
            other => panic!("{other:?}"),
        }
    }

    fn lease_state(view: &MemView, lease: &HubLease) -> (String, i64) {
        let doc = view.entity(crate::entities::resource::KIND, &lease.resource).unwrap();
        let l = &doc["leases"][&lease.lease_id];
        (
            l["state"].as_str().unwrap_or_default().to_string(),
            l["until_us"].as_i64().unwrap_or(0),
        )
    }

    #[test]
    fn the_authority_applies_records_at_its_revision_and_a_lock_is_a_lease() {
        let mut view = MemView::new();
        // A lock is taken: its resource is defined on first use and leased to the agent.
        assert_eq!(
            apply(
                &mut view,
                0,
                "resource-acquire",
                "a1",
                vec![lock("a1", "demo:main")],
                10
            )
            .unwrap(),
            1
        );
        let lease = lock_lease(&view, "demo:main").expect("the lock holds a lease");
        assert_eq!(
            lease.resource,
            format!("hub.{}", kordlet_types::api::hub::lock_key("demo:main"))
        );
        assert_eq!(lease_state(&view, &lease).0, "active");
        assert_eq!(hub_state(&view).locks.len(), 1);
        // A change computed from an older revision is refused; nothing moves.
        let stale = apply(
            &mut view,
            0,
            "resource-acquire",
            "a2",
            vec![lock("a2", "demo:other")],
            11,
        );
        assert_eq!(stale, Err(Rejection::Conflict(STALE_REVISION.into())));
        assert_eq!(revision(&view), 1);
        // The agent's heartbeat renews its lease.
        let before = lease_state(&view, &lease).1;
        assert_eq!(apply(&mut view, 1, "heartbeat", "a1", vec![], 5_000_000).unwrap(), 2);
        assert!(lease_state(&view, &lease).1 > before, "renewed");
        // A resource a Kordlet run holds cannot be locked by a hub session, and nothing is recorded.
        let held = format!("hub.{}", kordlet_types::api::hub::lock_key("demo:run"));
        decide(
            &mut view,
            Command::Resource(crate::command::resource::Cmd::Define {
                id: held.clone(),
                kind: "exclusive".into(),
                capacity: 1.0,
            }),
            12,
        )
        .unwrap();
        decide(
            &mut view,
            Command::Resource(crate::command::resource::Cmd::Acquire(Box::new(
                crate::command::resource::AcquireArgs {
                    resource: held,
                    holder: "kordlet:step-1:1".into(),
                    mode: "exclusive".into(),
                    amount: 1.0,
                    ttl_s: 60,
                    proof_sha256: None,
                    epoch: 1,
                    by: "system".into(),
                },
            ))),
            13,
        )
        .unwrap();
        let refused = apply(&mut view, 2, "resource-acquire", "a1", vec![lock("a1", "demo:run")], 14).unwrap_err();
        assert!(
            matches!(&refused, Rejection::Conflict(t) if t.starts_with(LOCK_HELD)),
            "{refused:?}"
        );
        assert_eq!(revision(&view), 2);
        assert_eq!(hub_state(&view).locks.len(), 1);
        // Releasing the lock releases the lease and takes the record out of the index.
        let unlock = HubRecordChange::Unlock {
            resource: "demo:main".into(),
        };
        assert_eq!(
            apply(&mut view, 2, "resource-release", "a1", vec![unlock], 15).unwrap(),
            3
        );
        assert_eq!(lease_state(&view, &lease).0, "released");
        assert!(hub_state(&view).locks.is_empty());
        assert!(lock_lease(&view, "demo:main").is_none());
        // The share's own files are kept, and journaled only when they change.
        let channel = |text: &str| {
            Command::Hub(Cmd::Channel {
                agents_md: Some(text.into()),
                machines: None,
            })
        };
        assert_eq!(
            decide(&mut view, channel("# p"), 16).unwrap(),
            crate::Reply::Hub(Reply::Done { changed: true })
        );
        assert_eq!(
            decide(&mut view, channel("# p"), 17).unwrap(),
            crate::Reply::Hub(Reply::Done { changed: false })
        );
    }

    #[test]
    fn the_adoption_window_closes_once_and_for_good_and_an_adoption_after_it_is_refused() {
        let mut view = MemView::new();
        assert!(adoption_open(&view));
        assert_eq!(
            apply(&mut view, 0, ADOPT_VERB, "share", vec![lock("a1", "demo:main")], 10).unwrap(),
            1
        );
        let close = |tasks: u32| {
            Command::Hub(Cmd::CloseAdoption(Box::new(AdoptionCounts {
                tasks,
                ..AdoptionCounts::default()
            })))
        };
        assert_eq!(
            decide(&mut view, close(3), 11).unwrap(),
            crate::Reply::Hub(Reply::Done { changed: true })
        );
        assert!(!adoption_open(&view));
        assert_eq!(view.entity(KIND, AUTHORITY).unwrap()["adoption"]["tasks"], 3);
        assert_eq!(
            decide(&mut view, close(9), 12).unwrap(),
            crate::Reply::Hub(Reply::Done { changed: false }),
            "closed once"
        );
        assert_eq!(view.entity(KIND, AUTHORITY).unwrap()["adoption"]["tasks"], 3);
        let late = apply(&mut view, 1, ADOPT_VERB, "share", vec![lock("b2", "demo:late")], 13);
        assert_eq!(late, Err(Rejection::Conflict(ADOPTION_CLOSED.into())));
        // A journal that served an exclusive verb before the window existed counts as closed.
        let mut older = MemView::new();
        apply(&mut older, 0, "resource-acquire", "a1", vec![lock("a1", "demo:x")], 14).unwrap();
        assert!(!adoption_open(&older));
    }

    #[test]
    fn every_adoption_renews_the_adopted_leases_so_a_silent_holder_keeps_its_lock() {
        let mut view = MemView::new();
        apply(&mut view, 0, ADOPT_VERB, "share", vec![lock("a1", "demo:main")], 10).unwrap();
        let lease = lock_lease(&view, "demo:main").unwrap();
        let first = lease_state(&view, &lease).1;
        // Hours later, an adoption with nothing new to take renews it.
        let later = 3_600_000_000;
        apply(&mut view, 1, ADOPT_VERB, "share", vec![], later).unwrap();
        let (state, until) = lease_state(&view, &lease);
        assert_eq!(state, "active");
        assert!(until > first, "{until} > {first}");
        // An ordinary verb renews nothing.
        apply(&mut view, 2, "send", "a2", vec![], later * 2).unwrap();
        assert_eq!(lease_state(&view, &lease).1, until);
    }

    #[test]
    fn one_large_adoption_hands_a_lock_over_within_the_batch_and_keeps_every_record() {
        let mut view = MemView::new();
        apply(&mut view, 0, ADOPT_VERB, "share", vec![lock("a1", "demo:main")], 10).unwrap();
        let first = lock_lease(&view, "demo:main").unwrap();
        // Thousands of records in one batch, with the lock released by its holder and taken by another inside it.
        let mut changes: Vec<HubRecordChange> = (0..3000).map(|i| lock("a1", &format!("demo:{i}"))).collect();
        changes.push(HubRecordChange::Unlock {
            resource: "demo:main".into(),
        });
        changes.push(lock("b2", "demo:main"));
        changes.push(lock("b2", "demo:main"));
        apply(&mut view, 1, ADOPT_VERB, "share", changes, 11).unwrap();
        assert_eq!(lease_state(&view, &first).0, "released");
        let handed = lock_lease(&view, "demo:main").unwrap();
        assert_ne!(handed.lease_id, first.lease_id);
        assert_eq!(lease_state(&view, &handed).0, "active");
        let records = hub_state(&view);
        assert_eq!(records.locks.len(), 3001);
        assert_eq!(
            records
                .locks
                .iter()
                .find(|l| l.resource == "demo:main")
                .map(|l| l.agent.as_str()),
            Some("b2")
        );
    }

    fn summary(agents: u32, at_us: i64) -> Cmd {
        Cmd::Indexed(Box::new(IndexSummary {
            agents,
            present: 1,
            tasks: 2,
            active_tasks: 1,
            locks: 1,
            stale_locks: 0,
            leftover_mutations: 3,
            old_registrations: 0,
            unreadable: 0,
            at_us,
        }))
    }

    #[test]
    fn only_a_change_is_journaled_and_the_share_record_follows_availability() {
        let mut view = MemView::new();
        assert!(run(&mut view, summary(3, 1)).unwrap());
        assert!(
            !run(&mut view, summary(3, 2)).unwrap(),
            "the same counts later: nothing new"
        );
        assert!(run(&mut view, summary(4, 3)).unwrap());
        assert!(
            !run(&mut view, Cmd::Available { at_us: 4 }).unwrap(),
            "already available"
        );
        let down = |failures: u32, next: i64| Cmd::Unavailable {
            reason: "the share did not answer".into(),
            failures,
            next_at_us: next,
        };
        assert!(run(&mut view, down(1, 30)).unwrap());
        assert!(
            !run(&mut view, down(1, 30)).unwrap(),
            "the same failure is not journaled twice"
        );
        assert!(run(&mut view, down(2, 90)).unwrap());
        let doc = view.entity(KIND, SHARE).unwrap();
        assert_eq!(
            (doc["available"].clone(), doc["failures"].clone()),
            (json!(false), json!(2))
        );
        assert_eq!(
            doc["summary"]["agents"], 4,
            "the last summary is kept while the share is down"
        );
        // The share answers again with the same counts (as after a restart during the outage): still recorded.
        assert!(run(&mut view, summary(4, 100)).unwrap());
        assert_eq!(view.entity(KIND, SHARE).unwrap()["available"], true);
        assert!(
            !run(&mut view, Cmd::Available { at_us: 101 }).unwrap(),
            "already available"
        );
        assert!(
            run(
                &mut view,
                Cmd::Unavailable {
                    reason: " ".into(),
                    failures: 1,
                    next_at_us: 0
                }
            )
            .is_err()
        );
    }
}
