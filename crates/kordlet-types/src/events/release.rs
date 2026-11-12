//! Events of the `release` family. Not built yet.

/// Events of the `release` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum ReleaseEvent {}

crate::empty_event_family!(ReleaseEvent);
