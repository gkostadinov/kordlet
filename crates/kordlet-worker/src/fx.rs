//! The `fx` process: custody of signing keys and credentials, away from agent sessions.

use std::path::Path;
use std::process::ExitCode;

use kordlet_net::LiveGrant;

/// Runs the `fx` process with a grant issued by the binary.
pub fn run(grant: LiveGrant, config: &Path) -> ExitCode {
    let _ = (grant, config);
    eprintln!("kordlet fx: not built yet");
    ExitCode::FAILURE
}
