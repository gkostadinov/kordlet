//! Events of the `hub` family. Not built yet.

/// Events of the `hub` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum HubEvent {}

crate::empty_event_family!(HubEvent);
