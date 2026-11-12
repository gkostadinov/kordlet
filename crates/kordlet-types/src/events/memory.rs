//! Events of the `memory` family. Not built yet.

/// Events of the `memory` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum MemoryEvent {}

crate::empty_event_family!(MemoryEvent);
