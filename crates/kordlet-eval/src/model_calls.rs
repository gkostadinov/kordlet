//! The eval role's model calls on a worker's harness login (`kordlet_types::model_call`; owner decision 2026-11-16):
//! the improver without a provider API key.
//!
//! The role never runs a harness: it asks the controller over its eval channel (`queue-model-call`, read back with
//! `model-call-result`; `kordlet_controller::admin_sock`) to queue a `workspace` call, which only a worker in the
//! controller's `[policy.model_calls]` allowlist runs, within the owner's caps and backoff. [`WorkspaceImprover`] is
//! the improver's [`crate::improver::WorkspaceModel`] over that channel: the trace tree the improver may read (the dev
//! split, the archive and the weaknesses; `crate::improver::bundle`) goes as the call's files, and the call's
//! `out/result.json` comes back as the proposal, which then goes through every check `kit_propose` has. Each call is
//! queued under an idempotency key, so an answer the role lost never queues it twice. Nothing here is reached in
//! `observe` or `off`: `crate::role` runs the improver only in `shadow` and `auto` on an isolated host.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

/// How long a queue request waits for the controller's answer: a pass never waits longer for a model call.
pub const QUEUE_WAIT: Duration = Duration::from_secs(15);
/// How long a call may stay in flight before the improver drops it (its answer is collected on later passes, never
/// waited for): the workspace session's bound, the time a call may wait for a worker, and a margin.
pub const DEFAULT_WAIT: Duration =
    Duration::from_secs(kordlet_types::model_call::DEFAULT_WORKSPACE_TIMEOUT_S + 1_800 + 120);
/// The improver's configuration name for this route.
pub const CODEX_LOGIN: &str = "codex-login";

/// A model call's outcome as the controller answers it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CallAnswer {
    pub finished: bool,
    pub succeeded: bool,
    pub output: Option<Value>,
    /// The failure's category (`quota` for a usage limit) and message.
    pub failure: Option<(String, String)>,
}

impl CallAnswer {
    pub fn from_wire(v: &Value) -> CallAnswer {
        CallAnswer {
            finished: v.get("finished") == Some(&Value::Bool(true)),
            succeeded: v.get("succeeded") == Some(&Value::Bool(true)),
            output: v.get("output").cloned(),
            failure: v.get("failure").filter(|f| f.is_object()).map(|f| {
                (
                    f.get("category")
                        .and_then(Value::as_str)
                        .unwrap_or("runtime")
                        .to_string(),
                    f.get("message").and_then(Value::as_str).unwrap_or_default().to_string(),
                )
            }),
        }
    }
}

/// The eval role's side of model calls.
pub trait ModelCallChannel: Send + Sync {
    /// Queues one call (`{mode, prompt, files?, schema?, purpose, timeout_s?, idempotency_key}`); answers its id.
    fn queue(&self, call: &Value) -> Result<String, String>;
    /// Reads a call back.
    fn result(&self, job_id: &str) -> Result<CallAnswer, String>;
}

/// The controller's eval endpoint (`eval` in its run directory).
pub struct ControllerModelCalls {
    endpoint: kordlet_net::ipc::Endpoint,
}

impl ControllerModelCalls {
    pub fn new(run_dir: &Path) -> ControllerModelCalls {
        ControllerModelCalls {
            endpoint: kordlet_net::ipc::Endpoint::in_dir(run_dir, crate::kit_channel::ENDPOINT_NAME),
        }
    }

    fn call(&self, req: &Value, wait: Duration) -> Result<Value, String> {
        let answer =
            kordlet_net::ipc::call_within(&self.endpoint, req, wait).map_err(|e| format!("the controller: {e}"))?;
        if answer.get("ok") == Some(&Value::Bool(true)) {
            Ok(answer)
        } else {
            Err(answer
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("the controller refused")
                .to_string())
        }
    }
}

impl ModelCallChannel for ControllerModelCalls {
    fn queue(&self, call: &Value) -> Result<String, String> {
        let answer = self.call(&json!({"op": "queue-model-call", "call": call}), QUEUE_WAIT)?;
        answer
            .get("job_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "the controller named no model call".into())
    }

    fn result(&self, job_id: &str) -> Result<CallAnswer, String> {
        let answer = self.call(
            &json!({"op": "model-call-result", "job_id": job_id}),
            kordlet_net::ipc::IO_TIMEOUT,
        )?;
        Ok(CallAnswer::from_wire(&answer))
    }
}

/// The improver's model over workspace calls on a worker's harness login: it queues a call and reads it back, each in
/// one short request to the controller, and never waits for the call itself (`crate::improver::improve_workspace`
/// collects it on a later pass).
pub struct WorkspaceImprover {
    channel: Arc<dyn ModelCallChannel>,
    harness: String,
}

impl WorkspaceImprover {
    pub fn new(channel: Arc<dyn ModelCallChannel>) -> WorkspaceImprover {
        WorkspaceImprover {
            channel,
            harness: "codex".into(),
        }
    }
}

impl crate::improver::WorkspaceModel for WorkspaceImprover {
    fn id(&self) -> String {
        format!("{CODEX_LOGIN}/{}", self.harness)
    }

