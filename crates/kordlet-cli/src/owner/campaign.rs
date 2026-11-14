//! `kordlet campaign brief <id>`: what a session of a campaign is told at its start, through
//! `GET /api/v2/campaigns/<id>/brief` (BUILD_PLAN P10-06).

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::Value;

use super::ask::{encode, fetch, with_endpoint_args};
use super::card::{print, resolve};

/// The `campaign` command.
pub fn command() -> Command {
    Command::new("campaign")
        .about("Show campaigns")
        .subcommand_required(true)
        .subcommand(with_endpoint_args(
            Command::new("brief")
                .about("Show the derived brief of a campaign")
                .arg(Arg::new("id").value_name("ID").help("The campaign id").required(true))
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Print JSON instead of text"),
                ),
        ))
}

/// The brief for a terminal.
pub fn render_brief(b: &Value) -> String {
    let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default();
    let list = |k: &str| -> Vec<String> {
        b.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let mut out = format!("{} ({})\n", s("objective"), s("status"));
    let trials = b
        .get("open_trials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !trials.is_empty() {
        out.push_str("Open trials:\n");
        for t in trials {
            let f = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
            out.push_str(&format!("  {} {} -> {}\n", f("id"), f("state"), f("next_state")));
        }
    }
    for (title, key) in [("Waiting on you", "open_human_actions"), ("Invariants", "invariants")] {
        let items = list(key);
        if !items.is_empty() {
            out.push_str(&format!("{title}:\n"));
            for i in items {
                out.push_str(&format!("  - {i}\n"));
            }
        }
    }
    out
}

/// Runs the `campaign` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let Some(("brief", m)) = matches.subcommand() else {
        return ExitCode::from(2);
    };
    let ep = match resolve(m) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let id = m.get_one::<String>("id").cloned().unwrap_or_default();
    let path = format!("/api/v2/campaigns/{}/brief", encode(&id));
    print(fetch(&ep, &path), &[200], m.get_flag("json"), render_brief)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_brief_renders_its_objective_trials_and_lists() {
        let text = render_brief(&json!({"objective": "Halve build time", "status": "running",
            "open_trials": [{"id": "t1", "state": "running", "next_state": "measured"}],
            "open_human_actions": ["Plug in the bench phone"], "invariants": ["Tests stay green"]}));
        assert_eq!(
            text,
            "Halve build time (running)\nOpen trials:\n  t1 running -> measured\nWaiting on you:\n  - Plug in the bench phone\nInvariants:\n  - Tests stay green\n"
        );
    }
}
