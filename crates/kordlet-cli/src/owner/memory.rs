//! `kordlet memory`, `import` and `export`: memory and knowledge (BUILD_PLAN P6-05), through the owner's memory API.
//!
//! - `kordlet memory search <question>`, `show <fact>`, `disputes`, `notes`: read memory.
//! - `kordlet memory confirm <preference>`, `invalidate <fact> --reason <text>`, `purge <fact>`: the owner's
//!   corrections (P6-03, P6-01).
//! - `kordlet import knowledge <dir>`: reads the `*.md` notes of a directory on this machine and sends them to the
//!   controller, which records each line as an owner-stated fact (stale until re-verified); a line of an exported
//!   note that was edited by hand comes back as a candidate, never a fact.
//! - `kordlet import history <path-or-source>`: reads v1's session-history rows from v1's state on this machine (its
//!   `controller.sqlite3`, or the state directory that holds it, as v1's store opens it) and sends their metadata
//!   (title, counts, follow-up locator) to the controller, which records each as an episode of its project. No
//!   conversation text is read or sent.
//! - `kordlet export knowledge <dir>`: writes the notes memory generates into a directory on this machine.
//! - `kordlet import archive [--machine] [--project] [--since] [--budget]`: queues the archive import on the machine
//!   that hosts the private transcript reader (P6-06); the worker there reads, summarises and sends back summaries,
//!   entities and locators only.
//!
//! The directory or source is always an argument.

use std::path::Path;
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use super::ask::{encode, fetch, new_key, send, with_endpoint_args};
use super::card::{print, resolve};

fn json_flag() -> Arg {
    Arg::new("json")
        .long("json")
        .action(ArgAction::SetTrue)
        .help("Print JSON instead of text")
}

fn scope_arg() -> Arg {
    Arg::new("scope")
        .long("scope")
        .value_name("SCOPE")
        .help("global (the default) or project:<id>")
}

/// The `memory` command.
pub fn command() -> Command {
    Command::new("memory")
        .about("Search and inspect memory")
        .subcommand_required(true)
        .subcommand(with_endpoint_args(
            Command::new("search")
                .about("Search the facts memory holds")
                .arg(Arg::new("question").value_name("QUESTION").required(true))
                .arg(
                    Arg::new("limit")
                        .long("limit")
                        .value_name("N")
                        .value_parser(clap::value_parser!(u16).range(1..=50))
                        .help("At most this many facts (1–50, default 10)"),
                )
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("show")
                .about("Show one fact")
                .arg(Arg::new("fact").value_name("FACT").required(true))
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("disputes")
                .about("Facts that contradict each other")
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("notes")
                .about("Notes sessions left for consolidation")
                .arg(
                    Arg::new("scope")
                        .long("scope")
                        .value_name("SCOPE")
                        .help("global, project:<id>, machine:<id>, target:<id> or task:<id>"),
                )
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("confirm")
                .about("Confirm a preference memory heard you state (it becomes an owner-stated fact)")
                .arg(Arg::new("preference").value_name("PREFERENCE").required(true))
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("invalidate")
                .about("Mark a fact as no longer holding from now on (history keeps it)")
                .arg(Arg::new("fact").value_name("FACT").required(true))
                .arg(
                    Arg::new("reason")
                        .long("reason")
                        .value_name("TEXT")
                        .required(true)
                        .help("Why it no longer holds (1–500 characters)"),
                )
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("purge")
                .about("Remove a fact and its older wordings for good, leaving only a tombstone")
                .arg(Arg::new("fact").value_name("FACT").required(true))
                .arg(json_flag()),
        ))
}

/// The answer of a confirm, an invalidation or a purge, in one line.
pub fn render_correction(body: &Value) -> String {
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or_default();
    match s("status") {
        "purged" => format!("purged {} (tombstone {})", s("fact_id"), s("tombstone")),
        status => format!("{status} {}", s("fact_id")),
    }
}

