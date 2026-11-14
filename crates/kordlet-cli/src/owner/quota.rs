//! `kordlet quota`: the account pool and its quota windows, through `GET /api/v2/accounts` (BUILD_PLAN P10-06).

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::Value;

use super::ask::{fetch, with_endpoint_args};
use super::card::{print, resolve};

/// The `quota` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("quota").about("Show quota windows").arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        ),
    )
}

/// One line per account window: how much is used and when it resets.
pub fn render_accounts(body: &Value) -> String {
    let accounts = body
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if accounts.is_empty() {
        return "No accounts are defined.\n".into();
    }
    let mut out = String::new();
    for a in &accounts {
        let id = a.get("id").and_then(Value::as_str).unwrap_or("-");
        let provider = a.get("provider").and_then(Value::as_str).unwrap_or("-");
        out.push_str(&format!("{id} ({provider})\n"));
        let windows = a.get("windows").and_then(Value::as_array).cloned().unwrap_or_default();
        for w in windows {
            let name = w.get("name").and_then(Value::as_str).unwrap_or("-");
            let used = w
                .get("utilization_pct")
                .and_then(Value::as_f64)
                .map_or("unknown".to_string(), |p| format!("{p:.0}% used"));
            out.push_str(&format!("  {name:<10} {used}\n"));
        }
    }
    out
}

/// Runs the `quota` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let ep = match resolve(matches) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    print(
        fetch(&ep, "/api/v2/accounts"),
        &[200],
        matches.get_flag("json"),
        render_accounts,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accounts_render_one_line_per_window() {
        let text = render_accounts(&json!({"accounts": [{"id": "max", "provider": "claude-code",
            "windows": [{"name": "five_hour", "utilization_pct": 40.0}, {"name": "seven_day", "utilization_pct": null}]}]}));
        assert_eq!(text, "max (claude-code)\n  five_hour  40% used\n  seven_day  unknown\n");
        assert_eq!(render_accounts(&json!({"accounts": []})), "No accounts are defined.\n");
    }
}
