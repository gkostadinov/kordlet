//! The HTTP client.

use crate::grant::LiveGrant;
use crate::policy::NetPolicy;
use crate::sse::SseStream;

/// Why a request failed. Messages never carry URLs with credentials.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    /// The operation is a stub.
    #[error("not built yet")]
    NotBuilt,
}

/// A request.
#[derive(Debug, Clone)]
pub struct Request;

/// A response with a bounded body.
#[derive(Debug, Clone)]
pub struct Response;

/// The HTTP client; every send needs a grant.
#[derive(Clone)]
pub struct Client;

#[allow(unused)]
impl Client {
    /// A client that follows the policy.
    pub fn new(policy: NetPolicy) -> Self {
        todo!()
    }

    /// Sends one request.
    pub async fn send(&self, g: &LiveGrant, req: Request) -> Result<Response, NetError> {
        todo!()
    }

    /// Sends one request and reads the response as server-sent events.
    pub async fn sse(&self, g: &LiveGrant, req: Request) -> Result<SseStream, NetError> {
        todo!()
    }
}
