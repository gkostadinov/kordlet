//! The external route scorer: the optional service that is asked which eligible worker should take a step
//! (`swarmhub/routing.py`, the router's `choose` and its call).
//!
//! The domain does everything that is a decision. A claim that needs the scorer stores a routing ticket on the step and
//! emits `Outbound::RouteChoice { ticket, step_id, request: {"job", "candidates", "auto"?, "fixed"?} }`;
//! `kordlet_domain::sched::route` builds the typed choice request from it, judges the scorer's answer and writes every
//! fallback. This service is the transport between the two, and nothing more:
//!
//! 1. It builds the request (`RouteRequest::build_with`). A request that needs no call is answered at once without
//!    opening a socket or reading a credential: a scorer that is off (`enabled` is not `true`), or a route that is
//!    already decided (a single eligible worker, more than 100 routes, a plan's policy machine) with no model or effort
//!    question to ask. **With the scorer off no socket is ever opened.**
//! 2. Otherwise it posts the bounded request to the configured endpoint. The endpoint must be HTTPS, or HTTP on
//!    loopback, or HTTP to the host the owner named with `allow_http: true`; it carries no credentials, query or
//!    fragment; redirects are refused; no proxy is used. The bearer credential comes from the file the owner named for
//!    that endpoint (`key_file`, a private regular file; loopback endpoints and `auth_optional` need none). The request
//!    body is at most 32 KiB, the answer at most 64 KiB.
//! 3. It hands the answer to `RouteRequest::answer`, which accepts only a valid typed choice among the options that were
//!    sent and otherwise answers the deterministic fallback with a fixed reason. The route, with the time the whole
//!    choice took, goes back as `Cmd::RouteAnswered` for the ticket.
//!
//! **On any doubt the answer is the deterministic route.** An unreadable or world-readable credential file, a failed or
//! refused call, an oversized or malformed answer, an invalid configuration, a request this service cannot read: each
//! ends as an answer the domain turns into the first eligible worker (`router_unavailable`) or into the scorer's own
//! fallback reasons. A ticket is never left waiting for a service that gave up, and an error text, a response body, a
//! header or a path is never copied anywhere.
//!
//! **Time.** Each call may take the configured `timeout_s` (1 to 30 s), as in v1, and one choice has a ceiling of 15 s
//! from its start to its end, across the first call, the wait before the one retry and the retry: the claim that
//! asked is held no longer than that. v1 had no ceiling. The single retry is v1's: a 429, 503 or 529 answer is
//! retried once after `Retry-After` seconds (0 to 5, one when absent or unreadable); nothing else is retried.
//!
//! **Names.** No endpoint or host is written here. The endpoint and the credential file come from the owner's private
//! configuration (the `router` section; `endpoint_options` bind a credential and a model to one endpoint), as the
//! design says (`ARCHITECTURE.md` section 9, the external route scorer). The default backend, model and metric names
//! are v1's wire values, which `route.selected` events carry (see [`defaults`]).

use std::any::Any;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kordlet_domain::Command;
use kordlet_domain::command::worker::Cmd as WorkerCmd;
use kordlet_domain::config::Config as DomainConfig;
use kordlet_domain::engine::Outbound;
use kordlet_domain::entities::run::truthy;
use kordlet_domain::sched::route::{
    MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, RouteRequest, RouterDefaults, RouterSettings, with_latency,
};
use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
use kordlet_secrets::file::read_file;
use kordlet_types::{BoxFut, Clock};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::private_history::expand_user;
use crate::reactor::ROUTER_SERVICE;
use crate::session_history::{ControllerPort, HandlePort};
use crate::startup::{ServiceDeps, ServiceHandle};

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = ROUTER_SERVICE;
/// The longest one choice may take, whatever the configuration says.
pub const CEILING: Duration = Duration::from_secs(15);
/// The longest wait before the one retry.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(5);
/// The wait before the retry when the answer names none.
pub const DEFAULT_RETRY_WAIT: Duration = Duration::from_secs(1);
/// The answers that are tried once more (`routing.py:111`).
pub const RETRYABLE: [u16; 3] = [429, 503, 529];
/// The most choices asked at the same time.
pub const MAX_CONCURRENT: usize = 8;

/// What the configuration does not say. No default endpoint or host is built in. The names are v1's wire values
/// (`swarmhub/routing.py`): the backend name of the default endpoint and of any other one, the model that is asked
/// for when the configuration names none, and the label of the confidence metric. They show in every `route.selected`
/// event, which the board and the owner's clients read, so parity keeps them.
pub fn defaults() -> RouterDefaults {
    RouterDefaults {
        endpoint: String::new(),
        default_endpoint_backend: "jev".to_string(),
        other_endpoint_backend: "systemone".to_string(),
        model: "jev-1.14.0".to_string(),
        confidence_metric: "jev_choice_concentration".to_string(),
    }
}

/// Where the bearer credential comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyPolicy {
    /// No credential is sent (a loopback endpoint, or `auth_optional`, with no `key_file`).
    NoKey,
    /// The credential is in this file.
    File(PathBuf),
    /// An endpoint that needs a credential and has none configured: every call is refused (v1 raised `KeyError`).
    Missing,
}

