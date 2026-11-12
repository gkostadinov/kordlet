//! `cargo xtask conformance --sut <s> --area <a>`: runs conformance scenarios against a system under test.
//!
//! A stub: the conformance runner fills this file. `cargo xtask ci` calls `run(&["--in-scope"])`, which runs the
//! scenarios and simulator seeds that exist for the systems under test that are built.

use std::process::ExitCode;

/// Runs the scenarios; the stub reports that it is not built yet and succeeds.
pub fn run(args: &[String]) -> ExitCode {
    let _ = args;
    println!("conformance: not built yet");
    ExitCode::SUCCESS
}
