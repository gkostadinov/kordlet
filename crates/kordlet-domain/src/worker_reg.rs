//! Worker registration (`controller.py:385-444`), and the publication-scope validation it shares with the
//! scheduler (`swarmhub/management.py:18-51`).

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::{V1Entity, truthy};
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::lease::{self, Seams, Wired, Work, clip, dict, identifier, obj, py_str, seen_op, v1_now, v1_time};
use crate::reply::Reply;

/// The harnesses a worker may advertise and a project may allow: v1's two, then the ones only Kordlet's workers run
/// (`api-loop` is Kordlet's own API tool loop on a local model, offered only by a worker that enrolled one).
pub const HARNESSES: [&str; 5] = ["codex", "claude", "omp", "paseo", "api-loop"];

/// COMPUTER-USE-01: how far in the future a report's times may lie, in seconds, before the report is malformed (the
/// worker's clock may run ahead of the controller's a little).
pub const COMPUTER_USE_SKEW_S: i64 = 300;
/// The reason a malformed entry of the report carries.
pub const COMPUTER_USE_MALFORMED: &str = "The worker's report was malformed";
/// The reason an entry whose passed check is past [`kordlet_types::link::COMPUTER_USE_STALE_S`] reads with.
pub const COMPUTER_USE_STALE: &str = "The last passed check is more than 36 hours old";
/// The reason of a harness the worker offers but reported nothing for.
pub const COMPUTER_USE_UNCHECKED: &str = "Not checked yet";
/// The reason of a `none` entry whose report gave none.
const COMPUTER_USE_NO_REASON: &str = "No check has passed";

fn computer_use_entry(level: &str, verified_at: Option<i64>, checked_at: Option<i64>, reason: Option<&str>) -> Value {
    json!({"level": level, "verified_at": verified_at, "checked_at": checked_at, "reason": reason})
}

/// One reported time: `None` when absent or null, `Err` when not an integer or past `now` by more than the skew.
fn computer_use_time(value: Option<&Value>, now_s: i64) -> Result<Option<i64>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .filter(|t| *t >= 0 && *t <= now_s.saturating_add(COMPUTER_USE_SKEW_S))
            .map(Some)
            .ok_or(()),
    }
}

/// One entry of a computer-use report, cleaned: `{level, verified_at, checked_at, reason}`. An entry that is not an
/// object, names an unknown level, has a time that is not an integer or lies in the future, has a reason that is not
/// text, or claims a level above none without `verified_at` is malformed and reads as none.
fn clean_computer_use_entry(entry: &Value, now_s: i64) -> Value {
    use kordlet_types::link::{COMPUTER_USE_REASON_CHARS, ComputerUseLevel};
    let malformed = || computer_use_entry("none", None, None, Some(COMPUTER_USE_MALFORMED));
    let Some(map) = entry.as_object() else {
        return malformed();
    };
    if map
        .keys()
        .any(|key| !matches!(key.as_str(), "level" | "verified_at" | "checked_at" | "reason"))
    {
        return malformed();
    }
    let Some(level) = map
        .get("level")
        .and_then(Value::as_str)
        .and_then(ComputerUseLevel::parse)
    else {
        return malformed();
    };
    let (Ok(verified_at), Ok(checked_at)) = (
        computer_use_time(map.get("verified_at"), now_s),
        computer_use_time(map.get("checked_at"), now_s),
    ) else {
        return malformed();
    };
    let reason = match map.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text),
        Some(_) => return malformed(),
    };
    if level != ComputerUseLevel::None && verified_at.is_none() {
        return malformed();
    }
    let reason: String = reason
        .map(|r| {
            let plain: String = r.chars().filter(|c| !c.is_control()).collect();
            clip(plain.trim(), COMPUTER_USE_REASON_CHARS)
        })
        .unwrap_or_default();
    let reason = if reason.is_empty() {
        (level == ComputerUseLevel::None).then_some(COMPUTER_USE_NO_REASON)
    } else {
        Some(reason.as_str())
    };
    computer_use_entry(level.as_str(), verified_at, checked_at, reason)
}

/// COMPUTER-USE-01: a worker's per-harness computer-use report, cleaned for storage (`now_s` in Unix seconds): not an
/// object is empty; only the worker's own `harnesses` are kept, at most
/// [`kordlet_types::link::COMPUTER_USE_MAX_HARNESSES`]; a malformed entry is kept as none with a reason, never a
/// refusal.
pub fn clean_computer_use(report: Option<&Value>, harnesses: &[&str], now_s: i64) -> Map<String, Value> {
    let Some(Value::Object(map)) = report else {
        return Map::new();
    };
    map.iter()
        .filter(|(harness, _)| harnesses.contains(&harness.as_str()))
        .take(kordlet_types::link::COMPUTER_USE_MAX_HARNESSES)
        .map(|(harness, entry)| (harness.clone(), clean_computer_use_entry(entry, now_s)))
        .collect()
}

/// COMPUTER-USE-REQUEST-01: a worker's report of how it settles a step's computer-use request before a session
/// starts, cleaned for storage: `{"<harness>": {"apps": bool, "sites": bool}}`. Not an object is empty; only the
/// worker's own `harnesses`, never `paseo`, at most [`kordlet_types::link::COMPUTER_USE_MAX_HARNESSES`]; an entry that
/// is not an object, has another key, or a value that is not a boolean is dropped (a missing one is `false`).
pub fn clean_computer_use_settle(report: Option<&Value>, harnesses: &[&str]) -> Map<String, Value> {
    let Some(Value::Object(map)) = report else {
        return Map::new();
    };
    map.iter()
        .filter(|(harness, _)| harness.as_str() != "paseo" && harnesses.contains(&harness.as_str()))
        .filter_map(|(harness, entry)| {
            let entry = entry.as_object()?;
            if entry.keys().any(|k| k != "apps" && k != "sites") {
                return None;
            }
            let flag = |k: &str| match entry.get(k) {
                None => Some(false),
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => None,
            };
            Some((harness.clone(), json!({"apps": flag("apps")?, "sites": flag("sites")?})))
        })
        .take(kordlet_types::link::COMPUTER_USE_MAX_HARNESSES)
        .collect()
}

