//! The state every route handler receives.

use std::sync::Arc;

use kordlet_controller::Handle;
use kordlet_journal::Journal;
use kordlet_types::link::AttemptRef;
use kordlet_types::{FailureCode, GateResult};

use crate::auth::identity::Auth;

/// Classifies a v1 result into a failure code and a gate result. Passed in by the binary so this crate does not
/// depend on the v1 compatibility crate.
pub type V1Classify = fn(result: &serde_json::Value, stage: &str) -> (Option<FailureCode>, Option<GateResult>);

/// v1's largest JSON request body (`swarmhub/server.py:20`).
pub const MAX_JSON: usize = 256 * 1024;
/// v1's largest artifact upload body (`swarmhub/server.py:21`).
pub const MAX_ARTIFACT_JSON: usize = 29 * 1024 * 1024;

/// API configuration that is not a credential. Credentials live in [`Auth`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiConfig {
    /// Largest JSON request body, in bytes.
    pub max_json: usize,
    /// Largest artifact upload body, in bytes.
    pub max_artifact_json: usize,
}

impl Default for ApiConfig {
    fn default() -> Self {
        ApiConfig {
            max_json: MAX_JSON,
            max_artifact_json: MAX_ARTIFACT_JSON,
        }
    }
}

/// The state shared by every handler.
#[derive(Clone)]
pub struct AppState {
    pub controller: Handle,
    pub journal: Journal,
    pub auth: Auth,
    pub cfg: Arc<ApiConfig>,
    pub v1_classify: Option<V1Classify>,
    /// The services beyond the controller and the journal.
    pub services: Arc<Services>,
}

/// The services the API reaches beyond the controller and the journal. The default has none of them, and the routes
/// that need one answer that it is unavailable.
#[derive(Default)]
pub struct Services {
    /// `memory.db`, when the controller opened one.
    pub memory: Option<MemoryStore>,
    /// The MCP sessions of the HTTP transport.
    pub mcp: crate::mcp::server::HttpSessions,
    /// The eval plane's directory on this host (`KORDLET_EVAL_DIR`), read only by the owner's Learning view.
    pub eval_dir: Option<std::path::PathBuf>,
    /// The relay of a worker session's brokered model turns to the custody process on this host
    /// (`crate::v2::link`'s `model-turn` route); without it the route answers that it is unavailable.
    pub model_turns: Option<ModelTurns>,
}

/// One relayed turn: the attempt, the replicate whose session it is, the turn's body and how long the custody process
/// may take in, the broker's answer out. The relay itself gives up at that wait, so a turn the route stopped waiting
/// for does not hold the custody process's connection longer. A relay that opens custody sessions refuses a turn of a
/// replicate whose session it ended (`kordlet_controller::fx_sessions::FxSessions::ensure`).
pub type RelayTurn = dyn Fn(&AttemptRef, u32, &serde_json::Value, std::time::Duration) -> Result<serde_json::Value, String>
    + Send
    + Sync;

/// Whether the relay may be used now (the controller's custody is isolated); while it answers `false` the route
/// answers that it is unavailable.
pub type RelayReady = dyn Fn() -> bool + Send + Sync;

/// The most model turns one worker has in flight at once.
pub const MAX_TURNS_PER_WORKER: usize = 2;

/// Relays one brokered model turn of the session opened for an attempt to the custody process (`kordlet fx`, over
/// its control socket on this host), which attaches the key, enforces the lease and calls the provider: the
/// broker's answer, `{"ok": true, "response", "usage"}` or `{"ok": false, "error"}`. No key is in it. One turn per
/// attempt is in flight at a time, and at most [`MAX_TURNS_PER_WORKER`] per worker ([`ModelTurns::begin`]).
#[derive(Clone)]
pub struct ModelTurns {
    pub relay: Arc<RelayTurn>,
    pub ready: Arc<RelayReady>,
    /// The longest one turn may take, the provider's time included.
    pub wait: std::time::Duration,
    in_flight: Arc<std::sync::Mutex<InFlight>>,
}

#[derive(Default)]
struct InFlight {
    attempts: std::collections::BTreeSet<(String, String, i64)>,
    workers: std::collections::BTreeMap<String, usize>,
    /// When each worker last asked whether its brokered route is ready, within [`READY_CHECK_WINDOW`].
    ready_checks: std::collections::BTreeMap<String, std::collections::VecDeque<std::time::Instant>>,
}

/// The most brokered-route readiness checks one worker makes within [`READY_CHECK_WINDOW`].
pub const READY_CHECKS_PER_WINDOW: usize = 6;

/// The window [`READY_CHECKS_PER_WINDOW`] counts in.
pub const READY_CHECK_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// Why a turn was not started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    /// The attempt has a turn in flight.
    Attempt,
    /// The worker has [`MAX_TURNS_PER_WORKER`] turns in flight.
    Worker,
}

/// A turn in flight, counted until it is dropped (when the relay has answered or given up, not when the route
/// stopped waiting).
pub struct TurnSlot {
    key: (String, String, i64),
    in_flight: Arc<std::sync::Mutex<InFlight>>,
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        let mut f = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        f.attempts.remove(&self.key);
        if let Some(n) = f.workers.get_mut(&self.key.0) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                f.workers.remove(&self.key.0);
            }
        }
    }
}