/// The path and body of a confirm, an invalidation or a purge.
pub fn correction(name: &str, m: &ArgMatches) -> Option<(String, Value)> {
    let arg = |k: &str| m.get_one::<String>(k).map(String::as_str).unwrap_or_default();
    match name {
        "confirm" => Some((
            format!("/api/v2/memory/preferences/{}/confirm", encode(arg("preference"))),
            json!({}),
        )),
        "invalidate" => Some((
            format!("/api/v2/memory/facts/{}/invalidate", encode(arg("fact"))),
            json!({"reason": arg("reason")}),
        )),
        "purge" => Some((format!("/api/v2/memory/facts/{}/purge", encode(arg("fact"))), json!({}))),
        _ => None,
    }
}

/// One fact on one line: its statement, subject, trust and id.
pub fn fact_line(f: &Value) -> String {
    let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("-");
    format!(
        "{} — {} ({}, {}) [{}]",
        s("statement"),
        s("subject"),
        s("trust"),
        s("scope"),
        s("id")
    )
}

/// Search hits, one per line.
pub fn render_search(body: &Value) -> String {
    let items = body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return "Nothing in memory matches.\n".into();
    }
    items
        .iter()
        .map(|h| format!("{}\n", fact_line(h.get("fact").unwrap_or(&Value::Null))))
        .collect()
}

/// One fact with its windows.
pub fn render_fact(f: &Value) -> String {
    let mut out = format!("{}\n", fact_line(f));
    if let Some(s) = f.get("supersedes").and_then(Value::as_str) {
        out.push_str(&format!("  supersedes {s}\n"));
    }
    if let Some(d) = f.get("disputed_with").and_then(Value::as_str) {
        out.push_str(&format!("  disputed with {d}\n"));
    }
    out
}

/// Each dispute as its two facts.
pub fn render_disputes(body: &Value) -> String {
    let items = body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return "No disputes.\n".into();
    }
    let mut out = String::new();
    for d in items {
        let facts = d.get("facts").and_then(Value::as_array).cloned().unwrap_or_default();
        for (i, f) in facts.iter().enumerate() {
            out.push_str(if i == 0 { "  " } else { "  vs " });
            out.push_str(&fact_line(f));
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

/// Notes, one per line with their author.
pub fn render_notes(body: &Value) -> String {
    let items = body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return "No notes.\n".into();
    }
    items
        .iter()
        .map(|n| {
            let s = |k: &str| n.get(k).and_then(Value::as_str).unwrap_or("-");
            format!("{}: {} ({}, {})\n", s("subject"), s("text"), s("author"), s("scope"))
        })
        .collect()
}

/// Runs the `memory` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let Some((name, m)) = matches.subcommand() else {
        return ExitCode::from(2);
    };
    let ep = match resolve(m) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let as_json = m.get_flag("json");
    match name {
        "search" => {
            let q = m.get_one::<String>("question").map(String::as_str).unwrap_or_default();
            let mut path = format!("/api/v2/memory/search?q={}", encode(q));
            if let Some(n) = m.get_one::<u16>("limit") {
                path.push_str(&format!("&limit={n}"));
            }
            print(fetch(&ep, &path), &[200], as_json, render_search)
        }
        "show" => {
            let id = m.get_one::<String>("fact").map(String::as_str).unwrap_or_default();
            print(
                fetch(&ep, &format!("/api/v2/memory/facts/{}", encode(id))),
                &[200],
                as_json,
                render_fact,
            )
        }
        "disputes" => print(fetch(&ep, "/api/v2/memory/disputes"), &[200], as_json, render_disputes),
        "notes" => {
            let path = match m.get_one::<String>("scope") {
                Some(s) => format!("/api/v2/memory/notes?scope={}", encode(s)),
                None => "/api/v2/memory/notes".into(),
            };
            print(fetch(&ep, &path), &[200], as_json, render_notes)
        }
        other => match correction(other, m) {
            Some((path, body)) => print(send(&ep, &path, &body, &new_key()), &[200], as_json, render_correction),
            None => ExitCode::from(2),
        },
    }
}

