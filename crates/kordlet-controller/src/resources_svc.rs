//! The resources service (`ARCHITECTURE.md` 8.3, P8-03). A frozen safety surface (F9).
//!
//! What the controller does about leases on its own, as commands for the `resource` family (submitted as `system`):
//!
//! - [`sweep`] marks every active lease past its time `expired_unreleased` (still held), finds the active leases whose
//!   hold budget ran out, and lists the external holders' expired leases as owner items with their evidence. A
//!   stopped resource runs no automatic step. A hub lock's resource (`kordlet_domain::command::hub::is_lock_resource`)
//!   is never swept: its lease follows the hub's lock rules (its holder renews it on the share while the share is
//!   authoritative, before stage H4), so the sweep neither expires it nor lists it, and the domain refuses to mark
//!   one anyway.
//! - [`end_hold`] re-reads the lease, and only if it is still the same active lease with the same lapsed hold runs
//!   its safe-release steps through a [`SafeRelease`] executor (each with the lease and its fence, which the driver
//!   checks), then releases the lease with the last receipt (a provider-proved lease through its provider first); a
//!   step that fails stops the resource for inspection instead of releasing it. The step [`RELEASE_STEP`] is the
//!   release itself and runs nothing before it.
//! - [`release_provider`] calls a provider-proved reservation's enrolled release argv through a [`Provider`]: success
//!   releases the lease with the provider's receipt, failure (fail closed) stops the slot. An external holder's lease
//!   is never released here.
//!
//! The service ([`service`], one [`pass_once`] every [`EVERY`]) also fires the human actions' timeouts (P8-07): an
//! open human action past its deadline is timed out (`campaign::Cmd::TimeoutHumanAction`), and the hold commands
//! that answer it are submitted, so each lease it holds gets a one-second hold with the action's safe-release steps;
//! the next pass ends that lapsed hold. A timed-out action whose leases are still not under that release is asked
//! again, so a crash between the timeout and the holds loses nothing. This release has no executor for a named
//! safe-release step (that needs the custody process, P8-02): [`NoExecutor`] refuses it, which stops the resource
//! for the owner's inspection and never releases the lease silently; an action with no steps (or only
//! [`RELEASE_STEP`]) releases its leases at once. Nothing here acts without resource or human-action documents, which
//! only v2 features write.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_domain::campaign::{Cmd as CampaignCmd, HUMAN_ACTION, Reply as CampaignReply};
use kordlet_domain::command::hub::is_lock_resource;
use kordlet_domain::command::resource::Cmd;
use kordlet_domain::resource::leases_of;
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_types::{EntityDoc, TsUs};
use serde_json::Value;

/// The service's name.
pub const SERVICE: &str = "resources_svc";
/// How often the service sweeps.
pub const EVERY: Duration = Duration::from_secs(15);
/// The safe-release step that is the release itself: nothing runs before the lease is released.
pub const RELEASE_STEP: &str = "release";

/// A provider-proved reservation's enrolled argv (`acquire`, `renew`, `release`, `abort`).
pub trait Provider {
    /// Releases the reservation whose proof hash is `proof_sha256`; answers the provider's release receipt, `Err` when
    /// the provider did not confirm.
    fn release(&self, resource: &str, proof_sha256: &str) -> Result<String, String>;
}

/// Runs one safe-release step of a template (restore the last healthy image, ...) on the lease's resource, carrying
/// the lease's fence; answers its receipt's hash.
pub trait SafeRelease {
    fn run(&self, resource: &str, lease_id: &str, fence: u64, step: &str) -> Result<String, String>;
}

/// An external holder's expired lease, for the owner: who holds it and since when.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnerItem {
    pub resource: String,
    pub lease_id: String,
    pub holder: String,
    pub expired_for_us: i64,
}

/// What the sweep found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sweep {
    /// Mark these `expired_unreleased`.
    pub expire: Vec<Cmd>,
    /// Active leases whose hold budget ran out: `(resource, lease)`.
    pub lapsed_holds: Vec<(String, String)>,
    /// External holders' expired leases: one owner item each.
    pub owner_items: Vec<OwnerItem>,
}

