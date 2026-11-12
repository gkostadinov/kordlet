//! `kordlet quota`: shows quota windows.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `quota` command.
pub fn command() -> Command {
    Command::new("quota").about("Show quota windows").arg(
        Arg::new("json")
            .long("json")
            .action(ArgAction::SetTrue)
            .help("Print JSON instead of text"),
    )
}

/// Runs the `quota` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("quota")
}
