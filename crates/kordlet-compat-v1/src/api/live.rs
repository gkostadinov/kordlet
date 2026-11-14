//! `GET /api/v1/live` (`swarmhub/server.py:198-221`, `swarmhub/live.py:live`) and what the live-feed routes share:
//! the caller checks, the query parsing, and [`Snapshot`], the [`LiveSource`] over the controller's derived state
//! and the transcript database.
//!
//! The live routes are for the owner: a worker is refused with 403 `Live agent feeds require owner access`, and a
//! brain credential sees only what its `runs:read` scope and its projects allow (the active and recent jobs are
//! filtered by project; the worker list is not, as in v1). Reads never wait for the writer: they read `LiveState`,
//! the journal's read pool and the transcript pool on a blocking thread.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use kordlet_api::auth::identity::{Auth, Identity, Role};
use kordlet_api::errors::{ApiError, json_reply};
use kordlet_api::state::AppState;
use kordlet_controller::LiveState;
use kordlet_controller::startup::Config as ControllerConfig;
use kordlet_controller::writer_loop::SubmitError;
use kordlet_domain::View;
use kordlet_domain::entities::{card, node, run, step, worker};
use kordlet_journal::JournalError;
use kordlet_types::{Clock, IndexArg};
use serde_json::{Value, json};

use crate::api::transcript::Transcripts;
use crate::render::live::{self as render, Counts, LiveSource, ViewCache};

/// v1's refusal of every credential that is not the owner's or a brain's.
pub const OWNER_ONLY: &str = "Live agent feeds require owner access";

/// `if role not in {"admin", "brain"}: raise PermissionError("Live agent feeds require owner access")`.
pub fn owner_or_brain(identity: &Identity) -> Result<(), ApiError> {
    match identity.role {
        Role::Admin | Role::Brain => Ok(()),
        Role::Worker => Err(ApiError::Forbidden(OWNER_ONLY.to_string())),
    }
}

/// The owner only (the stream: a brain credential is refused too).
pub fn owner_only(identity: &Identity) -> Result<(), ApiError> {
    match identity.role {
        Role::Admin => Ok(()),
        Role::Brain | Role::Worker => Err(ApiError::Forbidden(OWNER_ONLY.to_string())),
    }
}

/// `_brain_scope(name, scope, project)`: the credential has the scope, and the project (when one is named) is one of
/// its own.
pub fn brain_scope(auth: &Auth, identity: &Identity, scope: &str, project: Option<&str>) -> Result<(), ApiError> {
    let denied = || ApiError::Forbidden("Authentication required".to_string());
    let name = identity.name.as_deref().ok_or_else(denied)?;
    let (scopes, projects) = auth.brain(name).ok_or_else(denied)?;
    if !scopes.iter().any(|s| s == scope) {
        return Err(ApiError::Forbidden(format!("Brain credential lacks scope: {scope}")));
    }
    if let Some(project) = project.filter(|p| !p.is_empty())
        && !projects.iter().any(|p| p == project)
    {
        return Err(ApiError::Forbidden(
            "Project is outside brain credential scope".to_string(),
        ));
    }
    Ok(())
}

/// The projects a brain credential may touch.
pub fn brain_projects(auth: &Auth, identity: &Identity) -> Vec<String> {
    identity
        .name
        .as_deref()
        .and_then(|name| auth.brain(name))
        .map(|(_, projects)| projects.to_vec())
        .unwrap_or_default()
}

/// What a writer failure answers. `Rejected` keeps v1's statuses; an internal failure is v1's 500; a full or low
/// disk is a 409 with the cause; a controller that is stopping, overloaded or without its clock asks to retry later.
pub fn submit_error(error: SubmitError) -> ApiError {
    match error {
        SubmitError::Rejected(rejection) => ApiError::from(rejection),
        SubmitError::Internal => ApiError::Internal,
        e @ (SubmitError::LowDisk { .. } | SubmitError::ReadOnly { .. }) => ApiError::Conflict(e.to_string()),
        e @ (SubmitError::Unavailable | SubmitError::ClockFailed | SubmitError::Overloaded { .. }) => {
            ApiError::RateLimited(e.to_string())
        }
    }
}

/// Runs blocking reads off the async threads. A failed read is v1's 500.
pub async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, JournalError> + Send + 'static,
) -> Result<T, ApiError> {
    match tokio::task::spawn_blocking(job).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "a live-feed read failed");
            Err(ApiError::Internal)
        }
        Err(_) => Err(ApiError::Internal),
    }
}

