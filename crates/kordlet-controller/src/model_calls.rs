//! Model calls on a worker's harness login (`kordlet_types::model_call`, `kordlet_domain::model_call`): the
//! controller's side.
//!
//! The controller never runs a harness: a model call is a step that an allowlisted worker runs on its own login. This
//! module keeps the payload in the content store apart from the step ([`queue`]: checked by
//! `kordlet_types::model_call::Payload`, stored, then `system::Cmd::QueueModelCall` submitted as the requester), gives
//! its exact text to the worker that claimed the step ([`attach_payload`], from the claim route), and reads a call's
//! outcome back for its requester only ([`result`]). Two requesters exist: the eval role over its channel
//! (`crate::admin_sock`, ops `queue-model-call` and `model-call-result`) and the controller's own clients, the memory
//! consolidator among them ([`ModelCallModel`], used by `crate::memory_svc` when `[policy.model_calls]` is set and no
//! API provider is configured for the consolidator).
//!
//! The service ([`service`]) records the controller's own OS user once at start, so the deciders can refuse a worker
//! on the controller's host that runs as that user (`kordlet_domain::model_call::HOST_KIND`). Nothing else runs on its
//! own: the caps and the backoff are the domain's, decided in the writer.

use std::sync::Arc;
use std::time::Duration;

use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::model_call::{CONTROLLER_ACTOR, HOST_FACT, HOST_ID, HOST_KIND, Settings};
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_types::model_call::{Mode, PAYLOAD_FIELD, Payload, STAGE, STEP_FIELD, check_output};
use serde_json::{Map, Value, json};

use crate::startup::{Handle, ServiceDeps, ServiceHandle};

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = "model_calls";
/// How long a queue command waits for the writer.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// The fields a queue request may carry.
const REQUEST_KEYS: [&str; 7] = [
    "mode",
    "prompt",
    "schema",
    "files",
    "purpose",
    "timeout_s",
    "idempotency_key",
];

fn error(message: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": message.to_string()})
}

/// Queues one model call for `requester` (`eval` or `model_calls`): `req` is `{mode, prompt, schema?, files?,
/// purpose, timeout_s?, idempotency_key?}`. A call queued under the requester's key before answers that call before
/// anything is checked or stored. Otherwise the caps and the backoff are checked first (and again by the domain in
/// the writer), the payload is checked and kept in the content store, and the step names its digest only. Answers
/// `{"ok": true, "run_id", "job_id", "new", "used"}` or `{"ok": false, "error"}`. Blocking.
pub fn queue(handle: &Handle, rt: &tokio::runtime::Handle, requester: &str, req: &Value) -> Value {
    let Some(obj) = req.as_object() else {
        return error("a model call is an object");
    };
    if let Some(k) = obj.keys().find(|k| !REQUEST_KEYS.contains(&k.as_str())) {
        return error(format!("a model call takes no {k}"));
    }
    if let Some(key) = obj.get("idempotency_key").filter(|k| !k.is_null()) {
        let key = match kordlet_domain::model_call::idem_key(key) {
            Ok(k) => k,
            Err(e) => return error(format!("rejected: {e:?}")),
        };
        if let Some(prior) = kordlet_domain::model_call::queued_call(&*handle.live(), requester, &key) {
            return prior;
        }
    }
    if let Err(e) = kordlet_domain::model_call::admits(&*handle.live(), &handle.config().domain, handle.now()) {
        return error(format!("rejected: {e:?}"));
    }
    let mut payload = Map::new();
    for key in ["mode", "prompt", "schema", "files"] {
        if let Some(v) = obj.get(key) {
            payload.insert(key.to_string(), v.clone());
        }
    }
    let payload = match Payload::from_json(&Value::Object(payload)) {
        Ok(p) => p,
        Err(e) => return error(e),
    };
    let text = payload.to_text();
    let digest = match handle.journal().cas().put(text.as_bytes()) {
        Ok(d) => d.hex(),
        Err(_) => return error("the model call's payload could not be stored"),
    };
    let mut body = Map::new();
    body.insert("requester".into(), Value::from(requester));
    body.insert("mode".into(), Value::from(payload.mode.as_str()));
    body.insert("payload_sha256".into(), Value::from(digest));
    body.insert("payload_bytes".into(), Value::from(text.len()));
    for key in ["purpose", "timeout_s", "idempotency_key"] {
        if let Some(v) = obj.get(key) {
            body.insert(key.to_string(), v.clone());
        }
    }
    let sub = Submission::new(
        Command::System(SystemCmd::QueueModelCall { body }),
        Actor::new(requester),
    );
    let submitted = rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await });
    match submitted {
        Ok(Ok(Reply::V1(reply))) => reply,
        Ok(Ok(other)) => error(format!("unexpected reply: {other:?}")),
        Ok(Err(e)) => error(e),
        Err(_) => error("the writer did not answer in time"),
    }
}