/// The scorer's configuration, validated.
#[derive(Debug, Clone, PartialEq)]
pub struct RouterConfig {
    /// The part the domain reads: backend name, model, threshold, `enabled`, request options.
    pub settings: RouterSettings,
    /// The address requests go to.
    pub endpoint: String,
    /// The host (and port) plain HTTP may reach, when the owner allowed it for a host that is not loopback.
    pub allow_http: Option<(String, Option<u16>)>,
    pub key: KeyPolicy,
}

impl RouterConfig {
    /// The router's `__init__` (`swarmhub/routing.py:41-76`): the settings of the `router` section (else a legacy
    /// section of the same shape, else the top level) with the options of the chosen endpoint merged in, and the
    /// endpoint checked. The text of an error never carries a value of the configuration.
    pub fn from_config(config: &DomainConfig) -> Result<RouterConfig, String> {
        let settings = RouterSettings::from_v1(config, &defaults())?;
        let endpoint = settings.endpoint.clone();
        if endpoint.is_empty() && !settings.enabled {
            // v1 validated its built-in endpoint here and then never called it. With none built in, a scorer that
            // is off needs none: every choice is decided without a call, and says `<backend>_disabled`.
            return Ok(RouterConfig {
                settings,
                endpoint,
                allow_http: None,
                key: KeyPolicy::NoKey,
            });
        }
        let bad = || "Router endpoint must be HTTPS or trusted loopback HTTP, without credentials or query".to_string();
        let request = Request::post(&endpoint).map_err(|_| bad())?;
        let url = &request.url;
        // Python's `urlsplit` sees no path in `https://host` and in `https://host?x`; the URL parser adds a `/`.
        let after_scheme = endpoint.split_once("://").map_or("", |(_, rest)| rest);
        let path_start = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
        let has_path = after_scheme[path_start..].starts_with('/');
        let host = url.host();
        let loopback = host.as_ref().is_some_and(kordlet_net::policy::is_loopback_host);
        let allow = settings.section.get("allow_http").is_some_and(truthy);
        if !matches!(url.scheme(), "http" | "https")
            || host.is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !has_path
            || (url.scheme() == "http" && !loopback && !allow)
        {
            return Err(bad());
        }
        let allow_http =
            (url.scheme() == "http" && !loopback).then(|| (url.host_str().unwrap_or_default().to_string(), url.port()));
        let auth_optional = settings.section.get("auth_optional").is_some_and(truthy);
        let key = match settings.section.get("key_file") {
            Some(Value::String(path)) if !path.is_empty() => KeyPolicy::File(expand_user(path)),
            Some(other) if truthy(other) => KeyPolicy::Missing,
            _ if loopback || auth_optional => KeyPolicy::NoKey,
            _ => KeyPolicy::Missing,
        };
        Ok(RouterConfig {
            settings,
            endpoint,
            allow_http,
            key,
        })
    }

    /// The network policy of the one client this configuration uses.
    pub fn net_policy(&self) -> NetPolicy {
        let policy = NetPolicy::new();
        match &self.allow_http {
            Some((host, port)) => policy.allow_http(host, *port),
            None => policy,
        }
    }

    /// The most time one call may take: the configured timeout (v1 gave each of its two calls that long).
    pub fn per_call(&self) -> Duration {
        Duration::try_from_secs_f64(self.settings.timeout_s)
            .unwrap_or(CEILING)
            .min(CEILING)
    }

    /// The most time one choice may take: two calls and the longest wait between them, at most [`CEILING`].
    pub fn budget(&self) -> Duration {
        (self.per_call() * 2 + MAX_RETRY_WAIT).min(CEILING)
    }
}

/// The part of an HTTP answer a choice looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpAnswer {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

/// Sends one bounded request to the scorer.
pub trait Transport: Send + Sync {
    fn post<'a>(
        &'a self,
        g: &'a LiveGrant,
        endpoint: &'a str,
        bearer: Option<&'a str>,
        body: Vec<u8>,
        timeout: Duration,
    ) -> BoxFut<'a, Result<HttpAnswer, NetError>>;
}

/// The real transport, over the network boundary's client.
pub struct NetTransport {
    policy: NetPolicy,
    client: OnceLock<Client>,
}

impl NetTransport {
    /// A transport that follows `policy`. The client is built when the first request is sent, so a scorer that is
    /// switched off never builds one.
    pub fn new(policy: NetPolicy) -> NetTransport {
        NetTransport {
            policy,
            client: OnceLock::new(),
        }
    }

    fn client(&self) -> &Client {
        self.client.get_or_init(|| Client::new(self.policy.clone()))
    }
}

impl Transport for NetTransport {
    fn post<'a>(
        &'a self,
        g: &'a LiveGrant,
        endpoint: &'a str,
        bearer: Option<&'a str>,
        body: Vec<u8>,
        timeout: Duration,
    ) -> BoxFut<'a, Result<HttpAnswer, NetError>> {
        Box::pin(async move {
            let mut request = Request::post(endpoint)?
                .header("Content-Type", "application/json")?
                .header("Accept", "application/json")?
                .body(body)
                .timeout(timeout)
                .max_body(MAX_RESPONSE_BYTES);
            if let Some(token) = bearer {
                request = request.bearer(token)?;
            }
            let response = self.client().send(g, request).await?;
            Ok(HttpAnswer {
                status: response.status.as_u16(),
                retry_after: response.retry_after(),
                body: response.body.to_vec(),
            })
        })
    }
}

