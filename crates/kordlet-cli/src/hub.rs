//! `kordlet hub`: the hub-v1 verb command line.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `hub` command.
pub fn command() -> Command {
    Command::new("hub")
        .about("Run a hub verb against the hub file layout")
        .arg(
            Arg::new("root")
                .long("root")
                .value_name("DIR")
                .help("Root of the hub tree"),
        )
        .arg(
            Arg::new("machine")
                .long("machine")
                .value_name("ID")
                .help("Machine id of the caller"),
        )
        .arg(
            Arg::new("verb")
                .value_name("VERB")
                .num_args(0..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .help("The verb and its arguments"),
        )
}

/// Runs the `hub` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("hub")
}
