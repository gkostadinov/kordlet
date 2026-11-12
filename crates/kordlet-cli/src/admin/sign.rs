//! `kordlet admin sign-release`: asks the custody process to sign a release manifest.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `sign-release` command.
pub fn command() -> Command {
    Command::new("sign-release")
        .about("Sign a release manifest through the custody process")
        .arg(
            Arg::new("manifest")
                .long("manifest")
                .value_name("PATH")
                .help("The unsigned manifest"),
        )
}

/// Runs the `sign-release` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("sign-release")
}
