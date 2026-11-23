//! The attached-device target (`ARCHITECTURE.md` 8.2, P8-09): flash a development board, dispatch a job to a printer,
//! under the same rules as every other effect.
//!
//! `plan` requires the exclusive lease on the device URI (the fact `lease:<uri>` reads `held`; the custody executor
//! adds it from its own fences, never the device) and that the identity read from the port equals the profile's
//! serial. It reads the image or job file as a hash-pinned artifact (absolute, regular, bounded, hashing to the
//! permitted sha256) and hands the tool a private staged copy, so the bytes checked are the bytes written. `perform`
//! re-checks the staged copy and re-reads the identity on the port right before the one run of the enrolled tool
//! (which may also take `{serial}` to check it itself), and never retries; a confirmation is read back only (the
//! firmware hash the device reports); an unknown outcome is observed, never resent. Tiers come from the profile: a
//! `bench` flash is tier 2, everything else tier 3, every dispatch tier 3.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kordlet_net::LiveGrant;
use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, CollectSink, Runner};
use kordlet_types::BoxFut;
use kordlet_types::failure::{FailureClass, FailureCode};
use serde_json::Value;

use super::profile::DeviceProfile;
use crate::driver::{
    Ack, EffectPlan, EffectRequest, Outcome, PlanStep, Refusal, TargetDriver, TargetManifest, TargetSpec,
};
use crate::effects::catalogue::{read_pinned, recheck_staged, stage_pinned};
use crate::facts::{Expect, Facts};

/// How long one device tool run may take.
pub const TOOL_DEADLINE: Duration = Duration::from_secs(900);

/// An attached device.
pub struct DeviceTarget {
    pub profile: DeviceProfile,
    runner: Arc<dyn Runner>,
    /// The custody process's private directory the checked artifacts are staged in (absolute).
    stage: PathBuf,
    manifest: TargetManifest,
}

impl DeviceTarget {
    pub fn new(profile: DeviceProfile, runner: Arc<dyn Runner>, stage: PathBuf) -> DeviceTarget {
        DeviceTarget {
            profile,
            runner,
            stage,
            manifest: TargetManifest {
                kind: "device".into(),
                effects: vec![
                    "device.read_identity".into(),
                    "device.flash".into(),
                    "device.dispatch".into(),
                ],
            },
        }
    }

    fn run(&self, argv: &[String]) -> Result<(Option<i32>, bool, String), FailureCode> {
        let cmd = BoundedCommand::new(argv.iter().cloned(), std::env::temp_dir(), TOOL_DEADLINE);
        let mut sink = CollectSink::default();
        self.runner
            .run(&cmd, &mut sink, &CancelToken::new())
            .map(|r| {
                (
                    r.exit_code,
                    r.timed_out,
                    String::from_utf8_lossy(&sink.stdout).trim().to_string(),
                )
            })
            .map_err(|e| {
                FailureCode::new(FailureClass::Effect, "outcome_unknown")
                    .unwrap_or_else(|_| FailureCode::unclassified())
                    .with_param("detail", e.to_string())
            })
    }
}

fn file_and_hash(params: &Value) -> Option<(String, String)> {
    Some((
        params.get("file")?.as_str()?.to_string(),
        params.get("sha256")?.as_str()?.to_string(),
    ))
}

impl TargetDriver for DeviceTarget {
    fn manifest(&self) -> &TargetManifest {
        &self.manifest
    }

    fn validate(&self, target: &TargetSpec) -> Result<(), Refusal> {
        if !self.profile.uri_ok() || target.uri != self.profile.uri {
            return Err(Refusal::new("the target is not this profile's device"));
        }
        Ok(())
    }

