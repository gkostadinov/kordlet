//! The canonical event vocabulary of an executor session.

use kordlet_types::{FailureCode, SessionStart};

/// One entry of a transcript, in v1's nine kinds and six statuses.
#[derive(Debug, Clone)]
pub struct TranscriptEntry;

/// An incremental piece of output.
#[derive(Debug, Clone)]
pub struct Delta;

/// A usage report increment.
#[derive(Debug, Clone)]
pub struct UsageDelta;

/// A rate-limit signal.
#[derive(Debug, Clone)]
pub struct RateLimit;

/// A request for a permission.
#[derive(Debug, Clone)]
pub struct PermissionRequest;

/// A child session started by the session.
#[derive(Debug, Clone)]
pub struct ChildSession;

/// The result of a turn.
#[derive(Debug, Clone)]
pub struct TurnResult;

/// Everything an executor session emits.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ExecEvent {
    Entry(TranscriptEntry),
    Delta(Delta),
    Usage(UsageDelta),
    RateLimit(RateLimit),
    ApprovalRequest(PermissionRequest),
    Child(ChildSession),
    SessionStarted(SessionStart),
    Result(TurnResult),
    Failure(FailureCode),
}

/// A stream of executor events.
pub struct ExecEventStream;