/// COMPUTER-USE-01: what the controller reads from one stored entry at `now_s`: the entry itself, except that a level
/// above none whose `verified_at` is older than [`kordlet_types::link::COMPUTER_USE_STALE_S`] reads as none with the
/// reason [`COMPUTER_USE_STALE`], and anything that does not read as a cleaned entry reads as none (malformed). No
/// entry reads as none, "Not checked yet".
pub fn computer_use_read(entry: Option<&Value>, now_s: i64) -> Value {
    let Some(entry) = entry else {
        return computer_use_entry("none", None, None, Some(COMPUTER_USE_UNCHECKED));
    };
    let cleaned = clean_computer_use_entry(entry, now_s);
    let stale = cleaned["verified_at"]
        .as_i64()
        .is_some_and(|t| now_s.saturating_sub(t) > kordlet_types::link::COMPUTER_USE_STALE_S);
    if cleaned["level"] != "none" && stale {
        return computer_use_entry(
            "none",
            cleaned["verified_at"].as_i64(),
            cleaned["checked_at"].as_i64(),
            Some(COMPUTER_USE_STALE),
        );
    }
    cleaned
}

/// COMPUTER-USE-01: the computer-use state of every harness a worker document advertises, read at `now_s`: a harness
/// with no report reads as none, "Not checked yet".
pub fn computer_use_view(worker_doc: &Value, now_s: i64) -> Map<String, Value> {
    let report = worker_doc.get(kordlet_types::link::COMPUTER_USE_KEY);
    worker_doc
        .get("harnesses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|h| (h.to_string(), computer_use_read(report.and_then(|r| r.get(h)), now_s)))
        .collect()
}

/// v1 `register_worker` (`controller.py:385-444`), including the reconciliation of fenced jobs at 438-443.
/// `worker_id` is the id the worker credential authenticated.
pub fn register(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    register_with(ctx, worker_id, body, &Wired)
}

fn bad(text: &str) -> Rejection {
    Rejection::BadRequest(text.to_string())
}

fn forbidden(text: &str) -> Rejection {
    Rejection::Forbidden(text.to_string())
}

/// A list body field with v1's default of `[]`; `None` when it is present and not a list.
fn list_or_empty<'b>(body: &'b Map<String, Value>, key: &str) -> Option<&'b [Value]> {
    match body.get(key) {
        None => Some(&[]),
        Some(Value::Array(items)) => Some(items),
        Some(_) => None,
    }
}

/// `set(items) <= allowed` over strings; a non-string item is outside.
fn subset(items: &[Value], allowed: &[&str]) -> bool {
    items.iter().all(|v| v.as_str().is_some_and(|s| allowed.contains(&s)))
}

