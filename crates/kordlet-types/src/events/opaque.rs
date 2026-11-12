//! A kind or version this binary does not know, kept verbatim so release N can read release N+1's journal.
//!
//! [`crate::event::Event::decode`] folds any kind no family claims, and any version above the newest one its family
//! knows, into an `OpaqueEvent`. The payload is kept as parsed; its canonical bytes are the bytes it was stored
//! with, because the journal stores canonical JSON. `apply` ignores it.

use serde_json::Value;

/// The static kind [`crate::event::Event::kind`] answers for an opaque event; the stored kind is
/// [`OpaqueEvent::kind`].
pub const OPAQUE_KIND: &str = "opaque";

/// An event of an unknown kind or version. It re-serialises to the same bytes and `apply` ignores it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpaqueEvent {
    pub kind: String,
    pub ver: u32,
    pub payload: serde_json::Value,
}

impl OpaqueEvent {
    /// An opaque event that keeps the stored kind, version and payload.
    pub fn new(kind: &str, ver: u32, payload: Value) -> Self {
        OpaqueEvent {
            kind: kind.to_string(),
            ver,
            payload,
        }
    }
}
