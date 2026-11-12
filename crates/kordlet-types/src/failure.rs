//! Failure classes and codes.

/// The class of a failure; recovery policy is chosen by class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureClass {
    Transient,
    Capacity,
    Quota,
    Auth,
    Model,
    Env,
    Workspace,
    Code,
    Destination,
    Effect,
    Integrity,
    Policy,
    Resource,
    Lease,
    Internal,
}

/// A typed failure with a stable code and a fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub struct FailureCode {
    pub class: FailureClass,
    pub code: String,
    pub params: serde_json::Map<String, serde_json::Value>,
    pub phase: Option<String>,
    pub effect_possible: bool,
    pub fingerprint: String,
}