/// v1 `private_history.is_node`: `[a-z0-9][a-z0-9._-]{0,63}`.
pub fn is_node(value: &Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && text.chars().count() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

/// v1 `register_worker` with its seams passed in.
pub(crate) fn register_with(
    ctx: &mut Ctx<'_>,
    authenticated: &str,
    body: &Map<String, Value>,
    seams: &dyn Seams,
) -> Result<Decision, Rejection> {
    let worker_id = identifier(body.get("id"), "worker id")?.to_string();
    if worker_id != authenticated {
        return Err(forbidden("Worker credential does not match worker id"));
    }
    let harnesses = list_or_empty(body, "harnesses")
        .filter(|h| subset(h, &HARNESSES))
        .ok_or_else(|| bad("Invalid worker harnesses"))?;
    let enrolled = crate::config::effective_projects(ctx.view, ctx.config);
    let projects = list_or_empty(body, "projects")
        .filter(|p| p.iter().all(|v| v.as_str().is_some_and(|s| enrolled.contains_key(s))))
        .ok_or_else(|| bad("Worker advertised an unenrolled project"))?;
    let project_ids: BTreeSet<&str> = projects.iter().filter_map(Value::as_str).collect();
    // v1 checks `config["worker_projects"]` after `projects.initialize` granted every owner-managed project to its
    // selected workers; the file's allowlist alone refuses a selected worker that advertises a managed project.
    let effective = crate::projects::effective_worker_projects(ctx.view, ctx.config, ctx.now);
    if let Some(allowlist) = effective.get(&worker_id) {
        let allowed: BTreeSet<&str> = allowlist.iter().map(String::as_str).collect();
        if !project_ids.is_subset(&allowed) {
            return Err(forbidden("Worker is not authorized for that project"));
        }
    }
    let evidence_answers = body.get("evidence_answers").unwrap_or(&Value::Bool(false));
    let evidence_harnesses = list_or_empty(body, "evidence_harnesses");
    let harness_names: Vec<&str> = harnesses.iter().filter_map(Value::as_str).collect();
    let evidence_ok = match (evidence_answers.as_bool(), evidence_harnesses) {
        (Some(answers), Some(eh)) => subset(eh, &harness_names) && (answers || eh.is_empty()),
        _ => false,
    };
    if !evidence_ok {
        return Err(bad("Invalid context-only evidence capability"));
    }
    let private_history = body.get("private_history").unwrap_or(&Value::Bool(false));
    let history_node = body.get("private_history_node").cloned().unwrap_or(Value::Null);
    let history_ok = match private_history.as_bool() {
        Some(private) => (history_node.is_null() || is_node(&history_node)) && (private || history_node.is_null()),
        None => false,
    };
    if !history_ok {
        return Err(bad("Invalid private history capability"));
    }
    let private = private_history.as_bool() == Some(true);
    let expected_node = ctx
        .config
        .get("session_history")
        .and_then(|s| s.get("worker_nodes"))
        .and_then(|n| n.get(&worker_id))
        .filter(|n| !n.is_null());
    if private && expected_node.is_some_and(|expected| *expected != history_node) {
        return Err(forbidden("Private history machine differs from owner enrollment"));
    }
    let profiles = match body.get("local_harness_profiles") {
        None => Map::new(),
        Some(Value::Object(map)) if map.keys().all(|k| HARNESSES.contains(&k.as_str())) => map.clone(),
        Some(_) => return Err(bad("Invalid local harness profiles")),
    };
    let mut local_profiles = Map::new();
    for (harness, settings) in &profiles {
        local_profiles.insert(harness.clone(), seams.validate_profile(harness, settings)?);
    }
    let scopes = publication_scopes(body.get("publication_scopes").unwrap_or(&Value::Array(Vec::new())))?;
    let one = Value::from(1);
    let capacity = body.get("capacity").unwrap_or(&one);
    let capacity = capacity
        .as_i64()
        .filter(|c| !capacity.is_boolean() && (1..=8).contains(c))
        .ok_or_else(|| bad("Invalid worker capacity"))?;
    let machine = identifier(body.get("machine"), "machine")?.to_string();
    let capabilities: Vec<Value> = match body.get("capabilities") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .take(12)
            .map(|c| Value::String(clip(&py_str(c), 120)))
            .collect(),
        Some(Value::String(text)) => text.chars().take(12).map(|c| Value::String(c.to_string())).collect(),
        Some(_) => return Err(bad("Invalid worker capabilities")),
    };
    let version = body
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| (8..=64).contains(&v.len()) && v.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)))
        .map_or(Value::Null, |v| Value::String(clip(v, 64)));
    // RUN-MODE-01: the machine's configured run mode, as a v2 worker states it; a v1 worker states none and its
    // document stays v1's.
    let run_mode = match body.get("run_mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(mode)) if crate::command::system::RUN_MODES.contains(&mode.as_str()) => Some(mode.clone()),
        Some(_) => return Err(bad("Invalid worker run mode")),
    };
    let now = ctx.now;
    let computer_use = clean_computer_use(
        body.get(kordlet_types::link::COMPUTER_USE_KEY),
        &harness_names,
        now.0 / 1_000_000,
    );
    let mut worker = obj([
        ("id", Value::from(worker_id.as_str())),
        ("machine", Value::from(machine.as_str())),
        ("harnesses", Value::Array(harnesses.to_vec())),
        ("projects", Value::Array(projects.to_vec())),
        ("capacity", Value::from(capacity)),
        ("evidence_answers", evidence_answers.clone()),
        (
            "evidence_harnesses",
            Value::Array(evidence_harnesses.unwrap_or_default().to_vec()),
        ),
        ("private_history", private_history.clone()),
        ("private_history_node", history_node),
        ("local_harness_profiles", Value::Object(local_profiles)),
        (
            "effective_harness_defaults",
            Value::Object(crate::exec_settings::clean_effective_defaults(
                body.get("effective_harness_defaults"),
                &HARNESSES,
            )),
        ),
        (
            "codex_model_catalog",
            crate::exec_settings::clean_machine_catalog(body.get("codex_model_catalog")).unwrap_or(Value::Null),
        ),
        ("publication_scopes", Value::Array(scopes)),
        ("capabilities", Value::Array(capabilities)),
        (
            "interactive_lane",
            Value::Bool(body.get("interactive_lane") == Some(&Value::Bool(true))),
        ),
        ("version", version),
        ("registered_at", Value::from(v1_now(now))),
    ]);
    if let Some(mode) = run_mode {
        worker.insert("run_mode".into(), Value::String(mode));
    }
    // COMPUTER-USE-01: what the worker reports for computer use per harness, cleaned; a worker that reports nothing
    // (an older one) keeps no key.
    if body.contains_key(kordlet_types::link::COMPUTER_USE_KEY) {
        worker.insert(
            kordlet_types::link::COMPUTER_USE_KEY.into(),
            Value::Object(computer_use),
        );
    }
    // COMPUTER-USE-REQUEST-01: how the worker settles computer-use requests per harness, cleaned; a worker that says
    // nothing (an older one) keeps no key and never receives a step that asks for computer use.
    if body.contains_key(kordlet_types::link::COMPUTER_USE_SETTLE_KEY) {
        worker.insert(
            kordlet_types::link::COMPUTER_USE_SETTLE_KEY.into(),
            Value::Object(clean_computer_use_settle(
                body.get(kordlet_types::link::COMPUTER_USE_SETTLE_KEY),
                &harness_names,
            )),
        );
    }
    if let Some(node) = ctx.view.node(&worker_id) {
        let node = dict(&node);
        let allowed: Option<BTreeSet<&str>> = node
            .get("projects")
            .map(|p| p.as_array().into_iter().flatten().filter_map(Value::as_str).collect());
        let revoked = node.get("revoked").is_some_and(truthy);
        if !node.is_empty() && (revoked || allowed.is_some_and(|a| !project_ids.is_subset(&a))) {
            return Err(forbidden("Node enrollment does not allow these projects"));
        }
    }
    let mut work = Work::new(ctx);
    work.put::<Worker>(&worker_id, &worker);
    work.event(
        "worker.registered",
        obj([
            ("worker_id", Value::from(worker_id.as_str())),
            ("machine", Value::from(machine.as_str())),
        ]),
        None,
    );
    // A fresh registration proves the worker's previous process is gone, so its fenced attempts can be retried.
    let held = work.with(|c| {
        c.view
            .query("step_worker", &[kordlet_types::IndexArg::from(worker_id.as_str())])
    });
    for doc in held {
        let Some(step) = Step::from_doc(&doc) else {
            continue;
        };
        let mut job = dict(&step);
        let status = lease::status_of(&step);
        if ["blocked", "lost", "failed"].contains(&status.as_str())
            && job.get("lease_fenced").is_some_and(truthy)
            && !job.get("outcome_reconciled").is_some_and(truthy)
        {
            job.insert("outcome_reconciled".into(), Value::Bool(true));
            job.insert("outcome_reconciled_by".into(), Value::from("worker_restart"));
            work.put::<Step>(step.id(), &job);
        }
    }
    let mut shown = worker;
    shown.insert("last_seen".into(), lease::float(v1_time(now)));
    let mut decision = Decision::events(work.events);
    decision.leases.push(seen_op(&worker_id, now));
    decision.reply = Reply::V1(Value::Object(obj([("worker", Value::Object(shown))])));
    Ok(decision)
}

