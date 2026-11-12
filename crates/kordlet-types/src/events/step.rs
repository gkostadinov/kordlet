//! Events of the `step` family. Not built yet.

/// Events of the `step` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum StepEvent {}

crate::empty_event_family!(StepEvent);
