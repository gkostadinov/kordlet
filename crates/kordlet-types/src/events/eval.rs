//! Events of the `eval` family. Not built yet.

/// Events of the `eval` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum EvalEvent {}

crate::empty_event_family!(EvalEvent);