/// A parsed query string, like Python's `parse_qs`: values are percent-decoded, blank values are dropped, and a
/// name keeps its values in order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Query {
    values: HashMap<String, Vec<String>>,
}

fn decode(component: &str) -> String {
    let bytes = component.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if bytes
                .get(i + 1)
                .zip(bytes.get(i + 2))
                .is_some_and(|(a, b)| a.is_ascii_hexdigit() && b.is_ascii_hexdigit()) =>
            {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                i += 2;
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Python's `int(text)` for the digits and signs a client can reasonably send: optional blanks and sign, digits
/// with single underscores between them.
fn py_int(text: &str) -> Option<i128> {
    let t = text.trim();
    let (negative, digits) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let mut value: i128 = 0;
    for c in digits.chars().filter(|c| *c != '_') {
        let d = i128::from(c.to_digit(10)?);
        value = value.checked_mul(10)?.checked_add(d)?;
    }
    Some(if negative { -value } else { value })
}

impl Query {
    /// Parses a raw query string.
    pub fn parse(raw: Option<&str>) -> Query {
        let mut values: HashMap<String, Vec<String>> = HashMap::new();
        for pair in raw.unwrap_or("").split('&') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let (name, value) = (decode(name), decode(value));
            if !value.is_empty() {
                values.entry(name).or_default().push(value);
            }
        }
        Query { values }
    }

    /// Whether the name has a (non-blank) value.
    pub fn has(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    /// The first value of a name.
    pub fn first(&self, name: &str) -> Option<&str> {
        self.values.get(name).and_then(|v| v.first()).map(String::as_str)
    }

    /// `max(0, int(query.get(name, ["0"])[0]))`: 400 `<name> must be an integer` when the value is not one.
    pub fn number(&self, name: &str) -> Result<i64, ApiError> {
        let Some(text) = self.first(name) else {
            return Ok(0);
        };
        let value = py_int(text).ok_or_else(|| ApiError::BadRequest(format!("{name} must be an integer")))?;
        Ok(i64::try_from(value.max(0)).unwrap_or(i64::MAX))
    }
}

/// The renderers' view of the controller: the derived live state (entity documents in their v1 shape), the clock,
/// the controller's configuration and the transcript database.
#[derive(Clone)]
pub struct Snapshot {
    live: Arc<LiveState>,
    clock: Arc<dyn Clock>,
    config: Arc<ControllerConfig>,
    transcripts: Transcripts,
}

/// The snapshot of the controller behind a request.
pub fn snapshot(state: &AppState) -> Snapshot {
    // What a worker sent a moment ago is in the transcript before anything reads it (v1 wrote it in the same
    // transaction as the request).
    kordlet_controller::session_svc::flush(&state.controller);
    snapshot_with(state, Transcripts::open(state.controller.journal().dir()))
}

/// What the live feed says about a question (`answers::LIVE_STATUS_KEY`): whether it is a progress question and the
/// run's status text, the recent activity of the run's running steps and, for a workspace conversation, the
/// facts of its project. The decider has no transcript, so the route reads it and hands it over.
pub async fn live_slot(state: &AppState, run: Option<&Value>, project: &str, text: &str) -> Option<Value> {
    use crate::render::live::LiveSource;
    let (run, project, text) = (run.cloned(), project.to_string(), text.to_string());
    let snapshot = snapshot(state);
    blocking(move || {
        let progress = render::is_progress_question(&text);
        let status = match (&run, progress) {
            (Some(run), true) => Some(render::run_status_text(&snapshot, run)),
            _ => None,
        };
        let run_id = run
            .as_ref()
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut activity = serde_json::Map::new();
        for job in snapshot.jobs() {
            let running = job.get("status").and_then(Value::as_str) == Some("running");
            let answer = job.get("stage").and_then(Value::as_str) == Some("answer");
            if running && !answer && job.get("run_id").and_then(Value::as_str) == Some(run_id) {
                let id = job.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                activity.insert(id, json!(render::live_activity(&snapshot, &job, 8)));
            }
        }
        let workspace = run
            .as_ref()
            .is_none_or(|r| r.get("kind").and_then(Value::as_str) == Some("workspace"))
            .then(|| render::workspace_facts(&snapshot, &project, &snapshot.archived()));
        Ok(json!({"progress": progress, "text": status, "activity": activity, "workspace": workspace}))
    })
    .await
    .ok()
}

/// [`snapshot`] over a transcript reader the caller keeps, so a long-lived caller reuses its connections.
pub fn snapshot_with(state: &AppState, transcripts: Transcripts) -> Snapshot {
    Snapshot {
        live: state.controller.live(),
        clock: state.controller.journal().clock(),
        config: state.controller.config(),
        transcripts,
    }
}

impl Snapshot {
    /// The transcript reader.
    pub fn transcripts(&self) -> &Transcripts {
        &self.transcripts
    }

    /// One job document.
    pub fn job_doc(&self, id: &str) -> Option<Value> {
        self.job(id)
    }

    /// The tile of one job, counters included.
    pub fn view_of(&self, job: &Value) -> Value {
        render::job_view(self, job, &mut ViewCache::default(), true)
    }

    /// The projects the owner deleted.
    pub fn archived(&self) -> BTreeSet<String> {
        kordlet_domain::projects::archived_projects(&*self.live)
            .keys()
            .cloned()
            .collect()
    }

    /// The effective project ids.
    pub fn project_ids(&self) -> Vec<String> {
        kordlet_domain::config::effective_projects(&*self.live, &self.config.domain)
            .into_keys()
            .collect()
    }

    fn docs(&self, kind: &kordlet_types::EntityKind) -> Vec<Value> {
        self.live.docs_of(kind).into_iter().map(|d| d.doc).collect()
    }
}

impl LiveSource for Snapshot {
    fn now(&self) -> f64 {
        self.clock.now().0 as f64 / 1e6
    }

    fn jobs(&self) -> Vec<Value> {
        self.docs(&step::KIND)
    }

    fn jobs_of_run(&self, run_id: &str) -> Vec<Value> {
        self.live
            .query("step_run", &[IndexArg::from(run_id)])
            .into_iter()
            .map(|d| d.doc)
            .collect()
    }

    fn job(&self, id: &str) -> Option<Value> {
        self.live.doc(&step::KIND, id).map(|d| d.doc)
    }

    fn run(&self, id: &str) -> Option<Value> {
        self.live.doc(&run::KIND, id).map(|d| d.doc)
    }

    fn runs(&self) -> Vec<Value> {
        self.docs(&run::KIND)
    }

    fn card(&self, id: &str) -> Option<Value> {
        if id.is_empty() {
            return None;
        }
        self.live.doc(&card::KIND, id).map(|d| d.doc)
    }

    fn worker(&self, id: &str) -> Option<Value> {
        self.live.doc(&worker::KIND, id).map(|d| d.doc)
    }

    fn workers(&self) -> Vec<Value> {
        self.docs(&worker::KIND)
    }

    fn nodes(&self) -> Vec<Value> {
        self.docs(&node::KIND)
    }

    fn last_seen(&self, worker: &Value) -> f64 {
        let id = worker.get("id").and_then(Value::as_str).unwrap_or("");
        match self.live.worker_seen(id) {
            Some(at) => at.0 as f64 / 1e6,
            None => worker.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0),
        }
    }

    fn messages(&self, run_id: &str) -> Vec<Value> {
        self.live
            .query("message_run", &[IndexArg::from(run_id)])
            .into_iter()
            .map(|d| d.doc)
            .collect()
    }

    fn setting(&self, key: &str) -> Option<Value> {
        self.live.setting(key)
    }

    fn release(&self) -> Value {
        self.config.domain.get("release").cloned().unwrap_or(Value::Null)
    }

    fn fresh_seconds(&self) -> f64 {
        self.config.domain.fresh_seconds as f64
    }

    fn default_project(&self) -> Option<String> {
        let projects = self.project_ids();
        let preferred = self
            .config
            .domain
            .get("project_management")
            .and_then(|m| m.get("default_project"))
            .and_then(Value::as_str);
        match preferred {
            Some(p) if projects.iter().any(|id| id == p) => Some(p.to_string()),
            _ => projects.into_iter().next(),
        }
    }

    fn tail(&self, job_id: &str, limit: usize) -> Vec<Value> {
        self.transcripts.tail(job_id, limit).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the transcript tail could not be read");
            Vec::new()
        })
    }

    fn entries(&self, job_id: &str, limit: usize) -> Vec<Value> {
        self.transcripts
            .after_raw(0, Some(job_id), None, i64::try_from(limit).unwrap_or(i64::MAX))
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "the transcript could not be read");
                Vec::new()
            })
    }

    fn counts(&self, job_id: &str) -> Counts {
        self.transcripts.counts(job_id).unwrap_or_default()
    }
}

