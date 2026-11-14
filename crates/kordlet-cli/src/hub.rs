//! `kordlet hub`: the hub-v1 verb command line.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `hub` command.
pub fn command() -> Command {
    Command::new("hub")
        .about("Run a hub verb against the hub file layout")
        // argparse reads `--ro` as `--root`.
        .infer_long_args(true)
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

/// Runs the `hub` command: the configuration of this machine (`$KORDLET_HUB_CONFIG` or
/// `~/.config/kordlet/hub.toml`), then the verb.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let config = match kordlet_hub::cli::HubConfig::load(kordlet_hub::cli::HubConfig::locate().as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "{{\"error\": \"hub configuration: {}\", \"command\": \"hub\"}}",
                e.replace('"', "'")
            );
            return ExitCode::from(2);
        }
    };
    let argv: Vec<String> = matches
        .get_many::<String>("verb")
        .map(|v| v.cloned().collect())
        .unwrap_or_default();
    // `controller` mode reaches the controller's hub endpoint; only then is a network grant issued.
    let backend = std::env::var_os("KORDLET_HUB_BACKEND");
    let grant = (kordlet_hub::cli::route(backend.as_deref()) == kordlet_hub::cli::Route::Controller)
        .then(|| kordlet_net::LiveGrant::issue("hub verb to the controller"));
    let code = kordlet_hub::cli::main_with(
        &config,
        matches.get_one::<String>("root").map(String::as_str),
        matches.get_one::<String>("machine").map(String::as_str),
        &argv,
        grant.as_ref(),
    );
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