/// The `import` command.
pub fn import_command() -> Command {
    Command::new("import")
        .about("Import knowledge or an archive")
        .subcommand_required(true)
        .subcommand(with_endpoint_args(
            Command::new("knowledge")
                .about("Import a directory of notes")
                .arg(Arg::new("dir").value_name("DIR").required(true))
                .arg(scope_arg())
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("history")
                .about("Import v1 session history as episodes of their projects (metadata only)")
                .arg(
                    Arg::new("source")
                        .value_name("PATH-OR-SOURCE")
                        .required(true)
                        .help("v1's controller.sqlite3, or the v1 state directory that holds it"),
                )
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("archive")
                .about("Import archived conversations: summaries, entities and locators, read on the reader's machine")
                .arg(
                    Arg::new("machine")
                        .long("machine")
                        .value_name("ID")
                        .help("Machine that hosts the reader (default: the one whose worker reports it)"),
                )
                .arg(
                    Arg::new("project")
                        .long("project")
                        .value_name("ID")
                        .help("Project to import for (default: every project a worker there is enrolled for)"),
                )
                .arg(
                    Arg::new("since")
                        .long("since")
                        .value_name("DATE")
                        .help("Only sessions updated after this date, such as 2026-11-01"),
                )
                .arg(
                    Arg::new("budget")
                        .long("budget")
                        .value_name("SESSIONS")
                        .value_parser(clap::value_parser!(u16).range(1..=500))
                        .help("At most this many sessions summarised, newest first (1-500, default 25)"),
                )
                .arg(json_flag()),
        ))
}

/// The body of `kordlet import archive`: only the options given.
pub fn archive_body(m: &ArgMatches) -> Value {
    let mut body = json!({});
    for key in ["machine", "project", "since"] {
        if let Some(v) = m.get_one::<String>(key) {
            body[key] = json!(v);
        }
    }
    if let Some(b) = m.get_one::<u16>("budget") {
        body["budget"] = json!(b);
    }
    body
}

/// What `kordlet import archive` queued, in one line per project.
pub fn render_archive(body: &Value) -> String {
    let machine = body.get("machine").and_then(Value::as_str).unwrap_or_default();
    let mut out = String::new();
    for q in body.get("queued").and_then(Value::as_array).into_iter().flatten() {
        out.push_str(&format!(
            "Queued the archive import of {} on {machine} (run {}).\n",
            q.get("project").and_then(Value::as_str).unwrap_or_default(),
            q.get("run_id").and_then(Value::as_str).unwrap_or_default()
        ));
    }
    for p in body
        .get("already_queued")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        out.push_str(&format!(
            "{} already has an archive import queued on {machine}.\n",
            p.as_str().unwrap_or_default()
        ));
    }
    if out.is_empty() {
        out.push_str("Nothing was queued.\n");
    }
    out
}

/// The body that sends the notes of `dir`: its own name and each `*.md` file with its text and date.
pub fn import_body(dir: &Path, scope: Option<&str>) -> Result<Value, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(0));
    let notes = kordlet_memory::import::knowledge::read_notes(dir, now)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    if notes.is_empty() {
        return Err(format!("{} holds no .md notes", dir.display()));
    }
    let dir_name = dir
        .canonicalize()
        .ok()
        .and_then(|d| d.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .ok_or_else(|| format!("{} has no name", dir.display()))?;
    let notes: Vec<Value> = notes
        .into_iter()
        .map(|n| json!({"name": n.name, "text": String::from_utf8_lossy(&n.bytes), "modified_us": n.modified_us}))
        .collect();
    let mut body = json!({"dir_name": dir_name, "notes": notes});
    if let Some(s) = scope {
        body["scope"] = json!(s);
    }
    Ok(body)
}

/// What an import did, in one line, then any candidates.
pub fn render_imported(body: &Value) -> String {
    let n = |k: &str| body.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut out = format!(
        "{} added, {} unchanged, {} disputed.\n",
        n("added"),
        n("unchanged"),
        n("disputes")
    );
    let candidates = body
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !candidates.is_empty() {
        out.push_str("Edited lines, kept as candidates, not facts:\n");
        for c in candidates {
            out.push_str(&format!("  {}\n", c.as_str().unwrap_or_default()));
        }
    }
    out
}

/// The most rows `kordlet import history` sends in one request.
pub const HISTORY_BATCH: usize = 200;

/// One request's answer: the status and the JSON body, or why it was not sent.
pub type Answer = Result<(u16, Value), String>;

