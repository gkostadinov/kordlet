//! `kordlet time [--card <id> | --week]`: where the time went, through `GET /api/v2/time` (BUILD_PLAN P10-06).
//! Without a flag, the current ISO week; `--week` is the last one.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::Value;

use super::ask::{encode, fetch, with_endpoint_args};
use super::card::{print, resolve};

/// The `time` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("time")
            .about("Show where the time went")
            .arg(
                Arg::new("card")
                    .long("card")
                    .value_name("CARD")
                    .conflicts_with("week")
                    .help("A card id"),
            )
            .arg(
                Arg::new("week")
                    .long("week")
                    .action(ArgAction::SetTrue)
                    .help("The last week (default: this week)"),
            )
            .arg(
                Arg::new("json")
                    .long("json")
                    .action(ArgAction::SetTrue)
                    .help("Print JSON instead of text"),
            ),
    )
}

/// The query of the time route from the flags.
pub fn path(m: &ArgMatches) -> String {
    match m.get_one::<String>("card") {
        Some(card) => format!("/api/v2/time?card={}", encode(card)),
        None if m.get_flag("week") => "/api/v2/time?week=last".into(),
        None => "/api/v2/time?week=current".into(),
    }
}

fn hours(seconds: f64) -> String {
    if seconds >= 3600.0 {
        format!("{:.1} h", seconds / 3600.0)
    } else {
        format!("{:.0} min", seconds / 60.0)
    }
}

/// Totals per kind of span, largest first.
pub fn render_time(body: &Value) -> String {
    let totals = body
        .get("totals")
        .or_else(|| body.get("by_kind"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut rows: Vec<(String, f64)> = totals
        .iter()
        .filter_map(|(k, v)| {
            v.as_f64()
                .or_else(|| v.get("seconds").and_then(Value::as_f64))
                .map(|s| (k.clone(), s))
        })
        .collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    if rows.is_empty() {
        return "No time recorded.\n".into();
    }
    rows.iter().map(|(k, s)| format!("{k:<16} {}\n", hours(*s))).collect()
}

/// Runs the `time` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let ep = match resolve(matches) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    print(
        fetch(&ep, &path(matches)),
        &[200],
        matches.get_flag("json"),
        render_time,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_flags_choose_the_card_or_the_week_and_totals_render_largest_first() {
        let m = |args: &[&str]| command().try_get_matches_from(args.to_vec()).unwrap();
        assert_eq!(path(&m(&["time"])), "/api/v2/time?week=current");
        assert_eq!(path(&m(&["time", "--week"])), "/api/v2/time?week=last");
        assert_eq!(path(&m(&["time", "--card", "card 1"])), "/api/v2/time?card=card%201");
        assert!(
            command()
                .try_get_matches_from(["time", "--card", "c", "--week"])
                .is_err()
        );
        let text = render_time(&json!({"totals": {"queue": 600.0, "agent": 7200.0}}));
        assert_eq!(text, "agent            2.0 h\nqueue            10 min\n");
    }
}
