//! Events of the `wait` family. Not built yet.

/// Events of the `wait` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum WaitEvent {}

crate::empty_event_family!(WaitEvent);
