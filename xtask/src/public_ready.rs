//! `cargo xtask public-ready`: scans the tree, a revision range or standard input for private names and paths.
//!
//! A stub: the public-readiness scanner fills this file. `cargo xtask ci` calls `run(&[])` for the tree and
//! `run(&["--history", "<base>..HEAD"])` for the commits of the branch.

use std::process::ExitCode;

/// Runs the scanner; the stub reports that it is not built yet and succeeds.
pub fn run(args: &[String]) -> ExitCode {
    let _ = args;
    println!("public-ready: not built yet");
    ExitCode::SUCCESS
}
