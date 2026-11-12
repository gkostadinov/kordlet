//! `kordlet admin backup`: writes an online backup.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `backup` command.
pub fn command() -> Command {
    Command::new("backup")
        .about("Write an online backup")
        .arg(
            Arg::new("output")
                .long("output")
                .value_name("PATH")
                .help("Where to write the backup")
                .required(true),
        )
        .arg(
            Arg::new("ship-to")
                .long("ship-to")
                .value_name("HOST:PATH")
                .help("Copy the backup to another host"),
        )
}

/// Runs the `backup` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("backup")
}
