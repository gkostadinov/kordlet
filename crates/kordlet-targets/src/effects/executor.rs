//! The custody executor (`ARCHITECTURE.md` 8.5, P8-02). A frozen safety surface (F1, F4).
//!
//! [`perform`] runs one permitted effect, in this order, and never twice:
//!
//! 1. what is about to run is what the permit covers: the request's effect type, target, argv and dry-run flag must
//!    equal the payload's (the payload is what the hash covers), the target must be the driver's, and the catalogue
//!    must accept both the parameters and the argv (a tier 3 type never takes a raw command);
//! 2. the permit's signature, payload hash, time window, fences and epoch;
//! 3. the plan's tier (the target profile's, never the caller's) must be within what the permit's source authorizes
//!    ([`source_ceiling`]: the domain's automatic authority tier 1, a standing grant tier 2, an approval the tier the
//!    owner approved it at, which its signed source names, any other source nothing); a dry run stops here with a
//!    `not_sent` receipt: the plan only, no observation, no traffic, no nonce spent;
//! 4. the preconditions are re-observed on the target and must hold (a `lease:<target>` fact is the custody process's
//!    own: `held` when the permit's fence for that target is the current one, never the target's word); the plan is
//!    made on those facts, read just now under the target's current boot, and its tier checked again as in step 3; a
//!    tier 2+ effect needs a fence for every target;
//! 5. the permit's window is checked again on the clock read just now (observing may have taken long), then the
//!    intent record is created with an exclusive create, named by the nonce: an existing one means "inspect, do not
//!    start again" and nothing is performed (a crash at any later point leaves that record);
//! 6. each step is sent once through the driver; any step that does not exit 0 stops the remaining ones;
//! 7. the target is observed again: the postconditions are checked, and the protected children must be unchanged;
//! 8. the outcome receipt (exit codes as known, unknown kept unknown, the preservation check, what it does not
//!    establish) is sealed under `kordlet/receipt/v1`, stored without overwriting, and the intent finished with its
//!    id. A failure to store it after the effect ran is `AfterEffect` with the sealed receipt, never a plain refusal.

use std::collections::BTreeMap;
use std::path::PathBuf;

use kordlet_net::LiveGrant;
use kordlet_secrets::sign::{PublicKey, Signer};
use kordlet_types::receipt::{EvidenceReceipt, Permit};
use serde_json::{Map, Value, json};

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
    #[error("what is about to run is not what the permit covers: {0}")]
    Mismatch(&'static str),
    #[error("a tier 2 or higher effect needs a lease fence for every target")]
    NoFence,
    #[error("the effect is tier {tier} on this target, above what a permit from {from} authorizes")]
    Tier { tier: u8, from: String },
    #[error("the effect ran but its receipt could not be stored")]
    AfterEffect(Box<EvidenceReceipt>),
}

/// The highest tier a permit's source authorizes: the domain's automatic authority (`enrollment`) tier 1, a standing
/// grant (`grant:<id>`) tier 2, an approval (`approval:t<tier>:<id>`) the tier the owner approved it at, which the
/// signed source names (a tier 2 tap never reaches a tier 3 effect; only a tier 3 approval carries the owner's passkey
/// assertion), at most tier 3. Any other source (a fleet release permit under build mode, an approval source that does
/// not name its tier) authorizes no target effect.
pub fn source_ceiling(source: &str) -> Option<u8> {
    if source == "enrollment" {
        Some(1)
    } else if source.starts_with("grant:") {
        Some(2)
    } else if let Some(rest) = source.strip_prefix("approval:") {
        let (tier, id) = rest.split_once(':')?;
        let tier = match tier {
            "t0" => 0,
            "t1" => 1,
            "t2" => 2,
            "t3" => 3,
            _ => return None,
        };
        (!id.is_empty()).then_some(tier)
    } else {
        None
    }
}

fn within_source(tier: u8, permit: &Permit) -> Result<(), PerformError> {
    match source_ceiling(&permit.source) {
        Some(ceiling) if tier <= ceiling => Ok(()),
        _ => Err(PerformError::Tier {
            tier,
            from: permit.source.clone(),
        }),
    }
}

