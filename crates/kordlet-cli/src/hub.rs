//! `kordlet hub`: the hub-v1 verb command line, and `kordlet hub --shim <CONFIG>`, which prints the shared entry-point
//! shim (`kordlet_hub::shim`) the owner installs at stage H2 and switches between modes later
//! (`docs/v2/hub-compat.md`). Rendering writes nothing: installing the shim on the share stays the owner's step.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use kordlet_hub::shim::{Mode, ShimConfig};
use serde::Deserialize;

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
        // `--shim` shares no prefix with `--root` or `--machine`, so every abbreviation v1 accepts keeps its meaning.
        .arg(
            Arg::new("shim")
                .long("shim")
                .value_name("CONFIG")
                .conflicts_with_all(["root", "machine", "verb"])
                .help("Print the shared entry-point shim rendered from a TOML file; writes nothing"),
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
/// `~/.config/kordlet/hub.toml`), then the verb. With `--shim`, prints the rendered shim instead.
pub fn run(matches: &ArgMatches) -> ExitCode {
    if let Some(path) = matches.get_one::<String>("shim") {
        return match std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {path}: {e}"))
            .and_then(|text| render_shim(&text))
        {
            Ok(shim) => {
                print!("{shim}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{}", error_line(&e));
                ExitCode::from(2)
            }
        };
    }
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

/// The shim configuration file: every machine id of the hub, the ids that use `kordlet hub`, the mode of each verb
/// class (`legacy`, `file` or `controller`; `legacy` when left out) and the absolute path of `kordlet` on the
/// machines that run the shim.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShimFile {
    machines: Vec<String>,
    #[serde(default)]
    enabled: Vec<String>,
    #[serde(default)]
    read: ShimMode,
    #[serde(default)]
    append: ShimMode,
    #[serde(default)]
    exclusive: ShimMode,
    kordlet: String,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ShimMode {
    #[default]
    Legacy,
    File,
    Controller,
}

impl From<ShimMode> for Mode {
    fn from(m: ShimMode) -> Mode {
        match m {
            ShimMode::Legacy => Mode::Legacy,
            ShimMode::File => Mode::File,
            ShimMode::Controller => Mode::Controller,
        }
    }
}

/// Renders the shim from the text of a configuration file, under every rule of [`kordlet_hub::shim::render`]
/// (controller mode only with every machine enabled and exclusive verbs in controller mode). An enabled id that is
/// not among the machines is refused, so a typo cannot leave a machine on the original code unnoticed.
fn render_shim(text: &str) -> Result<String, String> {
    let file: ShimFile = toml::from_str(text).map_err(|e| format!("shim configuration: {}", e.message()))?;
    let unknown: Vec<&str> = file
        .enabled
        .iter()
        .filter(|m| !file.machines.contains(m))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "enabled names machines not in `machines`: {}",
            unknown.join(", ")
        ));
    }
    kordlet_hub::shim::render(&ShimConfig {
        enabled: file.enabled,
        machines: file.machines,
        read: file.read.into(),
        append: file.append.into(),
        exclusive: file.exclusive.into(),
        kordlet: file.kordlet,
    })
    .map_err(|e| e.to_string())
}

/// The hub's error line, in the verbs' shape and key order: `{"error": ..., "command": "hub"}`.
fn error_line(message: &str) -> String {
    let text = serde_json::Value::from(message).to_string();
    format!("{{\"error\": {text}, \"command\": \"hub\"}}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "machines = [\"host-a\", \"worker-1\"]\nkordlet = \"/usr/local/bin/kordlet\"\n";

    #[test]
    fn the_shim_renders_from_a_configuration_file_with_legacy_as_the_default_mode() {
        let shim = render_shim(&format!("{BASE}enabled = [\"host-a\"]\nread = \"file\"\n")).unwrap();
        assert!(shim.contains(r#"["host-a"]"#), "the enable list is in the shim");
        assert!(
            shim.contains(r#"["host-a", "worker-1"]"#),
            "every machine is in the shim"
        );
        assert!(shim.contains(r#""read": "file""#) && shim.contains(r#""exclusive": "legacy""#));
        assert!(shim.contains("/usr/local/bin/kordlet"));
        assert!(
            !shim.contains("@ENABLED@") && !shim.contains("@MODES@"),
            "every placeholder is filled"
        );
        let none = render_shim(BASE).unwrap();
        assert!(
            none.contains(r#""append": "legacy""#),
            "every class stays on the original code unless set"
        );
    }

    #[test]
    fn a_shim_that_breaks_a_rule_is_refused() {
        let partial = format!("{BASE}enabled = [\"host-a\"]\nread = \"controller\"\nexclusive = \"controller\"\n");
        assert!(
            render_shim(&partial).unwrap_err().contains("every machine"),
            "controller mode needs every machine"
        );
        let all = format!("{BASE}enabled = [\"host-a\", \"worker-1\"]\nread = \"controller\"\n");
        assert!(
            render_shim(&all).unwrap_err().contains("exclusive"),
            "and exclusive verbs in controller mode"
        );
        let stranger = format!("{BASE}enabled = [\"host-b\"]\n");
        assert!(render_shim(&stranger).unwrap_err().contains("host-b"));
        assert!(
            render_shim(&format!("{BASE}other = 1\n")).is_err(),
            "unknown keys are refused"
        );
        assert!(render_shim(&format!("{BASE}read = \"sometimes\"\n")).is_err());
        assert!(
            render_shim("machines = [\"host-a\"]\nkordlet = \"kordlet\"\n").is_err(),
            "a relative path"
        );
        assert_eq!(error_line("a \"b\""), r#"{"error": "a \"b\"", "command": "hub"}"#);
    }

    #[test]
    fn the_shim_option_keeps_the_abbreviations_v1_accepts() {
        let root = command()
            .try_get_matches_from(["hub", "--ro", "/tmp/hub", "agents"])
            .unwrap();
        assert_eq!(root.get_one::<String>("root").map(String::as_str), Some("/tmp/hub"));
        let r = command()
            .try_get_matches_from(["hub", "--r", "/tmp/hub", "agents"])
            .unwrap();
        assert_eq!(r.get_one::<String>("root").map(String::as_str), Some("/tmp/hub"));
        let machine = command()
            .try_get_matches_from(["hub", "--m", "host-a", "agents"])
            .unwrap();
        assert_eq!(machine.get_one::<String>("machine").map(String::as_str), Some("host-a"));
        let shim = command().try_get_matches_from(["hub", "--shim", "shim.toml"]).unwrap();
        assert_eq!(shim.get_one::<String>("shim").map(String::as_str), Some("shim.toml"));
        assert!(
            command()
                .try_get_matches_from(["hub", "--shim", "shim.toml", "agents"])
                .is_err()
        );
        let verb = command()
            .try_get_matches_from(["hub", "tasks", "--status", "queued"])
            .unwrap();
        assert_eq!(
            verb.get_many::<String>("verb").unwrap().count(),
            3,
            "a verb's own flags stay its own"
        );
    }
}
