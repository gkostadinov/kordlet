//! The SSH host target (`ARCHITECTURE.md` 8.2, P8-05).
//!
//! The system `ssh` runs through `kordlet_proc::run` with an argv array: `ssh -o BatchMode=yes ... -T <host> sh -s`.
//! The remote side reads one structured script on standard input; the command inside it is the argv, each argument
//! single-quoted, so nothing is ever built into a remote shell string by concatenation.
//!
//! The target's profile declares its read-only argv prefixes (tier 0), its mutating prefixes and their tier, its
//! protected children, blast-radius class and reach. A command outside the prefixes gets the profile's highest tier
//! ([`SshProfile::tier_of`], the same rule as `kordlet_domain::tier::classify`, which stays authoritative). A tier 2
//! or higher effect needs facts read under the current boot and within their time to live, and a protected child that
//! changed since the baseline blocks the effect. A dry run causes no traffic; a step is sent once, and an answer that
//! did not come (a timeout, no exit code) is `Unknown`, to be observed, never resent.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kordlet_net::LiveGrant;
use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, CollectSink, Runner, StdinSpec};
use kordlet_types::BoxFut;
use kordlet_types::failure::{FailureClass, FailureCode};

use crate::driver::{
    Ack, EffectPlan, EffectRequest, Outcome, PlanStep, Refusal, TargetDriver, TargetManifest, TargetSpec,
};
use crate::facts::{Facts, preserved};

/// How long one SSH step may take.
pub const STEP_DEADLINE: Duration = Duration::from_secs(600);

/// What a target profile declares.
#[derive(Debug, Clone, PartialEq)]
pub struct SshProfile {
    /// The `ssh` destination (an alias of the user's ssh configuration).
    pub host: String,
    pub uri: String,
    pub read_only: Vec<Vec<String>>,
    pub mutating: Vec<Vec<String>>,
    pub mutating_tier: u8,
    pub highest_tier: u8,
    pub protected_children: Vec<String>,
    pub blast_radius: String,
    /// Facts to read: key and the argv that prints the value.
    pub observe: Vec<(String, Vec<String>)>,
    pub facts_ttl_s: i64,
}

impl SshProfile {
    /// The tier of an argv on this target: safe characters only; a read-only prefix followed by plain words is 0; a
    /// mutating prefix is the mutating tier; anything else the highest.
    pub fn tier_of(&self, argv: &[String]) -> u8 {
        let safe = |a: &String| {
            !a.is_empty()
                && a.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | ':' | '=' | ',' | '@' | '+' | '-')
                })
        };
        if argv.is_empty() || !argv.iter().all(safe) {
            return self.highest_tier;
        }
        let prefix = |p: &Vec<String>| !p.is_empty() && argv.len() >= p.len() && argv[..p.len()] == p[..];
        // After a declared prefix only plain words may follow: no path, no flag, no other host.
        let plain_tail = |p: &Vec<String>| {
            argv[p.len()..].iter().all(|a| {
                !a.starts_with('-')
                    && a.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
        };
        let read_only = self.read_only.iter().any(|p| prefix(p) && plain_tail(p));
        let mutating = self.mutating.iter().any(|p| prefix(p) && plain_tail(p));
        if mutating {
            self.mutating_tier.max(1).min(self.highest_tier)
        } else if read_only {
            0
        } else {
            self.highest_tier
        }
    }
}

/// Quotes one argument for a POSIX shell: single quotes, with each `'` closed, escaped and reopened.
pub fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// The script piped to `sh -s` for one argv.
pub fn script(argv: &[String]) -> String {
    let words: Vec<String> = argv.iter().map(|a| quote(a)).collect();
    format!("set -eu\nexec {}\n", words.join(" "))
}

fn fail(class: FailureClass, code: &str, detail: &str) -> FailureCode {
    FailureCode::new(class, code)
        .unwrap_or_else(|_| FailureCode::unclassified())
        .with_param("detail", detail.chars().take(500).collect::<String>())
}

/// An SSH host.
pub struct SshHost {
    pub profile: SshProfile,
    runner: Arc<dyn Runner>,
    manifest: TargetManifest,
}

