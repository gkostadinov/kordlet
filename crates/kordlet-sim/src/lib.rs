//! Deterministic simulator: virtual clock, scripted workers and providers, fault injection, invariants and journal replay.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod clock;
pub mod fault;
pub mod invariant;
pub mod provider;
pub mod replay;
pub mod seeds;
pub mod worker;
pub mod world;
