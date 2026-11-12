//! `kordlet sandbox-exec`: applies an OS sandbox profile and runs a command.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `sandbox-exec` command.
pub fn command() -> Command {
    Command::new("sandbox-exec")
        .about("Run a command under an OS sandbox profile")
        .arg(
            Arg::new("probe")
                .long("probe")
                .action(ArgAction::SetTrue)
                .help("Try to connect out and report whether the sandbox stopped it"),
        )
        .arg(
            Arg::new("profile")
                .long("profile")
                .value_name("PATH")
                .help("Sandbox profile to apply"),
        )
        .arg(
            Arg::new("command")
                .value_name("COMMAND")
                .num_args(0..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .help("The command to run"),
        )
}

/// Runs the `sandbox-exec` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("sandbox-exec")
}
