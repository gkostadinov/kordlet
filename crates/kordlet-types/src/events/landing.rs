//! Events of the `landing` family. Not built yet.

/// Events of the `landing` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum LandingEvent {}

crate::empty_event_family!(LandingEvent);