fn lease<'a>(doc: &'a Value, lease_id: &str) -> Option<&'a Value> {
    doc.get("leases").and_then(|l| l.get(lease_id))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

/// The sweep at `now` over the resource documents.
pub fn sweep(docs: &[EntityDoc], now: TsUs) -> Sweep {
    let mut out = Sweep::default();
    let docs: Vec<EntityDoc> = docs.iter().filter(|d| !is_lock_resource(&d.id)).cloned().collect();
    let docs = docs.as_slice();
    for (resource, lease_id) in kordlet_domain::command::resource::due_expiries(docs, now) {
        out.expire.push(Cmd::MarkExpired { resource, lease_id });
    }
    for d in docs {
        let stopped = d.doc.get("stopped").is_some_and(|v| !v.is_null());
        let Some(leases) = d.doc.get("leases").and_then(Value::as_object) else {
            continue;
        };
        for (id, l) in leases {
            let holder = s(l, "holder");
            if holder.starts_with("external:") && s(l, "state") == "expired_unreleased" {
                out.owner_items.push(OwnerItem {
                    resource: d.id.clone(),
                    lease_id: id.clone(),
                    holder: holder.to_string(),
                    expired_for_us: now.0 - l.get("until_us").and_then(Value::as_i64).unwrap_or(now.0),
                });
            }
            let lapsed = l
                .get("hold")
                .and_then(|h| h.get("until_us"))
                .and_then(Value::as_i64)
                .is_some_and(|t| t <= now.0);
            // Only an active Kordlet lease: an expired one needs evidence, an external one the owner.
            if !stopped && lapsed && s(l, "state") == "active" && holder.starts_with("kordlet:") {
                out.lapsed_holds.push((d.id.clone(), id.clone()));
            }
        }
    }
    out
}

