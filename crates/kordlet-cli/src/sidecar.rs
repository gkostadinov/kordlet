//! `kordlet controller --sidecar`: import and tail a v1 database read-only and serve read surfaces.

use std::process::ExitCode;

use clap::ArgMatches;

/// Runs the sidecar.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("controller --sidecar")
}