impl ModelTurns {
    /// A relay always ready.
    pub fn new(relay: Arc<RelayTurn>, wait: std::time::Duration) -> ModelTurns {
        ModelTurns {
            relay,
            ready: Arc::new(|| true),
            wait,
            in_flight: Default::default(),
        }
    }

    /// Ready while the controller's journaled custody fact is `isolated` (`crate::v2::learning::custody_isolation`), as
    /// the production controller's relay is. It reads the journal: call it off the async threads.
    pub fn custody_ready(journal: kordlet_journal::Journal) -> Arc<RelayReady> {
        Arc::new(move || crate::v2::learning::custody_isolation(&journal).as_deref() == Some("isolated"))
    }

    /// The same relay, ready only while `ready` says so.
    pub fn when(mut self, ready: Arc<RelayReady>) -> ModelTurns {
        self.ready = ready;
        self
    }

    /// Starts a turn of `worker`'s `attempt` of `step`, or says why not.
    pub fn begin(&self, worker: &str, step: &str, attempt: i64) -> Result<TurnSlot, Busy> {
        let mut f = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        let key = (worker.to_string(), step.to_string(), attempt);
        if f.attempts.iter().any(|(_, s, a)| s == step && *a == attempt) {
            return Err(Busy::Attempt);
        }
        if f.workers.get(worker).copied().unwrap_or(0) >= MAX_TURNS_PER_WORKER {
            return Err(Busy::Worker);
        }
        f.attempts.insert(key.clone());
        *f.workers.entry(worker.to_string()).or_insert(0) += 1;
        Ok(TurnSlot {
            key,
            in_flight: self.in_flight.clone(),
        })
    }

    /// Whether a turn of `step` at `attempt` is in flight now.
    pub fn in_flight(&self, step: &str, attempt: i64) -> bool {
        let f = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        f.attempts.iter().any(|(_, s, a)| s == step && *a == attempt)
    }

    /// Counts one brokered-route readiness check of `worker` at `now`: `false` once it made
    /// [`READY_CHECKS_PER_WINDOW`] within the last [`READY_CHECK_WINDOW`] (a check answers which providers and models
    /// the controller brokers, so a worker does not get to probe them quickly).
    pub fn ready_check(&self, worker: &str, now: std::time::Instant) -> bool {
        let mut f = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        f.ready_checks.retain(|_, at| {
            at.back()
                .is_some_and(|t| now.saturating_duration_since(*t) < READY_CHECK_WINDOW)
        });
        let at = f.ready_checks.entry(worker.to_string()).or_default();
        while at
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= READY_CHECK_WINDOW)
        {
            at.pop_front();
        }
        if at.len() >= READY_CHECKS_PER_WINDOW {
            return false;
        }
        at.push_back(now);
        true
    }
}

/// The memory store, one connection behind a lock, used off the async threads.
#[derive(Clone)]
pub struct MemoryStore(Arc<std::sync::Mutex<kordlet_memory::facts::Memory>>);

impl MemoryStore {
    pub fn new(memory: kordlet_memory::facts::Memory) -> MemoryStore {
        MemoryStore(Arc::new(std::sync::Mutex::new(memory)))
    }

    /// Opens (and creates) `memory.db` at `path`.
    pub fn open(path: &std::path::Path) -> Result<MemoryStore, String> {
        Ok(MemoryStore::new(kordlet_memory::facts::Memory::new(
            kordlet_memory::schema::open(path)?,
        )))
    }

    /// Runs `job` on the store on a blocking thread.
    pub async fn with<R: Send + 'static>(
        &self,
        job: impl FnOnce(&kordlet_memory::facts::Memory) -> R + Send + 'static,
    ) -> Result<R, crate::errors::ApiError> {
        let inner = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let memory = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            job(&memory)
        })
        .await
        .map_err(|_| crate::errors::ApiError::Internal)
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
mod tests {
    use super::*;

    #[test]
    fn defaults_are_v1_limits() {
        let cfg = ApiConfig::default();
        assert_eq!(cfg.max_json, 262_144);
        assert_eq!(cfg.max_artifact_json, 30_408_704);
    }

    // BROKER-PROD-01: a worker's brokered-route readiness checks are limited per window, each worker on its own.
    #[test]
    fn readiness_checks_are_limited_per_worker() {
        let turns = ModelTurns::new(
            Arc::new(|_: &AttemptRef, _: u32, _: &serde_json::Value, _: std::time::Duration| Err("unused".into())),
            std::time::Duration::from_secs(1),
        );
        let start = std::time::Instant::now();
        for _ in 0..READY_CHECKS_PER_WINDOW {
            assert!(turns.ready_check("worker-1", start));
        }
        assert!(!turns.ready_check("worker-1", start), "one more within the window");
        assert!(turns.ready_check("worker-2", start), "another worker counts on its own");
        assert!(
            turns.ready_check("worker-1", start + READY_CHECK_WINDOW),
            "a new window"
        );
    }
}