/// Sends the history rows in batches through `post` and adds up what each batch did; the first failure stops it.
pub fn send_history(rows: &[Value], skipped: usize, post: &mut dyn FnMut(&Value) -> Answer) -> Result<Value, String> {
    let mut total = json!({"added": 0, "updated": 0, "unchanged": 0, "refused": 0, "skipped": skipped});
    for batch in rows.chunks(HISTORY_BATCH) {
        match post(&json!({"rows": batch}))? {
            (200, body) => {
                for k in ["added", "updated", "unchanged", "refused"] {
                    let sum = total[k].as_u64().unwrap_or(0) + body.get(k).and_then(Value::as_u64).unwrap_or(0);
                    total[k] = json!(sum);
                }
            }
            (status, body) => return Err(super::ask::failure(status, &body)),
        }
    }
    Ok(total)
}

/// What a history import did, in one line.
pub fn render_history(body: &Value) -> String {
    let n = |k: &str| body.get(k).and_then(Value::as_u64).unwrap_or(0);
    format!(
        "{} added, {} updated, {} unchanged, {} refused, {} skipped (no run or locator in v1).\n",
        n("added"),
        n("updated"),
        n("unchanged"),
        n("refused"),
        n("skipped")
    )
}

/// Runs the `import` command.
pub fn import_run(matches: &ArgMatches) -> ExitCode {
    match matches.subcommand() {
        Some(("knowledge", m)) => {
            let ep = match resolve(m) {
                Ok(ep) => ep,
                Err(code) => return code,
            };
            let dir = Path::new(m.get_one::<String>("dir").map(String::as_str).unwrap_or_default());
            let body = match import_body(dir, m.get_one::<String>("scope").map(String::as_str)) {
                Ok(body) => body,
                Err(e) => {
                    eprintln!("kordlet: {e}");
                    return ExitCode::from(2);
                }
            };
            print(
                send(&ep, "/api/v2/memory/import/knowledge", &body, &new_key()),
                &[200],
                m.get_flag("json"),
                render_imported,
            )
        }
        Some(("history", m)) => {
            let ep = match resolve(m) {
                Ok(ep) => ep,
                Err(code) => return code,
            };
            let source = Path::new(m.get_one::<String>("source").map(String::as_str).unwrap_or_default());
            let read = match kordlet_memory::import::history::read_v1(source) {
                Ok(read) if !read.rows.is_empty() => read,
                Ok(_) => {
                    eprintln!("kordlet: {} holds no v1 session history", source.display());
                    return ExitCode::from(2);
                }
                Err(e) => {
                    eprintln!("kordlet: {e}");
                    return ExitCode::from(2);
                }
            };
            let mut post = |body: &Value| send(&ep, "/api/v2/memory/import/history", body, &new_key());
            print(
                send_history(&read.rows, read.skipped, &mut post).map(|total| (200, total)),
                &[200],
                m.get_flag("json"),
                render_history,
            )
        }
        Some(("archive", m)) => {
            let ep = match resolve(m) {
                Ok(ep) => ep,
                Err(code) => return code,
            };
            print(
                send(&ep, "/api/v2/archive/import", &archive_body(m), &new_key()),
                &[200],
                m.get_flag("json"),
                render_archive,
            )
        }
        _ => ExitCode::from(2),
    }
}

/// The `export` command.
pub fn export_command() -> Command {
    Command::new("export")
        .about("Export knowledge")
        .subcommand_required(true)
        .subcommand(with_endpoint_args(
            Command::new("knowledge")
                .about("Write the notes that memory generates")
                .arg(Arg::new("dir").value_name("DIR").required(true))
                .arg(scope_arg()),
        ))
}

