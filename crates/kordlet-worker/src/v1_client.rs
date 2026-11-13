//! The v1 worker protocol client.
//!
//! Request rules of v1 `Worker._request` (`swarmhub/worker.py:545-577`): only `/api/v1/` paths without a query, a JSON
//! body, a bearer token, no redirects (a 3xx answer is a rejection), HTTPS unless the host is loopback or plain HTTP
//! was allowed, a 35 s deadline, a body limit of 29 MiB and a JSON object as the answer. A rejection keeps only the
//! controller's own short error text, redacted; never a URL, a body or a credential.
//!
//! One deliberate difference from v1 (`swarmhub/worker.py:2320-2356`): the `release` value of a heartbeat is reported
//! ([`reported_release`]) and never acted on. A Rust worker updates only through signed manifests.

use std::sync::Arc;
use std::time::Duration;

use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
use serde_json::{Value, json};

/// The deadline of one worker request (v1 `timeout=35`).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(35);
/// The largest controller answer read (v1 `29 * 1024 * 1024`).
pub const MAX_RESPONSE: usize = 29 * 1024 * 1024;

/// A request that did not complete. `status` is the HTTP status of a rejection, `None` for transport and decoding
/// failures; `transient` marks what a later try may fix (transport, 408, 429, 5xx).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ControllerError {
    pub status: Option<u16>,
    pub transient: bool,
    pub message: String,
}

impl ControllerError {
    /// The transport is unavailable (no connection, a timeout, a reset).
    pub fn transport() -> Self {
        ControllerError {
            status: None,
            transient: true,
            message: "Controller transport is unavailable".into(),
        }
    }

    /// The controller answered something that is not a JSON object.
    pub fn invalid() -> Self {
        ControllerError {
            status: None,
            transient: false,
            message: "Controller returned an invalid response".into(),
        }
    }

    /// The controller rejected the request with `status`; `reason` is its own error text, already redacted.
    pub fn rejected(status: u16, reason: &str) -> Self {
        let suffix = if reason.is_empty() {
            String::new()
        } else {
            format!(": {reason}")
        };
        ControllerError {
            status: Some(status),
            transient: status == 408 || status == 429 || (500..=599).contains(&status),
            message: format!("Controller rejected worker request ({status}{suffix})"),
        }
    }

    /// The request path broke the worker API rules; nothing was sent.
    pub fn bad_path() -> Self {
        ControllerError {
            status: None,
            transient: false,
            message: "Invalid worker API path".into(),
        }
    }
}

/// Sends one worker request. `body` `None` is a GET.
pub trait Transport: Send + Sync {
    fn request(&self, path: &str, body: Option<&Value>) -> Result<Value, ControllerError>;
}

/// Checks v1's path rule: `/api/v1/` and no query.
pub fn path_ok(path: &str) -> bool {
    path.starts_with("/api/v1/") && !path.contains('?')
}

/// The controller over HTTP through `kordlet-net`. Blocks on the runtime handle, so it is called from plain threads.
pub struct HttpTransport {
    grant: LiveGrant,
    client: Client,
    base: String,
    token: String,
    secrets: Vec<String>,
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpTransport").finish_non_exhaustive()
    }
}

impl HttpTransport {
    /// A transport to `base` (already validated by the configuration) with the worker token. `allow_insecure_http`
    /// lets plain HTTP reach a host that is not loopback; `ca_pem` replaces the bundled roots.
    pub fn new(
        grant: LiveGrant,
        base: &str,
        token: String,
        allow_insecure_http: bool,
        ca_pem: Option<Vec<u8>>,
        secrets: Vec<String>,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, NetError> {
        let mut policy = NetPolicy::new()
            .with_timeout(REQUEST_TIMEOUT)
            .with_max_body(MAX_RESPONSE)
            .with_user_agent("kordlet-worker");
        if allow_insecure_http {
            let url = url_host_port(base).ok_or(NetError::InvalidUrl)?;
            policy = policy.allow_http(&url.0, url.1);
        }
        if let Some(pem) = ca_pem {
            policy = policy.with_ca_pem(pem);
        }
        let client = Client::try_new(policy)?;
        let mut all = vec![token.clone()];
        all.extend(secrets);
        Ok(HttpTransport {
            grant,
            client,
            base: base.trim_end_matches('/').to_string(),
            token,
            secrets: all,
            runtime,
        })
    }

    fn reason(&self, body: &[u8]) -> String {
        let head = &body[..body.len().min(4097)];
        let Ok(value) = serde_json::from_slice::<Value>(head) else {
            return String::new();
        };
        let Some(error) = value.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) else {
            return String::new();
        };
        let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        kordlet_secrets::redact::redact_with(error, &refs)
            .chars()
            .take(300)
            .collect()
    }
}

