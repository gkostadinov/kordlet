//! The `eval` role: the process that owns `eval.db`, the gate and the sealed material.

use std::path::Path;
use std::process::ExitCode;

use kordlet_net::LiveGrant;

/// Runs the eval role with a grant issued by the binary.
pub fn run(grant: LiveGrant, config: &Path) -> ExitCode {
    let _ = (grant, config);
    eprintln!("kordlet eval: not built yet");
    ExitCode::FAILURE
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
