//! The network policy: HTTPS or loopback only unless an endpoint allows plain HTTP.

/// The rules a client or listener follows.
#[derive(Debug, Clone, Default)]
pub struct NetPolicy;