/// Waits between the two calls of a choice.
pub trait Sleeper: Send + Sync {
    fn sleep(&self, wait: Duration) -> BoxFut<'_, ()>;
}

/// The real wait.
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, wait: Duration) -> BoxFut<'_, ()> {
        Box::pin(tokio::time::sleep(wait))
    }
}

/// The service.
pub struct RouterService {
    port: Arc<dyn ControllerPort>,
    clock: Arc<dyn Clock>,
    grant: LiveGrant,
    config: Result<RouterConfig, String>,
    transport: Arc<dyn Transport>,
    sleeper: Arc<dyn Sleeper>,
}

impl RouterService {
    /// A service of the configuration's scorer, with the real transport and wait.
    pub fn new(port: Arc<dyn ControllerPort>, clock: Arc<dyn Clock>, grant: LiveGrant, config: &DomainConfig) -> Self {
        let config = RouterConfig::from_config(config);
        let policy = config
            .as_ref()
            .map_or_else(|_| NetPolicy::new(), RouterConfig::net_policy);
        RouterService {
            port,
            clock,
            grant,
            config,
            transport: Arc::new(NetTransport::new(policy)),
            sleeper: Arc::new(TokioSleeper),
        }
    }

    /// The service with another transport, for a test.
    pub fn with_transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.transport = transport;
        self
    }

    /// The service with another wait, for a test.
    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// Why the configuration is unusable, if it is (never carries a value of it).
    pub fn config_error(&self) -> Option<&str> {
        self.config.as_ref().err().map(String::as_str)
    }

    /// The typed request of one `Outbound::RouteChoice`: built from the claim's `{"job", "candidates"}`, or read back
    /// when it already is a typed request. `None` for anything else.
    fn typed_request(&self, request: &Value) -> Option<RouteRequest> {
        if let (Some(job), Some(Value::Array(candidates))) = (request.get("job"), request.get("candidates")) {
            let config = self.config.as_ref().ok()?;
            let (auto, fixed) = (request.get("auto"), request.get("fixed"));
            return RouteRequest::build_with(job, candidates, auto, fixed, &config.settings).ok();
        }
        RouteRequest::from_json(request)
    }

    /// One choice: the route to answer with, or `Value::Null` when the domain should fall back to the first eligible
    /// worker.
    pub async fn choose(&self, request: &Value) -> Value {
        let started = self.clock.monotonic_us();
        let took = |clock: &Arc<dyn Clock>| clock.monotonic_us().saturating_sub(started) as f64 / 1000.0;
        let Some(typed) = self.typed_request(request) else {
            return Value::Null;
        };
        // A request that needs no call is answered here, before any credential is read or any socket is opened.
        if typed.payload.is_none() {
            return with_latency(typed.answer(None), took(&self.clock));
        }
        let response = match (&self.config, &typed.payload) {
            (Ok(config), Some(payload)) => self.call(config, payload).await,
            _ => None,
        };
        with_latency(typed.answer(response.as_ref()), took(&self.clock))
    }

    /// The router's `_call` (`swarmhub/routing.py:77-121`): the credential, the bounded body, and at most one retry.
    /// `None` for any failure.
    async fn call(&self, config: &RouterConfig, payload: &Value) -> Option<Value> {
        let secret = match &config.key {
            KeyPolicy::NoKey => None,
            KeyPolicy::File(path) => Some(read_file(&self.grant, path).ok()?),
            KeyPolicy::Missing => return None,
        };
        let bearer = secret.as_ref().and_then(|s| s.expose_str());
        let body = serde_json::to_vec(payload)
            .ok()
            .filter(|b| b.len() <= MAX_REQUEST_BYTES)?;
        let start = self.clock.monotonic_us();
        let budget = config.budget();
        for attempt in 0..2 {
            let spent = Duration::from_micros(self.clock.monotonic_us().saturating_sub(start));
            let remaining = budget.checked_sub(spent).filter(|d| !d.is_zero())?;
            let answer = self
                .transport
                .post(
                    &self.grant,
                    &config.endpoint,
                    bearer,
                    body.clone(),
                    remaining.min(config.per_call()),
                )
                .await
                .ok()?;
            if (200..300).contains(&answer.status) {
                return serde_json::from_slice(&answer.body).ok();
            }
            if attempt == 1 || !RETRYABLE.contains(&answer.status) {
                return None;
            }
            let wait = answer.retry_after.unwrap_or(DEFAULT_RETRY_WAIT).min(MAX_RETRY_WAIT);
            // A wait that would use up the rest of the budget is not started: the second call could not be made.
            let spent = Duration::from_micros(self.clock.monotonic_us().saturating_sub(start));
            if wait >= budget.saturating_sub(spent) {
                return None;
            }
            self.sleeper.sleep(wait).await;
        }
        None
    }

    /// Answers one ticket: chooses, and submits the route as `Cmd::RouteAnswered`.
    pub async fn answer(&self, ticket: String, step_id: String, request: Value) {
        let answer = self.choose(&request).await;
        let command = Command::Worker(WorkerCmd::RouteAnswered {
            ticket: ticket.clone(),
            answer,
        });
        if let Err(error) = self.port.submit_command(command).await {
            // The ticket expires after a minute and the next claim asks again.
            tracing::warn!(%error, step = %step_id, "a route answer was not taken");
        }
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

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
///
/// It always runs: a claim asks through the outbox whether or not the scorer is on, and a scorer that is off answers
/// without any call. An invalid configuration is reported once in the log and every choice then falls back, instead of
/// stopping the controller (v1 refused to start; `RouterConfig::from_config` lets `doctor` do that).
pub fn service(deps: &ServiceDeps) -> Option<ServiceHandle> {
    let service = Arc::new(RouterService::new(
        Arc::new(HandlePort(deps.handle.clone())),
        deps.clock.clone(),
        deps.grant.clone(),
        &deps.config.domain,
    ));
    if let Some(reason) = service.config_error() {
        tracing::warn!(
            reason,
            "the route scorer is misconfigured; every choice falls back to the first eligible worker"
        );
    }
    let mut outbox = deps.handle.outbox(ROUTER_SERVICE);
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT));
    let serving = service.clone();
    let task = tokio::spawn(async move {
        while let Some(item) = outbox.recv().await {
            let Outbound::RouteChoice {
                ticket,
                step_id,
                request,
            } = item
            else {
                continue;
            };
            let Ok(permit) = permits.clone().acquire_owned().await else {
                return;
            };
            let one = serving.clone();
            tokio::spawn(async move {
                one.answer(ticket, step_id, request).await;
                drop(permit);
            });
        }
    });
    let state: Arc<dyn Any + Send + Sync> = service;
    Some(ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::session_history::fakes::{FakePort, StepClock, T0};

    type Posted = (String, Option<String>, Vec<u8>, Duration);

    /// A transport that answers from a script and records what it was sent.
    struct Scripted {
        answers: Mutex<VecDeque<Result<HttpAnswer, NetError>>>,
        posted: Mutex<Vec<Posted>>,
    }

    impl Scripted {
        fn new(answers: Vec<Result<HttpAnswer, NetError>>) -> Arc<Scripted> {
            Arc::new(Scripted {
                answers: Mutex::new(answers.into()),
                posted: Mutex::new(Vec::new()),
            })
        }

        fn posts(&self) -> Vec<Posted> {
            self.posted.lock().unwrap().clone()
        }
    }

    impl Transport for Scripted {
        fn post<'a>(
            &'a self,
            _g: &'a LiveGrant,
            endpoint: &'a str,
            bearer: Option<&'a str>,
            body: Vec<u8>,
            timeout: Duration,
        ) -> BoxFut<'a, Result<HttpAnswer, NetError>> {
            self.posted
                .lock()
                .unwrap()
                .push((endpoint.to_string(), bearer.map(str::to_string), body, timeout));
            let next = self.answers.lock().unwrap().pop_front();
            Box::pin(async move { next.unwrap_or(Err(NetError::Connect)) })
        }
    }

    /// A wait that moves the test clock and records itself.
    struct Moving {
        clock: Arc<StepClock>,
        waits: Mutex<Vec<Duration>>,
    }

    impl Sleeper for Moving {
        fn sleep(&self, wait: Duration) -> BoxFut<'_, ()> {
            self.waits.lock().unwrap().push(wait);
            self.clock.advance_s(wait.as_secs() as i64);
            Box::pin(async {})
        }
    }

    fn ok(body: &Value) -> Result<HttpAnswer, NetError> {
        Ok(HttpAnswer {
            status: 200,
            retry_after: None,
            body: serde_json::to_vec(body).unwrap(),
        })
    }

    fn status(code: u16, retry_after: Option<u64>) -> Result<HttpAnswer, NetError> {
        Ok(HttpAnswer {
            status: code,
            retry_after: retry_after.map(Duration::from_secs),
            body: b"{\"error\":\"PRIVATE-BODY\"}".to_vec(),
        })
    }

    fn reply(choice: &str, confidence: Value) -> Value {
        json!({"model": "model-1", "answers": {"route": {"type": "choice", "choice": choice, "confidence": confidence,
            "probabilities": {"w000": 0.1, "w001": 0.9}}}, "usage": {"input_tokens": 20, "output_tokens": 5}})
    }

    fn workers() -> Value {
        json!([
            {"id": "b", "machine": "linux", "harnesses": ["codex"]},
            {"id": "a", "machine": "mac", "harnesses": ["codex", "claude"]},
        ])
    }

    fn job() -> Value {
        json!({"stage": "implement", "title": "Add feature", "prompt": "Implement scope", "harness": "codex",
            "project": "demo"})
    }

    fn request() -> Value {
        json!({"job": job(), "candidates": workers()})
    }

    fn domain(section: Value) -> DomainConfig {
        DomainConfig::from_v1(&json!({ "router": section }))
    }

    struct Rig {
        service: RouterService,
        port: Arc<FakePort>,
        transport: Arc<Scripted>,
        sleeper: Arc<Moving>,
    }

    fn rig(section: Value, answers: Vec<Result<HttpAnswer, NetError>>) -> Rig {
        let port = Arc::new(FakePort::default());
        let clock = StepClock::at(T0);
        let transport = Scripted::new(answers);
        let sleeper = Arc::new(Moving {
            clock: clock.clone(),
            waits: Mutex::new(Vec::new()),
        });
        let service = RouterService::new(
            port.clone(),
            clock.clone(),
            kordlet_testkit::sut::test_grant(),
            &domain(section),
        )
        .with_transport(transport.clone())
        .with_sleeper(sleeper.clone());
        Rig {
            service,
            port,
            transport,
            sleeper,
        }
    }

    fn loopback() -> Value {
        json!({"enabled": true, "endpoint": "http://127.0.0.1:8000/v1/choose", "name": "fixture-router",
            "model": "model-1"})
    }

    fn key_file(dir: &std::path::Path, text: &str, mode: u32) -> PathBuf {
        let path = dir.join("router.key");
        std::fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let _ = mode;
        path
    }

    #[tokio::test]
    async fn a_scorer_that_is_off_never_calls_or_reads_a_credential() {
        let mut section = loopback();
        section["enabled"] = json!(false);
        section["endpoint"] = json!("https://scorer.example.com/v1/choose");
        section["key_file"] = json!("/nonexistent/never-read.key");
        let rig = rig(section, vec![]);
        for candidates in [
            workers(),
            json!(workers().as_array().unwrap().iter().rev().cloned().collect::<Vec<_>>()),
        ] {
            let route = rig
                .service
                .choose(&json!({"job": job(), "candidates": candidates}))
                .await;
            assert_eq!(
                route["worker_id"],
                json!("a"),
                "stable whatever the order of the candidates"
            );
            assert_eq!(route["source"], json!("deterministic"));
            assert_eq!(route["reason"], json!("fixture-router_disabled"));
        }
        assert!(rig.transport.posts().is_empty());
    }

    #[tokio::test]
    async fn one_eligible_worker_needs_no_call_and_no_key() {
        let mut section = loopback();
        section["endpoint"] = json!("https://scorer.example.com/v1/choose");
        section["key_file"] = json!("/nonexistent/never-read.key");
        let rig = rig(section, vec![]);
        let only = json!({"job": job(), "candidates": [workers()[0].clone()]});
        let route = rig.service.choose(&only).await;
        assert_eq!(route["worker_id"], json!("b"));
        assert_eq!(route["reason"], json!("single_eligible_worker"));
        assert!(rig.transport.posts().is_empty());
        assert!(route["latency_ms"].as_f64().unwrap() >= 0.0);
    }

    // One eligible worker needs no route question, but the claim's model and effort questions are still sent, in one
    // call; the answers come back under the route's `auto`, and a policy's fixed route is answered as it is.
    #[tokio::test]
    async fn one_worker_with_model_and_effort_questions_still_asks_them() {
        let auto = kordlet_domain::sched::route::auto_questions(
            "implement",
            "claude",
            &[json!({"model": "claude-opus-5-5", "reasoning_effort": "high"})],
        )
        .unwrap();
        let body = json!({"model": "model-1", "answers": {
            "model": {"type": "choice", "choice": "m0", "confidence": 0.9, "probabilities": {"m0": 0.9, "m1": 0.05, "m2": 0.05}},
            "reasoning_effort": {"type": "choice", "choice": "e1", "confidence": 0.9,
                "probabilities": {"e0": 0.05, "e1": 0.9, "e2": 0.05}}},
            "usage": {"input_tokens": 20, "output_tokens": 5}});
        let rig = rig(loopback(), vec![ok(&body), ok(&body)]);
        let mut claude = job();
        claude["harness"] = json!("claude");
        let only = json!({"job": claude, "candidates": [workers()[1].clone()], "auto": auto});
        let route = rig.service.choose(&only).await;
        assert_eq!(route["worker_id"], json!("a"));
        assert_eq!(route["reason"], json!("single_eligible_worker"));
        assert_eq!(route["auto"]["model"], json!("haiku"));
        assert_eq!(route["auto"]["reasoning_effort"], json!("medium"));
        let posts = rig.transport.posts();
        assert_eq!(posts.len(), 1);
        let sent: Value = serde_json::from_slice(&posts[0].2).unwrap();
        let asked: Vec<&String> = sent["questions"].as_object().unwrap().keys().collect();
        assert_eq!(asked, ["model", "reasoning_effort"]);
        let fixed = json!({"worker_id": "a", "harness": "claude", "source": "policy",
            "reason": "instant_brain_dispatch", "usage": {}});
        let mut planned = only.clone();
        planned["fixed"] = fixed;
        let route = rig.service.choose(&planned).await;
        assert_eq!(route["reason"], json!("instant_brain_dispatch"));
        assert_eq!(route["auto"]["model"], json!("haiku"));
        assert_eq!(rig.transport.posts().len(), 2);
    }

    #[tokio::test]
    async fn a_typed_choice_can_only_select_an_offered_worker_and_carries_its_trace() {
        let rig = rig(loopback(), vec![ok(&reply("w001", json!(0.8)))]);
        let route = rig.service.choose(&request()).await;
        assert_eq!(route["worker_id"], json!("b"));
        assert_eq!(route["harness"], json!("codex"));
        assert_eq!(route["source"], json!("fixture-router"));
        assert_eq!(route["usage"]["input_tokens"], json!(20));
        assert_eq!(route["reason"], json!("typed_choice:model-1"));
        assert_eq!(route["requested_model"], json!("model-1"));
        assert_eq!(route["distribution"], json!({"w000": 0.1, "w001": 0.9}));
        let posts = rig.transport.posts();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, "http://127.0.0.1:8000/v1/choose");
        let sent: Value = serde_json::from_slice(&posts[0].2).unwrap();
        assert_eq!(sent["model"], json!("model-1"));
        assert_eq!(
            sent.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["model", "questions", "state"]
        );
    }

    #[tokio::test]
    async fn uncertainty_and_truncation_escalate_to_the_deterministic_rule() {
        let mut uniform = reply("w001", json!(0.0));
        uniform["answers"]["route"]["probabilities"] = json!({"w000": 0.5, "w001": 0.5});
        let mut truncated = reply("w001", json!(0.9));
        truncated["usage"]["truncated"] = json!(true);
        let rig = rig(loopback(), vec![ok(&uniform), ok(&truncated)]);
        let low = rig.service.choose(&request()).await;
        assert_eq!(
            (low["worker_id"].as_str(), low["source"].as_str()),
            (Some("a"), Some("deterministic"))
        );
        assert_eq!(
            low["reason"],
            json!("escalation_required:fixture-router_low_confidence")
        );
        let cut = rig.service.choose(&request()).await;
        assert_eq!(cut["reason"], json!("escalation_required:provider_truncated"));
    }

    #[tokio::test]
    async fn answers_that_are_not_a_valid_choice_never_route_from_the_provider() {
        let mut distribution = reply("w001", json!(0.8));
        distribution["answers"]["route"]["probabilities"]["unexpected"] = json!(0.1);
        let mut usage = reply("w001", json!(0.8));
        usage["usage"]["input_tokens"] = json!(true);
        let mut short_total = reply("w001", json!(0.8));
        short_total["answers"]["route"]["probabilities"] = json!({"w000": 0.1, "w001": 0.88});
        let samples = vec![
            json!({}),
            json!({"model": "bad model"}),
            reply("attacker", json!(0.8)),
            reply("w001", json!(true)),
            distribution,
            usage,
            short_total,
            json!("a string"),
        ];
        let rig = rig(loopback(), samples.iter().map(ok).collect());
        for sample in &samples {
            let route = rig.service.choose(&request()).await;
            assert_eq!(route["source"], json!("deterministic"), "{sample}");
            assert!(route["reason"].as_str().unwrap().starts_with("escalation_required"));
            assert!(!route.to_string().contains("attacker"));
        }
    }

    #[tokio::test]
    async fn a_failed_call_a_refused_redirect_and_an_oversized_answer_fall_back_without_leaking() {
        let rig = rig(
            loopback(),
            vec![
                Err(NetError::Connect),
                Err(NetError::Redirect { status: 302 }),
                Err(NetError::BodyTooLarge {
                    limit: MAX_RESPONSE_BYTES,
                }),
                Err(NetError::Timeout),
                status(500, None),
                status(404, None),
                Ok(HttpAnswer {
                    status: 200,
                    retry_after: None,
                    body: b"not json".to_vec(),
                }),
            ],
        );
        for _ in 0..7 {
            let route = rig.service.choose(&request()).await;
            assert_eq!(route["source"], json!("deterministic"));
            assert_eq!(
                route["reason"],
                json!("escalation_required:fixture-router_unavailable_or_invalid")
            );
            assert!(!route.to_string().contains("PRIVATE-BODY"));
        }
        assert_eq!(rig.transport.posts().len(), 7, "none of these is retried");
    }

    #[tokio::test]
    async fn a_busy_scorer_is_tried_once_more_after_its_hint_and_the_wait_is_bounded() {
        let rig = rig(loopback(), vec![status(429, Some(999)), ok(&reply("w001", json!(0.8)))]);
        let route = rig.service.choose(&request()).await;
        assert_eq!(route["source"], json!("fixture-router"));
        assert_eq!(rig.transport.posts().len(), 2);
        assert_eq!(*rig.sleeper.waits.lock().unwrap(), vec![MAX_RETRY_WAIT]);
        // 503 and 529 are retried as well; a missing hint waits one second; a second failure ends the choice.
        let again = self::rig(loopback(), vec![status(503, None), status(529, Some(2))]);
        let route = again.service.choose(&request()).await;
        assert_eq!(route["source"], json!("deterministic"));
        assert_eq!(again.transport.posts().len(), 2);
        assert_eq!(*again.sleeper.waits.lock().unwrap(), vec![DEFAULT_RETRY_WAIT]);
    }

    #[tokio::test]
    async fn one_choice_never_takes_longer_than_the_ceiling() {
        let mut section = loopback();
        section["timeout_s"] = json!(30);
        let rig = rig(section, vec![status(429, Some(5)), status(429, Some(5))]);
        rig.service.choose(&request()).await;
        let timeouts: Vec<Duration> = rig.transport.posts().iter().map(|p| p.3).collect();
        assert_eq!(timeouts, vec![CEILING, CEILING - Duration::from_secs(5)]);
        // A short configured timeout is each call's limit, as in v1, and the wait counts against the ceiling.
        let mut short = loopback();
        short["timeout_s"] = json!(3);
        let rig = self::rig(short, vec![status(429, Some(5)), status(429, Some(5))]);
        let route = rig.service.choose(&request()).await;
        assert_eq!(route["source"], json!("deterministic"));
        let timeouts: Vec<Duration> = rig.transport.posts().iter().map(|p| p.3).collect();
        assert_eq!(timeouts, vec![Duration::from_secs(3), Duration::from_secs(3)]);
        assert_eq!(*rig.sleeper.waits.lock().unwrap(), vec![MAX_RETRY_WAIT]);
    }

    #[tokio::test]
    async fn the_request_is_bounded_and_carries_no_credential_or_field_it_was_not_given() {
        let mut long = job();
        long["prompt"] = json!(format!("password=unsafe Bearer abc token:xyz {}", "x".repeat(20_000)));
        long["private_transcript"] = json!("NEVER_SEND");
        long["key_file"] = json!("/secret/path");
        let rig = rig(loopback(), vec![ok(&reply("w001", json!(0.8)))]);
        rig.service.choose(&json!({"job": long, "candidates": workers()})).await;
        let body = String::from_utf8(rig.transport.posts()[0].2.clone()).unwrap();
        for leaked in ["unsafe", "abc", "NEVER_SEND", "/secret/path"] {
            assert!(!body.contains(leaked), "{leaked}");
        }
        assert!(body.len() < 12_000, "{}", body.len());
    }

    #[tokio::test]
    async fn the_credential_comes_from_a_private_file_and_never_from_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(dir.path(), "private-fixture-key-123456789", 0o600);
        let mut section = loopback();
        section["endpoint"] = json!("https://scorer.example.com/v1/choose");
        section["key_file"] = json!(path.to_string_lossy());
        let rig = rig(section, vec![ok(&reply("w001", json!(0.8)))]);
        let route = rig.service.choose(&request()).await;
        assert_eq!(route["source"], json!("fixture-router"));
        let post = &rig.transport.posts()[0];
        assert_eq!(post.1.as_deref(), Some("private-fixture-key-123456789"));
        assert!(!String::from_utf8_lossy(&post.2).contains("private-fixture-key"));
        assert!(!route.to_string().contains("private-fixture-key"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_credential_file_that_others_can_read_or_that_is_missing_means_no_call() {
        let dir = tempfile::tempdir().unwrap();
        let loose = key_file(dir.path(), "private-fixture-key-123456789", 0o644);
        for file in [loose, dir.path().join("absent.key")] {
            let mut section = loopback();
            section["endpoint"] = json!("https://scorer.example.com/v1/choose");
            section["key_file"] = json!(file.to_string_lossy());
            let rig = rig(section, vec![ok(&reply("w001", json!(0.8)))]);
            let route = rig.service.choose(&request()).await;
            assert_eq!(route["source"], json!("deterministic"));
            assert!(rig.transport.posts().is_empty());
            assert!(!route.to_string().contains("private-fixture-key"));
        }
    }

    #[tokio::test]
    async fn an_endpoint_that_needs_a_credential_and_has_none_is_never_called() {
        let mut section = loopback();
        section["endpoint"] = json!("https://scorer.example.com/v1/choose");
        let none = rig(section.clone(), vec![ok(&reply("w001", json!(0.8)))]);
        let route = none.service.choose(&request()).await;
        assert_eq!(route["source"], json!("deterministic"));
        assert!(none.transport.posts().is_empty());
        // The owner may say the endpoint needs none.
        section["auth_optional"] = json!(true);
        let optional = rig(section, vec![ok(&reply("w001", json!(0.8)))]);
        assert_eq!(
            optional.service.choose(&request()).await["source"],
            json!("fixture-router")
        );
        assert_eq!(optional.transport.posts()[0].1, None);
        // A loopback endpoint needs none either.
        let local = rig(loopback(), vec![ok(&reply("w001", json!(0.8)))]);
        local.service.choose(&request()).await;
        assert_eq!(local.transport.posts()[0].1, None);
    }

    #[test]
    fn the_endpoint_is_https_or_trusted_loopback_without_credentials_or_a_query() {
        let build = |endpoint: &str, extra: Value| {
            let mut section = json!({"enabled": true, "endpoint": endpoint, "auth_optional": true});
            section
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            RouterConfig::from_config(&domain(section))
        };
        for good in [
            "https://scorer.example.com/v1/choose",
            "http://127.0.0.1:8000/v1/choose",
            "http://localhost/v1/choose",
            "http://[::1]:9/x",
            "https://scorer.example.com/",
        ] {
            assert!(build(good, json!({})).is_ok(), "{good}");
        }
        for bad in [
            "http://scorer.example.com/v1/choose",
            "https://user:password@scorer.example.com/api",
            "https://user@scorer.example.com/api",
            "https://scorer.example.com/api?token=abc",
            "https://scorer.example.com/api#frag",
            "https://scorer.example.com",
            "https://scorer.example.com?x=1",
            "file:///secret",
            "ftp://scorer.example.com/x",
            "not a url",
            "",
        ] {
            let error = build(bad, json!({})).expect_err(bad);
            assert!(!error.contains("password"), "{bad}: {error}");
        }
        let allowed = build("http://scorer.example.com:8080/v1/choose", json!({"allow_http": true})).unwrap();
        assert_eq!(allowed.allow_http, Some(("scorer.example.com".to_string(), Some(8080))));
        assert!(
            allowed
                .net_policy()
                .check_url(&Request::get("http://scorer.example.com:8080/x").unwrap().url)
                .is_ok()
        );
        assert!(
            allowed
                .net_policy()
                .check_url(&Request::get("http://other.example.com/x").unwrap().url)
                .is_err()
        );
    }

    #[test]
    fn the_names_the_domain_takes_come_from_the_configuration() {
        let config =
            RouterConfig::from_config(&domain(json!({"enabled": true, "endpoint": "http://127.0.0.1:1/x"}))).unwrap();
        assert_eq!(config.settings.backend, "systemone");
        assert_eq!(config.settings.model, "jev-1.14.0");
        assert_eq!(config.settings.confidence_metric, "jev_choice_concentration");
        assert!(!format!("{:?}", defaults()).contains("http"), "no endpoint is built in");
        let named = RouterConfig::from_config(&domain(json!({
            "enabled": true, "endpoint": "http://127.0.0.1:2/x",
            "endpoint_options": {"http://127.0.0.1:2/x": {"name": "local", "model": "m-2", "min_confidence": 0.9,
                "request_options": {"max_len": 64}}}})))
        .unwrap();
        assert_eq!(
            (named.settings.backend.as_str(), named.settings.model.as_str()),
            ("local", "m-2")
        );
        assert_eq!(named.settings.threshold, 0.9);
        for bad in [
            json!({"name": "bad name"}),
            json!({"model": "bad model"}),
            json!({"min_confidence": 2}),
            json!({"request_options": {"unknown": 1}}),
            json!({"request_options": {"max_len": 8}}),
        ] {
            let mut section = json!({"enabled": true, "endpoint": "http://127.0.0.1:1/x"});
            section
                .as_object_mut()
                .unwrap()
                .extend(bad.as_object().unwrap().clone());
            assert!(RouterConfig::from_config(&domain(section)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn an_invalid_configuration_answers_the_fallback_and_never_calls() {
        let rig = rig(
            json!({"enabled": true, "endpoint": "http://scorer.example.com/x"}),
            vec![],
        );
        assert!(rig.service.config_error().is_some());
        assert_eq!(rig.service.choose(&request()).await, Value::Null);
        assert!(rig.transport.posts().is_empty());
    }

    #[tokio::test]
    async fn the_typed_request_shape_is_accepted_and_anything_else_falls_back() {
        let rig = rig(loopback(), vec![ok(&reply("w001", json!(0.8)))]);
        let config = RouterConfig::from_config(&domain(loopback())).unwrap();
        let typed = RouteRequest::build(&job(), workers().as_array().unwrap(), &config.settings).unwrap();
        let route = rig.service.choose(&typed.to_json()).await;
        assert_eq!(route["source"], json!("fixture-router"));
        for unreadable in [
            json!(null),
            json!(7),
            json!({"job": job()}),
            json!({"job": job(), "candidates": []}),
            json!({"job": job(), "candidates": [{"id": "a", "harnesses": ["unknown"]}]}),
            json!({"routes": []}),
        ] {
            assert_eq!(rig.service.choose(&unreadable).await, Value::Null, "{unreadable}");
        }
        assert_eq!(rig.transport.posts().len(), 1);
    }

    #[tokio::test]
    async fn the_route_goes_back_for_its_ticket_and_a_request_nobody_can_read_still_gets_an_answer() {
        let rig = rig(loopback(), vec![ok(&reply("w001", json!(0.8)))]);
        rig.service.answer("ticket-1".into(), "step-1".into(), request()).await;
        rig.service
            .answer("ticket-2".into(), "step-2".into(), json!("garbage"))
            .await;
        let sent = rig.port.others.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        match (&sent[0], &sent[1]) {
            (
                Command::Worker(WorkerCmd::RouteAnswered {
                    ticket: first,
                    answer: route,
                }),
                Command::Worker(WorkerCmd::RouteAnswered {
                    ticket: second,
                    answer: nothing,
                }),
            ) => {
                assert_eq!((first.as_str(), second.as_str()), ("ticket-1", "ticket-2"));
                assert_eq!(route["worker_id"], json!("b"));
                assert_eq!(
                    *nothing,
                    Value::Null,
                    "the domain turns this into the first eligible worker"
                );
            }
            other => panic!("unexpected commands: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_latency_is_the_time_the_whole_choice_took() {
        let rig = rig(loopback(), vec![status(429, Some(2)), ok(&reply("w001", json!(0.8)))]);
        let route = rig.service.choose(&request()).await;
        assert_eq!(
            route["latency_ms"],
            json!(2000.0),
            "the wait before the retry is part of it"
        );
    }

    #[tokio::test]
    async fn a_refused_answer_is_only_logged() {
        use crate::writer_loop::SubmitError;
        let rig = rig(loopback(), vec![ok(&reply("w001", json!(0.8)))]);
        rig.port.answer(Err(SubmitError::Unavailable));
        rig.service.answer("t".into(), "s".into(), request()).await;
        assert_eq!(rig.port.others.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_calls_in_flight_are_bounded() {
        let permits = Semaphore::new(MAX_CONCURRENT);
        let held: Vec<_> = (0..MAX_CONCURRENT).map(|_| permits.try_acquire().unwrap()).collect();
        assert!(permits.try_acquire().is_err());
        drop(held);
    }
}
