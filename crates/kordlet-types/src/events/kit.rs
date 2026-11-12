//! Events of the `kit` family. Not built yet.

/// Events of the `kit` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum KitEvent {}

crate::empty_event_family!(KitEvent);
