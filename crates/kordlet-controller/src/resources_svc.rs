//! The resources service (`ARCHITECTURE.md` 8.3, P8-03). A frozen safety surface (F9).
//!
//! What the controller does about leases on its own, as commands for the `resource` family:
//!
//! - [`sweep`] marks every active lease past its time `expired_unreleased` (still held), and finds hold budgets that
//!   ran out.
//! - [`end_hold`] runs a lapsed hold's safe-release steps through a [`SafeRelease`] executor, each step with its own
//!   receipt, and then releases the lease with the last receipt; a step that fails stops the resource for inspection
//!   instead of releasing it.
//! - [`release_provider`] calls a provider-proved reservation's enrolled release argv through a [`Provider`]: success
//!   releases the lease, failure (fail closed) stops the slot for inspection.
//!
//! An external holder's lease is never touched here: it only ever becomes `expired_unreleased` and an owner item.

use kordlet_domain::command::resource::Cmd;
use kordlet_domain::resource::leases_of;
use kordlet_types::{EntityDoc, TsUs};
use serde_json::Value;

/// A provider-proved reservation's enrolled argv (`acquire`, `renew`, `release`, `abort`).
pub trait Provider {
    /// Releases the reservation whose proof hash is `proof_sha256`; `Err` when the provider did not confirm.
    fn release(&self, resource: &str, proof_sha256: &str) -> Result<(), String>;
}

/// Runs one safe-release step of a template (restore the last healthy image, ...); answers its receipt's hash.
pub trait SafeRelease {
    fn run(&self, resource: &str, step: &str) -> Result<String, String>;
}

/// What the sweep found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sweep {
    /// Mark these `expired_unreleased`.
    pub expire: Vec<Cmd>,
    /// Hold budgets that ran out: `(resource, lease, fence, safe-release steps)`.
    pub lapsed_holds: Vec<(String, String, u64, Vec<String>)>,
}

/// The sweep at `now` over the resource documents.
pub fn sweep(docs: &[EntityDoc], now: TsUs) -> Sweep {
    let mut out = Sweep::default();
    for (resource, lease_id) in kordlet_domain::command::resource::due_expiries(docs, now) {
        out.expire.push(Cmd::MarkExpired { resource, lease_id });
    }
    for d in docs {
        let Some(leases) = d.doc.get("leases").and_then(Value::as_object) else {
            continue;
        };
        for (id, l) in leases {
            let held = matches!(
                l.get("state").and_then(Value::as_str),
                Some("active" | "expired_unreleased")
            );
            let external = l
                .get("holder")
                .and_then(Value::as_str)
                .is_some_and(|h| h.starts_with("external:"));
            let Some(hold) = l.get("hold").filter(|h| !h.is_null()) else {
                continue;
            };
            let lapsed = hold.get("until_us").and_then(Value::as_i64).is_some_and(|t| t <= now.0);
            if held && lapsed && !external {
                let steps = hold
                    .get("safe_release")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                let fence = l.get("fence").and_then(Value::as_u64).unwrap_or(0);
                out.lapsed_holds.push((d.id.clone(), id.clone(), fence, steps));
            }
        }
    }
    out
}

/// Ends a lapsed hold: every safe-release step, then the release with the last receipt; a failed step stops the
/// resource instead.
pub fn end_hold(exec: &dyn SafeRelease, resource: &str, lease_id: &str, fence: u64, steps: &[String]) -> Vec<Cmd> {
    let mut last = None;
    for step in steps {
        match exec.run(resource, step) {
            Ok(receipt) => last = Some(receipt),
            Err(why) => {
                return vec![Cmd::Stop {
                    resource: resource.to_string(),
                    reason: format!(
                        "safe-release step failed: {}",
                        why.chars().take(200).collect::<String>()
                    ),
                }];
            }
        }
    }
    vec![Cmd::Release {
        resource: resource.to_string(),
        lease_id: lease_id.to_string(),
        fence,
        receipt: last,
    }]
}

/// Releases a provider-proved lease through its provider: the release command on success, a stop on failure.
pub fn release_provider(provider: &dyn Provider, doc: &EntityDoc, lease_id: &str) -> Option<Cmd> {
    let lease = leases_of(&doc.doc)
        .into_iter()
        .find(|l| l.id == lease_id && l.holds())?;
    let proof = doc
        .doc
        .get("leases")
        .and_then(|l| l.get(lease_id))
        .and_then(|l| l.get("proof_sha256"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(match provider.release(&doc.id, &proof) {
        Ok(()) => Cmd::Release {
            resource: doc.id.clone(),
            lease_id: lease_id.to_string(),
            fence: lease.fence,
            receipt: None,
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

    fn doc(leases: Value) -> EntityDoc {
        EntityDoc {
            kind: EntityKind::new("resource"),
            id: "pc:shared".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "pc:shared", "kind": "provider_proved", "capacity": 1.0, "fence": 2, "leases": leases}),
        }
    }

    struct FailingProvider;

    impl Provider for FailingProvider {
        fn release(&self, _: &str, _: &str) -> Result<(), String> {
            Err("exit 1".into())
        }
    }

    struct Steps(RefCell<Vec<String>>, Option<&'static str>);

    impl SafeRelease for Steps {
        fn run(&self, _: &str, step: &str) -> Result<String, String> {
            self.0.borrow_mut().push(step.to_string());
            if Some(step) == self.1 {
                Err("restore failed".into())
            } else {
                Ok(format!("receipt-{step}"))
            }
        }
    }

    #[test]
    fn a_failed_provider_release_stops_the_slot() {
        let d = doc(
            json!({"l1": {"holder": "kordlet:s1:1", "state": "active", "fence": 2, "proof_sha256": "p",
            "until_us": 0}}),
        );
        assert!(matches!(
            release_provider(&FailingProvider, &d, "l1"),
            Some(Cmd::Stop { .. })
        ));
    }

    #[test]
    fn a_lapsed_hold_runs_its_safe_release_steps_and_releases_with_receipts() {
        let d = doc(json!({
            "l1": {"holder": "kordlet:s1:1", "state": "active", "fence": 2, "until_us": 9_000_000_000i64,
                "hold": {"until_us": 5, "safe_release": ["restore last healthy image", "power off"]}},
            "l2": {"holder": "external:x", "state": "expired_unreleased", "fence": 1, "until_us": 0,
                "hold": {"until_us": 5, "safe_release": ["restore"]}},
            "l3": {"holder": "kordlet:s3:1", "state": "active", "fence": 1, "until_us": 5}}));
        let s = sweep(&[d], TsUs(10));
        assert_eq!(
            s.expire,
            [Cmd::MarkExpired {
                resource: "pc:shared".into(),
                lease_id: "l3".into()
            }]
        );
        assert_eq!(
            s.lapsed_holds.len(),
            1,
            "an external holder's lease is never released here"
        );
        let (resource, lease, fence, steps) = &s.lapsed_holds[0];
        let exec = Steps(RefCell::new(vec![]), None);
        let cmds = end_hold(&exec, resource, lease, *fence, steps);
        assert_eq!(exec.0.borrow().len(), 2);
        assert_eq!(
            cmds,
            [Cmd::Release {
                resource: "pc:shared".into(),
                lease_id: "l1".into(),
                fence: 2,
                receipt: Some("receipt-power off".into())
            }]
        );
        let broken = Steps(RefCell::new(vec![]), Some("restore last healthy image"));
        assert!(matches!(
            end_hold(&broken, resource, lease, *fence, steps).as_slice(),
            [Cmd::Stop { .. }]
        ));
    }
}
