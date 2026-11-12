//! `kordlet-testkit diff`: replays read requests against a v1 and a v2 controller and reports differences.

use std::process::ExitCode;

/// Entry point of `kordlet-testkit diff --v1 <url> --v2 <url> --routes <file>`.
pub fn main(args: Vec<String>) -> ExitCode {
    let _ = args;
    eprintln!("kordlet-testkit diff: not built yet");
    ExitCode::FAILURE
}
