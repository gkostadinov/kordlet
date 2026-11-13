//! The custody executor (`ARCHITECTURE.md` 8.5, P8-02). A frozen safety surface (F1, F4).
//!
//! [`perform`] runs one permitted effect, in this order, and never twice:
//!
//! 1. the effect's parameters fit the catalogue (a tier 3 type never takes a raw command);
//! 2. the permit's signature, payload hash (recomputed over what is about to run), time window, fences and epoch;
//! 3. a dry run stops here with a `not_sent` receipt: no observation, no traffic, no nonce spent;
//! 4. the preconditions are re-observed on the target and must hold;
//! 5. the intent record is created with an exclusive create, named by the nonce: an existing one means "inspect, do
//!    not start again" and nothing is performed (a crash at any later point leaves that record);
//! 6. each step is sent once through the driver; an unknown outcome stops the remaining steps;
//! 7. the target is observed again, the postconditions are checked;
//! 8. the outcome receipt (exit codes as known, unknown kept unknown, what it does not establish) is sealed under
//!    `kordlet/receipt/v1`, stored without overwriting, and the intent finished with its id.

use std::collections::BTreeMap;
use std::path::PathBuf;

use kordlet_net::LiveGrant;
use kordlet_secrets::sign::{PublicKey, Signer};
use kordlet_types::receipt::{EvidenceReceipt, Permit};
use serde_json::{Value, json};

use super::catalogue::{CatalogueError, check_params};
use super::intent::{IntentError, IntentStore};
use super::permit::{PermitError, check};
use crate::driver::{EffectRequest, Outcome, TargetDriver, TargetSpec};

/// What the custody process holds.
pub struct Custody {
    /// The controller's permit key.
    pub permit_key: PublicKey,
    /// This custody process's receipt key.
    pub signer: Signer,
    pub intents: IntentStore,
    pub receipts_dir: PathBuf,
    /// The current lease fences, by resource.
    pub fences: BTreeMap<String, u64>,
    pub epoch: u64,
    /// Who this receipt is produced by: `worker`, `machine`, `boot_id`.
    pub produced_by: serde_json::Map<String, Value>,
}

