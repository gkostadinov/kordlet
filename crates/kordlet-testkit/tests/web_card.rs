//! P10-03: the card page in a real browser (Playwright, at the version in `web/package-lock.json`) against a Rust
//! controller served on loopback: a running card's transcript, its changes and time, steering with its delivery, the
//! command palette, a landing train and the quota. The spec is `web/tests/card.spec.js`.
//!
//! The test needs `npm --prefix web ci` and Playwright's Chromium (`npx --prefix web playwright install chromium`);
//! without them it says so and passes, so a machine without Node still runs the rest of the suite.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
use kordlet_api::server::{Listeners, app, serve};
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_journal::db::Pragmas;
use kordlet_journal::transcript::TranscriptStore;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_secrets::Secret;
use kordlet_types::{Clock, FailureCode, GateResult, TsUs, rfc3339};
use serde_json::{Value, json};

const ADMIN: &str = "admin-token-for-web-tests-0123456789abcdef";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn put<T: V1Entity>(journal: &Journal, entity: &T) {
    let id = entity.doc_id().expect("an id");
    let doc = entity.to_doc(&id, 1);
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&doc))
        .wait()
        .expect("stored");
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
async fn the_card_page_runs_in_a_browser_against_a_rust_controller() {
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
    let iso = |back_s: i64| rfc3339(TsUs(now.0 - back_s * TsUs::SECOND));
    put(
        &journal,
        &Card::from_v1(&json!({"id": "card-live", "project": "demo", "title": "Add CSV export",
            "lane": "implement", "run_id": "run-live", "revision": 1, "run_history": [],
            "created_at": iso(3600), "updated_at": iso(600)}))
        .unwrap(),
    );
    put(
        &journal,
        &Run::from_v1(&json!({"id": "run-live", "project": "demo", "idea": "Add CSV export",
            "status": "running", "card_id": "card-live", "cycle": 1, "created_at": iso(3600),
            "updated_at": iso(600), "summary": ""}))
        .unwrap(),
    );
    put(
        &journal,
        &Step::from_v1(&json!({"id": "job-live", "run_id": "run-live", "project": "demo",
            "stage": "implement", "title": "Do it", "harness": "claude", "status": "running",
            "worker_id": "worker-1", "attempt": 1, "max_attempts": 2, "cycle": 1,
            // The browser exercises a running step; without a deadline the controller's next tick recovers it as
            // expired work. Keep the fixture leased for twice the browser test's 60-second timeout.
            "lease_until": (now.0 / TsUs::SECOND) + 120,
            "started_at": iso(500), "created_at": iso(3000)}))
        .unwrap(),
    );
    let at = |back_s: i64| ((now.0 / TsUs::SECOND) - back_s) as f64;
    let transcripts = TranscriptStore::open(dir.path(), Pragmas::transcript()).unwrap();
    transcripts
        .upsert(
            "job-live",
            "run-live",
            vec![
                json!({"id": "s1", "kind": "system", "ts": at(400), "text": "Session started"}),
                json!({"id": "t1", "kind": "tool", "ts": at(390), "status": "ok", "output": "3 passed",
                    "tool": {"name": "Bash", "title": "npm test", "input": "{\"command\": \"npm test\"}"}}),
                json!({"id": "e1", "kind": "tool", "ts": at(380), "status": "ok",
                    "files": [{"path": "src/export.rs", "change": "update"}],
                    "tool": {"name": "Edit", "title": "src/export.rs", "input": serde_json::to_string(
                        &json!({"file_path": "src/export.rs", "old_string": "writes CSV", "new_string": "writes JSON"})).unwrap()}}),
                json!({"id": "m1", "kind": "message", "ts": at(370), "text": "All green."}),
            ],
        )
        .unwrap();
    drop(transcripts);
    let mut config = kordlet_controller::Config::default();
    config.domain.projects.insert(
        "demo".into(),
        json!({"authorization": "Browser test project", "allowed_harnesses": ["claude", "codex", "omp"]}),
    );
    let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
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
        services: Default::default(),
    };
    let router = app(state, vec![kordlet_compat_v1::routes()]);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(router, Listeners { public, worker: None }, async move {
        let _ = stopped.await;
    }));
    let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
    let output = tokio::process::Command::new(npx)
        .args(["playwright", "test", "tests/card.spec.js"])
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
