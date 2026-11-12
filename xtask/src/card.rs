//! `cargo xtask card --plan <file> --package <id>`: prints the card text of one work package with every private
//! name replaced by a neutral one.
//!
//! A stub: the public-readiness scanner fills this file.

use std::process::ExitCode;

/// Prints the card text; the stub reports that it is not built yet and succeeds.
pub fn run(args: &[String]) -> ExitCode {
    let _ = args;
    println!("card: not built yet");
    ExitCode::SUCCESS
}
