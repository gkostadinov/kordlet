//! `cargo xtask gen [--check]`: generates the OpenAPI document, the event schema and the TypeScript types.
//!
//! A stub: the API and types packages fill this file. `cargo xtask ci` calls `run(&["--check"])`.

use std::process::ExitCode;

/// Runs the generators; the stub reports that it is not built yet and succeeds.
pub fn run(args: &[String]) -> ExitCode {
    let _ = args;
    println!("gen: not built yet");
    ExitCode::SUCCESS
}
