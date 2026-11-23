//! A real controller, the v1 facade and an HTTP client on loopback, for the facade packages' route tests.
//!
//! State is seeded as entity documents before the controller starts (it rebuilds its live state from them), so a
//! test begins with a run, a step or a project without driving the whole pipeline.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::http::Method;
use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, BrainToken, Tokens};
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_domain::entities::run::V1Entity;
use kordlet_domain::entities::settings::Setting;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_net::client::{Request, Response};
use kordlet_net::{Client, NetPolicy};
use kordlet_secrets::Secret;
use kordlet_types::{Clock, EntityDoc, TsUs};
use serde_json::{Value, json};

pub const ADMIN: &str = "admin-token-for-route-tests-0123456789abcdef";
pub const WORKER_1: &str = "worker-1-token-for-route-tests-0123456789ab";
pub const WORKER_2: &str = "worker-2-token-for-route-tests-0123456789ab";
pub const BRAIN: &str = "brain-token-for-route-tests-0123456789abcdef";
pub const BRAIN_B: &str = "brain-b-token-for-route-tests-0123456789abcd";
/// The second brain's scopes: node management, usage and merging, but not creating work.
pub const BRAIN_B_SCOPES: &[&str] = &["runs:read", "nodes:manage", "usage:read", "cards:merge"];
/// The brain credential's scopes in the support server.
pub const BRAIN_SCOPES: &[&str] = &["runs:read", "runs:create", "runs:message"];

pub const NOW_S: i64 = 1_800_000_000;

struct Fixed(AtomicI64);

impl Clock for Fixed {
    fn now(&self) -> TsUs {
        TsUs(self.0.load(Ordering::SeqCst))
    }
    fn monotonic_us(&self) -> u64 {
        u64::try_from(self.0.load(Ordering::SeqCst)).unwrap_or(0)
    }
    fn continuous_us(&self) -> u64 {
        self.monotonic_us()
    }
}

/// An entity document written to the journal before the controller starts.
pub fn doc<T: V1Entity>(value: Value) -> EntityDoc {
    let entity = T::from_v1(&value).expect("a valid v1 document");
    let id = entity.doc_id().expect("a document with an id");
    entity.to_doc(&id, 1)
}

pub fn setting(key: &str, value: Value) -> EntityDoc {
    Setting::new(key, value).to_doc(key, 1)
}

pub struct Server {
    pub journal: Journal,
    pub handle: kordlet_controller::Handle,
    pub base: String,
    client: Client,
    _dir: tempfile::TempDir,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

#[derive(Clone)]
pub enum Cred {
    None,
    Bearer(&'static str),
}

impl Server {
    pub async fn start(seed: Vec<EntityDoc>) -> Server {
        Server::start_with(seed, Vec::new()).await
    }

    /// Starts with entity documents and lease rows already in the journal.
    pub async fn start_with(seed: Vec<EntityDoc>, leases: Vec<kordlet_types::LeaseState>) -> Server {
        Server::start_flagged(seed, leases, kordlet_types::Flags::none()).await
    }

    /// [`Server::start_with`] with flags on, and the services they start (the link v2 hub with `LinkV2`).
    pub async fn start_flagged(
        seed: Vec<EntityDoc>,
        leases: Vec<kordlet_types::LeaseState>,
        flags: kordlet_types::Flags,
    ) -> Server {
        Server::start_prepared(seed, leases, flags, |_| {}).await
    }

    /// [`Server::start_flagged`] with `prepare` run on the data directory before the controller starts (a
    /// `memory.db` beside the journal, say).
    pub async fn start_prepared(
        seed: Vec<EntityDoc>,
        leases: Vec<kordlet_types::LeaseState>,
        flags: kordlet_types::Flags,
        prepare: impl FnOnce(&std::path::Path),
    ) -> Server {
        Server::start_with_services(seed, leases, flags, prepare, Default::default()).await
    }

