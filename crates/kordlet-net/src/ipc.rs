//! Local IPC with peer-credential checks before a request is read.

use crate::client::{NetError, Request, Response};
use crate::listen::Listener;

/// Who may connect: a user id and, optionally, a process tree.
#[derive(Debug, Clone, Default)]
pub struct PeerRule;

/// Where a local server listens.
#[derive(Debug, Clone)]
pub struct Endpoint;

/// Answers requests that passed the peer rule.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, req: Request) -> Response;
}

/// Serves requests on a listener; peer credentials are checked before a request is read.
#[allow(unused)]
pub fn serve(l: Listener, rule: PeerRule, handler: impl Handler) {
    todo!()
}

/// Calls a local server.
#[allow(unused)]
pub fn call(endpoint: &Endpoint, req: Request) -> Result<Response, NetError> {
    todo!()
}
