//! Executor trait, canonical events, steering, provider registry, attestation, drivers, usage readers and the credential broker.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod apiloop;
pub mod attest;
pub mod broker;
pub mod claude;
pub mod codex;
pub mod contract;
pub mod events;
pub mod failure_map;
pub mod omp;
pub mod paseo;
pub mod probe;
pub mod registry;
pub mod repo;
pub mod session_links;
pub mod steer;
pub mod usage;