/// The text v1's `normalize_repo` raises for a value that is not a repository.
const NOT_A_REPO: &str = "Use a GitHub owner/repository or HTTPS repository URL";

fn repo_part(part: &str) -> bool {
    let mut chars = part.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && part.len() <= 100
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// v1 `projects.normalize_repo` (`swarmhub/projects.py:133-150`): `owner/name` from a name, an HTTPS URL or an SSH
/// remote of github.com.
pub fn normalize_repo(value: &str) -> Result<String, Rejection> {
    if value.chars().count() > 240 || value.chars().any(|c| (c as u32) <= 32) {
        return Err(bad(NOT_A_REPO));
    }
    let mut value = value.to_string();
    if value.starts_with("github.com/") {
        value = format!("https://{value}");
    }
    if let Some(rest) = value.strip_prefix("git@github.com:") {
        value = rest.to_string();
    }
    if let Some(rest) = value.strip_prefix("https://") {
        let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (netloc, tail) = rest.split_at(cut);
        let (before_fragment, fragment) = tail.split_once('#').unwrap_or((tail, ""));
        let (path, query) = before_fragment.split_once('?').unwrap_or((before_fragment, ""));
        let (userinfo, host) = match netloc.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, netloc),
        };
        // `urlsplit`: a bracketed host is an IPv6 literal; brackets that do not pair are refused.
        let (hostname, port) = if let Some(bracketed) = host.strip_prefix('[') {
            let (name, after) = bracketed.split_once(']').ok_or_else(|| bad("Invalid IPv6 URL"))?;
            (name, after.strip_prefix(':').unwrap_or(""))
        } else if netloc.contains('[') || netloc.contains(']') {
            return Err(bad("Invalid IPv6 URL"));
        } else {
            host.split_once(':').unwrap_or((host, ""))
        };
        // `SplitResult.port`: ASCII digits or a refusal naming the text, then the 0-65535 range.
        let port = if port.is_empty() {
            0
        } else if port.chars().all(|c| c.is_ascii_digit()) {
            let digits = port.trim_start_matches('0');
            match digits.parse::<u32>() {
                Ok(n) if n <= 65_535 => n,
                _ if digits.is_empty() => 0,
                _ => return Err(bad("Port out of range 0-65535")),
            }
        } else {
            return Err(bad(&format!("Port could not be cast to integer value as '{port}'")));
        };
        // `username or password`: `https://:@github.com/...` has neither.
        let credentials = userinfo.is_some_and(|u| u.split(':').any(|part| !part.is_empty()));
        if !hostname.eq_ignore_ascii_case("github.com")
            || credentials
            || port != 0
            || !query.is_empty()
            || !fragment.is_empty()
        {
            return Err(bad("Use a credential-free github.com repository URL"));
        }
        let path = path.strip_prefix('/').unwrap_or(path);
        value = path.strip_suffix('/').unwrap_or(path).to_string();
    }
    let value = value.strip_suffix(".git").unwrap_or(&value).to_string();
    let parts: Vec<&str> = value.split('/').collect();
    if parts.len() != 2 || !parts.iter().all(|p| repo_part(p)) || parts.iter().any(|p| *p == "." || *p == "..") {
        return Err(bad(NOT_A_REPO));
    }
    Ok(value)
}

/// v1 `github_api.branch_name` (`swarmhub/github_api.py:21-28`).
pub fn branch_name(value: &Value) -> Result<String, Rejection> {
    let invalid = || bad("Invalid target branch");
    let text = value.as_str().ok_or_else(invalid)?;
    let len = text.chars().count();
    if !(1..=240).contains(&len)
        || text.starts_with(['-', '/', '.'])
        || text.ends_with('/')
        || text.ends_with('.')
        || text.ends_with(".lock")
    {
        return Err(invalid());
    }
    if text
        .chars()
        .any(|c| (c as u32) <= 32 || c as u32 == 127 || "~^:?*[\\".contains(c))
        || text.contains("..")
        || text.contains("@{")
        || text.contains("//")
        || text == "@"
    {
        return Err(invalid());
    }
    if text
        .split('/')
        .any(|part| part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(invalid());
    }
    Ok(text.to_string())
}

