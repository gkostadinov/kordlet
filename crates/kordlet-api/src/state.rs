//! The state every route handler receives.

use std::sync::Arc;

use kordlet_controller::Handle;
use kordlet_journal::Journal;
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

/// One relayed turn: the attempt and the turn's body in, the broker's answer out.
pub type RelayTurn =
    dyn Fn(&kordlet_types::link::AttemptRef, &serde_json::Value) -> Result<serde_json::Value, String> + Send + Sync;

/// Relays one brokered model turn of the session opened for an attempt to the custody process (`kordlet fx`, over
/// its control socket on this host), which attaches the key, enforces the lease and calls the provider: the
/// broker's answer, `{"ok": true, "response", "usage"}` or `{"ok": false, "error"}`. No key is in it.
#[derive(Clone)]
pub struct ModelTurns {
    pub relay: Arc<RelayTurn>,
    /// The longest one turn may take, the provider's time included.
    pub wait: std::time::Duration,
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
}
