//! `kordlet status` and `kordlet stops`: what the controller is doing and what is stopped.
//!
//! `status` asks the T0 route for the overview (`GET /api/v2/ask?q=status`). `stops` lists the runs that are blocked,
//! one typed cause each (`GET /api/v2/stops`): the failure class and code, the step that stopped the run and v1's
//! plain words for it. Both reach the controller the way `kordlet ask` does (see `owner::ask`).

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::Value;

use super::ask::{answer, endpoint, failure, fetch, with_endpoint_args};

/// The `status` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("status").about("Show what the controller is doing").arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        ),
    )
}

/// Runs the `status` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let env = |key: &str| std::env::var(key).ok();
    answer(matches, &env, "/api/v2/ask?q=status")
}

/// The `stops` command.
pub fn stops_command() -> Command {
    with_endpoint_args(
        Command::new("stops").about("List what is stopped, one cause each").arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        ),
    )
}

fn text<'v>(doc: &'v Value, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn age(seconds: Option<i64>) -> String {
    match seconds {
        None => "unknown".to_string(),
        Some(s) if s < 60 => format!("{s}s"),
        Some(s) if s < 3600 => format!("{}m", s / 60),
        Some(s) if s < 86_400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        Some(s) => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

/// One stop as a line and its reason: `- Task (run-1), blocked 25m: quota.window_exhausted at implement`.
fn render_stop(stop: &Value) -> String {
    let cause = match (stop.get("cause"), text(stop, "gate")) {
        (Some(c), _) if c.is_object() => format!("{}.{}", text(c, "class"), text(c, "code")),
        (_, gate) if !gate.is_empty() => format!("gate.{gate}"),
        _ => "unclassified".to_string(),
    };
    let stage = match text(stop, "stage") {
        "" => String::new(),
        stage => format!(" at {stage}"),
    };
    let mut out = format!(
        "- {} ({}), blocked {}: {cause}{stage}",
        text(stop, "task"),
        text(stop, "run_id"),
        age(stop.get("blocked_for_s").and_then(Value::as_i64))
    );
    let because: String = text(stop, "because").chars().take(200).collect();
    if !because.is_empty() {
        out.push_str(&format!("\n  {because}"));
    }
    out
}

/// The text of the stops answer.
pub fn render_stops(answer: &Value) -> String {
    let count = answer.get("count").and_then(Value::as_i64).unwrap_or(0);
    if count == 0 {
        return "Nothing is stopped.".to_string();
    }
    let unclassified = answer.get("unclassified").and_then(Value::as_i64).unwrap_or(0);
    let mut lines = vec![format!(
        "{count} blocked run{} ({unclassified} without a typed cause):",
        if count == 1 { "" } else { "s" }
    )];
    for stop in answer.get("stops").and_then(Value::as_array).into_iter().flatten() {
        lines.push(render_stop(stop));
    }
    lines.join("\n")
}

/// Runs the `stops` command.
pub fn run_stops(matches: &ArgMatches) -> ExitCode {
    let env = |key: &str| std::env::var(key).ok();
    let endpoint = match endpoint(matches, &env) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("kordlet: {error}");
            return ExitCode::from(2);
        }
    };
    match fetch(&endpoint, "/api/v2/stops") {
        Ok((200, body)) => {
            if matches.get_flag("json") {
                println!("{}", serde_json::to_string_pretty(&body).unwrap_or_default());
            } else {
                println!("{}", render_stops(&body));
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("kordlet: {}", failure(status, &body));
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("kordlet: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn both_commands_take_the_endpoint_flags_and_json() {
        for command in [command(), stops_command()] {
            command.clone().debug_assert();
            let m = command.get_matches_from(["x", "--url", "http://127.0.0.1:1", "--token-file", "/t", "--json"]);
            assert!(m.get_flag("json"));
            assert_eq!(
                m.get_one::<String>("url").map(String::as_str),
                Some("http://127.0.0.1:1")
            );
        }
    }

    #[test]
    fn stops_are_listed_with_their_typed_cause() {
        let answer = json!({"count": 2, "unclassified": 1, "stops": [
            {"task": "Fix the login page", "run_id": "run-2", "blocked_for_s": 1500, "stage": "implement",
             "cause": {"class": "quota", "code": "window_exhausted"}, "because": "You hit your usage limit."},
            {"task": "Ship the release", "run_id": "run-4", "blocked_for_s": 90_000, "stage": "",
             "cause": null, "gate": "findings", "because": ""},
        ]});
        let text = render_stops(&answer);
        assert!(text.starts_with("2 blocked runs (1 without a typed cause):"), "{text}");
        assert!(text.contains("- Fix the login page (run-2), blocked 25m: quota.window_exhausted at implement"));
        assert!(text.contains("\n  You hit your usage limit."));
        assert!(text.contains("- Ship the release (run-4), blocked 1d 1h: gate.findings"));
        assert_eq!(render_stops(&json!({"count": 0})), "Nothing is stopped.");
    }

    #[test]
    fn ages_read_naturally() {
        assert_eq!(age(None), "unknown");
        assert_eq!(age(Some(5)), "5s");
        assert_eq!(age(Some(125)), "2m");
        assert_eq!(age(Some(3700)), "1h 1m");
        assert_eq!(age(Some(200_000)), "2d 7h");
    }
}