pub fn url_host_port(base: &str) -> Option<(String, Option<u16>)> {
    let rest = base.strip_prefix("http://").or_else(|| base.strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = after.strip_prefix(':').and_then(|p| p.parse().ok());
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().ok())),
        None => Some((authority.to_string(), None)),
    }
}

impl Transport for HttpTransport {
    fn request(&self, path: &str, body: Option<&Value>) -> Result<Value, ControllerError> {
        if !path_ok(path) {
            return Err(ControllerError::bad_path());
        }
        let url = format!("{}{}", self.base, path);
        let req = match body {
            Some(b) => Request::post(&url).map(|r| r.json(b)),
            None => Request::get(&url),
        }
        .and_then(|r| r.bearer(&self.token))
        .map_err(|_| ControllerError::invalid())?
        .timeout(REQUEST_TIMEOUT)
        .max_body(MAX_RESPONSE);
        let resp = self
            .runtime
            .block_on(self.client.send(&self.grant, req))
            .map_err(|e| match e {
                NetError::Timeout | NetError::Connect | NetError::Transport => ControllerError::transport(),
                NetError::Redirect { status } => ControllerError::rejected(status, ""),
                _ => ControllerError::invalid(),
            })?;
        if !resp.is_success() {
            return Err(ControllerError::rejected(
                resp.status.as_u16(),
                &self.reason(&resp.body),
            ));
        }
        match serde_json::from_slice::<Value>(&resp.body) {
            Ok(v) if v.is_object() => Ok(v),
            _ => Err(ControllerError::invalid()),
        }
    }
}

/// The value a heartbeat reply advertises as the controller's release, reported only.
pub fn reported_release(reply: &Value) -> Option<&str> {
    reply.get("release").and_then(Value::as_str)
}

/// The worker API of one worker.
#[derive(Clone)]
pub struct V1Client {
    transport: Arc<dyn Transport>,
    worker_id: String,
}

impl std::fmt::Debug for V1Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("V1Client")
            .field("worker_id", &self.worker_id)
            .finish_non_exhaustive()
    }
}

impl V1Client {
    pub fn new(transport: Arc<dyn Transport>, worker_id: &str) -> Self {
        V1Client {
            transport,
            worker_id: worker_id.to_string(),
        }
    }

    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    fn api(&self, action: &str) -> String {
        format!("/api/v1/workers/{}/{}", self.worker_id, action)
    }

    /// Any worker API request.
    pub fn request(&self, path: &str, body: Option<&Value>) -> Result<Value, ControllerError> {
        if !path_ok(path) {
            return Err(ControllerError::bad_path());
        }
        self.transport.request(path, body)
    }

    /// Advertises the worker (`POST /api/v1/workers/register`).
    pub fn register(&self, body: &Value) -> Result<Value, ControllerError> {
        self.request("/api/v1/workers/register", Some(body))
    }

    /// Heartbeat; with a lease in `body` it also keeps that lease.
    pub fn heartbeat(&self, body: &Value) -> Result<Value, ControllerError> {
        self.request(&self.api("heartbeat"), Some(body))
    }

    /// Claims a job; `lane` `Some("interactive")` claims on the interactive lane. Returns the job, if any.
    pub fn claim(&self, lane: Option<&str>) -> Result<Option<Value>, ControllerError> {
        let body = match lane {
            Some(lane) => json!({"lane": lane}),
            None => json!({}),
        };
        let reply = self.request(&self.api("claim"), Some(&body))?;
        Ok(reply
            .get("job")
            .filter(|j| !j.is_null() && j != &&Value::Bool(false))
            .cloned())
    }

    /// Completes a lease; idempotent on the controller for one result and lease.
    pub fn complete(&self, body: &Value) -> Result<Value, ControllerError> {
        self.request(&self.api("complete"), Some(body))
    }

    /// Posts one progress event.
    pub fn event(&self, body: &Value) -> Result<Value, ControllerError> {
        self.request(&self.api("events"), Some(body))
    }

    /// Uploads an artifact of a lease.
    pub fn artifact(&self, body: &Value) -> Result<Value, ControllerError> {
        self.request(&self.api("artifacts"), Some(body))
    }

    /// Downloads artifact metadata and data by id.
    pub fn fetch_artifact(&self, id: &str) -> Result<Value, ControllerError> {
        self.request(&format!("/api/v1/artifacts/{id}"), None)
    }