/// The outcome of the model call `job_id` for its requester: `{"ok": true, "job_id", "status", "finished",
/// "succeeded", "summary", "output"?, "usage"?, "failure"?}`. Another requester's call, or a step that is no model
/// call, is answered as unknown. The output is the worker's, measured as the worker measures it (`check_output`): a
/// larger one reads as a failure.
pub fn result(handle: &Handle, requester: &str, job_id: &str) -> Value {
    let live = handle.live();
    let Some(step) = live.step(job_id).filter(|s| s.stage() == STAGE) else {
        return error("no model call has that id");
    };
    let doc = step.to_v1();
    if doc.pointer(&format!("/{STEP_FIELD}/requester")).and_then(Value::as_str) != Some(requester) {
        return error("no model call has that id");
    }
    let status = doc
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let finished = !matches!(status.as_str(), "queued" | "running" | "");
    let succeeded = status == "succeeded";
    let summary: String = doc
        .pointer("/result/summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .take(1_000)
        .collect();
    let mut out = json!({"ok": true, "job_id": job_id, "status": status, "finished": finished,
        "succeeded": succeeded, "summary": summary});
    if succeeded {
        match doc.pointer("/result/data/model_call/output") {
            Some(output) if check_output(output, None).is_ok() => out["output"] = output.clone(),
            _ => {
                out["succeeded"] = Value::Bool(false);
                out["failure"] = json!({"category": "integrity", "message": "the worker returned no usable output"});
            }
        }
    }
    if let Some(usage) = doc.pointer("/result/usage").filter(|u| u.is_object()) {
        out["usage"] = usage.clone();
    }
    if finished && !succeeded && out.get("failure").is_none() {
        let failure = doc.pointer("/result/data/failure").cloned().unwrap_or(Value::Null);
        out["failure"] = json!({
            "category": failure.get("category").and_then(Value::as_str).unwrap_or("runtime"),
            "message": failure.get("message").and_then(Value::as_str).map(|m| m.chars().take(500).collect::<String>()),
        });
    }
    out
}

/// The payload text of a claimed model-call step, read back from the content store and checked against the digest
/// the step names.
pub fn payload_text(cas: &kordlet_journal::cas::Cas, job: &Value) -> Result<String, String> {
    let digest = job
        .pointer(&format!("/{STEP_FIELD}/payload_sha256"))
        .and_then(Value::as_str)
        .and_then(kordlet_journal::cas::Sha256::from_hex)
        .ok_or("the model call names no payload")?;
    let bytes = cas
        .get(&digest)
        .ok()
        .flatten()
        .ok_or("the controller does not hold the model call's payload")?;
    if kordlet_types::hash::sha256(&bytes) != digest.0 {
        return Err("the model call's payload does not match its digest".into());
    }
    String::from_utf8(bytes).map_err(|_| "the model call's payload is not text".to_string())
}

/// Gives a claimed model call its payload ([`PAYLOAD_FIELD`], the exact text the step's digest names): only in the
/// claim reply to the worker that holds the new lease, never in the step. Any other job is unchanged; a payload the
/// controller cannot read is left out, and the worker then fails the call unrun.
pub async fn attach_payload(handle: &Handle, job: &mut Value) {
    if job.get("stage").and_then(Value::as_str) != Some(STAGE) {
        return;
    }
    let cas = handle.journal().cas();
    let doc = job.clone();
    let text = tokio::task::spawn_blocking(move || payload_text(&cas, &doc)).await;
    match text {
        Ok(Ok(text)) => {
            if let Value::Object(map) = job {
                map.insert(PAYLOAD_FIELD.into(), Value::String(text));
            }
        }
        Ok(Err(why)) => {
            tracing::warn!(target: "kordlet::model_calls", reason = %why, "a claimed model call goes without its payload")
        }
        Err(_) => tracing::warn!(target: "kordlet::model_calls", "a claimed model call's payload could not be read"),
    }
}

/// The controller's own client of model calls, for `kordlet_memory::consolidate::Model`: each answer is one `answer`
/// call (with a schema: a JSON object) that an allowlisted worker runs on its login, waited for within a bound.
/// Called from a blocking thread (the consolidator's).
pub struct ModelCallModel {
    handle: Handle,
    runtime: tokio::runtime::Handle,
    purpose: String,
    harness: String,
    /// How long an answer is waited for in all: the session's bound, the time a call may wait for a worker, a margin.
    wait: Duration,
    poll: Duration,
}

impl ModelCallModel {
    /// The client for `purpose`, or `None` when model calls are not configured.
    pub fn new(handle: Handle, runtime: tokio::runtime::Handle, purpose: &str) -> Option<ModelCallModel> {
        let settings = Settings::of(&handle.config().domain)?;
        let wait = Duration::from_secs(Mode::Answer.timeout_s(None) + settings.queue_wait_s + 60);
        Some(ModelCallModel {
            handle,
            runtime,
            purpose: purpose.to_string(),
            harness: settings.harness,
            wait,
            poll: Duration::from_secs(1),
        })
    }

    /// The harness the calls run on: the provider that reads what a call carries.
    pub fn harness(&self) -> &str {
        &self.harness
    }

    /// The client with another wait and poll interval (tests).
    pub fn with_wait(mut self, wait: Duration, poll: Duration) -> ModelCallModel {
        self.wait = wait;
        self.poll = poll;
        self
    }

    /// Queues one `answer` call and waits for its outcome within the bound.
    pub fn ask(&self, prompt: &str, schema: Option<Value>) -> Result<Value, String> {
        let mut req = json!({"mode": "answer", "prompt": prompt, "purpose": self.purpose});
        if let Some(schema) = schema {
            req["schema"] = schema;
        }
        let queued = queue(&self.handle, &self.runtime, CONTROLLER_ACTOR, &req);
        if queued.get("ok") != Some(&Value::Bool(true)) {
            return Err(format!(
                "the model call was not queued: {}",
                queued.get("error").and_then(Value::as_str).unwrap_or("refused")
            ));
        }
        let job = queued
            .get("job_id")
            .and_then(Value::as_str)
            .ok_or("the model call has no id")?
            .to_string();
        let deadline = std::time::Instant::now() + self.wait;
        loop {
            let answer = result(&self.handle, CONTROLLER_ACTOR, &job);
            if answer.get("finished") == Some(&Value::Bool(true)) {
                if answer.get("succeeded") == Some(&Value::Bool(true)) {
                    return answer
                        .get("output")
                        .cloned()
                        .ok_or_else(|| "the model call has no output".into());
                }
                let category = answer
                    .pointer("/failure/category")
                    .and_then(Value::as_str)
                    .unwrap_or("runtime");
                return Err(format!("the model call {job} failed ({category})"));
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("the model call {job} did not finish in time"));
            }
            std::thread::sleep(self.poll);
        }
    }
}