    fn plan(&self, effect: &EffectRequest, facts: &Facts) -> Result<EffectPlan, Refusal> {
        if !self.manifest.effects.contains(&effect.effect_type) {
            return Err(Refusal::new("this device does not plan that effect"));
        }
        if !effect.argv.is_empty() {
            return Err(Refusal::new("a device effect takes typed parameters, never a command"));
        }
        let tier = self.profile.tier_of(&effect.effect_type);
        if effect.effect_type == "device.read_identity" {
            let argv = self
                .profile
                .argv(&effect.effect_type, "")
                .ok_or_else(|| Refusal::new("no read_identity tool"))?;
            return Ok(EffectPlan {
                tier,
                preconditions: vec![],
                steps: vec![PlanStep {
                    effect_type: effect.effect_type.clone(),
                    target: effect.target.clone(),
                    argv,
                    stdin: None,
                    dry_run: effect.dry_run,
                }],
                postconditions: vec![],
                rollback: vec![],
            });
        }
        let (file, sha) =
            file_and_hash(&effect.params).ok_or_else(|| Refusal::new("the effect names no file and sha256"))?;
        if let Some(r) = self.refusal(effect, facts) {
            return Err(r);
        }
        // The file must hash to the permitted sha256 before anything is written, and the tool gets the checked copy.
        let bytes = read_pinned(&file, &sha).map_err(|e| Refusal::new(e.to_string()))?;
        let staged = stage_pinned(&self.stage, &sha, &bytes).map_err(|e| Refusal::new(e.to_string()))?;
        let argv = self
            .profile
            .argv(&effect.effect_type, &staged.to_string_lossy())
            .ok_or_else(|| Refusal::new("no enrolled tool for that effect"))?;
        let postconditions = if effect.effect_type == "device.flash" {
            vec![Expect {
                key: "firmware_sha256".into(),
                equals: Some(sha.clone()),
            }]
        } else {
            effect.expect.clone()
        };
        Ok(EffectPlan {
            tier,
            preconditions: vec![
                Expect {
                    key: format!("lease:{}", self.profile.uri),
                    equals: Some("held".into()),
                },
                Expect {
                    key: "serial".into(),
                    equals: Some(self.profile.serial.clone()),
                },
            ],
            steps: vec![PlanStep {
                effect_type: effect.effect_type.clone(),
                target: effect.target.clone(),
                argv,
                stdin: None,
                dry_run: effect.dry_run,
            }],
            postconditions,
            rollback: vec![],
        })
    }

    fn refusal(&self, effect: &EffectRequest, facts: &Facts) -> Option<Refusal> {
        if effect.dry_run || effect.effect_type == "device.read_identity" {
            return None;
        }
        if facts.get(&format!("lease:{}", self.profile.uri)) != Some("held") {
            return Some(Refusal::new("the device's exclusive lease is not held"));
        }
        match facts.get("serial") {
            Some(s) if s == self.profile.serial => None,
            _ => Some(Refusal::new(
                "the identity read from the port is not the profile's serial",
            )),
        }
    }

