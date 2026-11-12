//! Read-back probes: look at the world instead of trusting an acknowledgement.

use kordlet_net::LiveGrant;
use kordlet_types::events::effect::{Expect, Observation};
use kordlet_types::{BoxFut, FailureCode};

/// Observes the world for one expectation.
pub trait Probe: Send + Sync {
    fn observe<'a>(&'a self, g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>>;
}

/// Picks the reference, pull request or health probe for an expectation and runs it.
#[allow(unused)]
pub fn observe<'a>(g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>> {
    todo!()
}
