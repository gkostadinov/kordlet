//! `kordlet kit`: what the self-improvement loop changed, and how to undo it (`ARCHITECTURE.md` 7.8, P7-09).
//!
//! - `kordlet kit log`: every champion move, newest first (`GET /api/v2/learning/changed`);
//! - `kordlet kit rollback <id>`: undoes a scope's latest move (`POST /api/v2/learning/<id>/undo`);
//! - `kordlet kit mode <scope> <off|observe|shadow|auto>`: sets a scope's learning mode (`POST /api/v2/learning/mode`);
//!   a refusal says what is missing (custody isolation, a passing power test);
//! - `kordlet kit modes`: every scope's learning mode and the power test the eval role reported
//!   (`GET /api/v2/learning/modes`);
//! - `kordlet kit replay-owner <worker> <uid|none>`: records the owner's login uid on an enrolled worker's host, which
//!   no candidate replay there may run as (`POST /api/v2/machines/<worker>/replay-owner`); a worker without one runs
//!   no replay;
//! - `kordlet kit diff <a> <b> --store <dir>`: the files two stored variants differ in, read from the kit store's
//!   content directory on this host.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde_json::Value;

use super::ask::{Endpoint, endpoint, failure, fetch, with_endpoint_args};

/// The `kit` command.
pub fn command() -> Command {
    Command::new("kit")
        .about("See what the self-improvement loop changed, and undo it")
        .subcommand_required(true)
        .subcommand(with_endpoint_args(Command::new("log").about("Every kit change, newest first")).arg(json_arg()))
        .subcommand(
            with_endpoint_args(Command::new("rollback").about("Undo a scope's latest kit change"))
                .arg(
                    Arg::new("id")
                        .required(true)
                        .value_name("ID")
                        .help("The change, as kit log shows it"),
                )
                .arg(json_arg()),
        )
        .subcommand(
            with_endpoint_args(Command::new("mode").about("Set a scope's learning mode"))
                .arg(
                    Arg::new("scope")
                        .required(true)
                        .value_name("SCOPE")
                        .help("The kit scope: global, executor:<id>, project:<id> or project:<id>/executor:<id>"),
                )
                .arg(
                    Arg::new("mode")
                        .required(true)
                        .value_name("MODE")
                        .value_parser(["off", "observe", "shadow", "auto"])
                        .help("off, observe, shadow or auto"),
                )
                .arg(json_arg()),
        )
        .subcommand(
            with_endpoint_args(Command::new("modes").about("Every scope's learning mode and its power test"))
                .arg(json_arg()),
        )
        .subcommand(
            with_endpoint_args(
                Command::new("replay-owner")
                    .about("Record your login uid on a worker's host: no candidate replay there runs as it"),
            )
            .arg(
                Arg::new("worker")
                    .required(true)
                    .value_name("WORKER")
                    .help("The enrolled worker's id"),
            )
            .arg(
                Arg::new("uid")
                    .required(true)
                    .value_name("UID")
                    .help("Your login uid on that host (`id -u`), or `none` to forget it"),
            )
            .arg(json_arg()),
        )
        .subcommand(
            Command::new("diff")
                .about("The files two kit variants differ in")
                .arg(Arg::new("a").required(true).value_name("VARIANT"))
                .arg(Arg::new("b").required(true).value_name("VARIANT"))
                .arg(
                    Arg::new("store")
                        .long("store")
                        .required(true)
                        .value_name("DIR")
                        .value_parser(value_parser!(PathBuf))
                        .help("The kit store's content directory"),
                )
                .arg(json_arg()),
        )
}

fn json_arg() -> Arg {
    Arg::new("json")
        .long("json")
        .action(ArgAction::SetTrue)
        .help("Print JSON instead of text")
}

