//! P5-04: a production step on a worker's brokered `api-loop` harness, end to end through the real controller, its
//! API, its custody sessions and an in-process custody process (`fx`), against the fake model endpoint. The worker's
//! enrollment names the controller's custody provider and no key; it claims a plan step and runs the session with its
//! turns relayed up the link to the controller's model-turn route, bound to the step's attempt and lease token. The
//! controller opens the attempt's custody session with the provider's production terms (the lowest cap left), seals
//! the key from its custody store to `fx`, and relays each turn; `fx` attaches the key and calls the endpoint. The
//! key never reaches the worker or the journal; the spend is journaled on the step and the account's ledger moves; once
//! the step completes the session is ended and settled. A turn naming a provider without production terms, or any
//! turn once custody is not isolated, is refused with the owner's action, and nothing reaches the endpoint. No real
//! provider is called.

#![cfg(unix)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
use kordlet_api::state::{ApiConfig, AppState, ModelTurns, Services};
use kordlet_domain::View as _;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_exec::contract::{Close, Executor, SessionSpec};
use kordlet_exec::events::ExecEvent;
use kordlet_net::NetPolicy;
use kordlet_secrets::Secret;
use kordlet_secrets::SecretStore as _;
use kordlet_types::Clock as _;
use kordlet_worker::execute::agent::{BrokerLink, SystemDrivers};
use kordlet_worker::execute::modes::SessionSandbox;
use kordlet_worker::link::{HttpLink, LinkTransport};
use serde_json::{Value, json};

const TOKEN: &str = "worker-1-token-of-the-brokered-test-0123456789";
const KEY: &str = "sk-brokered-canary-0123456789abcdef";

fn short_dir() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("kbp").tempdir_in("/tmp").unwrap()
}

fn doc<T: V1Entity>(value: Value) -> kordlet_types::EntityDoc {
    let entity = T::from_v1(&value).unwrap();
    let id = entity.doc_id().unwrap();
    entity.to_doc(&id, 1)
}