    /// Posts a batch of transcript entries.
    pub fn transcript(&self, body: &Value) -> Result<Value, ControllerError> {
        self.request(&self.api("transcript"), Some(body))
    }

    /// The managed projects approved for this worker.
    pub fn projects(&self) -> Result<Value, ControllerError> {
        self.request(&self.api("projects"), None)
    }

    /// The owner's private-history grants.
    pub fn history_grants(&self) -> Result<Value, ControllerError> {
        self.request(&self.api("history-grants"), None)
    }

    /// The controller's published release metadata. Reported only; a Rust worker never installs it.
    pub fn release(&self) -> Result<Value, ControllerError> {
        self.request("/api/v1/release", None)
    }
}

/// A scripted controller for the tests of this crate.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    type Reply = Result<Value, ControllerError>;
    type Script = Box<dyn FnMut(&str, Option<&Value>) -> Option<Reply> + Send>;
    type Queue = Vec<(String, VecDeque<Reply>)>;

    /// Records every request; answers from a per-path queue, then from the script, then with `{}`.
    #[derive(Default)]
    pub struct FakeController {
        pub log: Mutex<Vec<(String, Option<Value>)>>,
        pub queued: Mutex<Queue>,
        pub script: Mutex<Option<Script>>,
    }

    impl FakeController {
        pub fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        /// Queues answers for requests whose path ends with `suffix`.
        pub fn answer(&self, suffix: &str, reply: Result<Value, ControllerError>) {
            let mut q = self.queued.lock().unwrap();
            match q.iter_mut().find(|(s, _)| s == suffix) {
                Some((_, list)) => list.push_back(reply),
                None => q.push((suffix.to_string(), VecDeque::from([reply]))),
            }
        }

        pub fn script(
            &self,
            f: impl FnMut(&str, Option<&Value>) -> Option<Result<Value, ControllerError>> + Send + 'static,
        ) {
            *self.script.lock().unwrap() = Some(Box::new(f));
        }

        pub fn paths(&self) -> Vec<String> {
            self.log.lock().unwrap().iter().map(|(p, _)| p.clone()).collect()
        }

        pub fn bodies(&self, suffix: &str) -> Vec<Value> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with(suffix))
                .filter_map(|(_, b)| b.clone())
                .collect()
        }
    }

    impl Transport for FakeController {
        fn request(&self, path: &str, body: Option<&Value>) -> Result<Value, ControllerError> {
            self.log.lock().unwrap().push((path.to_string(), body.cloned()));
            {
                let mut q = self.queued.lock().unwrap();
                if let Some((_, list)) = q.iter_mut().find(|(s, _)| path.ends_with(s.as_str()))
                    && let Some(reply) = list.pop_front()
                {
                    return reply;
                }
            }
            if let Some(f) = self.script.lock().unwrap().as_mut()
                && let Some(reply) = f(path, body)
            {
                return reply;
            }
            Ok(json!({}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_must_stay_under_the_worker_api() {
        let fake = fake::FakeController::new();
        let client = V1Client::new(fake.clone(), "worker-1");
        assert_eq!(client.request("/admin", None), Err(ControllerError::bad_path()));
        assert_eq!(client.request("/api/v1/x?y=1", None), Err(ControllerError::bad_path()));
        assert!(fake.paths().is_empty());
        client.heartbeat(&json!({})).unwrap();
        assert_eq!(fake.paths(), ["/api/v1/workers/worker-1/heartbeat"]);
    }

    #[test]
    fn rejections_classify_transience_and_keep_short_text() {
        assert!(ControllerError::rejected(503, "").transient);
        assert!(ControllerError::rejected(429, "").transient);
        assert!(!ControllerError::rejected(409, "").transient);
        assert_eq!(
            ControllerError::rejected(403, "nope").message,
            "Controller rejected worker request (403: nope)"
        );
        assert!(ControllerError::transport().transient);
    }

    #[test]
    fn a_claim_without_a_job_is_none_and_release_is_only_reported() {
        let fake = fake::FakeController::new();
        fake.answer("/claim", Ok(json!({"job": null})));
        let client = V1Client::new(fake.clone(), "worker-1");
        assert_eq!(client.claim(None).unwrap(), None);
        assert_eq!(reported_release(&json!({"release": "abc"})), Some("abc"));
        assert_eq!(url_host_port("http://[::1]:8080"), Some(("::1".into(), Some(8080))));
        assert_eq!(
            url_host_port("http://ctl.example.com"),
            Some(("ctl.example.com".into(), None))
        );
    }
}
