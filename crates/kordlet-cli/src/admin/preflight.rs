//! `kordlet admin preflight`: checks that the disk can hold what a flip needs.

use std::path::Path;
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// What the preflight found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightReport;

/// Why the preflight failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightFailure;

/// The `preflight` command.
pub fn command() -> Command {
    Command::new("preflight")
        .about("Check that the disk can hold what a flip needs")
        .arg(
            Arg::new("flip")
                .long("flip")
                .action(ArgAction::SetTrue)
                .help("Also count the pre-flip backup and the mirror"),
        )
}

/// Runs the `preflight` command (the clap entry point; `run` is the library entry other modules call).
pub fn cli(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("preflight")
}

/// Adds up what the data directory needs from the actual sizes and fails unless free space covers it.
#[allow(unused)]
pub fn run(data_dir: &Path, v1_db: Option<&Path>, flip: bool) -> Result<PreflightReport, PreflightFailure> {
    todo!()
}
