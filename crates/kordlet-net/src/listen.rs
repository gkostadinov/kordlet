//! The only place a listener is bound: TCP, TLS, Unix socket and named pipe.

use std::net::SocketAddr;
use std::path::Path;

use crate::policy::NetPolicy;

/// A bound listener that a server serves on.
pub struct Listener;

/// TLS settings of a listener.
#[derive(Debug, Clone, Default)]
pub struct TlsConfig;

/// Binds a TCP listener under the policy.
#[allow(unused)]
pub fn tcp(addr: SocketAddr, policy: NetPolicy) -> Listener {
    todo!()
}

/// Binds a TLS listener (TLS 1.2 or newer).
#[allow(unused)]
pub fn tls(addr: SocketAddr, cfg: TlsConfig) -> Listener {
    todo!()
}

/// Binds a Unix socket with the given mode in a private directory.
#[allow(unused)]
pub fn unix(path: &Path, mode: u32) -> Listener {
    todo!()
}

/// Creates a named pipe with an explicit DACL.
#[allow(unused)]
pub fn pipe(name: &str, dacl: &str) -> Listener {
    todo!()
}
