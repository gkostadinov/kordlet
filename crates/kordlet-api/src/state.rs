//! The state every route handler receives.

use std::sync::Arc;

use kordlet_controller::Handle;
use kordlet_journal::Journal;
use kordlet_types::{FailureCode, GateResult};

use crate::auth::identity::Auth;

/// Classifies a v1 result into a failure code and a gate result. Passed in by the binary so this crate does not
/// depend on the v1 compatibility crate.
pub type V1Classify = fn(result: &serde_json::Value, stage: &str) -> (Option<FailureCode>, Option<GateResult>);

/// API configuration.
#[derive(Debug, Default)]
pub struct ApiConfig;

/// The state shared by every handler.
#[derive(Clone)]
pub struct AppState {
    pub controller: Handle,
    pub journal: Journal,
    pub auth: Auth,
    pub cfg: Arc<ApiConfig>,
    pub v1_classify: Option<V1Classify>,
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