/// The log as text.
pub fn render_log(body: &Value) -> String {
    let items = body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return "No kit changes yet.".to_string();
    }
    let short = |v: &Value| {
        v.as_str()
            .map_or_else(|| "(none)".to_string(), |s| s.chars().take(12).collect())
    };
    items
        .iter()
        .map(|c| {
            let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or_default();
            let cause = c
                .get("cause")
                .and_then(Value::as_str)
                .map_or_else(String::new, |w| format!(": {w}"));
            format!(
                "{}  {}  {} -> {}  {}{cause}{}",
                s("at"),
                s("scope"),
                short(&c["previous"]),
                short(&c["variant"]),
                s("reason"),
                if c.get("current").and_then(Value::as_bool) == Some(true) {
                    format!("  [undo: kordlet kit rollback {}]", s("id"))
                } else {
                    String::new()
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The scopes' learning modes as text: each scope's mode, and the power test the eval role reported.
pub fn render_modes(body: &Value) -> String {
    let mut out = String::new();
    out.push_str(&match body.get("custody").and_then(Value::as_str) {
        Some("isolated") => "Custody is isolated: shadow and auto may be set.\n".to_string(),
        Some(other) => format!("Custody is {other}: only off and observe may be set.\n"),
        None => "Custody has not been checked yet: only off and observe may be set.\n".to_string(),
    });
    let rows = body
        .get("scopes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if rows.is_empty() {
        out.push_str("No scope has a mode set or a power test yet.");
        return out;
    }
    let target = body.get("power_target").and_then(Value::as_f64).unwrap_or(0.8) * 100.0;
    for r in rows {
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default();
        let power = match r.get("power").filter(|p| !p.is_null()) {
            Some(p) => format!(
                "power {:.0}% at {:.0} replay cases per window ({}; auto needs {target:.0}%)",
                p.get("at_volume").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
                p.get("volume").and_then(Value::as_f64).unwrap_or(0.0),
                if p.get("passes").and_then(Value::as_bool) == Some(true) {
                    "passes"
                } else {
                    "does not pass"
                }
            ),
            None => "no power test reported yet".to_string(),
        };
        out.push_str(&format!("{}: {}; {power}\n", s("scope"), s("mode")));
    }
    out.trim_end().to_string()
}

/// The paths two trees differ in: `(path, how)` with `added`, `removed` or `changed`.
pub fn diff_paths(a: &kordlet_kit::format::KitTree, b: &kordlet_kit::format::KitTree) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for (p, f) in a.iter() {
        match b.get(p) {
            None => out.push((p.to_string(), "removed")),
            Some(g) if g.bytes() != f.bytes() => out.push((p.to_string(), "changed")),
            Some(_) => {}
        }
    }
    for (p, _) in b.iter() {
        if a.get(p).is_none() {
            out.push((p.to_string(), "added"));
        }
    }
    out.sort();
    out
}

fn post(endpoint: &Endpoint, path: &str, body: &Value) -> Result<(u16, Value), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    runtime.block_on(async {
        let client = Client::new(NetPolicy::new());
        let grant = LiveGrant::issue("owner command");
        let request = Request::post(&format!("{}{}", endpoint.url, path))
            .and_then(|r| r.bearer(&endpoint.token))
            .map_err(|e| e.to_string())?
            .json(body)
            .timeout(Duration::from_secs(15));
        let response = client.send(&grant, request).await.map_err(|e| e.to_string())?;
        Ok((response.status.as_u16(), response.json().unwrap_or(Value::Null)))
    })
}

fn quote(id: &str) -> String {
    id.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn report(result: Result<(u16, Value), String>, json: bool, text: impl Fn(&Value) -> String) -> ExitCode {
    match result {
        Ok((200, body)) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&body).unwrap_or_default());
            } else {
                println!("{}", text(&body));
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("kordlet kit: {}", failure(status, &body));
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("kordlet kit: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the `kit` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let env = |key: &str| std::env::var(key).ok();
    match matches.subcommand() {
        Some(("log", m)) => match endpoint(m, &env) {
            Ok(ep) => report(fetch(&ep, "/api/v2/learning/changed"), m.get_flag("json"), render_log),
            Err(e) => {
                eprintln!("kordlet: {e}");
                ExitCode::from(2)
            }
        },
        Some(("rollback", m)) => {
            let id = m.get_one::<String>("id").cloned().unwrap_or_default();
            match endpoint(m, &env) {
                Ok(ep) => report(
                    post(
                        &ep,
                        &format!("/api/v2/learning/{}/undo", quote(&id)),
                        &serde_json::json!({}),
                    ),
                    m.get_flag("json"),
                    |b| {
                        format!(
                            "{} is back to {}",
                            b.get("scope").and_then(Value::as_str).unwrap_or_default(),
                            b.get("restored")
                                .and_then(Value::as_str)
                                .unwrap_or("the less specific layers")
                        )
                    },
                ),
                Err(e) => {
                    eprintln!("kordlet: {e}");
                    ExitCode::from(2)
                }
            }
        }
        Some(("mode", m)) => {
            let scope = m.get_one::<String>("scope").cloned().unwrap_or_default();
            let mode = m.get_one::<String>("mode").cloned().unwrap_or_default();
            match endpoint(m, &env) {
                Ok(ep) => report(
                    post(
                        &ep,
                        "/api/v2/learning/mode",
                        &serde_json::json!({"scope": scope, "mode": mode}),
                    ),
                    m.get_flag("json"),
                    |b| {
                        let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
                        format!("{} is in {} (was {})", s("scope"), s("mode"), s("previous"))
                    },
                ),
                Err(e) => {
                    eprintln!("kordlet: {e}");
                    ExitCode::from(2)
                }
            }
        }
        Some(("replay-owner", m)) => {
            let worker = m.get_one::<String>("worker").cloned().unwrap_or_default();
            let uid = match m.get_one::<String>("uid").map(String::as_str) {
                Some("none") => Value::Null,
                Some(text) => match text.parse::<u32>() {
                    Ok(uid) => Value::from(uid),
                    Err(_) => {
                        eprintln!("kordlet kit replay-owner: the uid is a number or `none`");
                        return ExitCode::from(2);
                    }
                },
                None => Value::Null,
            };
            match endpoint(m, &env) {
                Ok(ep) => report(
                    post(
                        &ep,
                        &format!("/api/v2/machines/{}/replay-owner", quote(&worker)),
                        &serde_json::json!({"uid": uid}),
                    ),
                    m.get_flag("json"),
                    |b| match b.get("uid").and_then(Value::as_u64) {
                        Some(uid) => format!(
                            "No replay on {} runs as uid {uid}",
                            b.get("worker_id").and_then(Value::as_str).unwrap_or_default()
                        ),
                        None => format!(
                            "{} has no owner uid recorded: it runs no replay",
                            b.get("worker_id").and_then(Value::as_str).unwrap_or_default()
                        ),
                    },
                ),
                Err(e) => {
                    eprintln!("kordlet: {e}");
                    ExitCode::from(2)
                }
            }
        }
        Some(("modes", m)) => match endpoint(m, &env) {
            Ok(ep) => report(fetch(&ep, "/api/v2/learning/modes"), m.get_flag("json"), render_modes),
            Err(e) => {
                eprintln!("kordlet: {e}");
                ExitCode::from(2)
            }
        },
        Some(("diff", m)) => {
            let dir = m.get_one::<PathBuf>("store").cloned().unwrap_or_default();
            let cas = match kordlet_journal::Cas::open(&dir) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("kordlet kit diff: the store cannot be opened: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let store = kordlet_kit::store::KitStore::new(cas);
            let load = |v: &str| store.get(v).ok().flatten();
            let a = m.get_one::<String>("a").cloned().unwrap_or_default();
            let b = m.get_one::<String>("b").cloned().unwrap_or_default();
            let (Some(ta), Some(tb)) = (load(&a), load(&b)) else {
                eprintln!("kordlet kit diff: a variant is not in the store");
                return ExitCode::FAILURE;
            };
            let paths = diff_paths(&ta, &tb);
            if m.get_flag("json") {
                let v: Vec<Value> = paths
                    .iter()
                    .map(|(p, how)| serde_json::json!({"path": p, "change": how}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else if paths.is_empty() {
                println!("The variants are identical.");
            } else {
                for (p, how) in paths {
                    println!("{how:8} {p}");
                }
            }
            ExitCode::SUCCESS
        }
        _ => ExitCode::from(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_kit::format::{KitFile, KitTree};
    use serde_json::json;

    #[test]
    fn the_log_names_the_undo_of_each_latest_change() {
        let body = json!({"items": [
            {"id": "project:demo@2", "scope": "project:demo", "variant": "b".repeat(64), "previous": "a".repeat(64),
             "reason": "promoted", "at": "2026-11-13T10:00:00Z", "current": true},
            {"id": "project:demo@1", "scope": "project:demo", "variant": "a".repeat(64), "previous": null,
             "reason": "promoted", "at": "2026-11-12T10:00:00Z", "current": false}]});
        let text = render_log(&body);
        assert!(text.contains("aaaaaaaaaaaa -> bbbbbbbbbbbb  promoted  [undo: kordlet kit rollback project:demo@2]"));
        assert!(text.lines().nth(1).unwrap().contains("(none) -> aaaaaaaaaaaa"));
        assert_eq!(render_log(&json!({"items": []})), "No kit changes yet.");
        let rolled = json!({"items": [{"id": "global@3", "scope": "global", "variant": null, "previous": "b".repeat(64),
            "reason": "rolled_back", "at": "2026-11-14T10:00:00Z", "current": true,
            "cause": "Rolled back kit bbbbbbbbbbbb in its canary: first-pass test failures rose after 9 cards."}]});
        assert!(
            render_log(&rolled).contains("rolled_back: Rolled back kit bbbbbbbbbbbb in its canary"),
            "the log says why in plain words"
        );
        assert_eq!(quote("project:demo@2"), "project%3Ademo%402");
        let root = command();
        for sub in ["log", "rollback", "diff", "mode", "modes"] {
            assert!(root.find_subcommand(sub).is_some(), "{sub}");
        }
    }

    #[test]
    fn the_modes_say_each_scopes_mode_and_its_power_test() {
        let body = json!({"custody": "isolated", "power_target": 0.8, "scopes": [
            {"scope": "project:demo", "mode": "auto", "power": {"at_volume": 0.85, "volume": 62.4, "passes": true}},
            {"scope": "global", "mode": "observe", "power": null}]});
        let text = render_modes(&body);
        assert!(text.starts_with("Custody is isolated"), "{text}");
        assert!(text.contains("project:demo: auto; power 85% at 62 replay cases per window (passes; auto needs 80%)"));
        assert!(text.contains("global: observe; no power test reported yet"));
        let shared = render_modes(&json!({"custody": "shared_user", "scopes": []}));
        assert!(
            shared.contains("only off and observe") && shared.contains("No scope"),
            "{shared}"
        );
        assert!(render_modes(&json!({"custody": null, "scopes": []})).contains("not been checked"));
        let root = command();
        let parsed = root
            .clone()
            .try_get_matches_from(["kit", "mode", "project:demo", "auto"])
            .unwrap();
        assert_eq!(parsed.subcommand_name(), Some("mode"));
        assert!(
            root.try_get_matches_from(["kit", "mode", "project:demo", "fast"])
                .is_err(),
            "only the four modes"
        );
    }

    #[test]
    fn diff_names_added_removed_and_changed_files() {
        let mut a = KitTree::new();
        a.insert("guardrails.md", KitFile::text("- [G1] one"));
        a.insert("tools.md", KitFile::text("t"));
        let mut b = KitTree::new();
        b.insert("guardrails.md", KitFile::text("- [G1] two"));
        b.insert("playbook.md", KitFile::text("p"));
        assert_eq!(
            diff_paths(&a, &b),
            [
                ("guardrails.md".to_string(), "changed"),
                ("playbook.md".to_string(), "added"),
                ("tools.md".to_string(), "removed")
            ]
        );
    }
}
