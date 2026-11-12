//! Events of the `run` family. Not built yet.

/// Events of the `run` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum RunEvent {}

crate::empty_event_family!(RunEvent);