/// Writes the exported `files` into `dir` (created if missing); answers the names written. A name that is not a
/// plain note file name is refused before anything is written.
pub fn write_export(dir: &Path, files: &Value) -> Result<Vec<String>, String> {
    let files = files.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for f in &files {
        let name = f.get("name").and_then(Value::as_str).unwrap_or_default();
        if !kordlet_memory::import::knowledge::note_name_ok(name) {
            return Err(format!("the controller sent {name:?}, which is not a note's file name"));
        }
        out.push((
            name.to_string(),
            f.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let mut written = Vec::new();
    for (name, text) in out {
        std::fs::write(dir.join(&name), text).map_err(|e| format!("cannot write {name}: {e}"))?;
        written.push(name);
    }
    Ok(written)
}

/// Runs the `export` command.
pub fn export_run(matches: &ArgMatches) -> ExitCode {
    let Some(("knowledge", m)) = matches.subcommand() else {
        return ExitCode::from(2);
    };
    let ep = match resolve(m) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let path = match m.get_one::<String>("scope") {
        Some(s) => format!("/api/v2/memory/export/knowledge?scope={}", encode(s)),
        None => "/api/v2/memory/export/knowledge".into(),
    };
    let dir = Path::new(m.get_one::<String>("dir").map(String::as_str).unwrap_or_default());
    match fetch(&ep, &path) {
        Ok((200, body)) => match write_export(dir, body.get("files").unwrap_or(&Value::Null)) {
            Ok(written) => {
                println!("{} notes written to {}.", written.len(), dir.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("kordlet: {e}");
                ExitCode::FAILURE
            }
        },
        Ok((status, body)) => {
            eprintln!("kordlet: {}", super::ask::failure(status, &body));
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("kordlet: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `kordlet memory confirm|invalidate|purge` post to the owner's memory routes, each id encoded into the path, and
    // read the answer as one line; an invalidation needs its reason.
    #[test]
    fn memory_corrections_post_to_their_routes_and_read_as_one_line() {
        let parse = |args: &[&str]| {
            let m = command().try_get_matches_from(args).unwrap();
            let (name, sub) = m.subcommand().unwrap();
            correction(name, sub).unwrap()
        };
        assert_eq!(
            parse(&["memory", "confirm", "PR-1a2b"]),
            ("/api/v2/memory/preferences/PR-1a2b/confirm".to_string(), json!({}))
        );
        assert_eq!(
            parse(&[
                "memory",
                "invalidate",
                "F-0a1b2c3d4e5f",
                "--reason",
                "moved to another tool"
            ]),
            (
                "/api/v2/memory/facts/F-0a1b2c3d4e5f/invalidate".to_string(),
                json!({"reason": "moved to another tool"})
            )
        );
        assert_eq!(
            parse(&["memory", "purge", "F-0a1b/../x"]).0,
            format!("/api/v2/memory/facts/{}/purge", encode("F-0a1b/../x"))
        );
        assert!(!parse(&["memory", "purge", "F-0a1b/../x"]).0.contains("/../"));
        assert!(command().try_get_matches_from(["memory", "invalidate", "F-1"]).is_err());
        assert_eq!(
            render_correction(&json!({"status": "invalidated", "fact_id": "F-1"})),
            "invalidated F-1"
        );
        assert_eq!(
            render_correction(&json!({"status": "purged", "fact_id": "F-1", "tombstone": "ab"})),
            "purged F-1 (tombstone ab)"
        );
        assert_eq!(
            render_correction(&json!({"status": "confirmed", "fact_id": "F-2"})),
            "confirmed F-2"
        );
    }

    #[test]
    fn import_archive_sends_only_the_options_given_and_renders_what_was_queued() {
        let parse = |args: &[&str]| {
            let m = import_command().try_get_matches_from(args).unwrap();
            let (_, sub) = m.subcommand().unwrap();
            archive_body(sub)
        };
        assert_eq!(parse(&["import", "archive"]), json!({}));
        assert_eq!(
            parse(&[
                "import",
                "archive",
                "--machine",
                "macbook",
                "--project",
                "demo",
                "--since",
                "2026-11-01",
                "--budget",
                "40"
            ]),
            json!({"machine": "macbook", "project": "demo", "since": "2026-11-01", "budget": 40})
        );
        assert!(
            import_command()
                .try_get_matches_from(["import", "archive", "--budget", "0"])
                .is_err()
        );
        let text = render_archive(
            &json!({"machine": "macbook", "queued": [{"project": "demo", "run_id": "run-1"}],
            "already_queued": ["web"]}),
        );
        assert!(text.contains("Queued the archive import of demo on macbook (run run-1)."));
        assert!(text.contains("web already has an archive import queued on macbook."));
    }

    #[test]
    fn import_history_takes_its_source_as_an_argument_and_sends_rows_in_batches() {
        assert!(import_command().try_get_matches_from(["import", "history"]).is_err());
        let m = import_command()
            .try_get_matches_from(["import", "history", "/Users/example/v1-state"])
            .unwrap();
        let (_, sub) = m.subcommand().unwrap();
        assert_eq!(sub.get_one::<String>("source").unwrap(), "/Users/example/v1-state");
        let rows: Vec<Value> = (0..HISTORY_BATCH + 5).map(|n| json!({"n": n})).collect();
        let mut sizes = Vec::new();
        let mut post = |body: &Value| {
            let n = body["rows"].as_array().unwrap().len();
            sizes.push(n);
            Ok((200, json!({"added": n, "updated": 0, "unchanged": 0, "refused": 0})))
        };
        let total = send_history(&rows, 2, &mut post).unwrap();
        assert_eq!(sizes, vec![HISTORY_BATCH, 5]);
        assert_eq!(total["added"], HISTORY_BATCH + 5);
        assert_eq!(
            render_history(&total),
            format!(
                "{} added, 0 updated, 0 unchanged, 0 refused, 2 skipped (no run or locator in v1).\n",
                HISTORY_BATCH + 5
            )
        );
    }

    #[test]
    fn import_history_stops_at_the_first_refused_batch() {
        let rows: Vec<Value> = (0..HISTORY_BATCH * 2).map(|n| json!({"n": n})).collect();
        let mut calls = 0;
        let mut post = |_: &Value| {
            calls += 1;
            Ok((403, json!({"error": {"code": "forbidden", "message": "owner only"}})))
        };
        let err = send_history(&rows, 0, &mut post).unwrap_err();
        assert_eq!(calls, 1);
        assert!(err.contains("403"), "{err}");
    }

    #[test]
    fn an_import_sends_each_note_with_its_text_date_and_the_directory_name() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("team-notes");
        std::fs::create_dir(&notes).unwrap();
        std::fs::write(notes.join("deploys.md"), "- Staging deploys on merge\n").unwrap();
        std::fs::write(notes.join("skip.txt"), "not a note").unwrap();
        let body = import_body(&notes, Some("project:demo")).unwrap();
        assert_eq!(body["dir_name"], "team-notes");
        assert_eq!(body["scope"], "project:demo");
        let sent = body["notes"].as_array().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["name"], "deploys.md");
        assert_eq!(sent[0]["text"], "- Staging deploys on merge\n");
        assert!(sent[0]["modified_us"].as_i64().unwrap() > 0);
        assert!(
            import_body(dir.path(), None).is_err(),
            "a directory without notes is refused"
        );
    }

    #[test]
    fn an_export_writes_plain_note_files_and_refuses_any_other_name() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("export");
        let files = json!([{"name": "deploys.md", "text": "# deploys\n"}]);
        assert_eq!(write_export(&out, &files).unwrap(), vec!["deploys.md".to_string()]);
        assert_eq!(std::fs::read_to_string(out.join("deploys.md")).unwrap(), "# deploys\n");
        for bad in ["../escape.md", "sub/dir.md", ".hidden.md", "notes.txt"] {
            let files = json!([{"name": bad, "text": "x"}]);
            assert!(write_export(&out, &files).is_err(), "{bad}");
        }
        assert!(!dir.path().join("escape.md").exists());
    }

    #[test]
    fn hits_disputes_and_an_import_read_as_lines() {
        let fact = json!({"id": "F-1", "subject": "deploys", "statement": "Staging deploys on merge",
            "trust": "owner_stated", "scope": "global"});
        assert_eq!(
            render_search(&json!({"items": [{"fact": fact, "rank": 1.0}]})),
            "Staging deploys on merge — deploys (owner_stated, global) [F-1]\n"
        );
        assert_eq!(render_search(&json!({"items": []})), "Nothing in memory matches.\n");
        let imported = render_imported(&json!({"added": 2, "unchanged": 1, "disputes": 0, "candidates": ["Edited"]}));
        assert!(imported.starts_with("2 added, 1 unchanged, 0 disputed.\n"));
        assert!(imported.contains("  Edited\n"));
    }
}
