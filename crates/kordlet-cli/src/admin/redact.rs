//! `kordlet admin redact-event`: replaces one event payload with a tombstone.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `redact-event` command.
pub fn command() -> Command {
    Command::new("redact-event")
        .about("Redact one event")
        .arg(
            Arg::new("seq")
                .value_name("SEQ")
                .help("Sequence number of the event")
                .required(true),
        )
        .arg(
            Arg::new("reason")
                .long("reason")
                .value_name("TEXT")
                .help("Why the event is redacted")
                .required(true),
        )
}

/// Runs the `redact-event` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("redact-event")
}
