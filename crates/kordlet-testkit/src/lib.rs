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
pub mod python_sut;
pub mod recorded;
pub mod rust_controller_sut;
pub mod rust_worker_sut;
pub mod scenario;
pub mod soft_passkey;
pub mod sut;
pub mod trap;

/// The repository root this test kit was built in (`KORDLET_REPO_ROOT` when a suite runs from another place).
pub fn repo_root() -> std::path::PathBuf {
    if let Some(root) = std::env::var_os("KORDLET_REPO_ROOT") {
        return std::path::PathBuf::from(root);
    }
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}
