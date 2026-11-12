//! Events of the `session` family. Not built yet.

/// Events of the `session` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {}

crate::empty_event_family!(SessionEvent);