impl kordlet_memory::consolidate::Model for ModelCallModel {
    fn id(&self) -> String {
        format!("model-call/{}", self.harness)
    }

    fn answer(&self, prompt: &str) -> Result<Value, String> {
        let output = self.ask(prompt, Some(json!({"type": "object"})))?;
        if output.is_object() {
            Ok(output)
        } else {
            Err("the model call's answer is not a JSON object".into())
        }
    }
}

/// Records the controller's own OS user and its host's boot identity (`kordlet_targets::worktree::wtlock::boot_id`, the
/// one a worker attests too) for the deciders (`kordlet_domain::model_call::HOST_KIND`): a worker on the controller's
/// host that runs as this user takes no model call.
pub fn record_host(handle: &Handle) -> Result<(), String> {
    #[cfg(unix)]
    let uid = kordlet_proc::posix::euid();
    #[cfg(not(unix))]
    let uid: u32 = u32::MAX;
    let value = json!({"uid": uid, "boot": kordlet_targets::worktree::wtlock::boot_id()});
    handle
        .journal()
        .writer()
        .submit(move |tx| tx.volatile_put(HOST_KIND, HOST_ID, HOST_FACT, Some(&value)))
        .wait()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: with `[policy.model_calls]` set, records the controller's own OS user once at start; nothing
/// otherwise.
pub fn service(deps: &ServiceDeps) -> Option<ServiceHandle> {
    Settings::of(&deps.config.domain)?;
    let handle = deps.handle.clone();
    let task = tokio::spawn(async move {
        let recorded = tokio::task::spawn_blocking(move || record_host(&handle)).await;
        if !matches!(recorded, Ok(Ok(()))) {
            tracing::warn!(target: "kordlet::model_calls", "the controller's own user could not be recorded; no worker on its host takes a model call");
        }
        // A service task that ends is a stopped part of the controller (`startup::supervise` degrades it); this one
        // has nothing more to do, so it waits until shutdown aborts it.
        std::future::pending::<()>().await;
    });
    Some(ServiceHandle {
        name: SERVICE,
        state: Some(Arc::new(()) as Arc<dyn std::any::Any + Send + Sync>),
        task,
    })
}