    fn observe<'a>(&'a self, _g: &'a LiveGrant, _target: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
        Box::pin(async move {
            let mut facts = Facts::default();
            if let Some(argv) = self.profile.argv("device.read_identity", "") {
                let (code, timed_out, out) = self.run(&argv)?;
                if !timed_out && code == Some(0) {
                    facts.values.insert("serial".into(), out);
                }
            }
            if let Some(argv) = self.profile.argv("device.read_firmware", "") {
                let (code, timed_out, out) = self.run(&argv)?;
                if !timed_out && code == Some(0) {
                    facts.values.insert("firmware_sha256".into(), out);
                }
            }
            Ok(facts)
        })
    }

    fn perform<'a>(&'a self, _g: &'a LiveGrant, step: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>> {
        Box::pin(async move {
            if step.dry_run {
                return Ok(Ack {
                    outcome: Outcome::NotSent,
                    stdout_sha256: None,
                });
            }
            if step.effect_type != "device.read_identity" {
                // Right before the run: the staged copy still checks and the board on the port is still this one.
                let staged: Vec<&String> = step
                    .argv
                    .iter()
                    .filter(|a| std::path::Path::new(a.as_str()).parent() == Some(self.stage.as_path()))
                    .collect();
                let staged_ok = !staged.is_empty() && staged.iter().all(|a| recheck_staged(&self.stage, a).is_ok());
                let identity = self
                    .profile
                    .argv("device.read_identity", "")
                    .and_then(|argv| self.run(&argv).ok())
                    .filter(|(code, timed_out, _)| *code == Some(0) && !timed_out)
                    .map(|(_, _, out)| out);
                if !staged_ok || identity.as_deref() != Some(self.profile.serial.as_str()) {
                    return Ok(Ack {
                        outcome: Outcome::NotSent,
                        stdout_sha256: None,
                    });
                }
            }
            // Once: a lost answer is unknown, to be read back, never a second flash.
            let outcome = match self.run(&step.argv) {
                Ok((Some(c), false, _)) => Outcome::Exited(c),
                _ => Outcome::Unknown,
            };
            Ok(Ack {
                outcome,
                stdout_sha256: None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_testkit::fake_device::FakeDevice;

    fn profile(class: &str) -> DeviceProfile {
        DeviceProfile {
            uri: "device:lab:board:SN42".into(),
            port: "/dev/ttyUSB0".into(),
            serial: "SN42".into(),
            blast_radius: class.into(),
            read_identity: vec!["devtool".into(), "id".into(), "{port}".into()],
            flash: vec!["devtool".into(), "flash".into(), "{port}".into(), "{file}".into()],
            dispatch: vec!["devtool".into(), "print".into(), "{port}".into(), "{file}".into()],
            read_firmware: vec!["devtool".into(), "fw".into(), "{port}".into()],
        }
    }

    fn request(effect: &str, file: &str, sha: &str) -> EffectRequest {
        EffectRequest {
            effect_type: effect.into(),
            target: "device:lab:board:SN42".into(),
            argv: vec![],
            params: serde_json::json!({"file": file, "sha256": sha}),
            expect: vec![],
            protected_baseline: Default::default(),
            now_us: 0,
            boot_id: String::new(),
            dry_run: false,
        }
    }

    fn facts(serial: &str, lease: &str) -> Facts {
        Facts {
            values: [
                ("serial".to_string(), serial.to_string()),
                ("lease:device:lab:board:SN42".to_string(), lease.to_string()),
            ]
            .into(),
            ..Facts::default()
        }
    }

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn a_wrong_serial_a_missing_lease_or_a_wrong_image_refuse_before_anything_is_staged() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("fw.bin");
        std::fs::write(&image, b"firmware").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"firmware");
        let fake = Arc::new(FakeDevice::new("SN42"));
        let stage = tmp.path().join("stage");
        let d = DeviceTarget::new(profile("bench"), fake.clone(), stage.clone());
        let f = image.display().to_string();
        for (req, facts, why) in [
            (
                request("device.flash", &f, &sha),
                facts("SN99", "held"),
                "serial mismatch",
            ),
            (request("device.flash", &f, &sha), facts("SN42", "free"), "no lease"),
            (
                request("device.flash", &f, &"0".repeat(64)),
                facts("SN42", "held"),
                "wrong hash",
            ),
            (
                request("device.flash", "fw.bin", &sha),
                facts("SN42", "held"),
                "relative path",
            ),
        ] {
            assert!(d.plan(&req, &facts).is_err(), "{why}");
        }
        assert!(!stage.exists(), "nothing was staged, so nothing can be written");
        let plan = d
            .plan(&request("device.flash", &f, &sha), &facts("SN42", "held"))
            .unwrap();
        assert_eq!(plan.tier, 2, "a bench flash is tier 2");
        assert!(
            plan.steps[0]
                .argv
                .iter()
                .any(|a| a.starts_with(&*stage.to_string_lossy())),
            "the tool gets the staged copy, not the original"
        );
        assert_eq!(
            plan.postconditions[0].equals.as_deref(),
            Some(sha.as_str()),
            "confirmed by read-back"
        );
        let lab = DeviceTarget::new(profile("lab"), fake.clone(), stage.clone());
        assert_eq!(
            lab.plan(&request("device.flash", &f, &sha), &facts("SN42", "held"))
                .unwrap()
                .tier,
            3
        );
        assert_eq!(
            d.plan(&request("device.dispatch", &f, &sha), &facts("SN42", "held"))
                .unwrap()
                .tier,
            3,
            "a dispatch is always tier 3"
        );
    }

    #[test]
    fn a_swapped_original_still_flashes_the_checked_bytes_and_a_swapped_board_is_not_flashed() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("fw.bin");
        std::fs::write(&image, b"firmware").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"firmware");
        let fake = Arc::new(FakeDevice::new("SN42"));
        let d = DeviceTarget::new(profile("bench"), fake.clone(), tmp.path().join("stage"));
        let plan = d
            .plan(
                &request("device.flash", &image.display().to_string(), &sha),
                &facts("SN42", "held"),
            )
            .unwrap();
        std::fs::write(&image, b"evil").unwrap();
        let g = kordlet_testkit::sut::test_grant();
        assert_eq!(
            block(d.perform(&g, &plan.steps[0])).unwrap().outcome,
            Outcome::Exited(0)
        );
        let seen = block(d.observe(
            &g,
            &TargetSpec {
                uri: d.profile.uri.clone(),
            },
        ))
        .unwrap();
        assert!(plan.postconditions[0].holds(&seen), "the checked image is what landed");
        // Another board answers on the port between observation and the flash: nothing is sent.
        let other = Arc::new(FakeDevice::new("SN99"));
        let swapped = DeviceTarget::new(profile("bench"), other.clone(), tmp.path().join("stage"));
        assert_eq!(
            block(swapped.perform(&g, &plan.steps[0])).unwrap().outcome,
            Outcome::NotSent
        );
        assert!(!other.runs().iter().any(|r| r.contains(&"flash".to_string())));
    }

    #[test]
    fn through_the_executor_the_lease_comes_from_the_fences_and_a_lost_flash_is_read_back_not_resent() {
        use crate::effects::executor::{Custody, perform};
        use crate::effects::intent::IntentStore;
        use kordlet_secrets::sign::{PERMIT, Signer};
        use kordlet_types::receipt::{Permit, permit_signing_bytes};

        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("fw.bin");
        std::fs::write(&image, b"firmware").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"firmware");
        let fake = Arc::new(FakeDevice::new("SN42").losing_flash());
        let d = DeviceTarget::new(profile("bench"), fake.clone(), tmp.path().join("stage"));
        let uri = d.profile.uri.clone();
        let params = serde_json::json!({"file": image.display().to_string(), "sha256": sha});
        let payload = serde_json::json!({"effect_type": "device.flash", "targets": [uri], "params": params});
        let controller = Signer::from_seed(&[1; 32]);
        let custody = |fence: u64| Custody {
            permit_key: controller.public_key(),
            signer: Signer::from_seed(&[2; 32]),
            intents: IntentStore::open(&tmp.path().join(format!("intents-{fence}"))).unwrap(),
            receipts_dir: tmp.path().join(format!("receipts-{fence}")),
            fences: [(uri.clone(), fence)].into(),
            epoch: 7,
            produced_by: serde_json::Map::new(),
        };
        let permit = Permit {
            effect: "device.flash".into(),
            payload_sha256: crate::effects::permit::payload_sha256(&payload),
            attempt: 1,
            fences: [(uri.clone(), 4)].into(),
            source: "grant:g".into(),
            not_before_us: 0,
            expires_at_us: 1_000,
            nonce: "n1".into(),
            epoch: 7,
        };
        let sig = controller.sign(PERMIT, &permit_signing_bytes(&permit)).to_hex();
        let mut req = request("device.flash", &image.display().to_string(), &sha);
        req.now_us = 10;
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: uri.clone() };
        let r = block(perform(&custody(4), &g, &d, &t, &permit, &sig, &payload, &req, &|| 10)).unwrap();
        assert_eq!(r.observed["steps"][0]["outcome"], "unknown", "the answer was lost");
        assert_eq!(
            fake.runs().iter().filter(|r| r.contains(&"flash".to_string())).count(),
            1,
            "sent once, never again"
        );
        assert_eq!(
            r.observed["postconditions"][0]["holds"], true,
            "the read-back shows it landed"
        );
        // A permit whose fence is no longer the current lease is refused, and nothing runs.
        let stale = block(perform(&custody(5), &g, &d, &t, &permit, &sig, &payload, &req, &|| 10));
        assert!(stale.is_err());
        assert_eq!(
            fake.runs().iter().filter(|r| r.contains(&"flash".to_string())).count(),
            1
        );
    }
}
