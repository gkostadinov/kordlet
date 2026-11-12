//! The deploy stage: the enrollment checks, the enrolled deploy commands, and the exact revision-and-URL health check.
//!
//! A deploy runs only when the worker's own enrollment and the controller's agree on the commands, on automatic
//! deployment, on the health address and on the revision field; a named environment deploys with its own locally enrolled
//! commands and health settings. After the commands, the health address must report the deployed head
//! (`kordlet_targets::deploy`). A health check that cannot be made (a 403, a refused connection) is reported as
//! unverified with its probable cause, not as the old revision serving; the result keeps v1's shape.
//!
//! Ported from `swarmhub/worker.py:1399-1420` and `:1581-1614`. Where the commands run and how they are sandboxed is the
//! host's business ([`StageHost::run_commands`]); the host is installed with [`super::merge::install_host`].

use kordlet_targets::deploy::{Environment, HealthFrom, ProbeSite, run as check_health};
use serde_json::{Value, json};

use super::merge::{CommandsOutcome, Refusal, StageHost, enrolled_commands, host};
use crate::run_loop::{Job, JobCtx, JobResult};

/// What the enrollment checks decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub commands: Vec<Vec<String>>,
    pub environment: Environment,
    pub head: String,
}

/// The enrollment checks of a deploy job.
pub fn enforce(job: &Value, local: &Value) -> Result<Plan, Refusal> {
    let remote = job.get("project_config").unwrap_or(&Value::Null);
    let named = job.get("environment").filter(|v| !v.is_null());
    let (settings, name) = match named {
        Some(name) => {
            // A named environment deploys with its own locally enrolled commands and health check.
            let label = name.as_str().unwrap_or_default();
            let enrolled = local
                .get("environments")
                .and_then(|e| e.get(label))
                .filter(|e| e.is_object());
            let known = remote.get("environment").and_then(Value::as_str) == Some(label);
            match enrolled {
                Some(enrolled) if known => {
                    let mut merged = local.clone();
                    merged["auto_deploy"] = json!(true);
                    for key in ["deploy_commands", "health_url", "health_commit_field", "health_from"] {
                        merged[key] = enrolled.get(key).cloned().unwrap_or(Value::Null);
                    }
                    (merged, label.to_string())
                }
                _ => {
                    let shown: String = label.chars().take(40).collect();
                    return Err(Refusal::new(&format!(
                        "Deployment environment {shown} is not enrolled on this worker"
                    )));
                }
            }
        }
        None => (local.clone(), "default".to_string()),
    };
    let commands = enrolled_commands(&settings, remote, "deploy_commands")?;
    if settings.get("auto_deploy") != Some(&Value::Bool(true)) || remote.get("auto_deploy") != Some(&Value::Bool(true))
    {
        return Err(Refusal::new(
            "Automatic deployment is not authorized in both local and controller enrollment",
        ));
    }
    let health_url = settings
        .get("health_url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty());
    let Some(health_url) = health_url.filter(|u| remote.get("health_url").and_then(Value::as_str) == Some(*u)) else {
        return Err(Refusal::new("Health URL does not match local deployment enrollment"));
    };
    let field = settings.get("health_commit_field").filter(|v| !v.is_null());
    if field != remote.get("health_commit_field").filter(|v| !v.is_null()) || field.is_some_and(|f| !f.is_string()) {
        return Err(Refusal::new("Health revision field differs from local enrollment"));
    }
    // Imported environments name no origin and keep v1's: the deploying worker.
    let origin = |v: &Value| {
        v.get("health_from")
            .and_then(Value::as_str)
            .unwrap_or("worker")
            .to_string()
    };
    let health_from = origin(&settings)
        .parse::<HealthFrom>()
        .map_err(|_| Refusal::new("Invalid health probe origin"))?;
    if remote
        .get("health_from")
        .is_some_and(|_| origin(remote) != origin(&settings))
    {
        return Err(Refusal::new("Health probe origin differs from local enrollment"));
    }
    let environment = Environment {
        name,
        health_url: health_url.to_string(),
        health_commit_field: field.and_then(Value::as_str).map(str::to_string),
        health_from,
    };
    environment.validate().map_err(|e| Refusal::new(&e.to_string()))?;
    let head = job
        .pointer("/workspace/expected_commit")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Plan {
        commands,
        environment,
        head: head.to_string(),
    })
}

/// Runs a deploy job: the checks, the enrolled commands, then the health check.
pub fn execute(host: &dyn StageHost, job: &Job, emit: &dyn Fn(&str, Value)) -> JobResult {
    let run = || -> Result<JobResult, Refusal> {
        let local = host
            .local_enrollment(job)
            .ok_or_else(|| Refusal::new("Deployment is not enrolled on this worker"))?;
        let plan = enforce(&job.spec, &local)?;
        let CommandsOutcome {
            ok,
            error,
            summary,
            commands,
        } = host.run_commands(job, "deploy", &plan.commands, emit);
        let mut data = json!({"commands": commands});
        if !ok {
            return Ok(super::deploy::failed(&summary, error.as_deref(), data));
        }
        let site = ProbeSite::Worker { node: host.node_id() };
        let receipt = check_health(&plan.environment, &plan.head, &site, host.health_probe().as_ref())
            .map_err(|e| Refusal::new(&e.to_string()))?;
        let v1 = receipt.to_v1();
        data["health"] = v1["data"]["health"].clone();
        data["deploy"] = serde_json::to_value(&receipt).unwrap_or(Value::Null);
        let mut out = JobResult {
            ok: v1["ok"] == true,
            summary: v1["summary"].as_str().unwrap_or_default().to_string(),
            extra: Default::default(),
        };
        out.extra.insert("data".into(), data);
        Ok(out)
    };
    run().unwrap_or_else(|refusal| refusal.to_result())
}

