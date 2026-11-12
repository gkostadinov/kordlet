//! Events of the `resource` family. Not built yet.

/// Events of the `resource` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum ResourceEvent {}

crate::empty_event_family!(ResourceEvent);
