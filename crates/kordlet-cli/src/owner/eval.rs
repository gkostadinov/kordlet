//! `kordlet eval report`: what the eval plane decided.

use std::process::ExitCode;

use clap::ArgMatches;

/// Runs `kordlet eval report`.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("eval report")
}