    fn submit(&self, key: &str, prompt: &str, files: &BTreeMap<String, String>) -> Result<String, String> {
        let call = json!({"mode": "workspace", "prompt": prompt, "files": files, "purpose": "improve",
            "idempotency_key": key});
        self.channel.queue(&call)
    }

    fn poll(&self, job: &str) -> Result<Option<Result<Value, String>>, String> {
        let answer = self.channel.result(job)?;
        if !answer.finished {
            return Ok(None);
        }
        if answer.succeeded {
            return Ok(Some(
                answer.output.ok_or_else(|| "the model call has no output".to_string()),
            ));
        }
        let (category, message) = answer.failure.unwrap_or_else(|| ("runtime".into(), String::new()));
        Ok(Some(Err(format!(
            "the model call {job} failed ({category}): {message}"
        ))))
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use super::*;

    /// A controller stand-in: records every call it is asked to queue (one job per idempotency key, as the
    /// controller) and answers each with the next scripted output.
    #[derive(Default)]
    pub(crate) struct FakeCalls {
        pub(crate) queued: Mutex<Vec<Value>>,
        pub(crate) answers: Mutex<Vec<Result<Value, (String, String)>>>,
        jobs: Mutex<BTreeMap<String, String>>,
        done: Mutex<BTreeMap<String, CallAnswer>>,
    }

    impl FakeCalls {
        pub(crate) fn answering(answers: Vec<Result<Value, (String, String)>>) -> Arc<FakeCalls> {
            Arc::new(FakeCalls {
                answers: Mutex::new(answers),
                ..FakeCalls::default()
            })
        }
    }

    impl ModelCallChannel for FakeCalls {
        fn queue(&self, call: &Value) -> Result<String, String> {
            let key = call["idempotency_key"].as_str().unwrap_or_default().to_string();
            if let Some(job) = self.jobs.lock().unwrap().get(&key) {
                return Ok(job.clone());
            }
            self.queued.lock().unwrap().push(call.clone());
            let job = format!("job-{}", self.queued.lock().unwrap().len());
            self.jobs.lock().unwrap().insert(key, job.clone());
            let next = self.answers.lock().unwrap().remove(0);
            let answer = match next {
                Ok(output) => CallAnswer {
                    finished: true,
                    succeeded: true,
                    output: Some(output),
                    failure: None,
                },
                Err(failure) => CallAnswer {
                    finished: true,
                    succeeded: false,
                    output: None,
                    failure: Some(failure),
                },
            };
            self.done.lock().unwrap().insert(job.clone(), answer);
            Ok(job)
        }

        fn result(&self, job_id: &str) -> Result<CallAnswer, String> {
            self.done
                .lock()
                .unwrap()
                .get(job_id)
                .cloned()
                .ok_or_else(|| "unknown".into())
        }
    }

    #[test]
    fn a_workspace_call_is_queued_once_per_key_and_its_result_or_failure_comes_back() {
        use crate::improver::WorkspaceModel;
        let fake = FakeCalls::answering(vec![
            Ok(json!({"action": "finish", "summary": "nothing"})),
            Err(("quota".into(), "usage limit".into())),
        ]);
        let model = WorkspaceImprover::new(fake.clone());
        let mut files = BTreeMap::new();
        files.insert("weaknesses/ranked.json".to_string(), "[]".to_string());
        let job = model.submit("improve-1:1", "p", &files).unwrap();
        assert_eq!(
            model.submit("improve-1:1", "p", &files).unwrap(),
            job,
            "the same key, the same call"
        );
        let first = model.poll(&job).unwrap().unwrap().unwrap();
        assert_eq!(first["action"], "finish");
        let other = model.submit("improve-1:2", "p", &files).unwrap();
        let failed = model.poll(&other).unwrap().unwrap().unwrap_err();
        assert!(failed.contains("quota"), "{failed}");
        let running = FakeCalls::default();
        running
            .done
            .lock()
            .unwrap()
            .insert("job-x".into(), CallAnswer::default());
        assert_eq!(
            WorkspaceImprover::new(Arc::new(running)).poll("job-x").unwrap(),
            None,
            "still running"
        );
        let queued = fake.queued.lock().unwrap();
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[0]["mode"], "workspace");
        assert_eq!(queued[0]["purpose"], "improve");
        assert_eq!(queued[0]["files"]["weaknesses/ranked.json"], "[]");
        assert_eq!(model.id(), "codex-login/codex");
    }
}
