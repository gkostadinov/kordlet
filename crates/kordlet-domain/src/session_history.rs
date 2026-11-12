//! Session history: how the catalog of past agent conversations becomes read-only cards, and which workers may read
//! which project's private history (`swarmhub/session_history.py`).
//!
//! Reading the private archive, its cursor and its schedule are the poller's (P1-20). It parses each listed item with
//! [`metadata`], collects the sessions Kordlet itself ran with [`known_execution_sessions`], and submits each parsed
//! session as `Cmd::ImportHistory { body: { "meta": {...}, "known_sessions": [[provider, id], ...] } }`. A body
//! without `known_sessions` is checked against every step in the view instead (slower, same answer).
//!
//! v1's `session_history_imports` rows are entities of kind [`IMPORT_KIND`], keyed by the run the import created
//! (the one thing that outlives a rotation of the archive's session key), with v1's columns as the document. The two
//! indexes below serve v1's two unique keys; both must be registered by `engine::indexes()`, as
//! `all.extend(crate::session_history::indexes())` (a serialized orchestrator change: `engine.rs` is not this
//! module's file). An import refuses to run without them, rather than risk a duplicate card.
//!
//! An import creates a card in `done` with status `imported_history`, a run of kind `session_history` that is already
//! `completed`, and the settings that tie them together. It never creates a job, a message or a lease.

use std::collections::BTreeSet;

use kordlet_types::{EntityKind, IndexArg, IndexSpec, NewEvent, new_id, parse_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{Config, effective_projects};
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::{Run, V1Entity, text_of, truthy};
use crate::entities::step::Step;
use crate::hub_intake::{put_card, redact_text};
use crate::projects::support::{Draft, Init, casefold, invalid, parse_iso, posix_normpath, py_str, v1_timestamp};
use crate::projects::{kordlet_workspace, normalize_repo};
use crate::reply::Reply;
use crate::view::{View, put};

/// v1's `session_history:status`.
pub const STATUS_KEY: &str = "session_history:status";
/// What the owner is told about an imported conversation.
pub const HISTORY_REASON: &str =
    "Imported conversation history is read-only. Ask a follow-up or create a separate task for new work.";
/// v1's `session_history_imports` rows.
pub const IMPORT_KIND: EntityKind = EntityKind::new("session_history_import");
/// The index on the archive's session key.
pub const INDEX_BY_KEY: &str = "session_history_import_key";
/// The index on the source identity (provider, machine and source session).
pub const INDEX_BY_IDENTITY: &str = "session_history_import_identity";

fn by_session_key(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "session_key")
}

fn by_source_identity(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "source_identity")
}

/// Registration point: the indexes this module declares, one per unique key of v1's table.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: INDEX_BY_KEY,
            kind: IMPORT_KIND,
            columns: &["session_key"],
            extract: by_session_key,
        },
        IndexSpec {
            name: INDEX_BY_IDENTITY,
            kind: IMPORT_KIND,
            columns: &["source_identity"],
            extract: by_source_identity,
        },
    ]
}

/// One listed archive session, validated and normalised by [`metadata`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryMeta {
    pub session_key: String,
    pub source_session_id: String,
    pub machine: String,
    pub provider: String,
    pub project_path: String,
    pub title: String,
    pub updated_at: String,
    pub last_message_at: String,
    pub first_message_at: String,
    pub message_count: i64,
    pub observed_state: String,
}

impl HistoryMeta {
    /// The reference a follow-up question carries to the worker that holds the archive (`history_context:<run>`).
    pub fn context_ref(&self) -> Value {
        json!({"session_key": self.session_key, "machine": self.machine, "provider": self.provider,
            "source_session_id": self.source_session_id, "project_path": self.project_path,
            "updated_at": self.updated_at})
    }
}

/// `private_history.is_node`: a machine as the archive names it, `[a-z0-9][a-z0-9._-]{0,63}`.
pub fn is_node(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| matches!(c, 'a'..='z' | '0'..='9'))
        && value.chars().count() <= 64
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-'))
}

