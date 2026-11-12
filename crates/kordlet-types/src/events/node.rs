//! Events of the `node` family. Not built yet.

/// Events of the `node` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeEvent {}

crate::empty_event_family!(NodeEvent);
