//! The fields every session records from the first v2 release.

/// A value or the explicit statement that it is not known. Serialises as the value or the string "unknown".
#[derive(Debug, Clone, PartialEq)]
pub enum Known<T> {
    Value(T),
    Unknown,
}

/// One candidate of a routing decision.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteCandidate;

/// A routing decision with the propensity of every candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteDecision {
    pub candidates: Vec<RouteCandidate>,
    pub propensities: Vec<f64>,
    pub chosen: usize,
    pub policy_version: String,
}

/// Mandatory on `session.started` and `attempt.started`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionStart {
    pub executor: Known<String>,
    pub provider: Known<String>,
    pub model: Known<String>,
    pub effort: Known<String>,
    pub account: Known<String>,
    pub kit_hash: Known<String>,
    pub kit_layers: Vec<String>,
    pub retrieval_id: Known<String>,
    pub route: Known<RouteDecision>,
    pub sandbox_profile: Known<String>,
    pub role: Known<String>,
    pub parent_session: Option<String>,
}
