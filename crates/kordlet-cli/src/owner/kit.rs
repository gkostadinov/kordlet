//! `kordlet kit`: what the self-improvement loop changed, and how to undo it (`ARCHITECTURE.md` 7.8, P7-09).
//!
//! - `kordlet kit log`: every champion move, newest first (`GET /api/v2/learning/changed`);
//! - `kordlet kit rollback <id>`: undoes a scope's latest move (`POST /api/v2/learning/<id>/undo`);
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

fn post(endpoint: &Endpoint, path: &str) -> Result<(u16, Value), String> {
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
            .json(&serde_json::json!({}))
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
                    post(&ep, &format!("/api/v2/learning/{}/undo", quote(&id))),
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
        for sub in ["log", "rollback", "diff"] {
            assert!(root.find_subcommand(sub).is_some(), "{sub}");
        }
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
