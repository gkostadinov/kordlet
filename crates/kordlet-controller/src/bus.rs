//! The event bus: a ring of recent events and an ephemeral channel for frames that never reach SQLite.

/// Events after a sequence number, then live.
pub struct EventStream;

/// One in-memory frame, for example a token delta.
#[derive(Debug, Clone)]
pub struct EphemeralFrame {
    pub stream: String,
    pub payload: serde_json::Value,
}

/// A stream of ephemeral frames.
pub struct EphemeralStream;

/// Fan-out of ephemeral frames.
#[derive(Clone)]
pub struct EphemeralBus;

#[allow(unused)]
impl EphemeralBus {
    /// Sends a frame to every subscriber.
    pub fn send(&self, frame: EphemeralFrame) {
        todo!()
    }

    /// Subscribes to frames.
    pub fn subscribe(&self) -> EphemeralStream {
        todo!()
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
