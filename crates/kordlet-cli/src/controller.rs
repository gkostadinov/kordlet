//! `kordlet controller`: runs the controller, or the read-only sidecar next to a v1 hub.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `controller` command.
pub fn command() -> Command {
    let cmd = Command::new("controller")
        .about("Run the controller, or the read-only sidecar next to a v1 hub")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .help("Path of kordlet.toml"),
        )
        .arg(
            Arg::new("sidecar")
                .long("sidecar")
                .action(ArgAction::SetTrue)
                .help("Import and tail a v1 database read-only"),
        )
        .arg(
            Arg::new("v1-db")
                .long("v1-db")
                .value_name("PATH")
                .help("The v1 database to import and tail"),
        )
        .arg(
            Arg::new("listen")
                .long("listen")
                .value_name("ADDR")
                .help("Address the sidecar serves on"),
        );
    #[cfg(feature = "test-clock")]
    let cmd = cmd.arg(
        Arg::new("test-clock")
            .long("test-clock")
            .action(ArgAction::SetTrue)
            .help("Read the clock from the test control file"),
    );
    cmd
}

/// Runs the `controller` command; `--sidecar` is handed to the sidecar.
pub fn run(matches: &ArgMatches) -> ExitCode {
    if matches.get_flag("sidecar") {
        return crate::sidecar::run(matches);
    }
    crate::not_built("controller")
}
