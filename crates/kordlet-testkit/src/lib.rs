//! Development-only test kit: conformance runner, systems under test, fake provider CLIs, trap listeners and fixtures.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod diff;
pub mod fake_cli;
pub mod fake_device;
pub mod fake_endpoint;
pub mod fake_hv;
pub mod fake_router;
pub mod fake_ssh;
pub mod fixture_repo;
pub mod load;
pub mod pyfunc;
pub mod python_sut;
pub mod rust_controller_sut;
pub mod rust_worker_sut;
pub mod scenario;
pub mod soft_passkey;
pub mod sut;
pub mod trap;
