//! A kind or version this binary does not know, kept verbatim so release N can read release N+1's journal.

/// An event of an unknown kind or version. It re-serialises to the same bytes and `apply` ignores it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpaqueEvent {
    pub kind: String,
    pub ver: u32,
    pub payload: serde_json::Value,
}
