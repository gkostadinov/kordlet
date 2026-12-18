//! The only code that binds or connects a socket: HTTP client, SSE reader, bounded bodies, listeners, local IPC and the egress proxy.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod body;
pub mod client;
pub mod grant;
pub mod ipc;
pub mod listen;
pub mod mcp_relay;
pub mod policy;
pub mod proxy;
pub mod sse;

pub use client::{Client, NetError, Request, Response};
pub use grant::LiveGrant;
pub use listen::Listener;
pub use policy::NetPolicy;
pub use sse::SseStream;