/// `GET /api/v1/live`.
async fn live_route(state: &AppState, identity: &Identity, request: Request) -> Result<Response, ApiError> {
    owner_or_brain(identity)?;
    let path = request.uri().path();
    if request.method() != Method::GET || path.trim_end_matches('/') != "/api/v1/live" {
        return Err(ApiError::UnknownRoute);
    }
    if identity.role == Role::Brain {
        brain_scope(&state.auth, identity, "runs:read", None)?;
    }
    let snapshot = snapshot(state);
    let mut payload = blocking(move || Ok(render::live(&snapshot))).await?;
    if identity.role == Role::Brain {
        filter_for_brain(&mut payload, &brain_projects(&state.auth, identity));
    }
    Ok(json_reply(StatusCode::OK, &payload))
}

/// Keeps the jobs of the brain's projects. The worker list itself is not filtered, as in v1.
pub fn filter_for_brain(payload: &mut Value, allowed: &[String]) {
    let keep = |job: &Value| {
        job.get("project")
            .and_then(Value::as_str)
            .is_some_and(|p| allowed.iter().any(|a| a == p))
    };
    for key in ["active", "recent"] {
        if let Some(Value::Array(jobs)) = payload.get_mut(key) {
            jobs.retain(keep);
        }
    }
    if let Some(Value::Array(workers)) = payload.get_mut("workers") {
        for worker in workers {
            if let Some(Value::Array(jobs)) = worker.get_mut("jobs") {
                jobs.retain(keep);
            }
        }
    }
}