/// v1 `management.publication_scopes` (`swarmhub/management.py:18-39`): public authorization metadata only.
pub fn publication_scopes(value: &Value) -> Result<Vec<Value>, Rejection> {
    let items = value
        .as_array()
        .filter(|items| items.len() <= 32)
        .ok_or_else(|| bad("Invalid publication scopes"))?;
    let mut clean = Vec::new();
    let mut seen = BTreeSet::new();
    for item in items {
        let keys: Option<BTreeSet<&str>> = item.as_object().map(|m| m.keys().map(String::as_str).collect());
        if keys != Some(BTreeSet::from(["branches", "policy", "repo"])) {
            return Err(bad("Publication scopes accept only repository, branches and policy"));
        }
        let repo = item["repo"]
            .as_str()
            .ok_or_else(|| bad("Invalid publication repository"))?;
        if normalize_repo(repo)? != repo || repo.chars().count() > 201 {
            return Err(bad("Invalid publication repository"));
        }
        let repo = repo.to_lowercase();
        let policy = item["policy"]
            .as_str()
            .filter(|p| ["pull_request", "protected_pr"].contains(p));
        let branches = item["branches"].as_array().filter(|b| (1..=100).contains(&b.len()));
        let (Some(policy), Some(branches)) = (policy, branches) else {
            return Err(bad("Invalid publication scope"));
        };
        if seen.contains(&repo) {
            return Err(bad("Invalid publication scope"));
        }
        let mut names: Vec<Value> = Vec::new();
        for branch in branches {
            let name = Value::String(branch_name(branch)?);
            if !names.contains(&name) {
                names.push(name);
            }
        }
        clean.push(Value::Object(obj([
            ("repo", Value::from(repo.as_str())),
            ("branches", Value::Array(names)),
            ("policy", Value::from(policy)),
        ])));
        seen.insert(repo);
    }
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::lease::testing::*;
    use crate::view::View;

    fn reg(world: &mut World, body_value: Value) -> Result<Decision, Rejection> {
        register_with(&mut world.ctx(), "worker-1", &body(body_value), &Fake::default())
    }

    fn base() -> Value {
        json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"], "capacity": 2,
            "version": "0123abcd", "capabilities": ["gpu", 5]})
    }

    fn with(key: &str, value: Value) -> Value {
        let mut b = base();
        b[key] = value;
        b
    }

    #[test]
    fn a_registration_writes_the_worker_and_its_event() {
        let mut w = World::new();
        let decision = reg(&mut w, base()).unwrap();
        assert_eq!(kinds(&decision), ["worker.fields_set", "worker.registered"]);
        assert!(matches!(&decision.leases[..], [crate::engine::LeaseOp::Seen { worker, .. }] if worker == "worker-1"));
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["worker"]["capabilities"], json!(["gpu", "5"]));
        assert_eq!(reply["worker"]["last_seen"], json!(1_700_000_000.0));
        assert_eq!(reply["worker"]["registered_at"], "2023-11-14T22:13:20+00:00");
        assert_eq!(reply["worker"]["version"], "0123abcd");
        w.commit(&decision);
        let worker = w.view.worker("worker-1").unwrap();
        assert_eq!(worker.capacity.get(), Some(&2));
        assert!(worker.last_seen.is_absent(), "last contact lives in worker_liveness");
        // A second registration replaces the row: keys v1 would not write again are removed.
        let mut doc = dict(&worker);
        doc.insert("update".into(), json!({"status": "ok"}));
        w.view.put(&crate::lease::typed::<Worker>(&doc));
        let decision = reg(&mut w, with("version", json!("not-hex"))).unwrap();
        w.commit(&decision);
        let worker = w.view.worker("worker-1").unwrap();
        assert!(worker.update.is_absent());
        assert!(worker.version.is_null());
    }

    // COMPUTER-USE-01: a registration keeps the worker's per-harness computer-use report on the worker, cleaned.
    #[test]
    fn registration_keeps_a_valid_computer_use_report_for_the_harnesses_it_offers() {
        let mut w = World::new();
        let now = 1_700_000_000;
        let body = with(
            "computer_use",
            json!({"codex": {"level": "desktop", "verified_at": now - 60, "checked_at": now - 30,
                    "reason": "All\u{7} good\n"},
                "claude": {"level": "none", "verified_at": null, "checked_at": now - 5, "reason": null},
                "omp": {"level": "browser", "verified_at": now}}),
        );
        let decision = reg(&mut w, body).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(
            reply["worker"]["computer_use"],
            json!({"codex": {"level": "desktop", "verified_at": now - 60, "checked_at": now - 30, "reason": "All good"}}),
            "only the harnesses the worker offers are kept"
        );
        w.commit(&decision);
        let stored = dict(&w.view.worker("worker-1").unwrap());
        assert_eq!(stored["computer_use"]["codex"]["level"], "desktop");
        // A worker that reports nothing keeps no key; one that reports a non-object keeps an empty report.
        let decision = reg(&mut w, base()).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert!(reply["worker"].get("computer_use").is_none());
        let decision = reg(&mut w, with("computer_use", json!(["desktop"]))).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["worker"]["computer_use"], json!({}));
    }

    // COMPUTER-USE-REQUEST-01: a registration keeps how the worker settles computer-use requests per harness, cleaned:
    // only its own harnesses, never Paseo, booleans only (a missing one is false; anything else drops the entry). A
    // worker that says nothing keeps no key, so it never receives a step that asks for computer use.
    #[test]
    fn registration_keeps_a_cleaned_computer_use_settle_report() {
        let mut w = World::new();
        let body = with(
            "computer_use_settle",
            json!({"codex": {"apps": true, "sites": false}, "claude": {"apps": true},
                "omp": {"apps": true, "sites": true}, "paseo": {"apps": true, "sites": true}}),
        );
        let decision = reg(&mut w, body).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(
            reply["worker"]["computer_use_settle"],
            json!({"codex": {"apps": true, "sites": false}}),
            "only the harnesses the worker offers"
        );
        let decision = reg(&mut w, base()).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert!(reply["worker"].get("computer_use_settle").is_none());
        let harnesses = ["codex", "claude", "paseo"];
        for (report, kept) in [
            (json!("yes"), json!({})),
            (json!({"codex": true}), json!({})),
            (json!({"codex": {"apps": "true"}}), json!({})),
            (json!({"codex": {"apps": true, "desktop": true}}), json!({})),
            (json!({"codex": {}}), json!({"codex": {"apps": false, "sites": false}})),
            (json!({"paseo": {"apps": true}}), json!({})),
        ] {
            assert_eq!(
                Value::Object(clean_computer_use_settle(Some(&report), &harnesses)),
                kept,
                "{report}"
            );
        }
        let many: Map<String, Value> = (0..12).map(|i| (format!("h{i}"), json!({"apps": true}))).collect();
        let names: Vec<String> = (0..12).map(|i| format!("h{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(
            clean_computer_use_settle(Some(&Value::Object(many)), &names).len(),
            kordlet_types::link::COMPUTER_USE_MAX_HARNESSES
        );
    }

    // COMPUTER-USE-01: a malformed entry never refuses the registration; it reads as none with a plain reason.
    #[test]
    fn a_malformed_computer_use_entry_reads_as_none() {
        let now = 1_700_000_000;
        let malformed = json!({"level": "none", "verified_at": null, "checked_at": null,
            "reason": COMPUTER_USE_MALFORMED});
        for entry in [
            json!("desktop"),
            json!(["desktop"]),
            json!({"level": "root", "verified_at": now}),
            json!({"verified_at": now}),
            json!({"level": "desktop", "verified_at": "yesterday"}),
            json!({"level": "desktop", "verified_at": 1.5}),
            json!({"level": "desktop", "verified_at": now + 86_400}),
            json!({"level": "desktop", "verified_at": now, "checked_at": -3}),
            json!({"level": "desktop", "verified_at": null}),
            json!({"level": "browser"}),
            json!({"level": "none", "reason": 7}),
            json!({"level": "desktop", "verified_at": now, "assumed": true}),
        ] {
            let cleaned = clean_computer_use(Some(&json!({"codex": entry.clone()})), &["codex"], now);
            assert_eq!(cleaned["codex"], malformed, "{entry}");
        }
        // Not an object at all, an unknown harness and a ninth harness are dropped.
        assert!(clean_computer_use(Some(&json!("desktop")), &["codex"], now).is_empty());
        assert!(clean_computer_use(None, &["codex"], now).is_empty());
        let report = json!({"gemini": {"level": "none"}, "codex": {"level": "none"}});
        assert_eq!(
            clean_computer_use(Some(&report), &["codex"], now)["codex"],
            json!({"level": "none", "verified_at": null, "checked_at": null, "reason": "No check has passed"})
        );
        assert_eq!(clean_computer_use(Some(&report), &["codex"], now).len(), 1);
        let long = "x".repeat(500);
        let cleaned = clean_computer_use(
            Some(&json!({"codex": {"level": "none", "reason": long}})),
            &["codex"],
            now,
        );
        assert_eq!(cleaned["codex"]["reason"].as_str().unwrap().chars().count(), 160);
        // The registration still succeeds.
        let mut w = World::new();
        let decision = reg(&mut w, with("computer_use", json!({"codex": "desktop"}))).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["worker"]["computer_use"]["codex"], malformed);
    }

    // COMPUTER-USE-01: a passed check older than the staleness limit reads as none; a fresh one keeps its level; a
    // harness the worker never reported reads as not checked.
    #[test]
    fn a_stale_computer_use_check_reads_as_none() {
        let now = 1_700_000_000;
        let stale_s = kordlet_types::link::COMPUTER_USE_STALE_S;
        let passed =
            |age: i64| json!({"level": "desktop", "verified_at": now - age, "checked_at": now - 5, "reason": null});
        assert_eq!(computer_use_read(Some(&passed(stale_s - 1)), now)["level"], "desktop");
        let stale = computer_use_read(Some(&passed(stale_s + 1)), now);
        assert_eq!(
            (&stale["level"], &stale["reason"], &stale["verified_at"]),
            (&json!("none"), &json!(COMPUTER_USE_STALE), &json!(now - stale_s - 1))
        );
        let doc = json!({"harnesses": ["codex", "claude"], "computer_use": {"codex": passed(stale_s + 1)}});
        let view = computer_use_view(&doc, now);
        assert_eq!(view["codex"]["level"], "none");
        assert_eq!(view["claude"]["reason"], COMPUTER_USE_UNCHECKED);
        assert_eq!(
            computer_use_read(Some(&json!({"level": "desktop"})), now)["reason"],
            COMPUTER_USE_MALFORMED
        );
    }

    // A worker running omp or Paseo advertises them, with their local profiles, and is accepted like any other.
    #[test]
    fn a_worker_may_advertise_omp_and_paseo() {
        let mut w = World::new();
        let mut body = with("harnesses", json!(["codex", "omp", "paseo"]));
        body["local_harness_profiles"] = json!({"omp": {"permission_mode": "full_access"},
            "paseo": {"permission_mode": "read_only", "model": "provider/model-1"}});
        body["evidence_answers"] = json!(true);
        body["evidence_harnesses"] = json!(["paseo"]);
        let decision = reg(&mut w, body).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["worker"]["harnesses"], json!(["codex", "omp", "paseo"]));
        assert_eq!(reply["worker"]["evidence_harnesses"], json!(["paseo"]));
        // The real profile check knows their modes too.
        for (harness, profile) in [
            ("omp", json!({"permission_mode": "read_only"})),
            ("paseo", json!({"model": null})),
        ] {
            assert!(
                crate::exec_settings::validate_profile(harness, &profile).is_ok(),
                "{harness}"
            );
        }
        assert!(crate::exec_settings::validate_profile("paseo", &json!({"permission_mode": "accept_edits"})).is_err());
    }

    // A worker that enrolled Kordlet's API tool loop advertises `api-loop` with its profile; its modes never include
    // an unconfined one and it takes no reasoning effort.
    #[test]
    fn a_worker_may_advertise_the_api_loop() {
        let mut w = World::new();
        let mut body = with("harnesses", json!(["codex", "api-loop"]));
        body["local_harness_profiles"] = json!({"api-loop": {"permission_mode": "workspace_write", "model": "small"}});
        let decision = reg(&mut w, body).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["worker"]["harnesses"], json!(["codex", "api-loop"]));
        use crate::exec_settings::{default_permission_mode, validate_profile, validate_reasoning_effort};
        assert_eq!(default_permission_mode("api-loop"), "workspace_write");
        assert!(validate_profile("api-loop", &json!({"permission_mode": "read_only"})).is_ok());
        for unconfined in ["full_access", "bypass_permissions"] {
            assert!(validate_profile("api-loop", &json!({"permission_mode": unconfined})).is_err());
        }
        assert!(validate_reasoning_effort("api-loop", &json!("high")).is_err());
        assert_eq!(crate::sched::fallback::agent_label("api-loop"), "API loop");
    }

    // What each agent runs with when the owner leaves a field unset is kept for display; a malformed report is
    // dropped, never a reason to refuse the worker.
    #[test]
    fn registration_keeps_the_effective_defaults_it_can_show_and_drops_the_rest() {
        let mut w = World::new();
        let mut body = with("harnesses", json!(["codex", "claude", "paseo"]));
        body["effective_harness_defaults"] = json!({
            "claude": {"model": "sonnet", "model_source": "cli_config", "reasoning_effort": null,
                "reasoning_effort_source": "cli_builtin", "secret": "x"},
            "paseo": {"provider": "claude", "model": "sonnet", "model_source": "cli_config",
                "reasoning_effort": "high", "reasoning_effort_source": "worker"},
            "codex": {"model": "has spaces", "model_source": "worker", "reasoning_effort": "high",
                "reasoning_effort_source": "made_up"},
            "gemini": {"model": "x", "model_source": "worker", "reasoning_effort": null,
                "reasoning_effort_source": "cli_builtin"},
        });
        let decision = reg(&mut w, body).unwrap();
        w.commit(&decision);
        let doc = dict(&w.view.worker("worker-1").unwrap());
        assert_eq!(
            doc["effective_harness_defaults"],
            json!({
                "claude": {"model": "sonnet", "model_source": "cli_config", "reasoning_effort": null,
                    "reasoning_effort_source": "cli_builtin"},
                "paseo": {"provider": "claude", "model": "sonnet", "model_source": "cli_config",
                    "reasoning_effort": "high", "reasoning_effort_source": "worker"},
            })
        );
        let mut odd = with("harnesses", json!(["codex"]));
        odd["effective_harness_defaults"] = json!(["not", "a", "map"]);
        let decision = reg(&mut w, odd).expect("a malformed report never refuses the worker");
        w.commit(&decision);
        let doc = dict(&w.view.worker("worker-1").unwrap());
        assert_eq!(doc["effective_harness_defaults"], json!({}));
    }

    #[test]
    fn registration_keeps_the_machines_codex_models_and_drops_a_malformed_list() {
        let mut w = World::new();
        let mut body = with("harnesses", json!(["codex"]));
        body["codex_model_catalog"] = json!({"fetched_at": "2026-11-19T00:00:00Z", "models": [
            {"slug": "gpt-next", "display_name": "GPT Next", "supported_reasoning_levels": [{"effort": "high"}],
                "default_reasoning_level": "high", "base_instructions": "never kept"},
            {"slug": "rm -rf /"}]});
        let decision = reg(&mut w, body).expect("registered");
        w.commit(&decision);
        let doc = dict(&w.view.worker("worker-1").unwrap());
        assert_eq!(
            doc["codex_model_catalog"]["models"],
            json!([{"id": "gpt-next", "label": "GPT Next", "reasoning_efforts": ["high"],
                "default_reasoning_effort": "high"}])
        );
        let mut odd = with("harnesses", json!(["codex"]));
        odd["codex_model_catalog"] = json!("not a catalog");
        let decision = reg(&mut w, odd).expect("a malformed list never refuses the worker");
        w.commit(&decision);
        let doc = dict(&w.view.worker("worker-1").unwrap());
        assert_eq!(doc["codex_model_catalog"], Value::Null);
    }

    // v1 grants every owner-managed project to its selected workers at start (`projects.initialize`), so a selected
    // worker whose file allowlist predates the project may advertise it; a worker not selected still may not.
    #[test]
    fn a_selected_worker_may_advertise_its_managed_project() {
        let mut w = World::new();
        w.config = crate::config::Config::from_v1(&json!({"projects": {"demo": {}},
            "worker_tokens": {"worker-1": "p"}, "worker_projects": {"worker-1": ["demo"]}}));
        let managed = |selected: &str| {
            json!({"repo-x": {"id": "repo-x", "managed": true, "selected_workers": [selected],
                "github_repo": "owner/x", "test_commands": [["true"]]}})
        };
        w.view.put_setting(crate::config::MANAGED_PROJECTS, managed("worker-1"));
        let decision = reg(&mut w, with("projects", json!(["demo", "repo-x"]))).unwrap();
        w.commit(&decision);
        let worker = dict(&w.view.worker("worker-1").unwrap());
        assert_eq!(worker["projects"], json!(["demo", "repo-x"]));
        w.view.put_setting(crate::config::MANAGED_PROJECTS, managed("worker-2"));
        assert_eq!(
            reg(&mut w, with("projects", json!(["demo", "repo-x"]))).unwrap_err(),
            Rejection::Forbidden("Worker is not authorized for that project".into())
        );
    }

    #[test]
    fn registration_refuses_with_v1_texts() {
        let mut w = World::new();
        w.config = crate::config::Config::from_v1(&json!({"projects": {"demo": {}, "other": {}},
            "worker_projects": {"worker-1": ["demo"]},
            "session_history": {"worker_nodes": {"worker-1": "host-a"}}}));
        let cases = [
            (
                with("id", json!("worker-2")),
                Rejection::Forbidden("Worker credential does not match worker id".into()),
            ),
            (with("id", json!("")), Rejection::BadRequest("Invalid worker id".into())),
            (
                with("harnesses", json!(["gemini"])),
                Rejection::BadRequest("Invalid worker harnesses".into()),
            ),
            (
                with("projects", json!(["nope"])),
                Rejection::BadRequest("Worker advertised an unenrolled project".into()),
            ),
            (
                with("projects", json!(["other"])),
                Rejection::Forbidden("Worker is not authorized for that project".into()),
            ),
            (
                with("evidence_harnesses", json!(["codex"])),
                Rejection::BadRequest("Invalid context-only evidence capability".into()),
            ),
            (
                with("private_history_node", json!("host-a")),
                Rejection::BadRequest("Invalid private history capability".into()),
            ),
            (
                with("local_harness_profiles", json!({"gemini": {}})),
                Rejection::BadRequest("Invalid local harness profiles".into()),
            ),
            (
                with("local_harness_profiles", json!({"codex": {"model": "bad"}})),
                Rejection::BadRequest("Invalid codex model".into()),
            ),
            (
                with("publication_scopes", json!({})),
                Rejection::BadRequest("Invalid publication scopes".into()),
            ),
            (
                with("capacity", json!(9)),
                Rejection::BadRequest("Invalid worker capacity".into()),
            ),
            (
                with("capacity", json!(true)),
                Rejection::BadRequest("Invalid worker capacity".into()),
            ),
            (
                with("machine", json!("bad machine")),
                Rejection::BadRequest("Invalid machine".into()),
            ),
        ];
        for (b, want) in cases {
            assert_eq!(reg(&mut w, b.clone()), Err(want), "{b}");
        }
        let mut b = with("private_history", json!(true));
        b["private_history_node"] = json!("host-b");
        assert_eq!(
            reg(&mut w, b),
            Err(Rejection::Forbidden(
                "Private history machine differs from owner enrollment".into()
            ))
        );
        let mut b = with("evidence_answers", json!(true));
        b["evidence_harnesses"] = json!(["codex"]);
        assert!(reg(&mut w, b).is_ok());
    }

    #[test]
    fn a_revoked_or_narrower_node_refuses_the_projects() {
        let mut w = World::new();
        w.view
            .put(&crate::entities::node::Node::from_v1(&json!({"id": "worker-1", "revoked": true})).unwrap());
        assert_eq!(
            reg(&mut w, base()),
            Err(Rejection::Forbidden(
                "Node enrollment does not allow these projects".into()
            ))
        );
        w.view
            .put(&crate::entities::node::Node::from_v1(&json!({"id": "worker-1", "projects": ["other"]})).unwrap());
        assert!(reg(&mut w, base()).is_err());
        w.view
            .put(&crate::entities::node::Node::from_v1(&json!({"id": "worker-1", "projects": ["demo"]})).unwrap());
        assert!(reg(&mut w, base()).is_ok());
    }

    #[test]
    fn a_fresh_registration_reconciles_fenced_attempts() {
        let mut w = World::new();
        w.put_step(json!({"id": "job-1", "run_id": "run-1", "status": "blocked", "worker_id": "worker-1", "lease_fenced": true}));
        w.put_step(
            json!({"id": "job-2", "run_id": "run-1", "status": "blocked", "worker_id": "worker-1", "lease_fenced": true,
            "outcome_reconciled": true, "outcome_reconciled_by": "owner"}),
        );
        w.put_step(json!({"id": "job-3", "run_id": "run-1", "status": "succeeded", "worker_id": "worker-1", "lease_fenced": true}));
        w.put_step(
            json!({"id": "job-4", "run_id": "run-1", "status": "lost", "worker_id": "worker-1", "lease_fenced": true}),
        );
        w.put_step(json!({"id": "job-5", "run_id": "run-1", "status": "failed", "worker_id": "worker-2", "lease_fenced": true}));
        let decision = reg(&mut w, base()).unwrap();
        w.commit(&decision);
        let by = |id: &str| w.view.step(id).and_then(|s| s.outcome_reconciled_by.get().cloned());
        assert_eq!(by("job-1").as_deref(), Some("worker_restart"));
        assert_eq!(by("job-2").as_deref(), Some("owner"));
        assert_eq!(by("job-3"), None);
        assert_eq!(by("job-4").as_deref(), Some("worker_restart"));
        assert_eq!(by("job-5"), None);
    }

    #[test]
    fn publication_scopes_are_validated_as_v1() {
        let ok = json!([{"repo": "Acme/Demo", "branches": ["main", "main", "release/1"], "policy": "pull_request"}]);
        assert_eq!(
            publication_scopes(&ok),
            Ok(vec![
                json!({"repo": "acme/demo", "branches": ["main", "release/1"], "policy": "pull_request"})
            ])
        );
        let refused = [
            (
                json!([{"repo": "a/b"}]),
                "Publication scopes accept only repository, branches and policy",
            ),
            (
                json!([{"repo": "a/b.git", "branches": ["m"], "policy": "pull_request"}]),
                "Invalid publication repository",
            ),
            (
                json!([{"repo": "https://github.com/a/b", "branches": ["m"], "policy": "pull_request"}]),
                "Invalid publication repository",
            ),
            (
                json!([{"repo": "a", "branches": ["m"], "policy": "pull_request"}]),
                NOT_A_REPO,
            ),
            (
                json!([{"repo": "a/b", "branches": [], "policy": "pull_request"}]),
                "Invalid publication scope",
            ),
            (
                json!([{"repo": "a/b", "branches": ["m"], "policy": "direct"}]),
                "Invalid publication scope",
            ),
            (
                json!([{"repo": "a/b", "branches": ["-x"], "policy": "pull_request"}]),
                "Invalid target branch",
            ),
            (
                json!([{"repo": "a/b", "branches": ["m"], "policy": "pull_request"},
                    {"repo": "A/B", "branches": ["m"], "policy": "pull_request"}]),
                "Invalid publication scope",
            ),
        ];
        for (value, text) in refused {
            assert_eq!(
                publication_scopes(&value),
                Err(Rejection::BadRequest(text.into())),
                "{value}"
            );
        }
        assert_eq!(
            normalize_repo("https://github.com/acme/demo.git"),
            Ok("acme/demo".into())
        );
        assert_eq!(normalize_repo("git@github.com:acme/demo"), Ok("acme/demo".into()));
        assert_eq!(normalize_repo("github.com/acme/demo/"), Ok("acme/demo".into()));
        assert_eq!(
            normalize_repo("https://user@github.com/acme/demo"),
            Err(Rejection::BadRequest(
                "Use a credential-free github.com repository URL".into()
            ))
        );
        for name in ["a..b", "a/.b", "x.lock", "a b", "@", "a@{b"] {
            assert!(branch_name(&json!(name)).is_err(), "{name}");
        }
        assert!(is_node(&json!("host-a_1")) && !is_node(&json!("Host")));
    }

    #[test]
    fn repository_urls_are_refused_with_v1_texts() {
        // Captured from v1 `projects.normalize_repo` (urlsplit's port and IPv6 rules).
        let refused = |text: &str| Err(Rejection::BadRequest(text.to_string()));
        for (input, expected) in [
            ("https://github.com:99999/a/b", refused("Port out of range 0-65535")),
            (
                "https://[::1]/a/b",
                refused("Use a credential-free github.com repository URL"),
            ),
            ("https://:@github.com/a/b", Ok("a/b".to_string())),
            ("https://github.com:0000/a/b", Ok("a/b".to_string())),
            ("https://[github.com/a/b", refused("Invalid IPv6 URL")),
            ("https://gith]ub.com/a/b", refused("Invalid IPv6 URL")),
            (
                "https://github.com:443/a/b",
                refused("Use a credential-free github.com repository URL"),
            ),
            (
                concat!("https://github.com", ":12a/a/b"),
                refused("Port could not be cast to integer value as '12a'"),
            ),
            ("https://github.com:/a/b", Ok("a/b".to_string())),
            ("https://[::1:/a/b", refused("Invalid IPv6 URL")),
        ] {
            assert_eq!(normalize_repo(input), expected, "{input}");
        }
    }
}