/// An OpenAI-wire answer calling `name` with `args`.
fn call(name: &str, args: Value) -> Value {
    json!({"status": 200, "body": {"choices": [{"finish_reason": "tool_calls", "message": {"content": null,
        "tool_calls": [{"id": "c1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 100}}})
}

/// The custody process of this test: `fx`'s control service for this process as the controller, sending provider `p`
/// (slot `metered/p`) to `url`; answers its socket and the public key the controller seals leases to.
fn fx(
    root: &std::path::Path,
    url: &str,
) -> (
    std::path::PathBuf,
    kordlet_secrets::seal::SealKey,
    kordlet_net::ipc::Stopper,
) {
    let root_s = root.display().to_string();
    let permit = kordlet_secrets::sign::Signer::from_seed(&[3; 32]).public_key().to_hex();
    let text = format!(
        "intent_dir = \"{root_s}/intents\"\nreceipts_dir = \"{root_s}/receipts\"\npermit_key = \"{permit}\"\n\
         epoch = 1\n[custody]\nsocket = \"{root_s}/run/fx.sock\"\nspent_dir = \"{root_s}/spent\"\n\
         store_dir = \"{root_s}/store\"\nkey_slot = \"fx/lease-seal\"\n[custody.providers.p]\nslot = \"metered/p\"\n\
         preset = \"openai-compatible\"\nendpoint = \"{url}\"\nmodel = \"small\"\ncost_basis = \"metered\"\n\
         roles_allowed = [\"architect\"]\ntimeout_s = 20\nmax_tokens = 512\nloopback_unauthenticated = true\n"
    );
    let custody = kordlet_worker::fx::parse_config(&text).unwrap().custody.unwrap();
    let grant = kordlet_testkit::sut::test_grant();
    let me = kordlet_proc::tree::current().unwrap();
    let (control, seal_key) = kordlet_worker::fx::custody_control(&grant, &custody, 1, me).unwrap();
    kordlet_proc::private_dir(custody.socket.parent().unwrap()).unwrap();
    let endpoint = kordlet_net::ipc::Endpoint::Unix(custody.socket.clone());
    let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
    let stopper = listener.stopper();
    let control = Arc::new(control);
    std::thread::spawn(move || kordlet_worker::fx::serve_control(listener, control));
    (custody.socket, seal_key, stopper)
}

/// The production terms of provider `p`: account `metered-p`, $1 a step, $25 a card run.
fn production() -> kordlet_controller::fx_sessions::ProductionTerms {
    kordlet_controller::fx_sessions::ProductionTerms {
        account: "metered-p".into(),
        step_cap_usd: 1.0,
        card_cap_usd: 25.0,
        day_cap_usd: None,
        month_cap_usd: None,
        max_turns: 10,
    }
}

/// Runs a plan session on `exec` in `ws` to its terminal event.
fn run_session(rt: &tokio::runtime::Runtime, exec: &mut dyn Executor, ws: &std::path::Path) -> Vec<ExecEvent> {
    rt.block_on(async {
        let mut stream = exec.events();
        let mut spec = SessionSpec::new("plan", ws, "What does this project do?");
        spec.sandbox = kordlet_exec::contract::SandboxMode::ReadOnly;
        exec.start(&kordlet_testkit::sut::test_grant(), spec).await.unwrap();
        let mut out = Vec::new();
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(60), stream.recv()).await {
            let terminal = event.is_terminal();
            out.push(event);
            if terminal {
                break;
            }
        }
        exec.close(Close::Graceful).await;
        out
    })
}

#[test]
fn a_production_step_runs_on_a_brokered_api_loop_route_with_the_key_held_by_fx() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = short_dir();
    let forge = kordlet_testkit::fake_endpoint::ForgeServer::start(
        &dir.path().join("forge"),
        &json!({"script": [{"match": "POST /v1/chat/completions", "responses": [
            call("read", json!({"path": "README.md"})),
            call("finish", json!({"summary": "It is the demo project."})),
        ]}]}),
    )
    .unwrap();
    let (fx_socket, seal_key, fx_stop) = fx(&dir.path().join("fx"), &forge.url());

    // The controller's custody store holds the provider's key; its custody terms carry production turns.
    let store_dir = dir.path().join("custody");
    kordlet_secrets::file::FileStore::new(&store_dir)
        .write(
            &kordlet_testkit::sut::test_grant(),
            &"metered/p".parse().unwrap(),
            &Secret::from_string(KEY.into()),
        )
        .unwrap();
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        "p".to_string(),
        kordlet_controller::fx_sessions::ProviderTerms {
            slot: "metered/p".into(),
            price: kordlet_exec::broker::Price {
                usd_per_mtok_in: 1.0,
                usd_per_mtok_out: 2.0,
            },
            max_spend_cap_usd: 5.0,
            models: vec!["small".into()],
            production: Some(production()),
        },
    );
    providers.insert(
        "replays-only".to_string(),
        kordlet_controller::fx_sessions::ProviderTerms {
            slot: "metered/p".into(),
            price: kordlet_exec::broker::Price {
                usd_per_mtok_in: 1.0,
                usd_per_mtok_out: 2.0,
            },
            max_spend_cap_usd: 5.0,
            models: vec!["small".into()],
            production: None,
        },
    );

    // The controller, its journal seeded with a plan step on the api-loop harness, and its API.
    let data = tempfile::tempdir().unwrap();
    let clock: Arc<dyn kordlet_types::Clock> = Arc::new(kordlet_proc::clock::SystemClock);
    let mut opts = kordlet_journal::OpenOpts::new(clock.clone());
    opts.reserve_bytes = 4096;
    opts.indexes = kordlet_domain::indexes();
    let journal = kordlet_journal::Journal::open(data.path(), opts).unwrap();
    let seed = vec![
        kordlet_domain::entities::settings::Setting::new(
            "managed_projects",
            json!({"demo": {"managed": true, "name": "Demo", "max_attempts": 2, "allowed_harnesses": ["api-loop"],
                "planner_harness": "api-loop", "authorization": "Local test fixture only"}}),
        )
        .to_doc("managed_projects", 1),
        doc::<Run>(
            json!({"id": "run-1", "project": "demo", "status": "planning", "cycle": 0, "kind": "task",
            "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "describe the project"}),
        ),
        doc::<Step>(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan",
            "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {},
            "harness": "api-loop", "worker_id": null, "lease_token": null, "lease_until": null,
            "limits": {"timeout_s": 1800}}),
        ),
    ];
    for d in seed {
        rt.block_on(journal.writer().submit(move |tx| tx.put_entity(&d)))
            .unwrap();
    }
    let mut flags = kordlet_types::Flags::none();
    flags.set(kordlet_types::Flag::LinkV2, true);
    let config = kordlet_controller::Config {
        flags,
        domain: kordlet_domain::config::Config::from_v1(
            &json!({"projects": {"demo": {"allowed_harnesses": ["api-loop"], "max_attempts": 2}}}),
        ),
        custody: Some(kordlet_controller::fx_sessions::CustodyConfig {
            fx_socket: fx_socket.clone(),
            fx_seal_key: seal_key,
            store_dir,
            providers,
        }),
        ..kordlet_controller::Config::default()
    };
    let (base_url, handle) = {
        let _in = rt.enter();
        let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
        let settings = AuthSettings::new(&AuthConfig {
            rp_id: "example.com".into(),
            origin: "https://app.example.com".into(),
            ..AuthConfig::default()
        })
        .unwrap();
        let tokens = Tokens {
            admin: None,
            workers: vec![("worker-1".into(), Secret::from_string(TOKEN.into()))],
            brains: Vec::new(),
        };
        let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
        // The replay relay is not used by a production turn; only the in-flight bounds and the wait are.
        let turns = ModelTurns::new(
            Arc::new(|_: &kordlet_types::link::AttemptRef, _: u32, _: &Value, _: Duration| {
                Err("no replay runs here".to_string())
            }),
            Duration::from_secs(60),
        );
        let state = AppState {
            controller: handle.clone(),
            journal: journal.clone(),
            auth,
            cfg: Arc::new(ApiConfig::default()),
            v1_classify: None,
            services: Arc::new(Services {
                model_turns: Some(turns),
                ..Default::default()
            }),
        };
        let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::routes()]);
        let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
        let addr = public.local_addr().unwrap();
        let listeners = kordlet_api::server::Listeners { public, worker: None };
        rt.spawn(kordlet_api::server::serve(app, listeners, std::future::pending::<()>()));
        (format!("http://{addr}"), handle)
    };
    let isolated = |isolation| kordlet_secrets::custody::CustodyCheck {
        isolation,
        reason: None,
    };
    let record = |isolation| {
        kordlet_controller::release::record_custody(&journal, isolated(isolation), clock.now()).unwrap();
    };
    record(kordlet_secrets::custody::CustodyIsolation::Isolated);

    // The worker registers with the brokered api-loop harness and claims the plan step.
    let http: Arc<dyn LinkTransport> = Arc::new(
        HttpLink::new(
            kordlet_testkit::sut::test_grant(),
            &base_url,
            TOKEN.into(),
            true,
            None,
            rt.handle().clone(),
        )
        .unwrap(),
    );
    http.post(
        "/api/v1/workers/register",
        &json!({"id": "worker-1", "machine": "host-a", "harnesses": ["api-loop"], "projects": ["demo"],
            "capacity": 1, "version": "release-a"}),
    )
    .unwrap();
    let link = BrokerLink {
        transport: http.clone(),
        worker_id: "worker-1".into(),
    };
    let settings = json!({"preset": "openai-compatible", "custody_provider": "p", "model": "small",
        "roles_allowed": ["architect"], "timeout_s": 30});
    // Before a step is claimed the route is attested by the controller's readiness, with no turn.
    let drivers = SystemDrivers {
        helper: "/nonexistent/kordlet".into(),
        broker: Some(link.clone()),
    };
    let grant = kordlet_testkit::sut::test_grant();
    kordlet_worker::run_loop::driver_attest(&drivers, "api-loop", &settings, &grant).unwrap();
    let off = json!({"preset": "openai-compatible", "custody_provider": "replays-only", "model": "small",
        "roles_allowed": ["architect"]});
    assert_eq!(
        kordlet_worker::run_loop::driver_attest(&drivers, "api-loop", &off, &grant).unwrap_err(),
        "policy.scope_denied"
    );
    assert!(forge.requests().is_empty(), "an attestation calls no model");
    let claimed = http.post("/api/v1/workers/worker-1/claim", &json!({})).unwrap();
    let spec = claimed["job"].clone();
    assert_eq!(spec["id"], "job-1", "{claimed}");
    assert_eq!(spec["harness"], "api-loop", "{claimed}");
    let binding = kordlet_exec::registry::BrokerBinding {
        step_id: "job-1".into(),
        attempt: spec["attempt"].as_i64().unwrap(),
        lease_token: spec["lease_token"].as_str().unwrap().to_string(),
    };

    // The worker's driver factory builds the session's executor with the brokered relay, as a job's session gets it.
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("README.md"), "demo: a small example project\n").unwrap();
    let sandbox = SessionSandbox {
        layer: kordlet_proc::sandbox::profile::SandboxLayer::None,
        profile: None,
        env: kordlet_proc::EnvSpec::InheritStripped,
        label: "none:read_only".into(),
        mode: kordlet_exec::contract::SandboxMode::ReadOnly,
        app_root: None,
    };
    use kordlet_worker::execute::agent::DriverFactory as _;
    let mut config = kordlet_worker::execute::agent::executor_config("api-loop", &settings).unwrap();
    config.broker = Some(binding.clone());
    let mut exec = drivers.driver("api-loop", config.clone(), &sandbox).unwrap();
    let events = run_session(&rt, exec.as_mut(), &ws);
    let Some(ExecEvent::Result(result)) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!(result.text, "It is the demo project.");
    let requests = forge.requests();
    assert_eq!(requests.len(), 2, "both turns reached the endpoint through fx");
    assert!(requests.iter().all(|r| r.body["model"] == "small"));
    assert!(!format!("{events:?}").contains(KEY), "no key in what the worker saw");

    // The attempt's spend is journaled on the step with its account, at its whole cap while open.
    let step = handle.live().step("job-1").unwrap().to_v1();
    let spend = &step[kordlet_domain::command::system::CUSTODY_SPEND_FIELD][binding.attempt.to_string()];
    assert_eq!(
        (
            spend["kind"].clone(),
            spend["account"].clone(),
            spend["provider"].clone()
        ),
        (json!("production"), json!("metered-p"), json!("p")),
        "{step}"
    );
    assert_eq!(spend["open_cap_usd"], 1.0, "the step's cap, the lowest left");
    let now = kordlet_types::TsUs(clock.now().0);
    let ledger = kordlet_domain::command::system::account_spend(&*handle.live(), "metered-p", now);
    assert_eq!(ledger.day_usd, 1.0, "the account counts the open session's cap");

    // A turn through a provider without production terms is refused with the owner's action, before fx.
    let turn = |provider: &str| {
        http.post(
            "/api/v2/workers/worker-1/attempts/job-1/model-turn",
            &json!({"attempt": binding.attempt, "lease_token": binding.lease_token, "provider": provider,
                "body": {"model": "small", "messages": []}}),
        )
        .unwrap()
    };
    let refused = turn("replays-only");
    assert_eq!(refused["ok"], false);
    assert!(refused["error"].as_str().unwrap().contains("Owner action"), "{refused}");

    // The step completes: the sweep ends its custody session and settles it at what fx counted; the account's ledger
    // moves to the settled cost.
    http.post(
        "/api/v1/workers/worker-1/complete",
        &json!({"job_id": "job-1", "lease_token": binding.lease_token, "result": {"ok": true,
            "summary": "It is the demo project."}}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let settled = loop {
        let step = handle.live().step("job-1").unwrap().to_v1();
        let spend = step[kordlet_domain::command::system::CUSTODY_SPEND_FIELD][binding.attempt.to_string()].clone();
        if spend["open_cap_usd"].is_null() {
            break spend;
        }
        assert!(Instant::now() < deadline, "the session was not settled: {spend}");
        std::thread::sleep(Duration::from_millis(100));
    };
    // Two turns of 1,000 tokens in and 100 out at $1 and $2 per million: $0.0024.
    let cost = settled["spent_usd"].as_f64().unwrap();
    assert!((cost - 0.0024).abs() < 1e-9, "{settled}");
    assert_eq!(settled["requests"], 2);
    let ledger = kordlet_domain::command::system::account_spend(&*handle.live(), "metered-p", now);
    assert!((ledger.day_usd - 0.0024).abs() < 1e-9, "{ledger:?}");

    // On shared custody no production turn is brokered, with the owner's action; nothing more reaches the endpoint.
    record(kordlet_secrets::custody::CustodyIsolation::SharedUser);
    assert_eq!(
        kordlet_worker::run_loop::driver_attest(&drivers, "api-loop", &settings, &grant).unwrap_err(),
        "policy.scope_denied"
    );
    assert_eq!(forge.requests().len(), 2);
    let journal_text = format!("{:?}", handle.live().step("job-1").unwrap().to_v1());
    assert!(!journal_text.contains(KEY), "no key in the journal");
    fx_stop.stop();
    rt.block_on(handle.shutdown());
}

/// The journal of `data`, opened (again) as the controller opens it.
fn open_journal(data: &std::path::Path, clock: Arc<dyn kordlet_types::Clock>) -> kordlet_journal::Journal {
    let mut opts = kordlet_journal::OpenOpts::new(clock);
    opts.reserve_bytes = 4096;
    opts.indexes = kordlet_domain::indexes();
    kordlet_journal::Journal::open(data, opts).unwrap()
}

/// A controller on `journal` with provider `p`'s production terms (an attempt may spend $1, a step $5) through the
/// custody process at `fx_socket`, and its API: the controller's handle and the API's base URL.
fn start_controller(
    rt: &tokio::runtime::Runtime,
    journal: &kordlet_journal::Journal,
    clock: &Arc<dyn kordlet_types::Clock>,
    fx_socket: &std::path::Path,
    seal_key: kordlet_secrets::seal::SealKey,
    store_dir: &std::path::Path,
) -> (kordlet_controller::Handle, String) {
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        "p".to_string(),
        kordlet_controller::fx_sessions::ProviderTerms {
            slot: "metered/p".into(),
            price: kordlet_exec::broker::Price {
                usd_per_mtok_in: 1.0,
                usd_per_mtok_out: 2.0,
            },
            max_spend_cap_usd: 1.0,
            models: vec!["small".into()],
            production: Some(kordlet_controller::fx_sessions::ProductionTerms {
                step_cap_usd: 5.0,
                ..production()
            }),
        },
    );
    let mut flags = kordlet_types::Flags::none();
    flags.set(kordlet_types::Flag::LinkV2, true);
    let config = kordlet_controller::Config {
        flags,
        domain: kordlet_domain::config::Config::from_v1(
            &json!({"projects": {"demo": {"allowed_harnesses": ["api-loop"], "max_attempts": 2}}}),
        ),
        custody: Some(kordlet_controller::fx_sessions::CustodyConfig {
            fx_socket: fx_socket.to_path_buf(),
            fx_seal_key: seal_key,
            store_dir: store_dir.to_path_buf(),
            providers,
        }),
        ..kordlet_controller::Config::default()
    };
    let _in = rt.enter();
    let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
    let settings = AuthSettings::new(&AuthConfig {
        rp_id: "example.com".into(),
        origin: "https://app.example.com".into(),
        ..AuthConfig::default()
    })
    .unwrap();
    let tokens = Tokens {
        admin: None,
        workers: vec![("worker-1".into(), Secret::from_string(TOKEN.into()))],
        brains: Vec::new(),
    };
    let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
    let turns = ModelTurns::new(
        Arc::new(|_: &kordlet_types::link::AttemptRef, _: u32, _: &Value, _: Duration| {
            Err("no replay runs here".to_string())
        }),
        Duration::from_secs(60),
    );
    let state = AppState {
        controller: handle.clone(),
        journal: journal.clone(),
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: None,
        services: Arc::new(Services {
            model_turns: Some(turns),
            ..Default::default()
        }),
    };
    let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::routes()]);
    let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
    let addr = public.local_addr().unwrap();
    let listeners = kordlet_api::server::Listeners { public, worker: None };
    rt.spawn(kordlet_api::server::serve(app, listeners, std::future::pending::<()>()));
    (handle, format!("http://{addr}"))
}

/// The worker's link to the controller's API at `base_url`.
fn worker_link(rt: &tokio::runtime::Runtime, base_url: &str) -> Arc<dyn LinkTransport> {
    Arc::new(
        HttpLink::new(
            kordlet_testkit::sut::test_grant(),
            base_url,
            TOKEN.into(),
            true,
            None,
            rt.handle().clone(),
        )
        .unwrap(),
    )
}

// BROKER-PROD-01: a controller restart in the middle of a production step neither fails the step nor charges it
// twice. While the in-process custody process keeps running (the same start), the restarted controller takes the
// attempt's open session back: the next turn is relayed on it with no new lease, although the first lease took the
// attempt's whole cap. When the custody process restarted too, the session it lost counts its whole cap against the
// step, and the next turn opens a new session with what the step has left instead of failing on the attempt's cap.
// Once the step completes, the session is settled at what fx counted.
#[test]
fn a_controller_restart_mid_step_keeps_the_brokered_session_or_reopens_one_with_the_steps_budget() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = short_dir();
    let answer = || {
        json!({"status": 200, "body": {"choices": [{"finish_reason": "stop", "message": {"content": "ok"}}],
            "usage": {"prompt_tokens": 1000, "completion_tokens": 100}}})
    };
    let forge = kordlet_testkit::fake_endpoint::ForgeServer::start(
        &dir.path().join("forge"),
        &json!({"script": [{"match": "POST /v1/chat/completions", "responses": [answer(), answer(), answer()]}]}),
    )
    .unwrap();
    let (fx_socket, seal_key, fx_stop) = fx(&dir.path().join("fx"), &forge.url());
    let store_dir = dir.path().join("custody");
    kordlet_secrets::file::FileStore::new(&store_dir)
        .write(
            &kordlet_testkit::sut::test_grant(),
            &"metered/p".parse().unwrap(),
            &Secret::from_string(KEY.into()),
        )
        .unwrap();
    let data = tempfile::tempdir().unwrap();
    let clock: Arc<dyn kordlet_types::Clock> = Arc::new(kordlet_proc::clock::SystemClock);
    let journal = open_journal(data.path(), clock.clone());
    let seed = vec![
        kordlet_domain::entities::settings::Setting::new(
            "managed_projects",
            json!({"demo": {"managed": true, "name": "Demo", "max_attempts": 2, "allowed_harnesses": ["api-loop"],
                "planner_harness": "api-loop", "authorization": "Local test fixture only"}}),
        )
        .to_doc("managed_projects", 1),
        doc::<Run>(
            json!({"id": "run-1", "project": "demo", "status": "planning", "cycle": 0, "kind": "task",
            "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "describe the project"}),
        ),
        doc::<Step>(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan",
            "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {},
            "harness": "api-loop", "worker_id": null, "lease_token": null, "lease_until": null,
            "limits": {"timeout_s": 1800}}),
        ),
    ];
    for d in seed {
        rt.block_on(journal.writer().submit(move |tx| tx.put_entity(&d)))
            .unwrap();
    }
    let (handle, base_url) = start_controller(&rt, &journal, &clock, &fx_socket, seal_key, &store_dir);
    kordlet_controller::release::record_custody(
        &journal,
        kordlet_secrets::custody::CustodyCheck {
            isolation: kordlet_secrets::custody::CustodyIsolation::Isolated,
            reason: None,
        },
        clock.now(),
    )
    .unwrap();
    let http = worker_link(&rt, &base_url);
    http.post(
        "/api/v1/workers/register",
        &json!({"id": "worker-1", "machine": "host-a", "harnesses": ["api-loop"], "projects": ["demo"],
            "capacity": 1, "version": "release-a"}),
    )
    .unwrap();
    let claimed = http.post("/api/v1/workers/worker-1/claim", &json!({})).unwrap();
    assert_eq!(claimed["job"]["id"], "job-1", "{claimed}");
    let attempt = claimed["job"]["attempt"].as_i64().unwrap();
    let token = claimed["job"]["lease_token"].as_str().unwrap().to_string();
    let turn = |http: &Arc<dyn LinkTransport>| {
        http.post(
            "/api/v2/workers/worker-1/attempts/job-1/model-turn",
            &json!({"attempt": attempt, "lease_token": token, "provider": "p",
                "body": {"model": "small", "messages": [{"role": "user", "content": "hi"}]}}),
        )
        .unwrap()
    };
    let record = |handle: &kordlet_controller::Handle| {
        handle.live().step("job-1").unwrap().to_v1()[kordlet_domain::command::system::CUSTODY_SPEND_FIELD]
            [attempt.to_string()]
        .clone()
    };
    let first = turn(&http);
    assert_eq!(first["ok"], true, "{first}");
    let opened = record(&handle);
    assert_eq!(
        (opened["open_cap_usd"].clone(), opened["sessions"].clone()),
        (json!(1.0), json!(1)),
        "the attempt's whole cap: {opened}"
    );

    // The controller restarts; the custody process keeps running: the session is taken back.
    rt.block_on(handle.shutdown());
    drop(journal);
    let journal = open_journal(data.path(), clock.clone());
    let (handle, base_url) = start_controller(&rt, &journal, &clock, &fx_socket, seal_key, &store_dir);
    let http = worker_link(&rt, &base_url);
    let second = turn(&http);
    assert_eq!(second["ok"], true, "the step goes on: {second}");
    let kept = record(&handle);
    assert_eq!(
        (
            kept["open_cap_usd"].clone(),
            kept["spent_usd"].clone(),
            kept["sessions"].clone(),
            kept["turns"].clone()
        ),
        (json!(1.0), json!(0.0), json!(1), json!(2)),
        "no second lease: {kept}"
    );

    // The controller restarts with a new custody process (its child restarted with it): the lost session counts its
    // whole cap, and the next turn opens a new one with what the step has left.
    rt.block_on(handle.shutdown());
    drop(journal);
    fx_stop.stop();
    let (fx_socket, seal_key, fx_stop) = fx(&dir.path().join("fx-2"), &forge.url());
    let journal = open_journal(data.path(), clock.clone());
    let (handle, base_url) = start_controller(&rt, &journal, &clock, &fx_socket, seal_key, &store_dir);
    let http = worker_link(&rt, &base_url);
    let third = turn(&http);
    assert_eq!(third["ok"], true, "the step still has budget: {third}");
    let reopened = record(&handle);
    assert_eq!(
        (
            reopened["spent_usd"].clone(),
            reopened["lost_usd"].clone(),
            reopened["capped"].clone(),
            reopened["open_cap_usd"].clone(),
            reopened["sessions"].clone()
        ),
        (json!(1.0), json!(1.0), json!(true), json!(1.0), json!(2)),
        "{reopened}"
    );
    assert_eq!(forge.requests().len(), 3, "every turn reached the endpoint once");

    // The step completes: the open session is settled at what fx counted, on top of the lost one.
    http.post(
        "/api/v1/workers/worker-1/complete",
        &json!({"job_id": "job-1", "lease_token": token, "result": {"ok": true, "summary": "done"}}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let settled = loop {
        let spend = record(&handle);
        if spend["open_cap_usd"].is_null() {
            break spend;
        }
        assert!(Instant::now() < deadline, "the session was not settled: {spend}");
        std::thread::sleep(Duration::from_millis(100));
    };
    // One turn of 1,000 tokens in and 100 out at $1 and $2 per million on the new session: $0.0012.
    let cost = settled["spent_usd"].as_f64().unwrap();
    assert!((cost - 1.0012).abs() < 1e-9, "{settled}");
    fx_stop.stop();
    rt.block_on(handle.shutdown());
}