/// Ends a lapsed hold on the current document: every safe-release step, then the release; nothing when the lease is
/// no longer that active lease with that lapsed hold; a stop when a step or the provider fails.
pub fn end_hold(
    exec: &dyn SafeRelease,
    provider: Option<&dyn Provider>,
    doc: &EntityDoc,
    lease_id: &str,
    now: TsUs,
) -> Vec<Cmd> {
    let Some(l) = lease(&doc.doc, lease_id) else {
        return Vec::new();
    };
    let hold = l.get("hold").filter(|h| !h.is_null());
    let lapsed = hold
        .and_then(|h| h.get("until_us"))
        .and_then(Value::as_i64)
        .is_some_and(|t| t <= now.0);
    let stopped = doc.doc.get("stopped").is_some_and(|v| !v.is_null());
    if stopped || !lapsed || s(l, "state") != "active" || !s(l, "holder").starts_with("kordlet:") {
        return Vec::new();
    }
    let fence = l.get("fence").and_then(Value::as_u64).unwrap_or(0);
    let steps: Vec<String> = hold
        .and_then(|h| h.get("safe_release"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let stop = |why: &str| {
        vec![Cmd::Stop {
            resource: doc.id.clone(),
            reason: why.chars().take(200).collect(),
        }]
    };
    let mut last = None;
    for step in steps.iter().filter(|s| *s != RELEASE_STEP) {
        match exec.run(&doc.id, lease_id, fence, step) {
            Ok(receipt) => last = Some(receipt),
            Err(why) => return stop(&format!("safe-release step failed: {why}")),
        }
    }
    if doc.doc.get("kind").and_then(Value::as_str) == Some("provider_proved") {
        let Some(p) = provider else {
            return stop("a provider-proved lease needs its provider to release");
        };
        match p.release(&doc.id, s(l, "proof_sha256")) {
            Ok(receipt) => last = Some(receipt),
            Err(why) => return stop(&format!("provider release failed: {why}")),
        }
    }
    vec![Cmd::Release {
        resource: doc.id.clone(),
        lease_id: lease_id.to_string(),
        fence,
        receipt: last,
        by: "system".into(),
    }]
}

/// Releases a provider-proved Kordlet lease through its provider: the release with the provider's receipt on success,
/// a stop on failure. Nothing for an external holder's lease, another kind, or a lease that no longer holds.
pub fn release_provider(provider: &dyn Provider, doc: &EntityDoc, lease_id: &str) -> Option<Cmd> {
    if doc.doc.get("kind").and_then(Value::as_str) != Some("provider_proved") {
        return None;
    }
    let held = leases_of(&doc.doc)
        .into_iter()
        .find(|l| l.id == lease_id && l.holds())?;
    if !held.holder.starts_with("kordlet:") || held.state != "active" {
        return None;
    }
    let proof = lease(&doc.doc, lease_id)
        .map(|l| s(l, "proof_sha256"))
        .unwrap_or_default();
    if proof.trim().is_empty() {
        return Some(Cmd::Stop {
            resource: doc.id.clone(),
            reason: "the lease has no provider proof to release".into(),
        });
    }
    Some(match provider.release(&doc.id, proof) {
        Ok(receipt) => Cmd::Release {
            resource: doc.id.clone(),
            lease_id: lease_id.to_string(),
            fence: held.fence,
            receipt: Some(receipt),
            by: "system".into(),
        },
        Err(why) => Cmd::Stop {
            resource: doc.id.clone(),
            reason: format!("provider release failed: {}", why.chars().take(200).collect::<String>()),
        },
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// The safe-release executor of this release: it runs no named step (that needs the custody process, P8-02), so a
/// lapsed hold with one stops its resource for the owner's inspection instead of releasing the lease.
pub struct NoExecutor;

impl SafeRelease for NoExecutor {
    fn run(&self, _: &str, _: &str, _: u64, step: &str) -> Result<String, String> {
        Err(format!(
            "no executor in this release runs the step {:?}",
            step.chars().take(80).collect::<String>()
        ))
    }
}

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pass {
    /// Human actions timed out (or asked again for their release) this pass.
    pub timed_out: Vec<String>,
    /// Resource commands submitted, and those the domain refused (a race with the holder is expected and harmless).
    pub submitted: usize,
    pub refused: usize,
    /// External holders' expired leases: the owner's items.
    pub owner_items: Vec<OwnerItem>,
}

/// The service's state, which the API may read: the owner items of the last pass.
#[derive(Debug, Default)]
pub struct State {
    pub owner_items: Mutex<Vec<OwnerItem>>,
}

async fn submit_resource(handle: &crate::Handle, cmd: Cmd, pass: &mut Pass) {
    match handle
        .submit(Submission::new(Command::Resource(cmd), Actor::system()))
        .await
    {
        Ok(_) => pass.submitted += 1,
        Err(e) => {
            pass.refused += 1;
            tracing::debug!(target: "kordlet::resources", rejection = ?e, "a sweep command was refused");
        }
    }
}

/// The human actions to time out at `now`: open ones past their deadline, and timed-out ones whose leases are not all
/// under their release yet.
pub fn due_human_actions(view: &dyn View, docs: &[EntityDoc], now: TsUs) -> Vec<String> {
    let mut out = Vec::new();
    for d in docs {
        let status = d.doc.get("status").and_then(Value::as_str).unwrap_or_default();
        let due = d
            .doc
            .get("deadline_us")
            .and_then(Value::as_i64)
            .is_some_and(|t| t <= now.0);
        let unreleased =
            || kordlet_domain::human_action::on_timeout(&d.doc, view, now.0).is_ok_and(|cmds| !cmds.is_empty());
        if (status == "open" && due) || (status == "timed_out" && unreleased()) {
            out.push(d.id.clone());
        }
    }
    out
}

/// One pass at `now`: the human actions' timeouts first (their holds), then the sweep of every resource but the hub
/// locks' (expiries, lapsed holds ended through [`NoExecutor`]).
pub async fn pass_once(handle: &crate::Handle, now: TsUs) -> Pass {
    let mut pass = Pass::default();
    let live = handle.live();
    let actions = live.docs_of(&HUMAN_ACTION);
    for id in due_human_actions(&*live, &actions, now) {
        let sub = Submission::new(
            Command::Campaign(CampaignCmd::TimeoutHumanAction { id: id.clone() }),
            Actor::system(),
        );
        match handle.submit(sub).await {
            Ok(Reply::Campaign(CampaignReply::TimedOut { release, .. })) => {
                pass.timed_out.push(id);
                for cmd in release {
                    submit_resource(handle, cmd, &mut pass).await;
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(target: "kordlet::resources", action = %id, rejection = ?e,
                    "a human action's timeout was refused")
            }
        }
    }
    let kind = kordlet_domain::entities::resource::KIND;
    let found = sweep(&live.docs_of(&kind), now);
    for cmd in found.expire {
        submit_resource(handle, cmd, &mut pass).await;
    }
    for (resource, lease_id) in found.lapsed_holds {
        // Read again: an earlier command of this pass may have changed it.
        let Some(doc) = live.docs_of(&kind).into_iter().find(|d| d.id == resource) else {
            continue;
        };
        for cmd in end_hold(&NoExecutor, None, &doc, &lease_id, now) {
            submit_resource(handle, cmd, &mut pass).await;
        }
    }
    pass.owner_items = found.owner_items;
    pass
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let handle = deps.handle.clone();
    let clock = deps.clock.clone();
    let state = Arc::new(State::default());
    let shared = state.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(EVERY).await;
            let pass = pass_once(&handle, clock.now()).await;
            if !pass.timed_out.is_empty() || pass.submitted > 0 {
                tracing::info!(target: "kordlet::resources", timed_out = pass.timed_out.len(),
                    submitted = pass.submitted, refused = pass.refused, "resources sweep");
            }
            if let Ok(mut items) = shared.owner_items.lock() {
                for item in pass.owner_items.iter().filter(|i| !items.contains(i)) {
                    tracing::warn!(target: "kordlet::resources", resource = %item.resource, lease = %item.lease_id,
                        holder = %item.holder, "an external holder's lease expired: the owner decides its release");
                }
                *items = pass.owner_items;
            }
        }
    });
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_types::EntityKind;
    use serde_json::json;
    use std::cell::RefCell;

    fn doc(kind: &str, leases: Value) -> EntityDoc {
        EntityDoc {
            kind: EntityKind::new("resource"),
            id: "pc:shared".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "pc:shared", "kind": kind, "capacity": 1.0, "fence": 2, "stopped": null, "leases": leases}),
        }
    }

    struct Prov(Result<&'static str, &'static str>);

    impl Provider for Prov {
        fn release(&self, _: &str, _: &str) -> Result<String, String> {
            self.0.map(str::to_string).map_err(str::to_string)
        }
    }

    struct Steps(RefCell<Vec<(String, u64)>>, Option<&'static str>);

    impl SafeRelease for Steps {
        fn run(&self, _: &str, _: &str, fence: u64, step: &str) -> Result<String, String> {
            self.0.borrow_mut().push((step.to_string(), fence));
            if Some(step) == self.1 {
                Err("restore failed".into())
            } else {
                Ok(format!("receipt-{step}"))
            }
        }
    }

    fn lapsed(state: &str, holder: &str) -> Value {
        json!({"holder": holder, "state": state, "fence": 2, "until_us": 9_000_000_000i64, "proof_sha256": "p",
            "hold": {"until_us": 5, "safe_release": ["restore last healthy image", "power off"]}})
    }

    #[test]
    fn the_sweep_never_touches_a_hub_lock_and_a_named_step_without_an_executor_stops_the_resource() {
        let mut hub = doc(
            "exclusive",
            json!({"l1": {"holder": "external:agent-1", "state": "active", "fence": 1, "until_us": 1},
                "l2": {"holder": "external:agent-2", "state": "expired_unreleased", "fence": 1, "until_us": 1}}),
        );
        hub.id = format!("hub.{}", "0f".repeat(32));
        let s = sweep(std::slice::from_ref(&hub), TsUs(10));
        assert_eq!(s, Sweep::default(), "neither expired nor listed");
        let named = doc("exclusive", json!({"l1": lapsed("active", "kordlet:s1:1")}));
        assert!(matches!(
            end_hold(&NoExecutor, None, &named, "l1", TsUs(10)).as_slice(),
            [Cmd::Stop { reason, .. }] if reason.contains("no executor")
        ));
        let plain = doc(
            "exclusive",
            json!({"l1": {"holder": "kordlet:s1:1", "state": "active", "fence": 2, "until_us": 9_000_000_000i64,
                "hold": {"until_us": 5, "safe_release": [RELEASE_STEP]}}}),
        );
        assert!(matches!(
            end_hold(&NoExecutor, None, &plain, "l1", TsUs(10)).as_slice(),
            [Cmd::Release {
                fence: 2,
                receipt: None,
                ..
            }]
        ));
    }

    #[test]
    fn a_failed_provider_release_stops_the_slot_and_an_external_lease_is_never_touched() {
        let d = doc("provider_proved", json!({"l1": lapsed("active", "kordlet:s1:1")}));
        assert!(matches!(
            release_provider(&Prov(Err("exit 1")), &d, "l1"),
            Some(Cmd::Stop { .. })
        ));
        assert!(matches!(
            release_provider(&Prov(Ok("r")), &d, "l1"),
            Some(Cmd::Release { receipt: Some(_), .. })
        ));
        let ext = doc("provider_proved", json!({"l1": lapsed("active", "external:x")}));
        assert_eq!(release_provider(&Prov(Ok("r")), &ext, "l1"), None);
    }

    #[test]
    fn a_lapsed_hold_runs_its_steps_on_the_same_lease_and_releases_with_receipts() {
        let d = doc(
            "exclusive",
            json!({
                "l1": lapsed("active", "kordlet:s1:1"),
                "l2": lapsed("expired_unreleased", "kordlet:s2:1"),
                "l3": {"holder": "external:x", "state": "expired_unreleased", "fence": 1, "until_us": 1},
                "l4": {"holder": "kordlet:s3:1", "state": "active", "fence": 1, "until_us": 5}}),
        );
        let s = sweep(std::slice::from_ref(&d), TsUs(10));
        assert_eq!(
            s.expire,
            [Cmd::MarkExpired {
                resource: "pc:shared".into(),
                lease_id: "l4".into()
            }]
        );
        assert_eq!(
            s.lapsed_holds,
            [("pc:shared".to_string(), "l1".to_string())],
            "only an active Kordlet lease"
        );
        assert_eq!(s.owner_items.len(), 1, "the external lease becomes an owner item");
        let exec = Steps(RefCell::new(vec![]), None);
        let cmds = end_hold(&exec, None, &d, "l1", TsUs(10));
        assert_eq!(exec.0.borrow().len(), 2);
        assert!(
            exec.0.borrow().iter().all(|(_, f)| *f == 2),
            "every step carries the lease's fence"
        );
        assert!(matches!(cmds.as_slice(), [Cmd::Release { receipt: Some(r), .. }] if r == "receipt-power off"));
        assert!(
            end_hold(&exec, None, &d, "l2", TsUs(10)).is_empty(),
            "an expired lease is not released by a hold"
        );
        let broken = Steps(RefCell::new(vec![]), Some("restore last healthy image"));
        assert!(matches!(
            end_hold(&broken, None, &d, "l1", TsUs(10)).as_slice(),
            [Cmd::Stop { .. }]
        ));
        let provider = doc("provider_proved", json!({"l1": lapsed("active", "kordlet:s1:1")}));
        assert!(matches!(
            end_hold(&exec, None, &provider, "l1", TsUs(10)).as_slice(),
            [Cmd::Stop { .. }]
        ));
        assert!(matches!(
            end_hold(&exec, Some(&Prov(Ok("prov-receipt"))), &provider, "l1", TsUs(10)).as_slice(),
            [Cmd::Release { receipt: Some(r), .. }] if r == "prov-receipt"
        ));
    }
}
