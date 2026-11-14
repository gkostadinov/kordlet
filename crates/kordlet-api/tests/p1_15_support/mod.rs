//! Shared rig of the P1-15 tests: a journal in a temporary directory, a manual clock and an authenticator.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, BrainToken, Tokens};
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_secrets::Secret;
use kordlet_types::{Clock, TsUs};

pub const RP_ID: &str = "localhost";
pub const ORIGIN: &str = "http://localhost:8788";
pub const ADMIN: &str = "admin-token-for-api-tests-0123456789abcdef";
pub const WORKER: &str = "worker-token-for-api-tests-0123456789abcdef";
pub const BRAIN: &str = "brain-token-for-api-tests-0123456789abcdef";

/// A clock that moves only when told to. Wall and monotonic time advance together.
pub struct ManualClock {
    now_us: AtomicI64,
}

impl ManualClock {
    pub fn new() -> Arc<ManualClock> {
        Arc::new(ManualClock {
            now_us: AtomicI64::new(1_800_000_000 * TsUs::SECOND),
        })
    }

    pub fn advance_secs(&self, secs: i64) {
        self.now_us.fetch_add(secs * TsUs::SECOND, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TsUs {
        TsUs(self.now_us.load(Ordering::SeqCst))
    }
    fn monotonic_us(&self) -> u64 {
        u64::try_from(self.now_us.load(Ordering::SeqCst)).unwrap_or(0)
    }
    fn continuous_us(&self) -> u64 {
        self.monotonic_us()
    }
}

pub struct Rig {
    pub dir: tempfile::TempDir,
    pub journal: Journal,
    pub clock: Arc<ManualClock>,
    pub auth: Auth,
    /// The controller behind [`Rig::state`], started on first use on a journal of its own, so its events never
    /// mix with the ones the authentication tests count.
    controller: std::sync::OnceLock<(tempfile::TempDir, kordlet_controller::Handle)>,
}

pub fn open_journal(dir: &std::path::Path, clock: Arc<ManualClock>) -> Journal {
    let mut opts = OpenOpts::new(clock);
    opts.reserve_bytes = 4096;
    // The controller's periodic commands read the domain's indexes; a tick that fires during a slow test needs them.
    opts.indexes = kordlet_domain::indexes();
    Journal::open(dir, opts).expect("journal opens")
}

pub fn tokens() -> Tokens {
    Tokens {
        admin: Some(Secret::from_string(ADMIN.into())),
        workers: vec![("worker-1".into(), Secret::from_string(WORKER.into()))],
        brains: vec![BrainToken {
            name: "planner".into(),
            token: Secret::from_string(BRAIN.into()),
            scopes: vec!["runs:read".into()],
            projects: vec!["demo".into()],
        }],
    }
}

pub fn settings(rp_id: &str, origin: &str) -> AuthSettings {
    AuthSettings::new(&AuthConfig {
        rp_id: rp_id.into(),
        origin: origin.into(),
        ..AuthConfig::default()
    })
    .expect("valid settings")
}

pub fn auth_for(journal: &Journal, clock: &Arc<ManualClock>, settings: AuthSettings) -> Auth {
    Auth::new(
        journal.clone(),
        clock.clone(),
        settings,
        tokens(),
        vec!["127.0.0.1".parse().unwrap()],
    )
}

pub fn rig_with(settings: AuthSettings) -> Rig {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    let auth = auth_for(&journal, &clock, settings);
    Rig {
        dir,
        journal,
        clock,
        auth,
        controller: std::sync::OnceLock::new(),
    }
}

pub fn rig() -> Rig {
    rig_with(settings(RP_ID, ORIGIN))
}

impl Rig {
    /// The application state. Call it inside a tokio runtime: the first call starts the controller.
    pub fn state(&self) -> AppState {
        let (_, controller) = self.controller.get_or_init(|| {
            let dir = tempfile::tempdir().expect("temp dir");
            let journal = open_journal(dir.path(), self.clock.clone());
            let handle = kordlet_testkit::sut::start_controller(journal, self.clock.clone());
            (dir, handle)
        });
        AppState {
            controller: controller.clone(),
            journal: self.journal.clone(),
            auth: self.auth.clone(),
            cfg: Arc::new(ApiConfig::default()),
            v1_classify: None,
            services: Default::default(),
        }
    }

    /// The raw stored authentication value under `key`.
    pub fn stored(&self, key: &'static str) -> Option<serde_json::Value> {
        self.journal
            .readers()
            .volatile(
                kordlet_api::auth::identity::KIND,
                kordlet_api::auth::identity::OWNER,
                key,
            )
            .expect("read")
    }

    /// Kinds of every journaled event, in order.
    pub fn event_kinds(&self) -> Vec<String> {
        self.journal
            .readers()
            .events_after(0, 10_000)
            .expect("events")
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    /// Stores a node document as the domain would.
    pub fn put_node(&self, id: &str, credential_hash: &str, revoked: bool) {
        let doc = kordlet_types::EntityDoc {
            kind: kordlet_domain::entities::node::KIND,
            id: id.to_string(),
            rev: 1,
            status: None,
            doc: serde_json::json!({"id": id, "machine": "host-a", "projects": ["demo"], "enabled": true,
                "revoked": revoked, "credential_hash": credential_hash}),
        };
        self.journal
            .writer()
            .submit(move |tx| tx.put_entity(&doc))
            .wait()
            .expect("node stored");
    }
}

pub fn cookie(token: &str) -> String {
    format!("kordlet_session={token}")
}