/// Why an effect was not performed.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum PerformError {
    #[error(transparent)]
    Catalogue(#[from] CatalogueError),
    #[error(transparent)]
    Permit(#[from] PermitError),
    #[error("the target refused the plan: {0}")]
    Refused(String),
    #[error("a precondition does not hold: {0}")]
    Precondition(String),
    #[error("an intent for this permit exists: inspect, do not start again")]
    InspectExisting,
    #[error("the intent store: {0}")]
    Intent(String),
    #[error("observing the target failed")]
    Observe,
    #[error("the receipt could not be stored")]
    Store,
}

/// Performs one permitted effect. `payload` is what the permit's hash covers; `request` is the driver's view of it.
#[allow(clippy::too_many_arguments)]
pub async fn perform(
    c: &Custody,
    g: &LiveGrant,
    driver: &dyn TargetDriver,
    target: &TargetSpec,
    permit: &Permit,
    signature: &str,
    payload: &Value,
    request: &EffectRequest,
    now_us: i64,
) -> Result<EvidenceReceipt, PerformError> {
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    check_params(&permit.effect, &params)?;
    check(permit, signature, &c.permit_key, payload, now_us, &c.fences, c.epoch)?;
    let base = |status: &str, observed: Value, not_established: &str| EvidenceReceipt {
        id: String::new(),
        kind: "effect".into(),
        schema_ver: 1,
        subject: format!("effect:{}", permit.nonce),
        target: Some(request.target.clone()),
        inputs: vec![permit.payload_sha256.clone()],
        observed,
        artifacts: vec![],
        status: status.into(),
        not_established: not_established.into(),
        scope: serde_json::Map::new(),
        produced_by: c.produced_by.clone(),
        at_us: now_us,
        signature: None,
    };
    if request.dry_run {
        let plan = driver
            .plan(request, &crate::facts::Facts::default())
            .map_err(|r| PerformError::Refused(r.reason))?;
        let steps: Vec<Value> = plan.steps.iter().map(|s| json!({"argv": s.argv})).collect();
        return Ok(super::receipt::seal(
            &c.signer,
            base(
                "not_sent",
                json!({"plan": steps, "tier": plan.tier}),
                "anything about the target: nothing was sent",
            ),
        ));
    }
    let before = driver.observe(g, target).await.map_err(|_| PerformError::Observe)?;
    let plan = driver
        .plan(request, &before)
        .map_err(|r| PerformError::Refused(r.reason))?;
    if let Some(p) = plan.preconditions.iter().find(|p| !p.holds(&before)) {
        return Err(PerformError::Precondition(p.key.clone()));
    }
    c.intents
        .create(
            &permit.nonce,
            &json!({"payload_sha256": permit.payload_sha256, "effect": permit.effect, "target": request.target,
                "steps": plan.steps.len(), "at_us": now_us}),
        )
        .map_err(|e| match e {
            IntentError::Exists => PerformError::InspectExisting,
            other => PerformError::Intent(other.to_string()),
        })?;
    let mut outcomes = Vec::new();
    for step in &plan.steps {
        let ack = driver.perform(g, step).await;
        let outcome = match &ack {
            Ok(a) => a.outcome,
            Err(_) => Outcome::Unknown,
        };
        outcomes.push(match outcome {
            Outcome::Exited(code) => json!({"exit_code": code}),
            Outcome::NotSent => json!({"exit_code": null, "sent": false}),
            Outcome::Unknown => json!({"exit_code": null, "outcome": "unknown"}),
        });
        if outcome == Outcome::Unknown {
            break;
        }
    }
    let unknown = outcomes.iter().any(|o| o.get("outcome").is_some());
    let after = driver.observe(g, target).await.ok();
    let held: Vec<Value> = plan
        .postconditions
        .iter()
        .map(|p| json!({"key": p.key, "holds": after.as_ref().is_some_and(|f| p.holds(f))}))
        .collect();
    let all_zero = outcomes.iter().all(|o| o.get("exit_code") == Some(&json!(0)));
    let all_held = held.iter().all(|h| h["holds"] == json!(true));
    let status = if unknown || after.is_none() {
        "unknown"
    } else if all_zero && all_held {
        "passed"
    } else {
        "failed"
    };
    let receipt = super::receipt::seal(
        &c.signer,
        base(
            status,
            json!({"steps": outcomes, "postconditions": held}),
            "anything beyond the listed postconditions; an unknown step may or may not have taken effect",
        ),
    );
    super::receipt::store(&c.receipts_dir, &receipt).map_err(|_| PerformError::Store)?;
    c.intents
        .finish(&permit.nonce, &receipt.id)
        .map_err(|e| PerformError::Intent(e.to_string()))?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{Ack, EffectPlan, PlanStep, Refusal, TargetManifest};
    use crate::facts::Facts;
    use kordlet_secrets::sign::PERMIT;
    use kordlet_types::receipt::permit_signing_bytes;
    use kordlet_types::{BoxFut, FailureCode};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake {
        manifest: TargetManifest,
        performed: AtomicUsize,
        observed: AtomicUsize,
        lose: bool,
    }

    impl TargetDriver for Fake {
        fn manifest(&self) -> &TargetManifest {
            &self.manifest
        }
        fn validate(&self, _: &TargetSpec) -> Result<(), Refusal> {
            Ok(())
        }
        fn plan(&self, e: &EffectRequest, _: &Facts) -> Result<EffectPlan, Refusal> {
            Ok(EffectPlan {
                tier: 2,
                preconditions: vec![],
                steps: vec![PlanStep {
                    effect_type: e.effect_type.clone(),
                    target: e.target.clone(),
                    argv: e.argv.clone(),
                    stdin: None,
                    dry_run: e.dry_run,
                }],
                postconditions: e.expect.clone(),
                rollback: vec![],
            })
        }
        fn refusal(&self, _: &EffectRequest, _: &Facts) -> Option<Refusal> {
            None
        }
        fn observe<'a>(&'a self, _: &'a LiveGrant, _: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
            self.observed.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(Facts {
                    values: [("service:app".to_string(), "active".to_string())].into(),
                    ..Facts::default()
                })
            })
        }
        fn perform<'a>(&'a self, _: &'a LiveGrant, _: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>> {
            self.performed.fetch_add(1, Ordering::SeqCst);
            let lose = self.lose;
            Box::pin(async move {
                Ok(Ack {
                    outcome: if lose { Outcome::Unknown } else { Outcome::Exited(0) },
                    stdout_sha256: None,
                })
            })
        }
    }

    fn fake(lose: bool) -> Fake {
        Fake {
            manifest: TargetManifest {
                kind: "fake".into(),
                effects: vec!["vm.start".into()],
            },
            performed: AtomicUsize::new(0),
            observed: AtomicUsize::new(0),
            lose,
        }
    }

    fn payload() -> Value {
        json!({"effect_type": "vm.start", "targets": ["vm:lab/1"], "params": {}})
    }

    fn setup(dir: &std::path::Path) -> (Custody, Signer) {
        let controller = Signer::from_seed(&[1; 32]);
        let c = Custody {
            permit_key: controller.public_key(),
            signer: Signer::from_seed(&[2; 32]),
            intents: IntentStore::open(&dir.join("intents")).unwrap(),
            receipts_dir: dir.join("receipts"),
            fences: [("vm:lab/1".to_string(), 4)].into(),
            epoch: 7,
            produced_by: serde_json::Map::new(),
        };
        (c, controller)
    }

    fn permit(nonce: &str) -> Permit {
        Permit {
            effect: "vm.start".into(),
            payload_sha256: super::super::permit::payload_sha256(&payload()),
            attempt: 1,
            fences: [("vm:lab/1".to_string(), 4)].into(),
            source: "grant:g".into(),
            not_before_us: 0,
            expires_at_us: 1_000,
            nonce: nonce.into(),
            epoch: 7,
        }
    }

    fn request(dry_run: bool) -> EffectRequest {
        EffectRequest {
            effect_type: "vm.start".into(),
            target: "vm:lab/1".into(),
            argv: vec![],
            expect: vec![crate::facts::Expect {
                key: "service:app".into(),
                equals: Some("active".into()),
            }],
            protected_baseline: BTreeMap::new(),
            now_us: 10,
            boot_id: "b".into(),
            dry_run,
        }
    }

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn a_permit_is_performed_once_and_a_replay_or_a_crash_never_repeats_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (c, controller) = setup(tmp.path());
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: "vm:lab/1".into() };
        let d = fake(false);
        let p = permit("n1");
        let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
        let r = block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(false), 10)).unwrap();
        assert_eq!(r.status, "passed");
        assert!(super::super::receipt::intact(&c.signer.public_key(), &r));
        assert_eq!(c.intents.outcome("n1"), Some(r.id.clone()));
        assert_eq!(
            block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(false), 11)),
            Err(PerformError::InspectExisting),
            "a replayed permit finds its intent"
        );
        assert_eq!(d.performed.load(Ordering::SeqCst), 1, "performed once");
        // A crash right after the intent was created: the next attempt inspects, it does not act.
        let p2 = permit("n2");
        let sig2 = controller.sign(PERMIT, &permit_signing_bytes(&p2)).to_hex();
        c.intents.create("n2", &json!({})).unwrap();
        assert_eq!(
            block(perform(&c, &g, &d, &t, &p2, &sig2, &payload(), &request(false), 12)),
            Err(PerformError::InspectExisting)
        );
        assert_eq!(d.performed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn forged_expired_wrong_hash_fence_and_epoch_permits_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut c, controller) = setup(tmp.path());
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: "vm:lab/1".into() };
        let d = fake(false);
        let p = permit("n1");
        let forged = Signer::from_seed(&[9; 32])
            .sign(PERMIT, &permit_signing_bytes(&p))
            .to_hex();
        let run = |c: &Custody, p: &Permit, sig: &str, payload: &Value, now: i64| {
            block(perform(c, &g, &d, &t, p, sig, payload, &request(false), now))
        };
        assert_eq!(
            run(&c, &p, &forged, &payload(), 10),
            Err(PerformError::Permit(PermitError::Signature))
        );
        let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
        assert_eq!(
            run(&c, &p, &sig, &payload(), 1_000),
            Err(PerformError::Permit(PermitError::Expired))
        );
        let other = json!({"effect_type": "vm.start", "targets": ["vm:lab/2"], "params": {}});
        assert_eq!(
            run(&c, &p, &sig, &other, 10),
            Err(PerformError::Permit(PermitError::Hash))
        );
        c.fences.insert("vm:lab/1".into(), 5);
        assert_eq!(
            run(&c, &p, &sig, &payload(), 10),
            Err(PerformError::Permit(PermitError::Fence("vm:lab/1".into())))
        );
        c.fences.insert("vm:lab/1".into(), 4);
        c.epoch = 8;
        assert_eq!(
            run(&c, &p, &sig, &payload(), 10),
            Err(PerformError::Permit(PermitError::Epoch))
        );
        assert_eq!(d.performed.load(Ordering::SeqCst), 0, "nothing was performed");
        assert!(!c.intents.exists("n1"), "no nonce was spent");
    }

    #[test]
    fn a_dry_run_sends_nothing_and_a_lost_answer_is_an_unknown_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let (c, controller) = setup(tmp.path());
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: "vm:lab/1".into() };
        let d = fake(false);
        let p = permit("n1");
        let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
        let r = block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(true), 10)).unwrap();
        assert_eq!(r.status, "not_sent");
        assert_eq!(
            (d.performed.load(Ordering::SeqCst), d.observed.load(Ordering::SeqCst)),
            (0, 0),
            "no traffic"
        );
        assert!(!c.intents.exists("n1"));
        let lost = fake(true);
        let r = block(perform(&c, &g, &lost, &t, &p, &sig, &payload(), &request(false), 10)).unwrap();
        assert_eq!(r.status, "unknown", "unknown is not success");
        assert_eq!(r.observed["steps"][0]["exit_code"], Value::Null);
    }
}
