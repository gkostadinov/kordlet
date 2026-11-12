//! Events of the `effect` family. Not built yet.

/// Events of the `effect` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectEvent {}

/// What a read-back probe should find. Declared here so the decider and the probe driver share it.
#[derive(Debug, Clone, PartialEq)]
pub struct Expect;

/// What a read-back probe found.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation;

crate::empty_event_family!(EffectEvent);