fn is_session_key(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_source_id(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && text.chars().count() <= 160
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

/// `session_history.source_identity`: the stable identity of a source session across rotations of the archive key.
pub fn source_identity(provider: &str, machine: &str, source_session_id: &str) -> String {
    // The three values are ASCII by validation, so Python's compact `json.dumps` writes exactly this.
    crate::projects::support::sha256_str(&format!("[\"{provider}\",\"{machine}\",\"{source_session_id}\"]"))
}

/// `session_history.path_key`: the comparable form of a project directory; a Windows path compares without case.
pub fn path_key(value: &Value) -> Result<String, Rejection> {
    let Some(text) = value
        .as_str()
        .filter(|t| (1..=4096).contains(&t.chars().count()) && !t.chars().any(|c| (c as u32) < 32))
    else {
        return Err(invalid("Invalid project directory"));
    };
    if crate::projects::support::WinPath::parse(text).is_absolute() {
        return Ok(casefold(&posix_normpath(&text.replace('\\', "/"))));
    }
    if !text.starts_with('/') {
        return Err(invalid("Project directory must be absolute"));
    }
    Ok(posix_normpath(text))
}

fn history_date(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str().filter(|t| t.chars().count() <= 80)?;
    parse_iso(text).map(v1_timestamp)
}

/// `session_history._metadata`: one archive listing item as the metadata an import needs, or `None` when it is
/// malformed, still running, a subagent, Kordlet's own session or empty. Titles are redacted and bounded.
pub fn metadata(item: &Value) -> Option<HistoryMeta> {
    let map = item.as_object()?;
    let provider = map
        .get("provider")?
        .as_str()
        .filter(|p| matches!(*p, "codex" | "claude"))?;
    let machine = map.get("machine")?.as_str().filter(|m| is_node(m))?;
    let key = map.get("session_key")?.as_str().filter(|k| is_session_key(k))?;
    let source = map.get("source_session_id")?.as_str().filter(|s| is_source_id(s))?;
    if source.contains(":subagent:") || map.get("last_observed_turn_state").and_then(Value::as_str) == Some("started") {
        return None;
    }
    let project = map.get("project")?;
    path_key(project).ok()?;
    let project = project.as_str()?;
    if kordlet_workspace(project) {
        // Kordlet's own job sessions already live on their task; never import them as history.
        return None;
    }
    let count = map.get("message_count").unwrap_or(&json!(0)).clone();
    let count = if count.is_boolean() { None } else { count.as_i64() }.filter(|c| *c >= 1)?;
    let title_value = map
        .get("title")
        .filter(|t| truthy(t))
        .map_or_else(|| format!("Imported {provider} session"), py_str);
    let title: String = redact_text(&title_value)
        .chars()
        .map(|c| if (c as u32) < 0x20 || c as u32 == 0x7f { ' ' } else { c })
        .take(160)
        .collect();
    let last = history_date(map.get("last_message_at"))?;
    let first = match map.get("first_message_at").filter(|v| truthy(v)) {
        Some(value) => history_date(Some(value))?,
        None => last.clone(),
    };
    let state: String = py_str(
        map.get("last_observed_turn_state")
            .filter(|v| truthy(v))
            .unwrap_or(&json!("unknown")),
    )
    .chars()
    .take(40)
    .collect();
    Some(HistoryMeta {
        session_key: key.to_string(),
        source_session_id: source.to_string(),
        machine: machine.to_string(),
        provider: provider.to_string(),
        project_path: project.to_string(),
        title,
        updated_at: history_date(map.get("updated_at"))?,
        last_message_at: last,
        first_message_at: first,
        message_count: count,
        observed_state: state,
    })
}

/// `session_history._match`: the project whose history directory holds the session's directory, the longest binding
/// winning; `None` when no binding matches or two projects tie.
pub fn match_project(
    projects: &std::collections::BTreeMap<String, Value>,
    machine: &str,
    project_path: &str,
) -> Option<String> {
    let current = path_key(&json!(project_path)).ok()?;
    let mut matches: Vec<(usize, &String)> = Vec::new();
    for (project, settings) in projects {
        let Some(Value::Array(bindings)) = settings.get("history_directories") else {
            continue;
        };
        for binding in bindings {
            if binding.get("machine").and_then(Value::as_str) != Some(machine) {
                continue;
            }
            let Some(parent) = binding.get("path").and_then(|p| path_key(p).ok()) else {
                continue;
            };
            let subtree = binding.get("subtree") == Some(&Value::Bool(true));
            let inside = current.starts_with(&format!("{}/", parent.trim_end_matches('/')));
            if current == parent || (subtree && inside) {
                matches.push((parent.chars().count(), project));
            }
        }
    }
    let longest = matches.iter().map(|(length, _)| *length).max()?;
    let choices: BTreeSet<&String> = matches.iter().filter(|(l, _)| *l == longest).map(|(_, p)| *p).collect();
    (choices.len() == 1)
        .then(|| choices.into_iter().next().cloned())
        .flatten()
}

/// `session_history.grants`: the bindings a worker may read, with no reader key and no conversation. Empty unless the
/// owner named the worker an answer worker and its node is neither revoked nor disabled.
pub fn grants(view: &dyn View, config: &Config, worker_id: &str) -> Value {
    let node = view.node(worker_id).map(|n| n.to_v1()).unwrap_or_else(|| json!({}));
    let allowed = config
        .get("session_history")
        .and_then(|s| s.get("answer_workers"))
        .map(crate::projects::support::strings)
        .unwrap_or_default();
    if !allowed.iter().any(|w| w == worker_id)
        || node.get("revoked").is_some_and(truthy)
        || node.get("enabled") == Some(&Value::Bool(false))
    {
        return json!({"bindings": []});
    }
    let scopes = view
        .setting("history_worker_projects")
        .filter(Value::is_object)
        .or_else(|| config.get("history_worker_projects").cloned())
        .unwrap_or_else(|| json!({}));
    let scope: BTreeSet<String> = scopes
        .get(worker_id)
        .map(crate::projects::support::strings)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut bindings = Vec::new();
    for (project, settings) in effective_projects(view, config) {
        if !scope.contains(&project) {
            continue;
        }
        if let Some(Value::Array(items)) = settings.get("history_directories") {
            for binding in items {
                let mut shown = Map::new();
                shown.insert("project".to_string(), json!(project));
                if let Value::Object(map) = binding {
                    shown.extend(map.clone());
                }
                bindings.push(Value::Object(shown));
            }
        }
    }
    json!({"bindings": bindings})
}

/// `session_history.record_paths` for a caller that cannot keep the bindings of a refused list: the history paths a
/// worker reports on register and heartbeat, all or nothing. A malformed list changes nothing and answers the refusal.
///
/// This is not v1: v1 commits each binding as it goes, so a malformed observation late in the list keeps the earlier
/// bindings. [`record_paths_partial`] is v1's behaviour; a caller that can commit events and still answer a refusal
/// (the register and heartbeat decider answers `Reply::RejectedAfterCommit` for exactly this) calls it instead, and
/// this function then has no caller. It stays because the decider's seam is `Result<Vec<NewEvent>, Rejection>`, a
/// signature frozen for the package that integrates the domain.
pub fn record_paths(ctx: &mut Ctx<'_>, worker_id: &str, paths: &Value) -> Result<Vec<NewEvent>, Rejection> {
    match record_paths_partial(ctx, worker_id, paths) {
        (events, None) => Ok(events),
        (_, Some(refusal)) => Err(refusal),
    }
}

/// `session_history.record_paths`: the history paths a worker reports on register and heartbeat. A reported
/// workspace becomes a binding only when its repository names exactly one project in the worker's history scope and
/// no saved binding already covers it. A full binding list never rejects the heartbeat.
///
/// Exactly v1's partial commit: observations are handled in order and each binding is kept as it is made, so a
/// malformed observation stops the list with the bindings before it recorded. The answer is the events of those
/// bindings and, when the list was malformed or the node is revoked, the refusal v1 raised (a revoked node and a list
/// that is not a list of at most 32 raise before any binding, so they come with no events).
pub fn record_paths_partial(ctx: &mut Ctx<'_>, worker_id: &str, paths: &Value) -> (Vec<NewEvent>, Option<Rejection>) {
    match bind_paths(ctx, worker_id, paths) {
        Ok(events) => (events, None),
        Err((events, refusal)) => (events, Some(refusal)),
    }
}

/// The body of [`record_paths_partial`]: `Err` carries the bindings made before the refusal.
fn bind_paths(ctx: &mut Ctx<'_>, worker_id: &str, paths: &Value) -> Result<Vec<NewEvent>, (Vec<NewEvent>, Rejection)> {
    let nothing = |refusal: Rejection| (Vec::new(), refusal);
    let Some(observations) = paths.as_array().filter(|p| p.len() <= 32) else {
        return Err(nothing(invalid("Invalid history directory observations")));
    };
    let worker = ctx
        .view
        .worker(worker_id)
        .map(|w| w.to_v1())
        .unwrap_or_else(|| json!({}));
    let machine = worker
        .get("private_history_node")
        .and_then(Value::as_str)
        .map(str::to_string);
    let expected = ctx
        .config
        .get("session_history")
        .and_then(|s| s.get("worker_nodes"))
        .and_then(|n| n.get(worker_id))
        .and_then(Value::as_str);
    let enabled = worker.get("private_history").is_some_and(truthy);
    let Some(machine) = machine.filter(|m| enabled && is_node(m) && Some(m.as_str()) == expected) else {
        return Ok(Vec::new());
    };
    let mut d = Draft::new(ctx, Init::Projects);
    if d.node_map(worker_id)
        .is_some_and(|n| n.get("revoked").is_some_and(truthy))
    {
        return Err(nothing(Rejection::Forbidden("Node is revoked".to_string())));
    }
    let scope: BTreeSet<String> = d
        .history_scopes
        .get(worker_id)
        .map(crate::projects::support::strings)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let bad = || invalid("Invalid history directory observation");
    for item in observations {
        // An observation that v1 raises on stops the list; the bindings made so far stay.
        let checked = (|| {
            let map = item
                .as_object()
                .filter(|m| m.len() == 2 && m.contains_key("path") && m.contains_key("github_repo"))
                .ok_or_else(bad)?;
            path_key(&map["path"])?;
            Ok::<_, Rejection>((map, casefold(&normalize_repo(&map["github_repo"])?)))
        })();
        let (map, repo) = match checked {
            Ok(parts) => parts,
            Err(refusal) => return Err((d.into_events(), refusal)),
        };
        let path = map["path"].as_str().unwrap_or_default();
        // Exact saved UI bindings win; ambiguous repository workspaces stay unmatched.
        if match_project(&d.projects, &machine, path).is_some() {
            continue;
        }
        let mut choices: Vec<String> = d
            .projects
            .iter()
            .filter(|(id, p)| {
                scope.contains(*id)
                    && casefold(p.get("github_repo").and_then(Value::as_str).unwrap_or_default()) == repo
            })
            .map(|(id, _)| id.clone())
            .collect();
        if choices.len() > 1 {
            let managed: Vec<String> = choices
                .iter()
                .filter(|id| d.projects[*id].get("managed").is_some_and(truthy))
                .cloned()
                .collect();
            if managed.len() == 1 {
                choices = managed;
            }
        }
        if choices.len() == 1 {
            if kordlet_workspace(path) {
                continue;
            }
            let mark = d.mark();
            // A full binding list is not a reason to reject the worker's heartbeat.
            if d.add_history_binding(&choices[0], &json!(machine), &map["path"])
                .is_err()
            {
                d.restore(mark);
            }
        }
    }
    Ok(d.into_events())
}

/// `session_history._known_execution_sessions`: the (harness, session) pairs Kordlet's own steps ran, so an archive
/// listing of one is never imported as history.
pub fn known_execution_sessions<'s>(steps: impl IntoIterator<Item = &'s Step>) -> BTreeSet<(String, String)> {
    let mut known = BTreeSet::new();
    for step in steps {
        let doc = step.to_v1();
        let harness = doc.get("harness").map(py_str).unwrap_or_default();
        let result = doc.get("result").cloned().unwrap_or_else(|| json!({}));
        let session = result
            .get("session_id")
            .filter(|s| truthy(s))
            .or_else(|| {
                result
                    .get("data")
                    .and_then(|d| d.get("session"))
                    .and_then(|s| s.get("session_id"))
            })
            .filter(|s| truthy(s));
        if let Some(session) = session {
            known.insert((harness.clone(), py_str(session)));
        }
        if let Some(Value::Array(attempts)) = doc.get("attempt_history") {
            for attempt in attempts {
                if let Some(session) = attempt.get("session_id").filter(|s| truthy(s)) {
                    let used = attempt
                        .get("harness")
                        .filter(|h| truthy(h))
                        .map(py_str)
                        .unwrap_or_else(|| harness.clone());
                    known.insert((used, py_str(session)));
                }
            }
        }
    }
    known
}

/// Every step in the view, by status: the slow path of the `known_sessions` default.
fn all_steps(view: &dyn View) -> Vec<Step> {
    let mut steps = Vec::new();
    for status in [
        "queued",
        "running",
        "succeeded",
        "failed",
        "blocked",
        "cancelled",
        "lost",
        "parked",
        "superseded",
    ] {
        for doc in view.query("step_status", &[IndexArg::from(status)]) {
            if let Some(step) = Step::from_doc(&doc) {
                steps.push(step);
            }
        }
    }
    steps
}

/// The `session_history_imports` row of an entity document, with the identity backfilled from the run's origin for a
/// row an older release wrote without one.
fn row_of(view: &dyn View, doc: kordlet_types::EntityDoc) -> Map<String, Value> {
    let mut row = doc.doc.as_object().cloned().unwrap_or_default();
    row.insert("run_id".to_string(), json!(doc.id));
    if !row.get("source_identity").is_some_and(truthy)
        && let Some(run) = view.run(&doc.id)
        && let Some(origin) = run.to_v1().get("origin")
    {
        let part = |key: &str| origin.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        if !part("provider").is_empty() && !part("machine").is_empty() && !part("thread_id").is_empty() {
            row.insert(
                "source_identity".to_string(),
                json!(source_identity(&part("provider"), &part("machine"), &part("thread_id"))),
            );
        }
    }
    row
}

/// The outcome of one import, as the reply tells the poller.
fn outcome(matched: bool, imported: bool) -> Decision {
    Decision::reply(Reply::V1(json!({"matched": matched, "imported": imported})))
}

/// `SessionHistory._import` and the match in front of it (`swarmhub/session_history.py:194-263`): one parsed archive
/// session becomes, or refreshes, a read-only history card and its run.
///
/// The session's directory must match exactly one project's history binding. A session Kordlet ran itself, one whose
/// run was imported from another source, and one whose archive timestamp is not newer than the stored one are left
/// alone. A source session keeps its card and run when the archive rotates its key. A hub card for the same source
/// thread is linked, not duplicated, and keeps its lane.
///
/// Answers `{"matched": bool, "imported": bool}`: `matched` is whether a project claims the session (v1 counts it as
/// observed), `imported` whether a new card was made.
pub fn import(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let meta: HistoryMeta = serde_json::from_value(body.get("meta").cloned().unwrap_or(Value::Null))
        .map_err(|_| invalid("Invalid history session"))?;
    let well_formed = is_node(&meta.machine)
        && matches!(meta.provider.as_str(), "codex" | "claude")
        && is_session_key(&meta.session_key)
        && is_source_id(&meta.source_session_id)
        && path_key(&json!(meta.project_path)).is_ok()
        && [&meta.updated_at, &meta.last_message_at, &meta.first_message_at]
            .iter()
            .all(|t| parse_rfc3339(t).is_some());
    if !well_formed {
        return Err(invalid("Invalid history session"));
    }
    for index in [INDEX_BY_KEY, INDEX_BY_IDENTITY] {
        if ctx.view.index_spec(index).is_none() {
            return Err(invalid("Session history indexes are not registered"));
        }
    }
    let mut d = Draft::new(ctx, Init::Projects);
    let Some(project) = match_project(&d.projects, &meta.machine, &meta.project_path) else {
        return Ok(outcome(false, false));
    };
    let known: BTreeSet<(String, String)> = match body.get("known_sessions") {
        Some(Value::Array(pairs)) => pairs
            .iter()
            .filter_map(|p| Some((p.get(0)?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string())))
            .collect(),
        _ => known_execution_sessions(all_steps(d.view()).iter()),
    };
    if known.contains(&(meta.provider.clone(), meta.source_session_id.clone())) {
        return Ok(outcome(true, false));
    }
    let identity = source_identity(&meta.provider, &meta.machine, &meta.source_session_id);
    let first = |index: &str, arg: &str| d.view().query(index, &[IndexArg::from(arg)]).into_iter().next();
    let key_row = first(INDEX_BY_KEY, &meta.session_key).map(|doc| row_of(d.view(), doc));
    let identity_row = first(INDEX_BY_IDENTITY, &identity).map(|doc| row_of(d.view(), doc));
    let run_of = |row: &Map<String, Value>| {
        row.get("run_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    if let (Some(a), Some(b)) = (&key_row, &identity_row)
        && run_of(a) != run_of(b)
    {
        return Ok(outcome(true, false));
    }
    let row = key_row.or(identity_row);
    if let Some(row) = &row {
        if row.get("project").and_then(Value::as_str) != Some(project.as_str()) {
            return Ok(outcome(true, false));
        }
        let original = d
            .view()
            .run(&run_of(row))
            .and_then(|r| r.to_v1().get("origin").cloned())
            .unwrap_or_else(|| json!({}));
        let same = original.get("provider").and_then(Value::as_str) == Some(meta.provider.as_str())
            && original.get("machine").and_then(Value::as_str) == Some(meta.machine.as_str())
            && original.get("thread_id").and_then(Value::as_str) == Some(meta.source_session_id.as_str());
        if !same {
            return Ok(outcome(true, false));
        }
        let stored = history_date(row.get("updated_at"));
        let newer = stored.as_deref().and_then(parse_rfc3339);
        let incoming = parse_rfc3339(&meta.updated_at);
        let stale = match (newer, incoming) {
            (Some(stored), Some(incoming)) => {
                stored > incoming
                    || (stored == incoming
                        && row.get("session_key").and_then(Value::as_str) == Some(meta.session_key.as_str()))
            }
            _ => true,
        };
        if stale {
            return Ok(outcome(true, false));
        }
    }
    let existing_card = match &row {
        Some(row) => match row
            .get("card_id")
            .and_then(Value::as_str)
            .and_then(|id| d.view().card(id))
        {
            Some(card) => Some(card.to_v1().as_object().cloned().unwrap_or_default()),
            None => return Ok(outcome(true, false)),
        },
        None => None,
    };
    // An exact registered source thread may already be an active hub card.
    let card = existing_card.or_else(|| {
        d.view()
            .query("card_project", &[IndexArg::from(project.as_str())])
            .into_iter()
            .filter_map(|doc| doc.doc.as_object().cloned())
            .find(|candidate| {
                let origin = candidate.get("origin").cloned().unwrap_or_else(|| json!({}));
                origin.get("source").and_then(Value::as_str) == Some("agent_hub")
                    && origin.get("thread_id").and_then(Value::as_str) == Some(meta.source_session_id.as_str())
                    && casefold(&origin.get("tool").map(py_str).unwrap_or_default()) == meta.provider
                    && origin.get("machine").and_then(Value::as_str) == Some(meta.machine.as_str())
            })
    });
    let stamp = v1_timestamp(ctx.now);
    let run_id = match &row {
        Some(row) => run_of(row),
        None => new_id("run", ctx.now, ctx.entropy),
    };
    let mut card = match card {
        Some(card) => card,
        None => json!({"id": new_id("card", ctx.now, ctx.entropy), "project": project, "lane": "done",
            "status": "imported_history", "title": meta.title,
            "description": "Imported conversation history. Outcomes are unverified.", "managed_externally": true,
            "autopilot": false, "run_id": null, "assignee": {"harness": meta.provider},
            "created_at": meta.first_message_at, "completion_action": "verify",
            "completion": {"action": "imported_history", "verified": false},
            "origin": {"source": "session_history"}})
        .as_object()
        .cloned()
        .unwrap_or_default(),
    };
    let origin = json!({"source": "session_history", "provider": meta.provider, "tool": meta.provider,
        "machine": meta.machine, "thread_id": meta.source_session_id, "project_path": meta.project_path,
        "source_updated_at": meta.last_message_at, "message_count": meta.message_count});
    if card.get("origin").and_then(|o| o.get("source")).and_then(Value::as_str) == Some("session_history") {
        card.insert("origin".to_string(), origin.clone());
        card.insert("title".to_string(), json!(meta.title));
        card.insert("imported_at".to_string(), json!(stamp));
        card.insert("external_reported_at".to_string(), json!(meta.last_message_at));
    }
    let followup = json!({"run_id": run_id, "mode": "recorded_context", "available": true});
    card.insert("followup".to_string(), followup.clone());
    let card_id = card.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    d.set_setting(&format!("history_followup:{card_id}"), followup);
    let before_run: Option<Run> = d.view().run(&run_id);
    let mut run = match &before_run {
        Some(run) => run.to_v1().as_object().cloned().unwrap_or_default(),
        None => json!({"id": run_id, "project": project, "kind": "session_history", "history_only": true,
            "source_card_id": card_id, "idea": meta.title, "source": "session_history", "cycle": 0,
            "status": "completed", "brain_harness": meta.provider, "created_at": meta.first_message_at,
            "summary": "Imported conversation history. Kordlet has not verified changes, tests, merge or deployment.",
            "completion": {"action": "imported_history", "verified": false}})
        .as_object()
        .cloned()
        .unwrap_or_default(),
    };
    run.insert("origin".to_string(), origin);
    run.insert("updated_at".to_string(), json!(stamp));
    run.insert("imported_at".to_string(), json!(stamp));
    if let Ok(after) = Run::from_v1(&Value::Object(run))
        && let Some(event) = put(before_run.as_ref(), &after)
    {
        d.emit(vec![event]);
    }
    d.set_setting(&format!("history_context:{run_id}"), meta.context_ref());
    put_card(&mut d, card);
    let mut set = Map::new();
    set.insert("session_key".to_string(), json!(meta.session_key));
    set.insert("updated_at".to_string(), json!(meta.updated_at));
    set.insert("source_identity".to_string(), json!(identity));
    if row.is_none() {
        set.insert("project".to_string(), json!(project));
        set.insert("card_id".to_string(), json!(card_id));
        set.insert("run_id".to_string(), json!(run_id));
    }
    d.field_change(IMPORT_KIND, &run_id, set, Vec::new());
    d.event(
        if row.is_some() {
            "history.updated"
        } else {
            "history.imported"
        },
        json!({"card_id": card_id, "project": project, "verified": false})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        Some(&run_id),
    );
    Ok(Decision {
        events: d.into_events(),
        reply: Reply::V1(json!({"matched": true, "imported": row.is_none()})),
        ..Decision::empty()
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::command::system::Cmd;
    use crate::config::effective_project;
    use crate::engine::Command;
    use crate::entities::card::{self, Card};
    use crate::entities::step::Step;
    use crate::projects::testing::{World, obj};

    const DIR: &str = "/home/user/project";

    /// The fixture on a view that serves only the indexes `engine::indexes()` declares.
    fn engine_world() -> World {
        let mut world = World::new(json!({
            "projects": {"demo": {"authorization": "History questions only", "history_only": true,
                "allowed_harnesses": ["codex", "claude"], "completion_action": "verify",
                "history_directories": [{"machine": "host-a", "path": DIR, "subtree": false}]}},
            "worker_tokens": {"reader": "p"}, "evidence_answer_workers": ["reader"],
            "session_history": {"enabled": true, "answer_workers": ["reader"], "worker_nodes": {"reader": "host-a"}},
            "history_worker_projects": {"reader": ["demo"]}}));
        world.node(json!({"id": "reader", "machine": "host-a", "projects": [], "enabled": true}));
        let reader = crate::entities::worker::Worker::from_v1(&json!({"id": "reader", "machine": "host-a",
            "projects": [], "capacity": 1, "harnesses": ["codex"], "evidence_answers": true,
            "evidence_harnesses": ["codex"], "private_history": true, "private_history_node": "host-a"}))
        .expect("a worker");
        world.view.put(&reader);
        world
    }

    /// The fixture with the history indexes added by hand, whatever the engine registers.
    fn world() -> World {
        engine_world().with_history_indexes()
    }

    fn item() -> Value {
        json!({"session_key": "a".repeat(64), "source_session_id": "saved-session", "provider": "codex",
            "machine": "host-a", "project": DIR, "title": "Prior implementation discussion", "message_count": 8,
            "first_message_at": "2026-01-01T00:00:00Z", "last_message_at": "2026-01-02T00:00:00Z",
            "updated_at": "2026-01-02T00:01:00Z", "last_observed_turn_state": "finished"})
    }

    fn with(mut base: Value, changes: Value) -> Value {
        if let (Some(map), Some(extra)) = (base.as_object_mut(), changes.as_object()) {
            map.extend(extra.clone());
        }
        base
    }

    fn submit(world: &mut World, item: &Value) -> Result<Decision, Rejection> {
        let meta = metadata(item).expect("a listable session");
        let body = obj(json!({ "meta": meta }));
        world.run(Command::System(Cmd::ImportHistory { body }))
    }

    fn answer(decision: Decision) -> Value {
        match decision.reply {
            Reply::V1(value) => value,
            other => panic!("{other:?}"),
        }
    }

    fn cards(world: &World) -> Vec<Value> {
        world.view.docs_of(&card::KIND).map(|d| d.doc.clone()).collect()
    }

    fn run_of(world: &World, card: &Value) -> Value {
        let id = card["followup"]["run_id"].as_str().expect("a follow-up run");
        world.view.run(id).expect("a run").to_v1()
    }

    #[test]
    fn an_import_is_a_done_metadata_only_card_without_execution() {
        let mut world = world();
        let decision = submit(&mut world, &item()).expect("imported");
        assert!(
            decision
                .events
                .iter()
                .any(|e| e.event.kind_name() == "history.imported")
        );
        let imported = decision
            .events
            .iter()
            .find(|e| e.event.kind_name() == "history.imported")
            .expect("an event");
        let run_id = world
            .view
            .docs_of(&crate::entities::run::KIND)
            .next()
            .expect("a run")
            .id
            .clone();
        assert_eq!(imported.stream, format!("run:{run_id}"));
        assert_eq!(answer(decision), json!({"matched": true, "imported": true}));
        let card = cards(&world).remove(0);
        assert_eq!(
            (card["lane"].clone(), card["status"].clone()),
            (json!("done"), json!("imported_history"))
        );
        assert_eq!(card["completion"]["verified"], json!(false));
        assert_eq!(card["run_id"], json!(null));
        assert_eq!(card["title"], json!("Prior implementation discussion"));
        assert_eq!(card["created_at"], json!("2026-01-01T00:00:00+00:00"));
        assert_eq!(card["origin"]["source"], json!("session_history"));
        assert_eq!(card["origin"]["thread_id"], json!("saved-session"));
        assert_eq!(card["followup"]["mode"], json!("recorded_context"));
        let run = run_of(&world, &card);
        assert_eq!(
            (run["kind"].clone(), run["status"].clone()),
            (json!("session_history"), json!("completed"))
        );
        assert_eq!(run["history_only"], json!(true));
        assert!(run.get("verified_commit").is_none());
        assert_eq!(run["source_card_id"], card["id"]);
        assert!(world.view.queued_steps().is_empty() && world.view.running_steps().is_empty());
        assert!(
            world
                .view
                .messages_of_run(run["id"].as_str().expect("an id"))
                .is_empty()
        );
        let card_id = card["id"].as_str().expect("an id");
        assert_eq!(
            world.setting(&format!("history_followup:{card_id}")),
            Some(card["followup"].clone())
        );
        let reference = world
            .setting(&format!("history_context:{}", run["id"].as_str().expect("an id")))
            .expect("a reference");
        assert_eq!(reference["session_key"], json!("a".repeat(64)));
        assert_eq!(reference["project_path"], json!(DIR));
        assert_eq!(reference["updated_at"], json!("2026-01-02T00:01:00+00:00"));
        let row = world
            .view
            .entity(IMPORT_KIND, run["id"].as_str().expect("an id"))
            .expect("a row");
        assert_eq!(
            row["source_identity"],
            json!(source_identity("codex", "host-a", "saved-session"))
        );
        assert_eq!(row["project"], json!("demo"));
        assert_eq!(row["card_id"], card["id"]);
    }

    #[test]
    fn a_duplicate_scan_changes_nothing_and_a_newer_one_updates_the_same_card() {
        let mut world = world();
        submit(&mut world, &item()).expect("imported");
        let first = cards(&world);
        let repeat = submit(&mut world, &item()).expect("repeated");
        assert!(repeat.events.is_empty());
        assert_eq!(answer(repeat), json!({"matched": true, "imported": false}));
        let later = with(
            item(),
            json!({"updated_at": "2026-01-03T00:00:00Z", "title": "Renamed discussion"}),
        );
        let update = submit(&mut world, &later).expect("updated");
        assert!(update.events.iter().any(|e| e.event.kind_name() == "history.updated"));
        assert_eq!(answer(update), json!({"matched": true, "imported": false}));
        let now = cards(&world);
        assert_eq!(now.len(), 1);
        assert_eq!(now[0]["id"], first[0]["id"]);
        assert_eq!(now[0]["title"], json!("Renamed discussion"));
        assert_eq!(now[0]["followup"], first[0]["followup"]);
        assert_eq!(world.view.docs_of(&crate::entities::run::KIND).count(), 1);
        // The same scan again is now stale.
        assert!(submit(&mut world, &later).expect("stale").events.is_empty());
    }

    #[test]
    fn running_subagent_and_foreign_sessions_are_not_listed_and_other_directories_do_not_match() {
        let world = world();
        for change in [
            json!({"last_observed_turn_state": "started"}),
            json!({"source_session_id": "id:subagent:child"}),
            json!({"provider": "gemini"}),
            json!({"project": "/home/user/.config/kordlet/worker-state/job"}),
            json!({"message_count": 0}),
            json!({"message_count": true}),
            json!({"session_key": "short"}),
            json!({"machine": "Bad Machine"}),
            json!({"updated_at": "yesterday"}),
            json!({"project": "relative"}),
        ] {
            assert_eq!(metadata(&with(item(), change.clone())), None, "{change}");
        }
        assert_eq!(metadata(&json!("text")), None);
        let mut world = world;
        for project in ["/home/user/project-other", "/home/user/project/child"] {
            let listed = with(item(), json!({ "project": project }));
            assert!(metadata(&listed).is_some());
            let reply = answer(submit(&mut world, &listed).expect("answered"));
            assert_eq!(reply["matched"], json!(false), "{project}");
        }
        assert!(cards(&world).is_empty());
    }

    #[test]
    fn a_session_kordlet_ran_itself_is_not_imported_as_history() {
        let mut world = world();
        let step = Step::from_v1(
            &json!({"id": "existing-job", "run_id": "other-run", "status": "succeeded",
            "stage": "plan", "harness": "codex", "result": {"session_id": "saved-session"}}),
        )
        .expect("a step");
        world.view.put(&step);
        let reply = answer(submit(&mut world, &item()).expect("answered"));
        assert_eq!(reply, json!({"matched": true, "imported": false}));
        assert!(cards(&world).is_empty());
        // The poller may hand in the known sessions itself; the answer is the same.
        let mut other = self::world();
        let meta = metadata(&item()).expect("listable");
        let body = obj(json!({"meta": meta, "known_sessions": [["codex", "saved-session"]]}));
        let decision = other
            .run(Command::System(Cmd::ImportHistory { body }))
            .expect("answered");
        assert!(decision.events.is_empty());
        assert!(cards(&other).is_empty());
        let body = obj(json!({"meta": metadata(&item()), "known_sessions": [["claude", "saved-session"]]}));
        other
            .run(Command::System(Cmd::ImportHistory { body }))
            .expect("imported");
        assert_eq!(cards(&other).len(), 1);
    }

    #[test]
    fn known_sessions_come_from_results_and_every_attempt() {
        let steps = [
            Step::from_v1(&json!({"id": "a", "harness": "codex", "result": {"session_id": "s1"}})).expect("a step"),
            Step::from_v1(&json!({"id": "b", "harness": "claude", "result": {"data": {"session": {"session_id": "s2"}}}}))
                .expect("a step"),
            Step::from_v1(&json!({"id": "c", "harness": "codex", "result": {},
                "attempt_history": [{"session_id": "s3"}, {"session_id": "s4", "harness": "claude"}, {"harness": "codex"}]}))
            .expect("a step"),
            Step::from_v1(&json!({"id": "d"})).expect("a step"),
        ];
        let known: Vec<(String, String)> = known_execution_sessions(steps.iter()).into_iter().collect();
        let expected = [("claude", "s2"), ("claude", "s4"), ("codex", "s1"), ("codex", "s3")];
        assert_eq!(
            known,
            expected
                .iter()
                .map(|(h, s)| (h.to_string(), s.to_string()))
                .collect::<Vec<_>>()
        );
    }

    fn hub_card() -> Value {
        json!({"id": "hub-card", "project": "demo", "title": "Active work", "description": "Reported task",
            "lane": "implement", "status": "implementing", "managed_externally": true,
            "origin": {"source": "agent_hub", "thread_id": "saved-session", "machine": "host-a", "tool": "codex"}})
    }

    #[test]
    fn an_exact_hub_card_is_linked_without_moving_its_active_lane() {
        let mut world = world();
        world.view.put(&Card::from_v1(&hub_card()).expect("a card"));
        submit(&mut world, &item()).expect("imported");
        let all = cards(&world);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["id"], json!("hub-card"));
        assert_eq!(all[0]["lane"], json!("implement"));
        assert_eq!(all[0]["origin"]["source"], json!("agent_hub"));
        assert_eq!(all[0]["title"], json!("Active work"));
        assert!(all[0]["followup"]["run_id"].is_string());
        assert!(world.setting("history_followup:hub-card").is_some());
        // Another machine's thread of the same id is not that card.
        let mut other = self::world();
        let mut foreign = hub_card();
        foreign["origin"]["machine"] = json!("host-b");
        other.view.put(&Card::from_v1(&foreign).expect("a card"));
        submit(&mut other, &item()).expect("imported");
        assert_eq!(cards(&other).len(), 2);
    }

    fn pinned_world() -> (World, Value, Value) {
        let mut world = world();
        submit(&mut world, &item()).expect("imported");
        let card = cards(&world).remove(0);
        let run = run_of(&world, &card);
        (world, card, run)
    }

    #[test]
    fn a_pinned_archive_key_rejects_source_header_rewrites_and_keeps_the_run() {
        let (mut world, card, run) = pinned_world();
        let run_id = run["id"].as_str().expect("an id").to_string();
        let reference = world
            .setting(&format!("history_context:{run_id}"))
            .expect("a reference");
        let origin = run["origin"].clone();
        let mut projects = world.config.projects.clone();
        if let Some(Value::Object(demo)) = projects.get_mut("demo")
            && let Some(Value::Array(bindings)) = demo.get_mut("history_directories")
        {
            bindings.push(json!({"machine": "host-a", "path": "/home/user/another-approved", "subtree": false}));
            bindings.push(json!({"machine": "host-b", "path": DIR, "subtree": false}));
        }
        world.config.projects = projects;
        for change in [
            json!({"provider": "claude"}),
            json!({"source_session_id": "different-source-session"}),
            json!({"machine": "host-b"}),
            json!({"project": "/home/user/not-approved"}),
        ] {
            let rewritten = with(
                with(item(), change.clone()),
                json!({"updated_at": "2026-01-04T00:00:00Z"}),
            );
            let decision = submit(&mut world, &rewritten).expect("answered");
            assert!(decision.events.is_empty(), "{change}");
            assert_eq!(
                world.setting(&format!("history_context:{run_id}")),
                Some(reference.clone())
            );
            assert_eq!(
                world.view.run(&run_id).map(|r| r.to_v1()["origin"].clone()),
                Some(origin.clone())
            );
            assert_eq!(cards(&world).len(), 1);
            assert_eq!(cards(&world)[0]["id"], card["id"]);
        }
    }

    #[test]
    fn the_directory_can_change_only_within_the_same_approved_project() {
        let (mut world, card, run) = pinned_world();
        let mut projects = world.config.projects.clone();
        if let Some(Value::Object(demo)) = projects.get_mut("demo")
            && let Some(Value::Array(bindings)) = demo.get_mut("history_directories")
        {
            bindings.push(json!({"machine": "host-a", "path": "/home/user/project/approved-child", "subtree": false}));
        }
        world.config.projects = projects;
        let moved = with(
            item(),
            json!({"project": "/home/user/project/approved-child", "updated_at": "2026-01-05T00:00:00Z"}),
        );
        submit(&mut world, &moved).expect("updated");
        let current = world
            .view
            .run(run["id"].as_str().expect("an id"))
            .expect("a run")
            .to_v1();
        assert_eq!(
            current["origin"]["project_path"],
            json!("/home/user/project/approved-child")
        );
        assert_eq!(cards(&world)[0]["id"], card["id"]);
        assert_eq!(cards(&world).len(), 1);
    }

    #[test]
    fn a_rotated_archive_key_rebinds_one_durable_card_and_run() {
        let (mut world, card, run) = pinned_world();
        let run_id = run["id"].as_str().expect("an id").to_string();
        let rotated = with(
            item(),
            json!({"session_key": "b".repeat(64), "updated_at": "2026-01-04T00:00:00Z"}),
        );
        submit(&mut world, &rotated).expect("rebound");
        assert!(submit(&mut world, &rotated).expect("stale").events.is_empty());
        let all = cards(&world);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["id"], card["id"]);
        assert_eq!(all[0]["followup"]["run_id"], json!(run_id));
        assert_eq!(world.view.docs_of(&crate::entities::run::KIND).count(), 1);
        assert_eq!(
            world
                .setting(&format!("history_context:{run_id}"))
                .expect("a reference")["session_key"],
            json!("b".repeat(64))
        );
        let by_key = |key: &str| world.view.query(INDEX_BY_KEY, &[IndexArg::from(key)]);
        assert_eq!(by_key(&"b".repeat(64)).len(), 1);
        assert!(by_key(&"a".repeat(64)).is_empty());
        let identity = source_identity("codex", "host-a", "saved-session");
        assert_eq!(
            world
                .view
                .query(INDEX_BY_IDENTITY, &[IndexArg::from(identity.as_str())])
                .len(),
            1
        );
        // The old key listed again, with the same archive time, is stale for the rebound row.
        assert!(submit(&mut world, &item()).expect("old key").events.is_empty());
    }

    #[test]
    fn a_hub_update_keeps_the_history_link_of_the_card_it_rebuilds() {
        let mut world = world();
        world.config = Config::from_v1(&json!({
            "projects": {"demo": {"authorization": "x", "managed": true,
                "history_directories": [{"machine": "host-a", "path": DIR, "subtree": false}]}},
            "hub_intake": {"enabled": true, "command": ["hub"], "project_map": {DIR: "demo"}, "since": "2026-01-01T00:00:00Z"},
            "session_history": {"enabled": true}}));
        let task = |note: &str, updated: &str| {
            json!({"id": "task-original", "project": DIR, "status": "active", "created_at": "2026-01-01T00:00:00Z",
                "updated_at": updated, "title": "Original external work", "owner": "original-codex",
                "created_by": "original-codex", "note": note})
        };
        let agent = json!({"id": "original-codex", "tool": "codex", "machine": "host-a", "thread": "saved-session"});
        let import_hub = |world: &mut World, task: Value| {
            let body = obj(json!({"tasks": [task], "agents": [agent.clone()]}));
            world.run(Command::System(Cmd::ImportHub { body })).expect("imported");
        };
        import_hub(
            &mut world,
            task("Stage: implement\nImplementation underway", "2026-01-02T00:00:00Z"),
        );
        submit(&mut world, &item()).expect("linked");
        let linked = cards(&world);
        assert_eq!(linked.len(), 1);
        let id = linked[0]["id"].as_str().expect("an id").to_string();
        let followup = linked[0]["followup"].clone();
        assert!(followup["run_id"].is_string());
        import_hub(
            &mut world,
            task("Stage: test\nOriginal agent is now testing", "2026-01-05T00:00:00Z"),
        );
        let current = cards(&world).remove(0);
        assert_eq!(
            (current["lane"].clone(), current["origin"]["source"].clone()),
            (json!("test"), json!("agent_hub"))
        );
        // The rebuilt card row drops the link; the setting the public card reads keeps it.
        assert_eq!(world.setting(&format!("history_followup:{id}")), Some(followup.clone()));
        // Unchanged archive metadata must keep the durable link.
        assert!(submit(&mut world, &item()).expect("unchanged").events.is_empty());
        assert_eq!(world.setting(&format!("history_followup:{id}")), Some(followup));
    }

    /// The production configuration: no index but what `engine::indexes()` declares. The history indexes belong in
    /// that list; until `engine::indexes()` calls `session_history::indexes()` (an orchestrator change, `engine.rs`
    /// being outside this module) every import on such a view is refused, and the test pins that refusal. Once the
    /// registration is there the same test requires the import to work, and not to import twice.
    #[test]
    fn a_view_with_only_the_engines_indexes_imports_history_once_the_engine_registers_them() {
        let declared = crate::engine::indexes();
        let registered = indexes()
            .iter()
            .all(|spec| declared.iter().any(|d| d.name == spec.name && d.kind == spec.kind));
        let mut world = engine_world();
        let first = submit(&mut world, &item());
        if !registered {
            assert_eq!(
                first.map(|_| ()),
                Err(Rejection::BadRequest(
                    "Session history indexes are not registered".into()
                )),
                "engine::indexes() must call session_history::indexes()"
            );
            return;
        }
        assert_eq!(
            answer(first.expect("imported")),
            json!({"matched": true, "imported": true})
        );
        assert_eq!(cards(&world).len(), 1);
        let again = submit(&mut world, &item()).expect("seen");
        assert!(again.events.is_empty(), "the second scan must find the first import");
        assert_eq!(cards(&world).len(), 1);
    }

    /// A view that does not serve the history indexes, whether or not the engine registers them.
    struct Blind<'v>(&'v crate::view::MemView);

    fn hidden(index: &str) -> bool {
        index == INDEX_BY_KEY || index == INDEX_BY_IDENTITY
    }

    impl View for Blind<'_> {
        fn run(&self, id: &str) -> Option<Run> {
            self.0.run(id)
        }
        fn step(&self, id: &str) -> Option<Step> {
            self.0.step(id)
        }
        fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
            self.0.steps_of_run(run_id)
        }
        fn card(&self, id: &str) -> Option<Card> {
            self.0.card(id)
        }
        fn worker(&self, id: &str) -> Option<crate::entities::worker::Worker> {
            self.0.worker(id)
        }
        fn workers(&self) -> Vec<crate::entities::worker::Worker> {
            self.0.workers()
        }
        fn node(&self, id: &str) -> Option<crate::entities::node::Node> {
            self.0.node(id)
        }
        fn project(&self, id: &str) -> Option<crate::entities::project::Project> {
            self.0.project(id)
        }
        fn setting(&self, key: &str) -> Option<Value> {
            self.0.setting(key)
        }
        fn queued_steps(&self) -> Vec<Step> {
            self.0.queued_steps()
        }
        fn running_steps(&self) -> Vec<Step> {
            self.0.running_steps()
        }
        fn nonterminal_runs(&self) -> Vec<Run> {
            self.0.nonterminal_runs()
        }
        fn messages_of_run(&self, run_id: &str) -> Vec<crate::entities::message::Message> {
            self.0.messages_of_run(run_id)
        }
        fn idem(&self, scope: &str, key: &str) -> Option<kordlet_types::IdemReceipt> {
            self.0.idem(scope, key)
        }
        fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
            self.0.entity(kind, id)
        }
        fn query(&self, index: &str, args: &[IndexArg]) -> Vec<kordlet_types::EntityDoc> {
            if hidden(index) {
                Vec::new()
            } else {
                self.0.query(index, args)
            }
        }
        fn lease(&self, step_id: &str) -> Option<kordlet_types::LeaseState> {
            self.0.lease(step_id)
        }
        fn worker_seen(&self, worker_id: &str) -> Option<kordlet_types::TsUs> {
            self.0.worker_seen(worker_id)
        }
        fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
            self.0.volatile(kind, id, key)
        }
        fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
            self.0.ordinal(kind, id)
        }
        fn index_spec(&self, name: &str) -> Option<IndexSpec> {
            if hidden(name) { None } else { self.0.index_spec(name) }
        }
    }

    #[test]
    fn an_import_refuses_to_run_without_its_indexes() {
        let mut world = world();
        let meta = metadata(&item()).expect("listable");
        let blind = Blind(&world.view);
        let refused = {
            let mut ctx = Ctx {
                view: &blind,
                now: world.now,
                config: &world.config,
                flags: &world.flags,
                prompts: &crate::projects::testing::NoKit,
                entropy: &mut world.entropy,
            };
            crate::engine::decide(
                &mut ctx,
                crate::engine::Submission::new(
                    Command::System(Cmd::ImportHistory {
                        body: obj(json!({"meta": meta})),
                    }),
                    crate::engine::Actor::new("owner"),
                ),
            )
        };
        assert_eq!(
            refused.map(|_| ()),
            Err(Rejection::BadRequest(
                "Session history indexes are not registered".into()
            ))
        );
        let mut ready = self::world();
        for body in [
            obj(json!({})),
            obj(json!({"meta": {"session_key": "x"}})),
            obj(json!({"meta": null})),
        ] {
            let result = ready.run(Command::System(Cmd::ImportHistory { body }));
            assert_eq!(
                result.map(|_| ()),
                Err(Rejection::BadRequest("Invalid history session".into()))
            );
        }
        let mut forged = metadata(&item()).expect("listable");
        forged.machine = "Not A Node".into();
        let result = ready.run(Command::System(Cmd::ImportHistory {
            body: obj(json!({"meta": forged})),
        }));
        assert_eq!(
            result.map(|_| ()),
            Err(Rejection::BadRequest("Invalid history session".into()))
        );
    }

    #[test]
    fn listing_metadata_is_normalised_redacted_and_bounded() {
        let meta = metadata(&with(
            item(),
            json!({"title": format!("Fix Bearer abcdefghijkl\u{1}\u{7f}thing {}", "z".repeat(300)), "updated_at": "2026-01-02T01:01:00+01:00",
                "first_message_at": null, "last_observed_turn_state": null}),
        ))
        .expect("listable");
        assert!(
            meta.title.starts_with("Fix Bearer [redacted]  thing zzz"),
            "{}",
            meta.title
        );
        assert_eq!(meta.title.chars().count(), 160);
        assert_eq!(meta.updated_at, "2026-01-02T00:01:00+00:00");
        assert_eq!(
            meta.first_message_at, meta.last_message_at,
            "no first message time means the last"
        );
        assert_eq!(meta.observed_state, "unknown");
        let untitled = metadata(&with(item(), json!({"title": ""}))).expect("listable");
        assert_eq!(untitled.title, "Imported codex session");
        assert_eq!(untitled.observed_state, "finished");
        assert_eq!(untitled.context_ref()["updated_at"], json!("2026-01-02T00:01:00+00:00"));
        assert!(is_node("host-a") && is_node("a.b_c-1") && !is_node("") && !is_node("-a") && !is_node("Host"));
        assert!(!is_node(&"a".repeat(65)));
    }

    #[test]
    fn a_session_matches_the_longest_binding_and_ties_match_nothing() {
        let mut projects = std::collections::BTreeMap::new();
        projects.insert(
            "wide".to_string(),
            json!({"history_directories": [{"machine": "host-a", "path": "/work", "subtree": true}]}),
        );
        projects.insert(
            "narrow".to_string(),
            json!({"history_directories": [{"machine": "host-a", "path": "/work/app", "subtree": true},
                {"machine": "host-b", "path": "/work/app/api", "subtree": true}]}),
        );
        let find = |projects: &std::collections::BTreeMap<String, Value>, machine: &str, path: &str| {
            match_project(projects, machine, path)
        };
        assert_eq!(find(&projects, "host-a", "/work/app/api/x"), Some("narrow".to_string()));
        assert_eq!(find(&projects, "host-a", "/work/other"), Some("wide".to_string()));
        assert_eq!(find(&projects, "host-a", "/work"), Some("wide".to_string()));
        assert_eq!(find(&projects, "host-b", "/work/app/api"), Some("narrow".to_string()));
        assert_eq!(find(&projects, "host-b", "/work"), None);
        assert_eq!(find(&projects, "host-a", "/elsewhere"), None);
        assert_eq!(find(&projects, "host-a", "relative"), None);
        projects.insert(
            "twin".to_string(),
            json!({"history_directories": [{"machine": "host-a", "path": "/work/app", "subtree": true}]}),
        );
        assert_eq!(
            find(&projects, "host-a", "/work/app/x"),
            None,
            "two projects at the longest length is ambiguous"
        );
        // An exact binding without the subtree flag does not cover its children.
        let mut exact = std::collections::BTreeMap::new();
        exact.insert(
            "p".to_string(),
            json!({"history_directories": [{"machine": "m", "path": "/a/b", "subtree": false}]}),
        );
        assert_eq!(match_project(&exact, "m", "/a/b/c"), None);
        assert_eq!(match_project(&exact, "m", "/a/b/"), Some("p".to_string()));
    }

    #[test]
    fn identities_and_path_keys_follow_v1() {
        assert_eq!(
            source_identity("codex", "host-a", "sess-1"),
            "831d90715c780f84d8c977536f24337b0ea909e2cde8809e4a944cffa40dcaa2"
        );
        assert_eq!(path_key(&json!("/a//b/./c/")), Ok("/a/b/c".to_string()));
        assert_eq!(
            path_key(&json!("C:\\Users\\Person\\Project\\")),
            Ok("c:/users/person/project".to_string())
        );
        for bad in [
            json!("relative"),
            json!(""),
            json!("/a\nb"),
            json!(3),
            json!("x".repeat(4097)),
        ] {
            assert!(path_key(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn grants_list_only_the_bindings_an_unrevoked_answer_worker_may_read() {
        let mut world = world();
        let granted = grants(&world.view, &world.config, "reader");
        assert_eq!(
            granted,
            json!({"bindings": [{"project": "demo", "machine": "host-a", "path": DIR, "subtree": false}]})
        );
        assert_eq!(grants(&world.view, &world.config, "stranger"), json!({"bindings": []}));
        world.node(json!({"id": "reader", "machine": "host-a", "projects": [], "enabled": false}));
        assert_eq!(grants(&world.view, &world.config, "reader"), json!({"bindings": []}));
        world.node(json!({"id": "reader", "machine": "host-a", "projects": [], "revoked": true}));
        assert_eq!(grants(&world.view, &world.config, "reader"), json!({"bindings": []}));
        world.node(json!({"id": "reader", "machine": "host-a", "projects": []}));
        // The stored scope, written by the grant code, wins over the file's.
        world.view.put_setting("history_worker_projects", json!({"reader": []}));
        assert_eq!(grants(&world.view, &world.config, "reader"), json!({"bindings": []}));
    }

    fn record(world: &mut World, worker: &str, paths: Value) -> Result<usize, Rejection> {
        let events = {
            let mut ctx = world.ctx();
            record_paths(&mut ctx, worker, &paths)?
        };
        world.view.apply_events(&events);
        Ok(events.len())
    }

    fn recording_world() -> World {
        let mut world = World::new(json!({
            "projects": {"demo": {"authorization": "x", "managed": true, "github_repo": "owner/repo",
                    "history_directories": [{"machine": "host-a", "path": DIR, "subtree": false}]},
                "twin": {"authorization": "x", "github_repo": "owner/twin"},
                "other": {"authorization": "x", "managed": true, "github_repo": "owner/shared"},
                "plain": {"authorization": "x", "github_repo": "owner/shared"}},
            "worker_tokens": {"reader": "p"},
            "session_history": {"answer_workers": ["reader"], "worker_nodes": {"reader": "host-a"}},
            "history_worker_projects": {"reader": ["demo", "twin", "other", "plain"]}}));
        let reader =
            crate::entities::worker::Worker::from_v1(&json!({"id": "reader", "machine": "host-a", "projects": [],
            "private_history": true, "private_history_node": "host-a"}))
            .expect("a worker");
        world.view.put(&reader);
        world
    }

    #[test]
    fn a_reported_workspace_binds_only_when_its_repository_names_one_project_in_scope() {
        let mut world = recording_world();
        let paths = |path: &str, repo: &str| json!([{"path": path, "github_repo": repo}]);
        // Already covered by a saved binding: nothing to write.
        assert_eq!(record(&mut world, "reader", paths(DIR, "owner/repo")), Ok(0));
        // A new workspace of a repository that names exactly one project is bound.
        assert!(record(&mut world, "reader", paths("/home/user/second", "owner/twin")).expect("recorded") > 0);
        let bound = effective_project(&world.view, &world.config, "twin")
            .expect("enrolled")
            .to_v1();
        assert_eq!(
            bound["history_directories"],
            json!([{"machine": "host-a", "path": "/home/user/second", "subtree": false}])
        );
        assert_eq!(
            record(&mut world, "reader", paths("/home/user/second", "owner/twin")),
            Ok(0)
        );
        // Two projects of one repository: the managed one wins; two managed ones would stay unmatched.
        assert!(record(&mut world, "reader", paths("/home/user/shared", "OWNER/shared")).expect("recorded") > 0);
        let managed = effective_project(&world.view, &world.config, "other")
            .expect("enrolled")
            .to_v1();
        assert_eq!(managed["history_directories"][0]["path"], json!("/home/user/shared"));
        let plain = effective_project(&world.view, &world.config, "plain")
            .expect("enrolled")
            .to_v1();
        assert!(plain.get("history_directories").is_none());
        // Kordlet's own workspaces and unknown repositories are not bound.
        assert_eq!(
            record(
                &mut world,
                "reader",
                paths("/home/user/.config/kordlet/managed-sources/x", "owner/twin")
            ),
            Ok(0)
        );
        assert_eq!(
            record(&mut world, "reader", paths("/home/user/nowhere", "owner/unknown")),
            Ok(0)
        );
    }

    fn twin_paths(world: &World) -> Vec<Value> {
        effective_project(&world.view, &world.config, "twin")
            .expect("enrolled")
            .to_v1()
            .get("history_directories")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn a_malformed_observation_stops_the_list_and_keeps_the_bindings_before_it_as_v1_does() {
        let bad = Rejection::BadRequest("Invalid history directory observation".into());
        let list = json!([
            {"path": "/home/user/second", "github_repo": "owner/twin"},
            {"path": "/home/user/bad"},
            {"path": "/home/user/third", "github_repo": "owner/twin"},
        ]);
        let mut world = recording_world();
        let (events, refusal) = {
            let mut ctx = world.ctx();
            record_paths_partial(&mut ctx, "reader", &list)
        };
        assert_eq!(refusal, Some(bad.clone()));
        assert!(!events.is_empty(), "the binding made before the bad item is kept");
        world.view.apply_events(&events);
        assert_eq!(
            twin_paths(&world),
            [json!({"machine": "host-a", "path": "/home/user/second", "subtree": false})],
            "the item after the bad one is never reached"
        );
        // A bad first item, or a list that is not a list, binds nothing and says why.
        for (case, text) in [
            (
                json!([{"path": "relative", "github_repo": "owner/twin"}]),
                "Project directory must be absolute",
            ),
            (
                json!([["not", "an", "object"]]),
                "Invalid history directory observation",
            ),
            (json!({}), "Invalid history directory observations"),
        ] {
            let mut ctx = world.ctx();
            assert_eq!(
                record_paths_partial(&mut ctx, "reader", &case),
                (Vec::new(), Some(Rejection::BadRequest(text.into())))
            );
        }
        // A good list answers its events and no refusal.
        let good = json!([{"path": "/home/user/fourth", "github_repo": "owner/twin"}]);
        let (events, refusal) = {
            let mut ctx = world.ctx();
            record_paths_partial(&mut ctx, "reader", &good)
        };
        assert_eq!((events.is_empty(), refusal), (false, None));
        // A revoked node raises before any binding.
        world.node(json!({"id": "reader", "projects": [], "revoked": true}));
        let mut ctx = world.ctx();
        assert_eq!(
            record_paths_partial(&mut ctx, "reader", &list),
            (Vec::new(), Some(Rejection::Forbidden("Node is revoked".into())))
        );
        // The all-or-nothing seam answers the same refusals and drops the events.
        let mut fresh = recording_world();
        let mut ctx = fresh.ctx();
        assert_eq!(record_paths(&mut ctx, "reader", &list), Err(bad));
        assert!(twin_paths(&fresh).is_empty());
    }

    #[test]
    fn a_report_from_a_worker_without_private_history_or_with_a_bad_list_is_handled_as_v1_handles_it() {
        let mut world = recording_world();
        let good = json!([{"path": "/home/user/second", "github_repo": "owner/twin"}]);
        assert_eq!(record(&mut world, "stranger", good.clone()), Ok(0));
        assert_eq!(
            record(&mut world, "stranger", json!({})).map(|_| ()),
            Err(Rejection::BadRequest("Invalid history directory observations".into()))
        );
        assert_eq!(
            record(&mut world, "reader", json!(vec![json!({}); 33])).map(|_| ()),
            Err(Rejection::BadRequest("Invalid history directory observations".into()))
        );
        for bad in [
            json!(["x"]),
            json!([{"path": "/a/b"}]),
            json!([{"path": "/a/b", "github_repo": "owner/twin", "x": 1}]),
            json!([{"path": "relative", "github_repo": "owner/twin"}]),
            json!([{"path": "/a/b", "github_repo": "https://bad.example/owner/twin"}]),
        ] {
            assert!(
                matches!(record(&mut world, "reader", bad.clone()), Err(Rejection::BadRequest(_))),
                "{bad}"
            );
        }
        // A worker whose machine differs from the owner's enrollment is ignored.
        let mut mismatch = recording_world();
        mismatch.config = Config::from_v1(
            &json!({"projects": {"twin": {"authorization": "x", "github_repo": "owner/twin"}},
            "session_history": {"answer_workers": ["reader"], "worker_nodes": {"reader": "host-z"}}}),
        );
        assert_eq!(record(&mut mismatch, "reader", good.clone()), Ok(0));
        world.node(json!({"id": "reader", "projects": [], "revoked": true}));
        assert_eq!(
            record(&mut world, "reader", good),
            Err(Rejection::Forbidden("Node is revoked".into()))
        );
    }
}

#[cfg(test)]
mod property_tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn arb_item() -> impl Strategy<Value = Value> {
        (
            "[a-f0-9]{60,66}",
            "[A-Za-z0-9._:-]{0,30}",
            prop::sample::select(vec!["codex", "claude", "other"]),
            "[a-z0-9._-]{0,10}",
            prop_oneof!["(/[a-z]{1,5}){1,3}", "[a-z/]{0,6}", Just("C:\\work\\app".to_string())],
            "(?s).{0,40}",
            -3i64..20,
            prop::sample::select(vec!["2026-01-02T00:00:00Z", "2026-01-02T03:00:00+02:00", "bad", ""]),
            prop::sample::select(vec!["started", "finished", ""]),
        )
            .prop_map(|(key, source, provider, machine, project, title, count, when, state)| {
                json!({"session_key": key, "source_session_id": source, "provider": provider, "machine": machine,
                    "project": project, "title": title, "message_count": count, "first_message_at": when,
                    "last_message_at": when, "updated_at": when, "last_observed_turn_state": state})
            })
    }

    proptest! {
        #[test]
        fn a_listed_item_is_either_dropped_or_well_formed(item in arb_item()) {
            if let Some(meta) = metadata(&item) {
                prop_assert!(is_node(&meta.machine));
                prop_assert!(meta.session_key.len() == 64 && meta.message_count >= 1);
                prop_assert!(meta.title.chars().count() <= 160 && !meta.title.chars().any(|c| (c as u32) < 0x20));
                prop_assert!(!meta.source_session_id.contains(":subagent:") && meta.observed_state != "started");
                prop_assert!(path_key(&json!(meta.project_path)).is_ok());
                prop_assert!(meta.updated_at.ends_with("+00:00"));
            }
        }

        #[test]
        fn any_json_listing_is_handled_without_panicking(item in crate::projects::testing::arb_json()) {
            let _ = metadata(&item);
            let _ = path_key(&item);
        }

        #[test]
        fn a_match_is_a_project_with_a_binding_for_that_machine(path in "(/[a-z]{1,3}){1,4}", subtree in any::<bool>()) {
            let mut projects = std::collections::BTreeMap::new();
            projects.insert("p".to_string(), json!({"history_directories": [{"machine": "m", "path": "/a/b", "subtree": subtree}]}));
            if match_project(&projects, "m", &path).is_some() {
                prop_assert!(path == "/a/b" || (subtree && path.starts_with("/a/b/")));
            }
            prop_assert_eq!(match_project(&projects, "other", &path), None);
        }
    }
}
