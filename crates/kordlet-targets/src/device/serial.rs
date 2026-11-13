//! The attached-device target (`ARCHITECTURE.md` 8.2, P8-09): flash a development board, dispatch a job to a printer,
//! under the same rules as every other effect.
//!
//! `plan` requires the exclusive lease on the device URI (the fact `lease:<uri>` reads `held`) and that the identity
//! read from the port equals the profile's serial, and checks that the image or job file hashes to the permitted
//! sha256 before anything is written. `perform` runs the enrolled tool once with that file and never retries; a
//! confirmation is read back only (the firmware hash the device reports); an unknown outcome is observed, never
//! resent. Tiers come from the profile: a `bench` flash is tier 2, everything else tier 3, every dispatch tier 3.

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
use crate::facts::{Expect, Facts};

/// How long one device tool run may take.
pub const TOOL_DEADLINE: Duration = Duration::from_secs(900);

/// An attached device.
pub struct DeviceTarget {
    pub profile: DeviceProfile,
    runner: Arc<dyn Runner>,
    manifest: TargetManifest,
}

impl DeviceTarget {
    pub fn new(profile: DeviceProfile, runner: Arc<dyn Runner>) -> DeviceTarget {
        DeviceTarget {
            profile,
            runner,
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
        // The file must hash to the permitted sha256 before anything is written.
        let bytes = std::fs::read(&file).map_err(|_| Refusal::new("the image or job file cannot be read"))?;
        if kordlet_types::hash::sha256_hex(&bytes) != sha {
            return Err(Refusal::new("the file does not hash to the permitted sha256"));
        }
        let argv = self
            .profile
            .argv(&effect.effect_type, &file)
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
    fn a_wrong_serial_a_missing_lease_or_a_wrong_image_refuse_before_anything_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("fw.bin");
        std::fs::write(&image, b"firmware").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"firmware");
        let fake = Arc::new(FakeDevice::new("SN42"));
        let d = DeviceTarget::new(profile("bench"), fake.clone());
        let f = image.display().to_string();
        assert!(
            d.plan(&request("device.flash", &f, &sha), &facts("SN99", "held"))
                .is_err(),
            "serial mismatch"
        );
        assert!(
            d.plan(&request("device.flash", &f, &sha), &facts("SN42", "free"))
                .is_err(),
            "no lease"
        );
        assert!(
            d.plan(&request("device.flash", &f, &"0".repeat(64)), &facts("SN42", "held"))
                .is_err(),
            "wrong hash"
        );
        assert!(fake.runs().is_empty(), "nothing was written");
        let plan = d
            .plan(&request("device.flash", &f, &sha), &facts("SN42", "held"))
            .unwrap();
        assert_eq!(plan.tier, 2, "a bench flash is tier 2");
        assert_eq!(
            plan.postconditions[0].equals.as_deref(),
            Some(sha.as_str()),
            "confirmed by read-back"
        );
        let lab = DeviceTarget::new(profile("lab"), fake.clone());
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
    fn a_flash_is_sent_once_and_a_lost_answer_is_read_back_not_resent() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("fw.bin");
        std::fs::write(&image, b"firmware").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"firmware");
        let fake = Arc::new(FakeDevice::new("SN42").losing_flash());
        let d = DeviceTarget::new(profile("bench"), fake.clone());
        let plan = d
            .plan(
                &request("device.flash", &image.display().to_string(), &sha),
                &facts("SN42", "held"),
            )
            .unwrap();
        let g = kordlet_testkit::sut::test_grant();
        let ack = block(d.perform(&g, &plan.steps[0])).unwrap();
        assert_eq!(ack.outcome, Outcome::Unknown);
        assert_eq!(
            fake.runs().iter().filter(|r| r.contains(&"flash".to_string())).count(),
            1,
            "one flash"
        );
        // The flash did land: the read-back shows the firmware, which is how the outcome is learned.
        let seen = block(d.observe(
            &g,
            &TargetSpec {
                uri: d.profile.uri.clone(),
            },
        ))
        .unwrap();
        assert!(plan.postconditions[0].holds(&seen));
    }
}
