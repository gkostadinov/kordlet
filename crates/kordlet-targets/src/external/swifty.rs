//! Swifty, the owner's agent whose approvals go through its own channel outside the reach of agents.
//!
//! Nothing lives here any more: the owner decided on 2026-11-14 that Swifty is an omp agent like any other, configured
//! in the worker's private configuration with `approvals = "external"` (`kordlet_exec::omp`, `Approvals::External`).
//! Kordlet then never answers, opens or records an approval on its behalf. The earlier bridge-client design, for which
//! this module was reserved, was withdrawn.
