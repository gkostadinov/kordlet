//! `kordlet schema-dump`: writes the JSON schemas that `cargo xtask gen` turns into TypeScript.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `schema-dump` command.
pub fn command() -> Command {
    Command::new("schema-dump")
        .about("Write the JSON schemas of the API and the events")
        .arg(
            Arg::new("out")
                .long("out")
                .value_name("DIR")
                .help("Directory to write into"),
        )
}

/// Runs the `schema-dump` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("schema-dump")
}
