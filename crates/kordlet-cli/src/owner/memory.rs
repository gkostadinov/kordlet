//! `kordlet memory`, `import` and `export`: memory and knowledge.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `memory` command.
pub fn command() -> Command {
    Command::new("memory").about("Search and inspect memory").arg(
        Arg::new("json")
            .long("json")
            .action(ArgAction::SetTrue)
            .help("Print JSON instead of text"),
    )
}

/// Runs the `memory` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("memory")
}

/// The `import` command.
pub fn import_command() -> Command {
    Command::new("import")
        .about("Import knowledge or an archive")
        .subcommand_required(true)
        .subcommand(
            Command::new("knowledge")
                .about("Import a directory of notes")
                .arg(Arg::new("dir").value_name("DIR").required(true)),
        )
        .subcommand(
            Command::new("archive")
                .about("Import archived conversations")
                .arg(
                    Arg::new("machine")
                        .long("machine")
                        .value_name("ID")
                        .help("Machine that hosts the reader"),
                )
                .arg(
                    Arg::new("project")
                        .long("project")
                        .value_name("ID")
                        .help("Project to import for"),
                )
                .arg(
                    Arg::new("since")
                        .long("since")
                        .value_name("DATE")
                        .help("Only newer than this"),
                )
                .arg(
                    Arg::new("budget")
                        .long("budget")
                        .value_name("AMOUNT")
                        .help("Spending budget"),
                ),
        )
}

/// Runs the `import` command.
pub fn import_run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("import")
}

/// The `export` command.
pub fn export_command() -> Command {
    Command::new("export")
        .about("Export knowledge")
        .subcommand_required(true)
        .subcommand(
            Command::new("knowledge")
                .about("Write the notes that memory generates")
                .arg(Arg::new("dir").value_name("DIR").required(true)),
        )
}

/// Runs the `export` command.
pub fn export_run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("export")
}
