//! The resources service (`ARCHITECTURE.md` 8.3, P8-03). A frozen safety surface (F9).
//!
//! What the controller does about leases on its own, as commands for the `resource` family (submitted as `system`):
//!
//! - [`sweep`] marks every active lease past its time `expired_unreleased` (still held), finds the active leases whose
//!   hold budget ran out, and lists the external holders' expired leases as owner items with their evidence. A
//!   stopped resource runs no automatic step.
//! - [`end_hold`] re-reads the lease, and only if it is still the same active lease with the same lapsed hold runs
//!   its safe-release steps through a [`SafeRelease`] executor (each with the lease and its fence, which the driver
//!   checks), then releases the lease with the last receipt (a provider-proved lease through its provider first); a
//!   step that fails stops the resource for inspection instead of releasing it.
//! - [`release_provider`] calls a provider-proved reservation's enrolled release argv through a [`Provider`]: success
//!   releases the lease with the provider's receipt, failure (fail closed) stops the slot. An external holder's lease
//!   is never released here.

use kordlet_domain::command::resource::Cmd;
use kordlet_domain::resource::leases_of;
use kordlet_types::{EntityDoc, TsUs};
use serde_json::Value;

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
    for step in &steps {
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

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let _ = deps;
    None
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
