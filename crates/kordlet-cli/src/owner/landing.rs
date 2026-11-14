//! `kordlet landing <target>`: a target's landing train, through `GET /api/v2/landing/<target>` (BUILD_PLAN P10-06).

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::Value;

use super::ask::{encode, fetch, with_endpoint_args};
use super::card::{print, resolve};

/// The `landing` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("landing")
            .about("Show the landing train of a target (owner/repo#branch)")
            .arg(
                Arg::new("target")
                    .value_name("TARGET")
                    .help("The target")
                    .required(true),
            )
            .arg(
                Arg::new("json")
                    .long("json")
                    .action(ArgAction::SetTrue)
                    .help("Print JSON instead of text"),
            ),
    )
}

/// The train for a terminal: the open entries in queue order (the one in its critical section marked), then the
/// latest finished ones.
pub fn render_train(train: &Value) -> String {
    let list = |k: &str| train.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let (open, finished) = (list("open"), list("finished"));
    if open.is_empty() && finished.is_empty() {
        return "The train is empty.\n".into();
    }
    let s = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
    let line = |e: &Value| {
        let mark = if e.get("critical").and_then(Value::as_bool) == Some(true) {
            "*"
        } else {
            " "
        };
        let head: String = s(e, "head").chars().take(12).collect();
        format!("{mark} {:<12} {:<24} {head}\n", s(e, "state"), s(e, "card_id"))
    };
    let mut out = String::new();
    if !open.is_empty() {
        out.push_str("Open:\n");
        out.extend(open.iter().map(line));
    }
    if !finished.is_empty() {
        out.push_str("Finished:\n");
        out.extend(finished.iter().map(line));
    }
    out
}

/// Runs the `landing` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let ep = match resolve(matches) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let target = matches.get_one::<String>("target").cloned().unwrap_or_default();
    let path = format!("/api/v2/landing/{}", encode(&target));
    print(fetch(&ep, &path), &[200], matches.get_flag("json"), render_train)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_train_lists_open_entries_then_finished_ones() {
        let text = render_train(&json!({"target": "acme/demo#main",
            "open": [{"state": "pushing", "card_id": "card-1", "head": "abcdef0123456789", "critical": true}],
            "finished": [{"state": "landed", "card_id": "card-0", "head": "0123", "critical": false}]}));
        assert_eq!(
            text,
            "Open:\n* pushing      card-1                   abcdef012345\nFinished:\n  landed       card-0                   0123\n"
        );
        assert_eq!(
            render_train(&json!({"open": [], "finished": []})),
            "The train is empty.\n"
        );
    }
}
