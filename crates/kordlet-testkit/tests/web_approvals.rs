//! P10-04: approvals, memory and learning in a real browser (Playwright, at the version in `web/package-lock.json`)
//! against a Rust controller served on loopback: a tier 2 approval approved in place, a tier 3 one sent to its own
//! page and declined there, memory searched with its notes, the learning lists, a campaign's brief and a machine. The spec is
//! `web/tests/approvals.spec.js`.
//!
//! The test needs `npm --prefix web ci` and Playwright's Chromium (`npx --prefix web playwright install chromium`);
//! without them it says so and passes, so a machine without Node still runs the rest of the suite.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
use kordlet_api::server::{Listeners, app, serve};
use kordlet_api::state::{ApiConfig, AppState, MemoryStore, Services};
use kordlet_domain::command::approval::{Cmd, RequestArgs};
use kordlet_domain::tier::Tier;
use kordlet_domain::{Actor, Command, Submission};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_memory::acl::{Principal, Scope};
use kordlet_memory::evidence::EvidenceLink;
use kordlet_memory::facts::{FactCandidate, Memory, Trust};
use kordlet_secrets::Secret;
use kordlet_types::{Clock, FailureCode, GateResult};
use serde_json::{Value, json};

const ADMIN: &str = "admin-token-for-web-tests-0123456789abcdef";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Whether Playwright's Chromium is installed where `npx playwright test` looks for it: `PLAYWRIGHT_BROWSERS_PATH`,
/// else the per-user cache of each OS. The npm package alone is not enough to run the browser tests.
fn playwright_chromium_installed() -> bool {
    let root = match std::env::var_os("PLAYWRIGHT_BROWSERS_PATH") {
        Some(p) if !p.is_empty() && p != "0" => PathBuf::from(p),
        _ => {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            if cfg!(target_os = "macos") {
                home.join("Library/Caches/ms-playwright")
            } else if cfg!(windows) {
                std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join("ms-playwright")
            } else {
                home.join(".cache/ms-playwright")
            }
        }
    };
    std::fs::read_dir(root).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("chromium"))
    })
}

fn classify(_result: &Value, _stage: &str) -> (Option<FailureCode>, Option<GateResult>) {
    (None, None)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approvals_memory_and_learning_run_in_a_browser_against_a_rust_controller() {
    let web = repo_root().join("web");
    if !web.join("node_modules/@playwright/test").is_dir() || !playwright_chromium_installed() {
        eprintln!("skipped: run `npm --prefix web ci` and `npx --prefix web playwright install chromium` first");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(kordlet_proc::clock::SystemClock);
    let mut opts = OpenOpts::new(clock.clone());
    opts.indexes = kordlet_domain::indexes();
    let journal = Journal::open(dir.path(), opts).unwrap();
    let now = clock.now();
    let worker = kordlet_domain::entities::worker::Worker::from_v1(&json!({"id": "mac-worker", "machine": "MacBook",
        "harnesses": ["claude", "codex"], "projects": ["demo"], "capacity": 2, "version": "0.2.0"}))
    .unwrap();
    let worker_doc = kordlet_domain::entities::run::V1Entity::to_doc(&worker, "mac-worker", 1);
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&worker_doc))
        .wait()
        .unwrap();
    let mut config = kordlet_controller::Config::default();
    config.domain.projects.insert(
        "demo".into(),
        json!({"authorization": "Browser test project", "allowed_harnesses": ["claude", "codex"]}),
    );
    let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
    for (kind, tier, subject, preview, target, radius) in [
        (
            "deploy.run",
            Tier::T2,
            "Deploy demo to staging",
            "+ image: demo:2\n- image: demo:1",
            "staging/demo",
            "env",
        ),
        (
            "host.command",
            Tier::T3,
            "Restart the host's container service",
            "systemctl restart docker",
            "host:vm-1",
            "host",
        ),
    ] {
        let request = RequestArgs {
            kind: kind.into(),
            tier,
            subject: subject.into(),
            payload: json!({"effect_type": kind, "targets": [target], "params": {"preview": preview}}),
            preview: preview.into(),
            targets: vec![target.into()],
            blast_radius: radius.into(),
            requested_by: "card-1".into(),
            ttl_s: 3600,
        };
        handle
            .submit(Submission::new(
                Command::Approval(Cmd::Request(Box::new(request))),
                Actor::new("system"),
            ))
            .await
            .expect("the approval is requested");
    }
    handle
        .submit(Submission::new(
            Command::Campaign(kordlet_domain::campaign::Cmd::Create {
                id: "faster-tests".into(),
                objective: "Halve the test suite's wall-clock".into(),
                predicate: "suite_seconds < 300".into(),
                invariants: vec!["No test is skipped to get there".into()],
            }),
            Actor::new("owner"),
        ))
        .await
        .expect("the campaign is created");
    let memory = Memory::new(kordlet_memory::schema::open(&dir.path().join("memory.db")).unwrap());
    let statement = "the exporter of demo writes CSV files";
    let bytes = statement.as_bytes().to_vec();
    let link = EvidenceLink {
        locator: "file:demo.md@abc".into(),
        sha256: kordlet_types::hash::sha256_hex(&bytes),
    };
    let fact = FactCandidate {
        scope: Scope::Project("demo".into()),
        subject: "exporter".into(),
        statement: statement.into(),
        trust: Trust::Verified,
        sensitivity: "normal".into(),
        world_from: None,
    };
    memory
        .assert(&fact, &[link], &|_| Some(bytes.clone()), now.0 - 10)
        .unwrap();
    memory
        .note(
            &Principal::Owner,
            &Scope::Project("demo".into()),
            "exporter",
            "it also writes JSON now",
            "participant:p1",
            now.0,
        )
        .unwrap();
    let public =
        kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), kordlet_net::NetPolicy::new()).unwrap();
    let port = public.local_addr().unwrap().port();
    let origin = format!("http://localhost:{port}");
    let settings = AuthSettings::new(&AuthConfig {
        rp_id: "localhost".into(),
        origin: origin.clone(),
        ..AuthConfig::default()
    })
    .unwrap();
    let tokens = Tokens {
        admin: Some(Secret::from_string(ADMIN.into())),
        workers: Vec::new(),
        brains: Vec::new(),
    };
    let auth = Auth::new(
        journal.clone(),
        clock.clone(),
        settings,
        tokens,
        vec!["127.0.0.1".parse().unwrap()],
    );
    let session = auth.open_session("browser-test-passkey").await.unwrap();
    let state = AppState {
        controller: handle,
        journal,
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: Some(classify as kordlet_api::state::V1Classify),
        services: Arc::new(Services {
            memory: Some(MemoryStore::new(memory)),
            ..Default::default()
        }),
    };
    let router = app(state, vec![kordlet_compat_v1::routes()]);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(router, Listeners { public, worker: None }, async move {
        let _ = stopped.await;
    }));
    let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
    let output = tokio::process::Command::new(npx)
        .args(["playwright", "test", "tests/approvals.spec.js"])
        .current_dir(&web)
        .env("KORDLET_BASE_URL", &origin)
        .env("KORDLET_SESSION", &session)
        .output()
        .await
        .expect("npx runs");
    let _ = stop.send(());
    let _ = server.await;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "the browser run failed:\n{text}");
}