    /// [`Server::start_prepared`] with the API's services beyond the controller (a model-turn relay, say).
    pub async fn start_with_services(
        seed: Vec<EntityDoc>,
        leases: Vec<kordlet_types::LeaseState>,
        flags: kordlet_types::Flags,
        prepare: impl FnOnce(&std::path::Path),
        services: kordlet_api::state::Services,
    ) -> Server {
        let dir = tempfile::tempdir().unwrap();
        prepare(dir.path());
        let clock = Arc::new(Fixed(AtomicI64::new(NOW_S * TsUs::SECOND)));
        let mut opts = OpenOpts::new(clock.clone());
        opts.reserve_bytes = 4096;
        opts.indexes = kordlet_domain::indexes();
        let journal = Journal::open(dir.path(), opts).unwrap();
        if !seed.is_empty() || !leases.is_empty() {
            journal
                .writer()
                .submit(move |tx| {
                    for d in &seed {
                        tx.put_entity(d)?;
                    }
                    for l in &leases {
                        tx.lease_put(l)?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
        }
        let settings = AuthSettings::new(&AuthConfig {
            rp_id: "example.com".into(),
            origin: "https://app.example.com".into(),
            ..AuthConfig::default()
        })
        .unwrap();
        let tokens = Tokens {
            admin: Some(Secret::from_string(ADMIN.into())),
            workers: vec![
                ("worker-1".into(), Secret::from_string(WORKER_1.into())),
                ("worker-2".into(), Secret::from_string(WORKER_2.into())),
            ],
            brains: vec![
                BrainToken {
                    name: "brain-a".into(),
                    token: Secret::from_string(BRAIN.into()),
                    scopes: BRAIN_SCOPES.iter().map(|s| (*s).to_string()).collect(),
                    projects: vec!["demo".into()],
                },
                BrainToken {
                    name: "brain-b".into(),
                    token: Secret::from_string(BRAIN_B.into()),
                    scopes: BRAIN_B_SCOPES.iter().map(|s| (*s).to_string()).collect(),
                    projects: vec!["demo".into()],
                },
            ],
        };
        let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
        let config = kordlet_controller::Config {
            flags,
            ..kordlet_controller::Config::default()
        };
        let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock);
        let state = AppState {
            controller: handle.clone(),
            journal: journal.clone(),
            auth,
            cfg: Arc::new(ApiConfig::default()),
            v1_classify: None,
            services: Arc::new(services),
        };
        let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::routes()]);
        let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
        let addr = public.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let listeners = kordlet_api::server::Listeners { public, worker: None };
        let task = tokio::spawn(kordlet_api::server::serve(app, listeners, async move {
            let _ = stopped.await;
        }));
        Server {
            journal,
            handle,
            base: format!("http://{addr}"),
            client: Client::new(NetPolicy::new().allow_http("127.0.0.1", Some(addr.port()))),
            _dir: dir,
            stop: Some(stop),
            task: Some(task),
        }
    }

    pub async fn call(&self, method: Method, path: &str, body: Option<Value>, cred: Cred) -> Response {
        let mut request = Request::new(method, &format!("{}{path}", self.base)).unwrap();
        if let Cred::Bearer(token) = cred {
            request = request.header("authorization", &format!("Bearer {token}")).unwrap();
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.client
            .send(&kordlet_testkit::sut::test_grant(), request)
            .await
            .unwrap()
    }

    /// [`Server::call`] with extra request headers (an `Idempotency-Key` for a v2 mutation).
    pub async fn call_with_headers(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        cred: Cred,
        headers: &[(&str, &str)],
    ) -> Response {
        let mut request = Request::new(method, &format!("{}{path}", self.base)).unwrap();
        if let Cred::Bearer(token) = cred {
            request = request.header("authorization", &format!("Bearer {token}")).unwrap();
        }
        for (name, value) in headers {
            request = request.header(name, value).unwrap();
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.client
            .send(&kordlet_testkit::sut::test_grant(), request)
            .await
            .unwrap()
    }

    pub async fn get(&self, path: &str, token: &'static str) -> Response {
        self.call(Method::GET, path, None, Cred::Bearer(token)).await
    }

    pub async fn post(&self, path: &str, body: Value, token: &'static str) -> Response {
        self.call(Method::POST, path, Some(body), Cred::Bearer(token)).await
    }

    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap().unwrap();
        }
    }
}

pub fn json_of(r: &Response) -> Value {
    r.json().unwrap()
}

pub fn text(r: &Response) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

pub fn error_of(r: &Response) -> String {
    // v1's `{"error": text}`, or the v2 envelope's message on `/api/v2` routes.
    let body = json_of(r);
    body["error"]
        .as_str()
        .or_else(|| body["error"]["message"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The project policy the facade tests share.
pub fn demo_project() -> EntityDoc {
    setting(
        "managed_projects",
        json!({"demo": {"managed": true, "name": "Demo", "github_repo": "acme/demo", "max_attempts": 2,
                        "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex",
                        "authorization": "Local test fixture only"}}),
    )
}

/// A running step held by `worker` with `token`, and its lease row, valid for 90 s after the support clock.
pub fn running_step(id: &str, worker: &str, token: &str) -> (EntityDoc, kordlet_types::LeaseState) {
    let until = (NOW_S + 90) * TsUs::SECOND;
    let hash = kordlet_types::sha256(token.as_bytes());
    let step = doc::<kordlet_domain::entities::step::Step>(json!({
        "id": id, "run_id": "run-1", "project": "demo", "stage": "implement", "status": "running", "attempt": 1,
        "max_attempts": 2, "worker_id": worker, "lease_token": null, "lease_token_sha256": hex::encode(hash),
        "lease_until": (NOW_S + 90) as f64, "started_at": "2027-01-15T07:59:30+00:00", "depends_on": [],
        "result": {}, "harness": "codex"}));
    let lease = kordlet_types::LeaseState {
        step: id.to_string(),
        attempt: 1,
        token_hash: hash.to_vec(),
        lease_until_us: u64::try_from(until).unwrap_or(0),
        last_beat_us: u64::try_from(NOW_S * TsUs::SECOND).unwrap_or(0),
    };
    (step, lease)
}