/// Performs one permitted effect. `payload` is what the permit's hash covers; `request` is the driver's view of it;
/// `clock` answers the time now (microseconds since the epoch). It is read at the start and again right before the
/// intent record is made, so a permit that expired while the target was observed starts nothing: the controller
/// counts an effect absent once its permit expired with no intent, and no intent is made after that.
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
    clock: &(dyn Fn() -> i64 + Sync),
) -> Result<EvidenceReceipt, PerformError> {
    let now_us = clock();
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    check_params(&permit.effect, &params)?;
    // What runs is the request; what the permit covers is the payload: they must be the same effect.
    let payload_argv: Vec<String> = params
        .get("argv")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let targets: Vec<&str> = payload
        .get("targets")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if request.effect_type != permit.effect {
        return Err(PerformError::Mismatch("effect type"));
    }
    if request.argv != payload_argv {
        return Err(PerformError::Mismatch("argv"));
    }
    // Typed parameters the driver reads must be the permitted ones (null and an empty object are the same).
    let norm = |v: &Value| {
        if v.is_null() || v.as_object().is_some_and(Map::is_empty) {
            Value::Null
        } else {
            v.clone()
        }
    };
    if norm(&request.params) != norm(&params) {
        return Err(PerformError::Mismatch("params"));
    }
    if request.target != target.uri || !targets.contains(&request.target.as_str()) {
        return Err(PerformError::Mismatch("target"));
    }
    if request.dry_run != payload.get("dry_run").and_then(Value::as_bool).unwrap_or(false) {
        return Err(PerformError::Mismatch("dry run"));
    }
    if super::catalogue::TYPED_ONLY.contains(&permit.effect.as_str()) && !request.argv.is_empty() {
        return Err(PerformError::Catalogue(CatalogueError::RawCommand(
            permit.effect.clone(),
        )));
    }
    driver.validate(target).map_err(|r| PerformError::Refused(r.reason))?;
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
        within_source(plan.tier, permit)?;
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
    let mut before = driver.observe(g, target).await.map_err(|_| PerformError::Observe)?;
    before.values.retain(|k, _| !k.starts_with("lease:"));
    for t in &targets {
        if permit.fences.get(*t).is_some_and(|f| c.fences.get(*t) == Some(f)) {
            before.values.insert(format!("lease:{t}"), "held".into());
        }
    }
    // The facts were read just now, under the target's current boot: the plan is made on them as such.
    let planned = EffectRequest {
        now_us: now_us.max(before.read_at_us),
        boot_id: before.boot_id.clone(),
        ..request.clone()
    };
    let plan = driver
        .plan(&planned, &before)
        .map_err(|r| PerformError::Refused(r.reason))?;
    within_source(plan.tier, permit)?;
    if let Some(p) = plan.preconditions.iter().find(|p| !p.holds(&before)) {
        return Err(PerformError::Precondition(p.key.clone()));
    }
    if plan.tier >= 2 && !targets.iter().all(|t| permit.fences.contains_key(*t)) {
        return Err(PerformError::NoFence);
    }
    // Observing the target may have taken long (a hypervisor tool call takes up to half an hour): the permit must
    // still be valid when its intent is made, or nothing starts.
    if clock() >= permit.expires_at_us {
        return Err(PerformError::Permit(PermitError::Expired));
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
        // Anything but a clean exit stops the plan: a later step must not run on a failed or unknown earlier one.
        if outcome != Outcome::Exited(0) {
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
    let all_zero = outcomes.len() == plan.steps.len() && outcomes.iter().all(|o| o.get("exit_code") == Some(&json!(0)));
    let all_held = held.iter().all(|h| h["holds"] == json!(true));
    // The protected children must be what they were before the effect.
    let changed: Vec<String> = after
        .as_ref()
        .map(|a| {
            crate::facts::preserved(&before, a)
                .into_iter()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let status = if unknown || after.is_none() {
        "unknown"
    } else if all_zero && all_held && changed.is_empty() {
        "passed"
    } else {
        "failed"
    };
    let receipt = super::receipt::seal(
        &c.signer,
        base(
            status,
            json!({"steps": outcomes, "postconditions": held, "preservation": {"changed": changed}}),
            "anything beyond the listed postconditions; an unknown step may or may not have taken effect",
        ),
    );
    if super::receipt::store(&c.receipts_dir, &receipt).is_err()
        || c.intents.finish(&permit.nonce, &receipt.id).is_err()
    {
        // The effect ran: the caller gets the sealed receipt and must not treat this as "not done".
        return Err(PerformError::AfterEffect(Box::new(receipt)));
    }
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    struct Fake {
        manifest: TargetManifest,
        performed: AtomicUsize,
        observed: AtomicUsize,
        lose: bool,
        /// The tier its plan gives every effect.
        tier: u8,
        /// A clock that observing moves on by this much, as a slow hypervisor tool call does.
        slow: Option<(Arc<AtomicI64>, i64)>,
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
                tier: self.tier,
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
            if let Some((clock, took)) = &self.slow {
                clock.fetch_add(*took, Ordering::SeqCst);
            }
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
            tier: 2,
            slow: None,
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
            params: serde_json::Value::Null,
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
        let r = block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(false), &|| 10)).unwrap();
        assert_eq!(r.status, "passed");
        assert!(super::super::receipt::intact(&c.signer.public_key(), &r));
        assert_eq!(c.intents.outcome("n1"), Some(r.id.clone()));
        assert_eq!(
            block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(false), &|| 11)),
            Err(PerformError::InspectExisting),
            "a replayed permit finds its intent"
        );
        assert_eq!(d.performed.load(Ordering::SeqCst), 1, "performed once");
        // A crash right after the intent was created: the next attempt inspects, it does not act.
        let p2 = permit("n2");
        let sig2 = controller.sign(PERMIT, &permit_signing_bytes(&p2)).to_hex();
        c.intents.create("n2", &json!({})).unwrap();
        assert_eq!(
            block(perform(&c, &g, &d, &t, &p2, &sig2, &payload(), &request(false), &|| 12)),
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
            block(perform(c, &g, &d, &t, p, sig, payload, &request(false), &move || now))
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
        // The same effect, but a payload the permit's hash does not cover.
        let other = json!({"effect_type": "vm.start", "targets": ["vm:lab/1"], "params": {}, "run": "another"});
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
    fn a_request_that_differs_from_the_permitted_payload_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (c, controller) = setup(tmp.path());
        let g = kordlet_testkit::sut::test_grant();
        let d = fake(false);
        let p = permit("n1");
        let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
        let mut other_argv = request(false);
        other_argv.argv = vec!["rm".into(), "-rf".into(), "/".into()];
        let mut other_target = request(false);
        other_target.target = "vm:lab/2".into();
        let mut other_effect = request(false);
        other_effect.effect_type = "host.reboot".into();
        for (r, what) in [
            (other_argv, "argv"),
            (other_target, "target"),
            (other_effect, "effect type"),
        ] {
            let t = TargetSpec { uri: r.target.clone() };
            assert_eq!(
                block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &r, &|| 10)),
                Err(PerformError::Mismatch(what)),
                "{what}"
            );
        }
        assert_eq!(d.performed.load(Ordering::SeqCst), 0);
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
        let dry_payload = json!({"effect_type": "vm.start", "targets": ["vm:lab/1"], "params": {}, "dry_run": true});
        let mut dp = p.clone();
        dp.payload_sha256 = super::super::permit::payload_sha256(&dry_payload);
        let dsig = controller.sign(PERMIT, &permit_signing_bytes(&dp)).to_hex();
        let r = block(perform(
            &c,
            &g,
            &d,
            &t,
            &dp,
            &dsig,
            &dry_payload,
            &request(true),
            &|| 10,
        ))
        .unwrap();
        assert_eq!(r.status, "not_sent");
        assert_eq!(
            (d.performed.load(Ordering::SeqCst), d.observed.load(Ordering::SeqCst)),
            (0, 0),
            "no traffic"
        );
        assert!(!c.intents.exists("n1"));
        let lost = fake(true);
        let r = block(perform(
            &c,
            &g,
            &lost,
            &t,
            &p,
            &sig,
            &payload(),
            &request(false),
            &|| 10,
        ))
        .unwrap();
        assert_eq!(r.status, "unknown", "unknown is not success");
        assert_eq!(r.observed["steps"][0]["exit_code"], Value::Null);
    }

    // The tier is the target's plan's, and the permit's source bounds it: the domain's automatic authority covers
    // tier 1, a grant tier 2, an approval tier 3, a build-mode release permit no target effect. A refusal spends no
    // nonce and sends nothing, also for a dry run.
    #[test]
    fn a_permit_never_reaches_above_what_its_source_authorizes() {
        assert_eq!(
            ["enrollment", "grant:g", "approval:t3:a", "build_mode", "approvalx", ""].map(source_ceiling),
            [Some(1), Some(2), Some(3), None, None, None]
        );
        let tmp = tempfile::tempdir().unwrap();
        let (c, controller) = setup(tmp.path());
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: "vm:lab/1".into() };
        let d = fake(false);
        let dry_payload = json!({"effect_type": "vm.start", "targets": ["vm:lab/1"], "params": {}, "dry_run": true});
        for (source, dry) in [("enrollment", false), ("build_mode", false), ("enrollment", true)] {
            let mut p = permit(&format!("n-{}-{dry}", source.replace('_', "-")));
            p.source = source.into();
            let body = if dry { dry_payload.clone() } else { payload() };
            p.payload_sha256 = super::super::permit::payload_sha256(&body);
            let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
            assert_eq!(
                block(perform(&c, &g, &d, &t, &p, &sig, &body, &request(dry), &|| 10)),
                Err(PerformError::Tier {
                    tier: 2,
                    from: source.into()
                }),
                "{source}"
            );
            assert!(!c.intents.exists(&p.nonce));
        }
        assert_eq!(d.performed.load(Ordering::SeqCst), 0, "nothing was sent");
    }

    // An approval authorizes the tier the owner approved it at, which its signed source names: a tier 2 tap never
    // reaches an effect the target's profile plans at tier 3 (that needs the passkey), and an approval source that does
    // not name its tier authorizes nothing. Nothing is sent and no nonce spent on a refusal.
    #[test]
    fn an_approval_authorizes_only_the_tier_it_was_approved_at() {
        assert_eq!(
            [
                "approval:t2:a",
                "approval:t3:a",
                "approval:a",
                "approval:t4:a",
                "approval:t3:",
                "approval:x:a"
            ]
            .map(source_ceiling),
            [Some(2), Some(3), None, None, None, None]
        );
        let tmp = tempfile::tempdir().unwrap();
        let (c, controller) = setup(tmp.path());
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: "vm:lab/1".into() };
        let mut d = fake(false);
        d.tier = 3;
        for source in ["approval:t2:ap-1", "approval:ap-1"] {
            let mut p = permit(&format!("n-{}", source.replace(':', "-")));
            p.source = source.into();
            let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
            assert_eq!(
                block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(false), &|| 10)),
                Err(PerformError::Tier {
                    tier: 3,
                    from: source.into()
                }),
                "{source}"
            );
            assert!(!c.intents.exists(&p.nonce));
        }
        assert_eq!(d.performed.load(Ordering::SeqCst), 0, "nothing was sent");
        let mut p = permit("n-t3");
        p.source = "approval:t3:ap-1".into();
        let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
        let r = block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(false), &|| 10)).unwrap();
        assert_eq!(r.status, "passed", "the passkey approval reaches tier 3");
    }

    // The permit is valid when the effect starts: observing the target may outlast it (a hypervisor tool call takes up
    // to half an hour), and then no intent is made and nothing is sent, so the controller's "absent once the permit
    // expired with no intent" stays true.
    #[test]
    fn a_permit_that_expires_while_the_target_is_observed_starts_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (c, controller) = setup(tmp.path());
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: "vm:lab/1".into() };
        let now = Arc::new(AtomicI64::new(10));
        let mut d = fake(false);
        d.slow = Some((now.clone(), 2_000));
        let p = permit("n-slow");
        let sig = controller.sign(PERMIT, &permit_signing_bytes(&p)).to_hex();
        let clock = {
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        };
        assert_eq!(
            block(perform(&c, &g, &d, &t, &p, &sig, &payload(), &request(false), &clock)),
            Err(PerformError::Permit(PermitError::Expired))
        );
        assert_eq!(d.observed.load(Ordering::SeqCst), 1, "it was observed");
        assert_eq!(d.performed.load(Ordering::SeqCst), 0, "nothing was sent");
        assert!(!c.intents.exists("n-slow"), "no intent after expiry");
    }
}
