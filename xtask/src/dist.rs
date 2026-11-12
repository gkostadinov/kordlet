//! `cargo xtask dist`: builds the release artifacts for the five targets.
//!
//! A stub: the platform spike and the release pipeline fill this file.

use std::process::ExitCode;

/// Builds the artifacts; the stub reports that it is not built yet and succeeds.
pub fn run(args: &[String]) -> ExitCode {
    let _ = args;
    println!("dist: not built yet");
    ExitCode::SUCCESS
}