fn failed(summary: &str, error: Option<&str>, data: Value) -> JobResult {
    let mut out = JobResult::failure(summary, error.unwrap_or("command_failed"));
    out.extra.insert("data".into(), data);
    out
}

/// Registration point: runs a job of this stage kind.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    match host() {
        Some(host) => execute(host.as_ref(), job, &|kind, data| ctx.emit(kind, data)),
        None => JobResult::failure(
            "The deploy stage needs the worker's enrollment, which is not installed",
            "authority_required",
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use kordlet_targets::deploy::{HealthGet, HealthReply, ProbeError};

    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const URL: &str = "https://staging.example.com/health";

    struct Host {
        probe: Arc<dyn HealthGet>,
    }

    struct Fixed(Result<HealthReply, ProbeError>);

    impl HealthGet for Fixed {
        fn get(&self, _: &str) -> Result<HealthReply, ProbeError> {
            self.0.clone()
        }
    }

    impl StageHost for Host {
        fn local_enrollment(&self, _: &Job) -> Option<Value> {
            Some(local())
        }
        fn workspace(&self, _: &Job) -> Option<PathBuf> {
            None
        }
        fn evidence_dir(&self, _: &Job) -> std::io::Result<PathBuf> {
            Ok(Path::new(".").to_path_buf())
        }
        fn run_commands(
            &self,
            _: &Job,
            stage: &str,
            commands: &[Vec<String>],
            _: &dyn Fn(&str, Value),
        ) -> CommandsOutcome {
            assert_eq!((stage, commands.len()), ("deploy", 1));
            CommandsOutcome {
                ok: true,
                error: None,
                summary: String::new(),
                commands: vec![json!({"argv": commands[0], "returncode": 0})],
            }
        }
        fn health_probe(&self) -> Arc<dyn HealthGet> {
            self.probe.clone()
        }
        fn node_id(&self) -> String {
            "worker-1".into()
        }
    }

    fn settings() -> Value {
        json!({"deploy_commands": [["deploy.sh"]], "health_url": URL, "health_commit_field": "revision"})
    }

    fn local() -> Value {
        json!({"environments": {"staging": settings()}})
    }

    fn job(environment: Value, extra: Value) -> Job {
        let mut remote = settings();
        remote["auto_deploy"] = json!(true);
        remote["environment"] = json!("staging");
        remote
            .as_object_mut()
            .expect("object")
            .extend(extra.as_object().cloned().unwrap_or_default());
        Job::from_claim(
            json!({"id": "job-1", "lease_token": "t", "stage": "deploy", "environment": environment,
            "workspace": {"expected_commit": HEAD}, "project_config": remote}),
        )
        .expect("a claimed job")
    }

    fn answer(status: u16, body: &str) -> Arc<dyn HealthGet> {
        Arc::new(Fixed(Ok(HealthReply {
            status,
            body: body.as_bytes().to_vec(),
        })))
    }

    #[test]
    fn an_environment_deploys_with_its_own_enrollment_and_is_healthy_only_on_the_exact_revision() {
        let healthy = Host {
            probe: answer(200, &format!("{{\"revision\":\"{HEAD}\"}}")),
        };
        let out = execute(&healthy, &job(json!("staging"), json!({})), &|_, _| {});
        assert!(out.ok, "{}", out.summary);
        assert_eq!(out.extra["data"]["health"]["revision"], HEAD);
        let old = Host {
            probe: answer(200, &format!("{{\"revision\":\"{}\"}}", "2".repeat(40))),
        };
        assert!(!execute(&old, &job(json!("staging"), json!({})), &|_, _| {}).ok);
    }

    #[test]
    fn a_health_address_that_answers_403_is_unverified_with_the_allowlist_cause() {
        let host = Host { probe: answer(403, "") };
        let out = execute(&host, &job(json!("staging"), json!({})), &|_, _| {});
        assert!(!out.ok);
        assert_eq!(out.extra["data"]["health"]["probable_cause"], "address_not_allowlisted");
        assert_eq!(out.extra["data"]["deploy"]["status"], "health_unverified");
        assert!(out.extra.get("error").is_none(), "the deploy itself did not fail");
    }

    #[test]
    fn a_deploy_the_enrollments_do_not_agree_on_is_refused_before_any_command() {
        let refused = |environment: Value, extra: Value| {
            let job = job(environment, extra);
            enforce(&job.spec, &local()).expect_err("refused").text
        };
        assert!(refused(json!("production"), json!({})).contains("not enrolled on this worker"));
        assert!(refused(json!("staging"), json!({"health_url": "https://other.example.com/h"})).contains("Health URL"));
        assert!(refused(json!("staging"), json!({"auto_deploy": false})).contains("Automatic deployment"));
        assert!(refused(json!("staging"), json!({"health_commit_field": "sha"})).contains("revision field"));
        assert!(refused(json!("staging"), json!({"deploy_commands": [["other"]]})).contains("do not exactly match"));
        let plan = enforce(&job(json!("staging"), json!({})).spec, &local()).expect("authorized");
        assert_eq!(plan.environment.health_from, HealthFrom::Worker);
    }
}
