//! Events of the `span` family. Not built yet.

/// Events of the `span` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum SpanEvent {}

crate::empty_event_family!(SpanEvent);
