//! `kordlet admin import-v1`: imports a v1 database.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `import-v1` command.
pub fn command() -> Command {
    Command::new("import-v1")
        .about("Import a v1 database")
        .arg(
            Arg::new("db")
                .long("db")
                .value_name("PATH")
                .help("The v1 database")
                .required(true),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Report what would be imported"),
        )
}

/// Runs the `import-v1` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("import-v1")
}