async fn handle(State(state): State<AppState>, identity: Identity, request: Request) -> Response {
    match live_route(&state, &identity, request).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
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

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/live", any(handle))
        .route("/api/v1/live/", any(handle))
        .route("/api/v1/live/{*rest}", any(handle))
}

/// A running controller behind the real HTTP application, with a manual clock and a seeded journal: what the route
/// tests of the live feed share.
#[cfg(test)]
pub(crate) mod testing {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicI64, Ordering};

    use axum::http::Method;
    use kordlet_api::auth::identity::{AuthConfig, AuthSettings, BrainToken, Tokens};
    use kordlet_api::state::ApiConfig;
    use kordlet_journal::db::Pragmas;
    use kordlet_journal::transcript::TranscriptStore;
    use kordlet_journal::{Journal, OpenOpts};
    use kordlet_net::client::{Request, Response};
    use kordlet_net::{Client, NetPolicy};
    use kordlet_secrets::Secret;
    use kordlet_types::{EntityDoc, EntityKind, LeaseState, TsUs};
    use serde_json::json;

    use super::*;

    pub const ADMIN: &str = "admin-token-for-live-tests-0123456789abcdef";
    pub const WORKER: &str = "worker-token-for-live-tests-0123456789abcdef";
    /// A brain with `runs:read` and `runs:message` on `demo`.
    pub const BRAIN: &str = "brain-token-for-live-tests-0123456789abcdef";
    /// A brain with `runs:read` only, on `demo` and `other`.
    pub const READER: &str = "reader-token-for-live-tests-0123456789abcdef";
    /// A brain with no scopes.
    pub const MUTE: &str = "mute-token-for-live-tests-0123456789abcdef";
    /// 2027-01-15T08:00:00Z.
    pub const T0: i64 = 1_800_000_000;

    /// A clock the test moves by hand.
    pub struct ManualClock(AtomicI64);

    impl ManualClock {
        pub fn advance(&self, seconds: i64) {
            self.0.fetch_add(seconds * 1_000_000, Ordering::SeqCst);
        }
    }

    impl Clock for ManualClock {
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

    /// The v1 `isoformat()` text of `T0` plus an offset in seconds.
    pub fn iso(offset: i64) -> String {
        crate::import::events::python_isoformat(TsUs((T0 + offset) * 1_000_000))
    }

    fn doc(kind: EntityKind, id: &str, status: Option<&str>, doc: Value) -> EntityDoc {
        EntityDoc {
            kind,
            id: id.to_string(),
            rev: 1,
            status: status.map(str::to_string),
            doc,
        }
    }

    /// A job document (v1's `jobs.data`) with the given fields over the defaults of a demo implement job.
    pub fn job(id: &str, run_id: &str, status: &str, fields: Value) -> EntityDoc {
        let mut base = json!({"id": id, "run_id": run_id, "project": "demo", "stage": "implement", "status": status,
            "title": "Implement", "attempt": 1, "harness": "codex", "worker_id": "worker-1", "machine": "host-a",
            "depends_on": [], "result": {}, "steering": [], "started_at": iso(-120)});
        if let (Value::Object(b), Value::Object(f)) = (&mut base, fields) {
            b.extend(f);
        }
        doc(step::KIND, id, Some(status), base)
    }

    pub fn run_doc(id: &str, project: &str, status: &str, fields: Value) -> EntityDoc {
        let mut base = json!({"id": id, "project": project, "status": status, "cycle": 0, "idea": "Add CSV export\nKeep filters",
            "summary": "", "created_at": iso(-600), "updated_at": iso(-10)});
        if let (Value::Object(b), Value::Object(f)) = (&mut base, fields) {
            b.extend(f);
        }
        doc(run::KIND, id, Some(status), base)
    }

    pub fn worker_doc(id: &str, machine: &str, last_seen: i64) -> EntityDoc {
        doc(
            worker::KIND,
            id,
            None,
            json!({"id": id, "machine": machine, "harnesses": ["codex", "claude"], "projects": ["demo"], "capacity": 1,
                "interactive_lane": true, "last_seen": (T0 + last_seen) as f64, "version": "abc123"}),
        )
    }

    pub fn node_doc(id: &str, fields: Value) -> EntityDoc {
        let mut base = json!({"id": id});
        if let (Value::Object(b), Value::Object(f)) = (&mut base, fields) {
            b.extend(f);
        }
        doc(node::KIND, id, None, base)
    }

    pub fn card_doc(id: &str, title: &str) -> EntityDoc {
        doc(
            card::KIND,
            id,
            None,
            json!({"id": id, "project": "demo", "title": title}),
        )
    }

    pub fn setting_doc(key: &str, data: Value) -> EntityDoc {
        doc(
            kordlet_domain::entities::settings::KIND,
            key,
            None,
            json!({"key": key, "data": data}),
        )
    }

    /// A lease row that stays live for an hour of the manual clock, so the controller's own tick leaves a seeded
    /// running job alone.
    pub fn lease(step: &str) -> LeaseState {
        LeaseState {
            step: step.to_string(),
            attempt: 1,
            token_hash: vec![7; 32],
            lease_until_us: ((T0 + 3600) * 1_000_000) as u64,
            last_beat_us: (T0 * 1_000_000) as u64,
        }
    }

    /// The documents of a typical hub: two workers (one revoked), a run with a card and its jobs, and a run of
    /// another project.
    pub fn standard() -> Vec<EntityDoc> {
        vec![
            worker_doc("worker-1", "host-a", -5),
            worker_doc("worker-2", "host-b", -300),
            node_doc("worker-2", json!({"revoked": true})),
            card_doc("card-1", "Add CSV export"),
            run_doc("run-1", "demo", "implementing", json!({"card_id": "card-1"})),
            run_doc("run-2", "other", "implementing", json!({"idea": "Other work"})),
            job("job-1", "run-1", "running", json!({})),
            job(
                "job-2",
                "run-1",
                "queued",
                json!({"stage": "test", "worker_id": null, "machine": null, "harness": null}),
            ),
            job(
                "job-3",
                "run-1",
                "succeeded",
                json!({"stage": "plan", "completed_at": iso(-60), "started_at": iso(-400), "result": {"ok": true}}),
            ),
            job(
                "job-old",
                "run-1",
                "failed",
                json!({"stage": "plan", "completed_at": iso(-7200), "started_at": iso(-7500)}),
            ),
            job(
                "job-4",
                "run-2",
                "running",
                json!({"project": "other", "worker_id": "worker-2", "machine": "host-b", "harness": "claude"}),
            ),
        ]
    }

    pub struct Harness {
        _dir: tempfile::TempDir,
        pub clock: Arc<ManualClock>,
        pub journal: Journal,
        pub state: AppState,
        pub transcripts: TranscriptStore,
        pub base: String,
        client: Client,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    }

    impl Harness {
        /// Seeds the journal with `docs` and `leases`, starts a controller on it and serves the application.
        pub async fn start(docs: Vec<EntityDoc>, leases: Vec<LeaseState>) -> Harness {
            let dir = tempfile::tempdir().unwrap();
            let clock = Arc::new(ManualClock(AtomicI64::new(T0 * 1_000_000)));
            let mut opts = OpenOpts::new(clock.clone());
            opts.reserve_bytes = 4096;
            opts.indexes = kordlet_domain::indexes();
            let journal = Journal::open(dir.path(), opts).unwrap();
            journal
                .writer()
                .submit(move |tx| {
                    for d in &docs {
                        tx.put_entity(d)?;
                    }
                    for l in &leases {
                        tx.lease_put(l)?;
                    }
                    Ok(())
                })
                .wait()
                .unwrap();
            let transcripts = TranscriptStore::open(dir.path(), Pragmas::transcript()).unwrap();
            let secret = |s: &str| Secret::from_string(s.to_string());
            let brain = |name: &str, token: &str, scopes: &[&str], projects: &[&str]| BrainToken {
                name: name.to_string(),
                token: secret(token),
                scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
                projects: projects.iter().map(|s| (*s).to_string()).collect(),
            };
            let tokens = Tokens {
                admin: Some(secret(ADMIN)),
                workers: vec![("worker-1".to_string(), secret(WORKER))],
                brains: vec![
                    brain("brain", BRAIN, &["runs:read", "runs:message"], &["demo"]),
                    brain("reader", READER, &["runs:read"], &["demo", "other"]),
                    brain("mute", MUTE, &[], &["demo"]),
                ],
            };
            let settings = AuthSettings::new(&AuthConfig {
                rp_id: "example.com".into(),
                origin: "https://app.example.com".into(),
                ..AuthConfig::default()
            })
            .unwrap();
            let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
            let controller = kordlet_testkit::sut::start_controller(journal.clone(), clock.clone());
            // The controller journals `controller.started` as it starts: wait for it, so a test's cursors are
            // not racing it.
            let mut started = controller.subscribe(0);
            let first = tokio::time::timeout(std::time::Duration::from_secs(10), started.next())
                .await
                .expect("the controller starts");
            assert!(first.is_some());
            let state = AppState {
                controller,
                journal: journal.clone(),
                auth,
                cfg: Arc::new(ApiConfig::default()),
                v1_classify: None,
                services: Default::default(),
            };
            let app = kordlet_api::server::app(state.clone(), vec![crate::routes()]);
            let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
            let addr = public.local_addr().unwrap();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let listeners = kordlet_api::server::Listeners { public, worker: None };
            let task = tokio::spawn(kordlet_api::server::serve(app, listeners, async move {
                let _ = stopped.await;
            }));
            Harness {
                _dir: dir,
                clock,
                journal,
                state,
                transcripts,
                base: format!("http://{addr}"),
                client: Client::new(NetPolicy::new().allow_http("127.0.0.1", Some(addr.port()))),
                stop: Some(stop),
                task: Some(task),
            }
        }

        /// Writes transcript entries of a job, as the transcript service does.
        pub fn upsert(&self, job_id: &str, run_id: &str, entries: Vec<Value>) {
            self.transcripts.upsert(job_id, run_id, entries).unwrap();
        }

        pub async fn call(&self, method: Method, path: &str, token: Option<&str>, body: Option<Value>) -> Response {
            let mut request = Request::new(method, &format!("{}{path}", self.base)).unwrap();
            if let Some(token) = token {
                request = request.bearer(token).unwrap();
            }
            if let Some(body) = body {
                request = request.json(&body);
            }
            self.client
                .send(&kordlet_testkit::sut::test_grant(), request)
                .await
                .unwrap()
        }

        pub async fn get(&self, path: &str, token: Option<&str>) -> Response {
            self.call(Method::GET, path, token, None).await
        }

        pub async fn post(&self, path: &str, token: Option<&str>, body: Value) -> Response {
            self.call(Method::POST, path, token, Some(body)).await
        }

        /// The owner's identity, for calling a route function directly.
        pub fn owner() -> Identity {
            Identity::admin()
        }

        /// Opens the event stream over HTTP.
        pub async fn sse(&self, path: &str, token: &str) -> Result<kordlet_net::sse::SseStream, kordlet_net::NetError> {
            let request = Request::new(Method::GET, &format!("{}{path}", self.base))
                .unwrap()
                .bearer(token)
                .unwrap();
            self.client.sse(&kordlet_testkit::sut::test_grant(), request).await
        }

        pub async fn stop(mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(task) = self.task.take() {
                let _ = task.await;
            }
        }
    }

    pub fn json_of(r: &Response) -> Value {
        r.json().unwrap()
    }

    /// A transcript entry as a worker would send it.
    pub fn entry(id: &str, kind: &str, offset: i64, fields: Value) -> Value {
        let mut base = json!({"id": id, "kind": kind, "ts": (T0 + offset) as f64});
        if let (Value::Object(b), Value::Object(f)) = (&mut base, fields) {
            b.extend(f);
        }
        base
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use serde_json::json;

    use super::testing::*;
    use super::*;

    #[test]
    fn query_strings_parse_like_python() {
        let q = Query::parse(Some("after=5&limit=&format=md&after=9&name=a%20b+c&bad=%zz&flag"));
        assert_eq!(q.first("after"), Some("5"));
        assert!(!q.has("limit"), "blank values are dropped, as parse_qs does");
        assert_eq!(q.first("name"), Some("a b c"));
        assert_eq!(q.first("bad"), Some("%zz"));
        assert!(!q.has("flag"));
        assert_eq!(q.number("after").unwrap(), 5);
        assert_eq!(q.number("limit").unwrap(), 0);
        assert!(Query::parse(None).first("x").is_none());
    }

    #[test]
    fn numbers_are_pythons_ints_clamped_at_zero() {
        let n = |text: &str| Query::parse(Some(&format!("n={text}"))).number("n");
        assert_eq!(n("12").unwrap(), 12);
        assert_eq!(n("+7").unwrap(), 7);
        assert_eq!(n("-3").unwrap(), 0, "max(0, int(value))");
        assert_eq!(n("1_000").unwrap(), 1000);
        assert_eq!(n("%2012%20").unwrap(), 12, "int() strips blanks");
        assert_eq!(n("99999999999999999999999").unwrap(), i64::MAX);
        for bad in ["1.5", "abc", "1__0", "_1", "1_", "0x10", "--1"] {
            assert_eq!(
                n(bad).unwrap_err(),
                ApiError::BadRequest("n must be an integer".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_brain_sees_only_the_jobs_of_its_projects_and_every_worker() {
        let job = |p: &str| json!({"id": p, "project": p});
        let mut payload = json!({
            "active": [job("demo"), job("other")], "recent": [job("other")],
            "workers": [{"id": "w", "jobs": [job("demo"), job("other")]}, {"id": "v", "jobs": []}],
        });
        filter_for_brain(&mut payload, &["demo".to_string()]);
        assert_eq!(payload["active"], json!([job("demo")]));
        assert_eq!(payload["recent"], json!([]));
        assert_eq!(payload["workers"][0]["jobs"], json!([job("demo")]));
        assert_eq!(payload["workers"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn writer_failures_keep_v1_statuses() {
        use kordlet_domain::Rejection;
        assert_eq!(
            submit_error(SubmitError::Rejected(Rejection::NotFound)),
            ApiError::NotFound
        );
        assert_eq!(submit_error(SubmitError::Internal), ApiError::Internal);
        assert_eq!(
            submit_error(SubmitError::Rejected(Rejection::Conflict("c".into()))),
            ApiError::Conflict("c".into())
        );
        assert!(matches!(
            submit_error(SubmitError::ReadOnly {
                free: Some(1),
                floor: 2
            }),
            ApiError::Conflict(_)
        ));
        assert!(matches!(
            submit_error(SubmitError::Unavailable),
            ApiError::RateLimited(_)
        ));
        assert!(matches!(
            submit_error(SubmitError::Overloaded { queued: 4 }),
            ApiError::RateLimited(_)
        ));
    }

    #[tokio::test]
    async fn the_live_payload_shows_workers_jobs_and_what_each_agent_is_doing() {
        let h = Harness::start(standard(), vec![lease("job-1"), lease("job-4")]).await;
        h.upsert(
            "job-1",
            "run-1",
            vec![
                entry(
                    "t1",
                    "tool",
                    -30,
                    json!({"tool": {"name": "Bash", "title": "npm test", "input": "{}"}, "status": "ok"}),
                ),
                entry(
                    "m1",
                    "message",
                    -20,
                    json!({"text": "Planning the export. More detail."}),
                ),
                entry(
                    "s1",
                    "system",
                    -100,
                    json!({"text": "Session started", "session_id": "01a1702a-c9e0"}),
                ),
            ],
        );
        let reply = h.get("/api/v1/live", Some(ADMIN)).await;
        assert_eq!(reply.status.as_u16(), 200);
        let payload = json_of(&reply);
        assert_eq!(payload["queue"], json!({"queued": 1, "running": 2, "blocked": 0}));
        assert_eq!(payload["paused"], json!(false));
        let active = payload["active"].as_array().unwrap();
        assert_eq!(active.len(), 2);
        let first = &active[0];
        assert_eq!(first["id"], json!("job-1"));
        assert_eq!(first["task_title"], json!("Add CSV export"));
        assert_eq!(first["activity"], json!("Planning the export."));
        assert_eq!(first["steerable"], json!(true));
        assert_eq!(
            first["counts"],
            json!({"messages": 1, "tools": 1, "edits": 0, "errors": 0})
        );
        assert_eq!(first["links"]["resume_command"], json!("codex resume 01a1702a-c9e0"));
        assert_eq!(first["elapsed_s"], json!(120));
        assert_eq!(first["last"]["seq"], json!(2), "entries carry the v1 cursor as seq");
        assert_eq!(first["last"]["job_id"], json!("job-1"));
        let recent: Vec<&str> = payload["recent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["id"].as_str().unwrap())
            .collect();
        assert_eq!(recent, ["job-3"], "a job that finished two hours ago is not recent");
        let workers = payload["workers"].as_array().unwrap();
        assert_eq!(workers[0]["id"], json!("worker-1"));
        assert_eq!(workers[0]["online"], json!(true));
        assert_eq!(workers[0]["jobs"][0]["id"], json!("job-1"));
        assert_eq!(workers[1]["online"], json!(false));
        assert_eq!(workers[1]["enabled"], json!(false), "a revoked node is not enabled");
        assert!(
            payload["server_time"]
                .as_str()
                .unwrap()
                .starts_with("2027-01-15T08:00:00")
        );
        h.stop().await;
    }

    #[tokio::test]
    async fn a_paused_hub_says_so() {
        let mut docs = standard();
        docs.push(setting_doc("paused", json!(true)));
        let h = Harness::start(docs, vec![lease("job-1"), lease("job-4")]).await;
        let payload = json_of(&h.get("/api/v1/live", Some(ADMIN)).await);
        assert_eq!(payload["paused"], json!(true));
        h.stop().await;
    }

    #[tokio::test]
    async fn only_the_owner_and_scoped_brains_may_look() {
        let h = Harness::start(standard(), vec![lease("job-1"), lease("job-4")]).await;
        let worker = h.get("/api/v1/live", Some(WORKER)).await;
        assert_eq!(worker.status.as_u16(), 403);
        assert_eq!(
            json_of(&worker),
            json!({"error": "Live agent feeds require owner access"})
        );
        let nobody = h.get("/api/v1/live", None).await;
        assert_eq!(nobody.status.as_u16(), 403);
        assert_eq!(json_of(&nobody), json!({"error": "Authentication required"}));
        let mute = h.get("/api/v1/live", Some(MUTE)).await;
        assert_eq!(mute.status.as_u16(), 403);
        assert_eq!(
            json_of(&mute),
            json!({"error": "Brain credential lacks scope: runs:read"})
        );
        let brain = json_of(&h.get("/api/v1/live", Some(BRAIN)).await);
        let ids: Vec<&str> = brain["active"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["job-1"], "a brain sees the jobs of its own projects only");
        assert_eq!(
            brain["workers"].as_array().unwrap().len(),
            2,
            "the worker list is not filtered, as in v1"
        );
        let wide = json_of(&h.get("/api/v1/live", Some(READER)).await);
        assert_eq!(wide["active"].as_array().unwrap().len(), 2);
        h.stop().await;
    }

    #[tokio::test]
    async fn anything_else_under_live_is_an_unknown_route_for_the_owner() {
        let h = Harness::start(standard(), vec![lease("job-1"), lease("job-4")]).await;
        for (method, path) in [
            (Method::POST, "/api/v1/live"),
            (Method::GET, "/api/v1/live/x"),
            (Method::DELETE, "/api/v1/live/"),
        ] {
            let reply = h.call(method.clone(), path, Some(ADMIN), None).await;
            assert_eq!(reply.status.as_u16(), 404, "{method} {path}");
            assert_eq!(json_of(&reply), json!({"error": "Unknown route"}));
        }
        let worker = h.call(Method::POST, "/api/v1/live", Some(WORKER), None).await;
        assert_eq!(worker.status.as_u16(), 403, "the caller check comes first");
        assert_eq!(
            h.get("/api/v1/live/", Some(ADMIN)).await.status.as_u16(),
            200,
            "a trailing slash is the same route"
        );
        h.stop().await;
    }

    #[tokio::test]
    async fn the_snapshot_reads_what_the_controller_holds() {
        let h = Harness::start(standard(), vec![lease("job-1"), lease("job-4")]).await;
        let snapshot = snapshot(&h.state);
        assert!((snapshot.now() - T0 as f64).abs() < 1.0);
        assert_eq!(snapshot.jobs().len(), 5);
        assert_eq!(snapshot.jobs_of_run("run-1").len(), 4);
        assert_eq!(snapshot.job("job-1").unwrap()["machine"], json!("host-a"));
        assert!(snapshot.job("nope").is_none());
        assert_eq!(snapshot.card("card-1").unwrap()["title"], json!("Add CSV export"));
        assert!(snapshot.card("").is_none());
        assert_eq!(snapshot.workers().len(), 2);
        assert_eq!(snapshot.nodes().len(), 1);
        assert_eq!(snapshot.fresh_seconds(), 45.0);
        assert!(snapshot.release().is_null(), "no release is configured yet");
        assert_eq!(snapshot.default_project(), None, "no project is enrolled");
        assert!(snapshot.tail("job-1", 5).is_empty(), "no transcript yet reads as empty");
        h.stop().await;
    }
}