impl SshHost {
    pub fn new(profile: SshProfile, runner: Arc<dyn Runner>) -> SshHost {
        SshHost {
            profile,
            runner,
            manifest: TargetManifest {
                kind: "ssh".into(),
                effects: vec!["ssh.exec".into(), "probe.read".into()],
            },
        }
    }

    /// The local argv that reaches the host.
    pub fn ssh_argv(&self) -> Vec<String> {
        [
            "ssh",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=yes",
            "-T",
            // The destination can never be read as an option.
            "--",
            self.profile.host.as_str(),
            "sh",
            "-s",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    fn run_script(&self, stdin: &str) -> Result<(Option<i32>, bool, Vec<u8>), FailureCode> {
        let mut cmd = BoundedCommand::new(self.ssh_argv(), std::env::temp_dir(), STEP_DEADLINE);
        cmd.stdin = StdinSpec::Bytes(stdin.as_bytes().to_vec());
        let mut sink = CollectSink::default();
        match self.runner.run(&cmd, &mut sink, &CancelToken::new()) {
            Ok(r) => Ok((r.exit_code, r.timed_out, sink.stdout)),
            Err(kordlet_proc::run::RunError::Spawn(e)) => Err(fail(FailureClass::Env, "tool_missing", &e.to_string())),
            Err(e) => Err(fail(FailureClass::Effect, "outcome_unknown", &e.to_string())),
        }
    }
}

impl TargetDriver for SshHost {
    fn manifest(&self) -> &TargetManifest {
        &self.manifest
    }

    fn validate(&self, target: &TargetSpec) -> Result<(), Refusal> {
        if self.profile.host.trim().is_empty() || self.profile.host.starts_with('-') {
            return Err(Refusal::new("the profile names no usable ssh destination"));
        }
        if target.uri != self.profile.uri {
            return Err(Refusal::new("the target is not this profile's"));
        }
        Ok(())
    }

    fn plan(&self, effect: &EffectRequest, facts: &Facts) -> Result<EffectPlan, Refusal> {
        if !self.manifest.effects.contains(&effect.effect_type) {
            return Err(Refusal::new("this target does not plan that effect"));
        }
        if effect.argv.is_empty() {
            return Err(Refusal::new("an exec effect needs a command"));
        }
        let tier = self.profile.tier_of(&effect.argv);
        if effect.effect_type == "probe.read" && tier != 0 {
            return Err(Refusal::new(
                "a probe may only observe: this command is not read-only on this target",
            ));
        }
        // A dry run only plans: it reads nothing and sends nothing, so freshness and preservation wait for the real
        // run, which re-observes.
        if !effect.dry_run {
            if let Some(r) = self.refusal(effect, facts) {
                return Err(r);
            }
            if tier >= 2 {
                if !facts.usable_for(tier, effect.now_us, &effect.boot_id) {
                    return Err(Refusal::new("the facts are stale or from another boot: observe first"));
                }
                if let Some(missing) = self
                    .profile
                    .protected_children
                    .iter()
                    .find(|c| facts.get(&format!("protected:{c}")).is_none())
                {
                    return Err(Refusal::new(format!("protected child {missing} was not observed")));
                }
            }
        }
        // The protected children must still read as observed when the effect starts.
        let preconditions = self
            .profile
            .protected_children
            .iter()
            .filter_map(|c| {
                let key = format!("protected:{c}");
                facts.get(&key).map(|v| crate::facts::Expect {
                    key: key.clone(),
                    equals: Some(v.to_string()),
                })
            })
            .collect();
        let step = PlanStep {
            effect_type: effect.effect_type.clone(),
            target: effect.target.clone(),
            argv: effect.argv.clone(),
            stdin: Some(script(&effect.argv)),
            dry_run: effect.dry_run,
        };
        Ok(EffectPlan {
            tier,
            preconditions,
            steps: vec![step],
            postconditions: effect.expect.clone(),
            rollback: Vec::new(),
        })
    }

    fn refusal(&self, effect: &EffectRequest, facts: &Facts) -> Option<Refusal> {
        let baseline = Facts {
            values: effect
                .protected_baseline
                .iter()
                .map(|(k, v)| (format!("protected:{k}"), v.clone()))
                .collect(),
            ..Facts::default()
        };
        let current = Facts {
            values: facts
                .values
                .iter()
                .filter(|(k, _)| {
                    k.strip_prefix("protected:")
                        .is_some_and(|c| self.profile.protected_children.iter().any(|p| p == c))
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            ..Facts::default()
        };
        let changed = preserved(&baseline, &current);
        (!effect.protected_baseline.is_empty() && !changed.is_empty())
            .then(|| Refusal::new(format!("protected children changed: {}", changed.join(", "))))
    }

    fn observe<'a>(&'a self, _g: &'a LiveGrant, _target: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
        Box::pin(async move {
            let mut values = BTreeMap::new();
            for (key, argv) in &self.profile.observe {
                let (code, timed_out, out) = self.run_script(&script(argv))?;
                if timed_out || code != Some(0) {
                    return Err(fail(
                        FailureClass::Effect,
                        "readback_mismatch",
                        &format!("observing {key} failed"),
                    ));
                }
                values.insert(key.clone(), String::from_utf8_lossy(&out).trim().to_string());
            }
            let boot_id = values.get("boot_id").cloned().unwrap_or_default();
            Ok(Facts {
                values,
                read_at_us: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_micros() as i64),
                ttl_s: self.profile.facts_ttl_s,
                boot_id,
            })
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
            let stdin = step.stdin.clone().unwrap_or_else(|| script(&step.argv));
            let (code, timed_out, out) = match self.run_script(&stdin) {
                Ok(r) => r,
                // Started or not, the step's fate is unknown: observe, never resend.
                Err(f) if f.code == "outcome_unknown" => {
                    return Ok(Ack {
                        outcome: Outcome::Unknown,
                        stdout_sha256: None,
                    });
                }
                Err(f) => return Err(f),
            };
            let outcome = match (timed_out, code) {
                // 255 is ssh's own failure (a connection lost mid-command, too): the step may have happened.
                (false, Some(255)) => Outcome::Unknown,
                (false, Some(c)) => Outcome::Exited(c),
                _ => Outcome::Unknown,
            };
            Ok(Ack {
                outcome,
                stdout_sha256: Some(kordlet_types::hash::sha256_hex(&out)),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A recording runner (the testkit's fake host lives in a crate that depends on this one).
    struct Host {
        sent: Mutex<Vec<String>>,
        answer: Option<(Option<i32>, bool, &'static str)>,
    }

    impl Runner for Host {
        fn run(
            &self,
            cmd: &BoundedCommand,
            sink: &mut dyn kordlet_proc::run::OutputSink,
            _c: &CancelToken,
        ) -> Result<kordlet_proc::run::RunResult, kordlet_proc::run::RunError> {
            if let StdinSpec::Bytes(b) = &cmd.stdin {
                self.sent.lock().unwrap().push(String::from_utf8_lossy(b).to_string());
            }
            let (code, timed_out, out) = self.answer.unwrap_or((Some(0), false, ""));
            sink.stdout(out.as_bytes());
            Ok(kordlet_proc::run::RunResult {
                exit_code: code,
                signal: None,
                timed_out,
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    fn profile() -> SshProfile {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        SshProfile {
            host: "lab-host".into(),
            uri: "ssh:lab".into(),
            read_only: vec![v(&["systemctl", "status"])],
            mutating: vec![v(&["systemctl", "restart", "app"])],
            mutating_tier: 2,
            highest_tier: 3,
            protected_children: vec!["vm/101".into()],
            blast_radius: "host".into(),
            observe: vec![("boot_id".into(), v(&["cat", "/proc/sys/kernel/random/boot_id"]))],
            facts_ttl_s: 60,
        }
    }

    fn host(answer: Option<(Option<i32>, bool, &'static str)>) -> (SshHost, Arc<Host>) {
        let h = Arc::new(Host {
            sent: Mutex::new(vec![]),
            answer,
        });
        (SshHost::new(profile(), h.clone()), h)
    }

    fn request(argv: &[&str], dry_run: bool) -> EffectRequest {
        EffectRequest {
            effect_type: "ssh.exec".into(),
            target: "ssh:lab".into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            params: serde_json::Value::Null,
            expect: vec![],
            protected_baseline: [("vm/101".to_string(), "running".to_string())].into(),
            now_us: 10,
            boot_id: "b1".into(),
            dry_run,
        }
    }

    fn facts(vm: &str) -> Facts {
        Facts {
            values: [("protected:vm/101".to_string(), vm.to_string())].into(),
            read_at_us: 0,
            ttl_s: 60,
            boot_id: "b1".into(),
        }
    }

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn a_dry_run_sends_nothing_and_a_lost_answer_is_unknown_never_resent() {
        let g = kordlet_testkit::sut::test_grant();
        let (dry, rec) = host(None);
        let plan = dry
            .plan(&request(&["systemctl", "restart", "app"], true), &facts("running"))
            .unwrap();
        assert_eq!(plan.tier, 2);
        let ack = block(dry.perform(&g, &plan.steps[0])).unwrap();
        assert_eq!(ack.outcome, Outcome::NotSent);
        assert!(rec.sent.lock().unwrap().is_empty(), "zero traffic");
        let (lost, rec) = host(Some((None, true, "")));
        let plan = lost
            .plan(&request(&["systemctl", "restart", "app"], false), &facts("running"))
            .unwrap();
        let ack = block(lost.perform(&g, &plan.steps[0])).unwrap();
        assert_eq!(ack.outcome, Outcome::Unknown);
        assert_eq!(rec.sent.lock().unwrap().len(), 1, "sent once");
        assert!(
            rec.sent.lock().unwrap()[0].contains("exec 'systemctl' 'restart' 'app'"),
            "argv quoted on stdin"
        );
    }

    #[test]
    fn tiers_staleness_and_protected_children() {
        let (h, _) = host(None);
        assert_eq!(
            h.profile.tier_of(&["rm".into(), "-rf".into(), "/".into()]),
            3,
            "outside the prefixes"
        );
        assert_eq!(
            h.profile.tier_of(&["systemctl".into(), "status".into(), "app".into()]),
            0
        );
        assert_eq!(
            h.profile
                .tier_of(&["systemctl".into(), "status".into(), "--host=x".into()]),
            3
        );
        assert_eq!(
            h.profile.tier_of(&[
                "systemctl".into(),
                "restart".into(),
                "app".into(),
                "--host=root@other".into()
            ]),
            3,
            "a mutating prefix does not stretch to other flags"
        );
        let mut probe = request(&["systemctl", "stop", "sshd"], false);
        probe.effect_type = "probe.read".into();
        assert!(
            h.plan(&probe, &facts("running")).is_err(),
            "a probe that mutates is refused"
        );
        assert!(
            h.plan(&request(&[], false), &facts("running")).is_err(),
            "an empty command"
        );
        let mut no_child = facts("running");
        no_child.values.clear();
        let mut no_baseline = request(&["systemctl", "restart", "app"], false);
        no_baseline.protected_baseline.clear();
        assert!(
            h.plan(&no_baseline, &no_child).is_err(),
            "an unobserved protected child refuses tier 2"
        );
        assert!(
            h.plan(&request(&["systemctl", "restart", "app"], true), &Facts::default())
                .is_ok(),
            "a dry run plans without facts"
        );
        let stale = Facts {
            read_at_us: -100_000_000,
            ..facts("running")
        };
        assert!(
            h.plan(&request(&["systemctl", "restart", "app"], false), &stale)
                .is_err(),
            "stale facts"
        );
        let changed = h.plan(&request(&["systemctl", "restart", "app"], false), &facts("stopped"));
        assert!(
            changed.unwrap_err().reason.contains("vm/101"),
            "a changed protected child blocks the effect"
        );
        assert!(
            h.validate(&TargetSpec {
                uri: "ssh:other".into()
            })
            .is_err()
        );
    }

    #[test]
    fn quoting_survives_every_shell_character() {
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), "'it'\\''s'");
        assert_eq!(
            script(&["echo".into(), "$(reboot)".into()]),
            "set -eu\nexec 'echo' '$(reboot)'\n"
        );
    }
}
