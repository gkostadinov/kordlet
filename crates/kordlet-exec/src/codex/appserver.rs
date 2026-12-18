//! The Codex app-server driver (`swarmhub/adapters.py:1265-1531` `_CodexAppServer`).
//!
//! `codex app-server` speaks JSON-RPC over stdio. A session is one process: `initialize`, `thread/start`, then
//! `turn/start`; a queued steer is `turn/steer` into the running turn, an interrupting steer is `turn/interrupt`
//! followed by `turn/start` on the same thread. [`AppServer`] is the protocol state machine: it turns the server's
//! messages into `codex exec` shaped events (one mapper and one session state serve both transports) and writes the
//! requests. It is only ever driven from the session core, under its lock.
//!
//! * Every server request for an approval is declined and said so in the transcript; a request outside the pinned
//!   schema is answered "method not found" and reported once.
//! * Helper agents run in threads of their own on the same connection: their messages never end this session or
//!   supply its answer.
//! * Message and reasoning deltas are coalesced (at most one `Delta` per half second per item, or per
//!   [`LIVE_DELTA_US`] while `TokenDeltas` streams them to the live view) and held back to a safe end
//!   ([`crate::events::live_piece`]) so a secret split across two deltas is never published in two harmless-looking
//!   halves.
//! * Rate limits are read on the open connection (`account/rateLimits/read`) instead of spawning a process.
//! * The exec fallback happens only before the first turn started; that is decided by the supervisor, from
//!   [`AppServer::started`] and [`AppServer::fallback`].
//! * Screen control is off for the whole process unless the session was granted computer use and holds the screen
//!   lease: the process starts with [`super::argv::app_server`]'s screen-off flags, and no thread or turn parameter
//!   Kordlet sends names a feature, a plugin or a configuration key.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use kordlet_proc::run::StdinWriter;
use kordlet_types::jsonrpc::{Dialect, Id, Message, Notification, Request, Response};
use serde_json::{Map, Value, json};

use super::exec::{CodexCore, CodexDriver};
use super::map::{USAGE_NAMES, app_item};
use super::schema::{Class, pinned};
use crate::events::{
    Delta, EntryKind, EntryStatus, ExecEvent, LIST_ITEMS, LIVE_DELTA_US, OUTPUT_CHARS, PermissionRequest, RateLimit,
    TEXT_CHARS, clip, entry_id, live_piece,
};
use crate::session_links::valid_session_id;
use crate::steer::{Lead, Steer};

/// The Codex app-server: threads that show in the Codex app, steering into the running turn.
pub type CodexAppServer = CodexDriver<AppServerKind>;

/// Marks [`CodexAppServer`]: sessions use the native transport when the CLI offers it.
#[derive(Debug, Clone, Copy)]
pub struct AppServerKind;

/// The longest a startup may take before the per-turn CLI takes over (v1: 90 s).
const STARTUP_US: u64 = 90_000_000;
/// Less than this and a new turn is not started.
const MIN_TURN_SECONDS: f64 = 30.0;
/// Items and delta buffers remembered at once.
const MEMORY: usize = 64;
const AGENT_DELTA_US: u64 = 500_000;
const OUTPUT_DELTA_US: u64 = 1_000_000;
const MAX_UNKNOWN_REPORTS: usize = 8;

/// What a session starts with.
#[derive(Debug, Clone)]
pub(crate) struct AppParams {
    pub(crate) cwd: String,
    pub(crate) prompt: String,
    pub(crate) sandbox: &'static str,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    /// The final answer's schema, already made strict.
    pub(crate) schema: Option<Value>,
    pub(crate) label: String,
    /// The checkout an existing Codex app project uses.
    pub(crate) app_root: Option<PathBuf>,
    /// The envelope permission requests are answered against (`RoutedPermissionPrompts`); `None` declines all.
    pub(crate) envelope: Option<kordlet_kit::hooks::Envelope>,
    /// `TokenDeltas`: message and reasoning deltas are published every [`LIVE_DELTA_US`], not every half second.
    pub(crate) token_deltas: bool,
}

/// The permission prompt a Codex approval request asks, as declared data: a command's argv and working directory,
/// or every path a change names. `None`, and so a decline, for anything not fully understood: a non-string argument,
/// a change entry without a path, a command line a shell would not split on whitespace alone.
pub fn permission_ask(method: &str, params: &Value) -> Option<kordlet_kit::hooks::PermissionAsk> {
    use kordlet_kit::hooks::PermissionAsk;
    let text = |v: &Value| v.as_str().map(str::to_string);
    match method {
        "item/commandExecution/requestApproval" => {
            let argv: Vec<String> = match params.get("command") {
                Some(Value::Array(a)) => a.iter().map(text).collect::<Option<_>>()?,
                Some(Value::String(s)) => {
                    // Whitespace is the only separator understood: a quote, an escape, a glob, an expansion or a
                    // control character (a newline is a second command) would make the shell run something else.
                    let shell = |c: char| (c.is_control() && c != '\t') || "*?~(){}[]\\'\"!#;|&`$<>".contains(c);
                    if s.chars().any(shell) {
                        return None;
                    }
                    s.split([' ', '\t'])
                        .filter(|w| !w.is_empty())
                        .map(str::to_string)
                        .collect()
                }
                _ => return None,
            };
            let cwd = params.get("cwd").and_then(Value::as_str).map(str::to_string);
            Some(PermissionAsk::Command { argv, cwd })
        }
        "item/fileChange/requestApproval" => {
            // A rename's destination is a path written too.
            let dest = |c: &Value| -> Option<Option<String>> {
                match c.get("move_path").or_else(|| c.get("movePath")) {
                    None | Some(Value::Null) => Some(None),
                    Some(v) => text(v).map(Some),
                }
            };
            let mut paths: Vec<String> = Vec::new();
            match params.get("changes").or_else(|| params.get("paths")) {
                Some(Value::Object(m)) => {
                    for (path, change) in m {
                        paths.push(path.clone());
                        paths.extend(dest(change)?);
                    }
                }
                Some(Value::Array(a)) => {
                    for c in a {
                        let path = c
                            .as_str()
                            .map(str::to_string)
                            .or_else(|| c.get("path").and_then(text))?;
                        paths.push(path);
                        if c.is_object() {
                            paths.extend(dest(c)?);
                        }
                    }
                }
                None if params.get("grantRoot").is_some() => {}
                _ => return None,
            }
            // A request for write access to a whole root for the rest of the session.
            match params.get("grantRoot") {
                None | Some(Value::Null) => {}
                Some(v) => paths.push(text(v)?),
            }
            Some(PermissionAsk::FileChange { paths })
        }
        _ => None,
    }
}

/// The answer to an approval request under an envelope: `{"decision": "accept"}` inside it, the pinned decline
/// otherwise; with the note for the transcript and, for a class needing a decision, the approval it asks for.
pub fn answer_permission(
    method: &str,
    params: &Value,
    envelope: &kordlet_kit::hooks::Envelope,
    decline: &Value,
) -> (Value, String, Option<String>) {
    use kordlet_kit::hooks::{PermissionAnswer, classify_permission};
    match permission_ask(method, params).map(|ask| classify_permission(&ask, envelope)) {
        Some(PermissionAnswer::Allow) => (
            json!({"decision": "accept"}),
            format!("Allowed {method} by policy"),
            None,
        ),
        Some(PermissionAnswer::NeedsDecision(what)) => (
            decline.clone(),
            format!("{method} needs a decision: an approval was requested"),
            Some(what),
        ),
        Some(PermissionAnswer::Decline(msg)) => (decline.clone(), format!("Declined {method}: {msg}"), None),
        None => (decline.clone(), format!("Declined {method}"), None),
    }
}

/// OpenAI strict structured output: every key required, optional keys nullable (`adapters.strict_schema`). Verified
/// against Codex 0.164: the plain plan schema is rejected ("required is required to include every key"); nulls are
/// dropped again before validation.
pub fn strict_schema(schema: &Value) -> Value {
    match schema {
        Value::Array(items) => Value::Array(items.iter().map(strict_schema).collect()),
        Value::Object(map) => {
            let mut out: Map<String, Value> = map
                .iter()
                .filter(|(k, _)| k.as_str() != "properties")
                .map(|(k, v)| (k.clone(), strict_schema(v)))
                .collect();
            if let Some(Value::Object(props)) = map.get("properties") {
                let required: HashSet<&str> = map
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|r| r.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let strict_props: Map<String, Value> = props
                    .iter()
                    .map(|(k, v)| {
                        let inner = strict_schema(v);
                        let value = if required.contains(k.as_str()) {
                            inner
                        } else {
                            json!({"anyOf": [inner, {"type": "null"}]})
                        };
                        (k.clone(), value)
                    })
                    .collect();
                out.insert(
                    "required".into(),
                    Value::Array(props.keys().map(|k| Value::String(k.clone())).collect()),
                );
                out.insert("properties".into(), Value::Object(strict_props));
                out.insert("additionalProperties".into(), Value::Bool(false));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Removes the nulls that strict structured output adds for absent optional keys (`adapters._drop_nulls`).
pub fn drop_nulls(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), drop_nulls(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(drop_nulls).collect()),
        other => other.clone(),
    }
}

/// One buffered item delta stream.
#[derive(Debug, Default, Clone)]
struct DeltaBuffer {
    /// Everything received, bounded.
    acc: String,
    /// The redacted text of the safe prefix that was already published.
    published: String,
    last_us: u64,
}

/// The protocol state of one app-server session.
/// The metadata key of a project Kordlet made: the repository key it was made for.
const REPOSITORY_METADATA: &str = "kordlet.repository";

/// The most projects read from `project/list`, over all its pages.
const LISTED_PROJECTS: usize = 500;

pub(crate) struct AppServer {
    params: AppParams,
    writer: Option<StdinWriter>,
    outbox: Vec<String>,
    closed: bool,
    calls: HashMap<i64, (String, Option<Vec<Steer>>)>,
    next_id: i64,
    project_id: Option<String>,
    /// The projects `project/list` has answered so far.
    listed: Vec<Value>,
    thread: Option<String>,
    active: Option<String>,
    pub(crate) fallback: Option<&'static str>,
    completion: Option<String>,
    pub(crate) started: bool,
    starting: bool,
    interrupting: bool,
    /// The batch of a `turn/steer` that is on its way.
    steering: Option<Vec<Steer>>,
    deferred: Vec<Steer>,
    items: Vec<(String, Value)>,
    deltas: Vec<(String, DeltaBuffer)>,
    usage_total: std::collections::BTreeMap<String, f64>,
    usage_reported: std::collections::BTreeMap<String, f64>,
    warnings: HashSet<String>,
    unknown: HashSet<String>,
    born_us: u64,
}

fn remember<V>(list: &mut Vec<(String, V)>, key: &str, value: V) {
    if let Some(slot) = list.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value;
        return;
    }
    list.push((key.to_string(), value));
    if list.len() > MEMORY {
        list.remove(0);
    }
}

impl AppServer {
    pub(crate) fn new(params: AppParams, now_us: u64) -> Self {
        AppServer {
            params,
            writer: None,
            outbox: Vec::new(),
            closed: false,
            calls: HashMap::new(),
            next_id: 0,
            project_id: None,
            listed: Vec::new(),
            thread: None,
            active: None,
            fallback: None,
            completion: None,
            started: false,
            starting: false,
            interrupting: false,
            steering: None,
            deferred: Vec::new(),
            items: Vec::new(),
            deltas: Vec::new(),
            usage_total: Default::default(),
            usage_reported: Default::default(),
            warnings: HashSet::new(),
            unknown: HashSet::new(),
            born_us: now_us,
        }
    }

    pub(crate) fn attach(&mut self, writer: StdinWriter) {
        self.writer = Some(writer);
    }

    fn line(&mut self, text: String) {
        match (&self.writer, self.closed) {
            (_, true) => {}
            (Some(w), false) => {
                let _ = w.write_line(&text);
            }
            (None, false) => self.outbox.push(text),
        }
    }

    fn request(&mut self, method: &str, params: Value, batch: Option<Vec<Steer>>) {
        if !pinned().may_request(method) {
            return; // a method outside the pin is never sent
        }
        self.next_id += 1;
        self.calls.insert(self.next_id, (method.to_string(), batch));
        let msg = Message::Request(Request::new(Id::Num(self.next_id), method, Some(params)));
        self.line(text_of(&msg));
    }

    fn notify(&mut self, method: &str, params: Option<Value>) {
        let msg = Message::Notification(Notification::new(method, params));
        self.line(text_of(&msg));
    }

    /// Closes the session's input; the process ends after its grace.
    pub(crate) fn close(&mut self, core: &mut CodexCore) {
        if let Some(w) = &self.writer
            && !self.closed
        {
            w.close();
        }
        self.closed = true;
        core.cancel.terminal();
    }

    fn input(text: &str) -> Value {
        json!([{"type": "text", "text": text, "text_elements": []}])
    }

    /// The first bytes of the session: handshake, then the project lookup or the thread.
    pub(crate) fn initial(&mut self) -> Vec<u8> {
        let mut params =
            json!({"clientInfo": {"name": "kordlet", "title": "Kordlet", "version": env!("CARGO_PKG_VERSION")}});
        if self.params.app_root.is_some() {
            // project/list and thread/start.projectId are experimental app-server API.
            params["capabilities"] = json!({"experimentalApi": true});
        }
        self.request("initialize", params, None);
        self.notify("initialized", None);
        // Rate limits are read on this connection, best effort, instead of spawning a process.
        self.request("account/rateLimits/read", json!({}), None);
        if self.params.app_root.is_some() {
            self.request("project/list", json!({"limit": 100}), None);
        } else {
            self.start_thread();
        }
        let mut bytes = self.outbox.join("\n").into_bytes();
        bytes.push(b'\n');
        self.outbox.clear();
        bytes
    }

    fn start_thread(&mut self) {
        let mut params = json!({"cwd": self.params.cwd, "sandbox": self.params.sandbox, "approvalPolicy": "never",
                                "ephemeral": false});
        if let Some(model) = &self.params.model {
            params["model"] = json!(model);
        }
        if let Some(project) = &self.project_id {
            params["projectId"] = json!(project);
        }
        self.request("thread/start", params, None);
    }

    /// The owner's project for this job's repository, in this order: one rooted at the job's source checkout, one
    /// Kordlet made for the repository (its `kordlet.repository` metadata), one rooted at another checkout of the same
    /// repository (the owner's own clone). A job's worktree is never a project of its own.
    fn match_project(&self, result: &Value) -> Option<String> {
        let root = self.params.app_root.as_ref()?.canonicalize().ok()?;
        let key = crate::repo::repo_key(&root);
        let projects: Vec<(String, Vec<PathBuf>, Option<String>)> = result
            .get("data")?
            .as_array()?
            .iter()
            .take(LISTED_PROJECTS)
            .filter_map(|project| {
                let id = project
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| valid_session_id(id))?;
                let roots = project
                    .get("roots")
                    .and_then(Value::as_array)
                    .map(|roots| {
                        roots
                            .iter()
                            .take(16)
                            .filter_map(|r| r.get("path").and_then(Value::as_str).map(PathBuf::from))
                            .filter(|p| p.is_absolute())
                            .filter_map(|p| p.canonicalize().ok())
                            .collect()
                    })
                    .unwrap_or_default();
                let made_for = project
                    .get("metadata")
                    .and_then(|m| m.get(REPOSITORY_METADATA))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some((id.to_string(), roots, made_for))
            })
            .collect();
        if let Some((id, _, _)) = projects.iter().find(|(_, roots, _)| roots.contains(&root)) {
            return Some(id.clone());
        }
        let key = key?;
        if let Some((id, _, _)) = projects
            .iter()
            .find(|(_, _, made)| made.as_deref() == Some(key.as_str()))
        {
            return Some(id.clone());
        }
        // Only a main checkout stands for the owner's project: a root that is a linked worktree (a job's, kept for a
        // while after it ran) reads the same repository but is never the project to join.
        projects
            .iter()
            .find(|(_, roots, _)| {
                roots.iter().any(|r| {
                    crate::repo::is_main_checkout(r) && crate::repo::repo_key(r).as_deref() == Some(key.as_str())
                })
            })
            .map(|(id, _, _)| id.clone())
    }

    /// `project/create` for the job's repository when the owner has no project for it: one project per repository,
    /// rooted at the job's source checkout and marked with its key, so later jobs find it instead of making another.
    fn create_project_params(&self) -> Option<Value> {
        // The root as configured: canonicalizing would give Windows' `\\?\` form.
        let root = self.params.app_root.as_ref().filter(|r| r.is_absolute())?;
        let key = crate::repo::repo_key(root)?;
        Some(json!({
            "idempotencyKey": format!("kordlet:{key}"),
            "name": crate::repo::repo_name(&key),
            "roots": [{"path": root}],
            "metadata": {REPOSITORY_METADATA: key},
        }))
    }

    fn start_turn(&mut self, text: &str, batch: Option<Vec<Steer>>) {
        let Some(thread) = self.thread.clone() else { return };
        let mut params = json!({"threadId": thread, "input": Self::input(text)});
        if let Some(effort) = &self.params.effort {
            params["effort"] = json!(effort);
        }
        if let Some(schema) = &self.params.schema {
            params["outputSchema"] = schema.clone();
        }
        self.starting = true;
        self.request("turn/start", params, batch);
    }

    fn fail(&mut self, core: &mut CodexCore, reason: &'static str) {
        if !self.started {
            self.fallback = Some(reason);
            self.close(core);
        }
    }

    /// Handles one message of the server; returns the `codex exec` shaped events it stands for.
    pub(crate) fn receive(&mut self, core: &mut CodexCore, value: Value) -> Vec<Value> {
        let Ok(message) = Message::from_value(value) else {
            return Vec::new();
        };
        let events = match message {
            Message::Request(request) => {
                self.decline(core, request);
                Vec::new()
            }
            Message::Response(response) => self.response(core, response),
            Message::Notification(note) => {
                let params = note.params.unwrap_or(Value::Null);
                self.notification(core, &note.method, &params)
            }
        };
        self.after(core);
        events
    }

    /// A request of the server. `approvalPolicy=never` should make approval requests impossible; none is ever
    /// approved here (parity mode), and each is said in the transcript.
    fn decline(&mut self, core: &mut CodexCore, request: Request) {
        let id = request.id.clone();
        let label = match &id {
            Id::Num(n) => n.to_string(),
            Id::Str(s) => s.clone(),
        };
        let reply = match pinned().decline(&request.method) {
            Some(result) if self.params.envelope.is_some() => {
                let envelope = self.params.envelope.clone().unwrap_or_default();
                let params = request.params.clone().unwrap_or(Value::Null);
                let (answer, title, decision) = answer_permission(&request.method, &params, &envelope, result);
                core.out.push(ExecEvent::ApprovalRequest(PermissionRequest {
                    request_id: crate::events::entry_id_str(&label).unwrap_or_else(|| "request".into()),
                    tool: request.method.clone(),
                    title: title.clone(),
                    input: decision.unwrap_or_default(),
                }));
                let rid = crate::events::entry_id_str(&label).unwrap_or_else(|| "request".into());
                core.system_entry(&format!("approval-{rid}"), EntryStatus::Ok, &title);
                Response::ok(id, answer)
            }
            Some(result) => {
                let title = format!("Declined {}", request.method);
                core.out.push(ExecEvent::ApprovalRequest(PermissionRequest {
                    request_id: crate::events::entry_id_str(&label).unwrap_or_else(|| "request".into()),
                    tool: request.method.clone(),
                    title: title.clone(),
                    input: String::new(),
                }));
                let rid = crate::events::entry_id_str(&label).unwrap_or_else(|| "request".into());
                core.system_entry(&format!("approval-{rid}"), EntryStatus::Ok, &title);
                Response::ok(id, result.clone())
            }
            None => {
                self.report_unknown(core, &request.method, "request");
                Response::err(Some(id), -32601, "Not supported by the Kordlet worker")
            }
        };
        let text = text_of(&Message::Response(reply));
        self.line(text);
    }

    fn report_unknown(&mut self, core: &mut CodexCore, method: &str, what: &str) {
        if self.unknown.len() >= MAX_UNKNOWN_REPORTS || !self.unknown.insert(method.to_string()) {
            return;
        }
        let text = format!(
            "Ignored Codex {what} `{}`: it is not in the pinned schema",
            core.ts.one_line(method, 120)
        );
        core.system_entry(
            &format!("unknown-method-{}", self.unknown.len()),
            EntryStatus::Error,
            &text,
        );
    }

    fn response(&mut self, core: &mut CodexCore, response: Response) -> Vec<Value> {
        let Some(Id::Num(id)) = response.id else {
            return Vec::new();
        };
        let (method, batch) = self.calls.remove(&id).unwrap_or_default();
        let (error, result) = match response.outcome {
            Ok(result) => (false, result),
            Err(_) => (true, Value::Null),
        };
        match method.as_str() {
            "initialize" if error => self.fail(core, "initialize_failed"),
            "account/rateLimits/read" if !error => {
                for limit in rate_limits(&result) {
                    core.out.push(ExecEvent::RateLimit(limit));
                }
            }
            "project/list" => {
                // Every page is read before matching (a project made for the repository may be on a later one), up
                // to LISTED_PROJECTS projects.
                if !error && let Some(page) = result.get("data").and_then(Value::as_array) {
                    self.listed.extend(page.iter().take(LISTED_PROJECTS).cloned());
                }
                let next = result
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty());
                if !error
                    && !self.closed
                    && self.listed.len() < LISTED_PROJECTS
                    && let Some(cursor) = next
                {
                    self.request("project/list", json!({"limit": 100, "cursor": cursor}), None);
                    return Vec::new();
                }
                let listed = json!({"data": std::mem::take(&mut self.listed)});
                // Without a matching project (or API) one is made for the repository; failing that the thread starts
                // unassigned, as before.
                self.project_id = self.match_project(&listed);
                if self.project_id.is_none()
                    && !error
                    && !self.closed
                    && let Some(params) = self.create_project_params()
                {
                    self.request("project/create", params, None);
                } else if !self.closed {
                    self.start_thread();
                }
            }
            "project/create" => {
                self.project_id = result
                    .get("project")
                    .and_then(|p| p.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !error && valid_session_id(id))
                    .map(str::to_string);
                if !self.closed {
                    self.start_thread();
                }
            }
            "thread/start" => {
                let thread = result
                    .get("thread")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .filter(|t| !error && valid_session_id(t))
                    .map(str::to_string);
                let Some(thread) = thread else {
                    if self.project_id.take().is_some() {
                        // The project vanished or refused: start unassigned instead.
                        self.start_thread();
                    } else {
                        self.fail(core, "thread_start_failed");
                    }
                    return Vec::new();
                };
                self.thread = Some(thread.clone());
                if !self.params.label.is_empty() {
                    let label = self.params.label.clone();
                    self.request("thread/name/set", json!({"threadId": thread, "name": label}), None);
                }
                let prompt = self.params.prompt.clone();
                self.start_turn(&prompt, None);
                return vec![json!({"type": "thread.started", "thread_id": thread})];
            }
            "turn/start" => {
                self.starting = false;
                let turn = result
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .filter(|_| !error);
                let Some(turn) = turn else {
                    if !self.started {
                        self.fail(core, "turn_start_failed");
                    } else {
                        core.reject_batch(&batch.unwrap_or_default(), "Codex did not accept the steering turn");
                        self.close(core);
                    }
                    return Vec::new();
                };
                self.active = Some(turn.to_string());
                self.started = true;
                if let Some(batch) = batch {
                    // The response precedes the turn's own events, so the old turn's result stands until here.
                    core.new_turn();
                    core.ack_batch(&batch);
                }
            }
            "turn/steer" => {
                self.steering = None;
                let batch = batch.unwrap_or_default();
                if error {
                    self.deferred.extend(batch); // the turn ended first: start a new one instead
                } else {
                    core.ack_batch(&batch);
                }
            }
            "turn/interrupt" if error => self.interrupting = false,
            _ => {}
        }
        Vec::new()
    }

    fn turn_usage(&mut self) -> Value {
        let mut out = Map::new();
        for (key, total) in &self.usage_total {
            let before = self.usage_reported.get(key).copied().unwrap_or(0.0);
            out.insert(key.clone(), json!((total - before).max(0.0)));
        }
        self.usage_reported = self.usage_total.clone();
        Value::Object(out)
    }

    fn buffer(&mut self, params: &Value, limit: usize, tail: bool) -> Option<String> {
        let id = params.get("itemId").and_then(entry_id)?;
        let delta = params.get("delta").and_then(Value::as_str)?;
        let slot = match self.deltas.iter().position(|(k, _)| k.as_str() == id) {
            Some(i) => i,
            None => {
                remember(&mut self.deltas, &id, DeltaBuffer::default());
                self.deltas.len() - 1
            }
        };
        let buf = &mut self.deltas[slot].1;
        buf.acc.push_str(delta);
        let count = buf.acc.chars().count();
        if count > limit {
            let cut = count - limit;
            let at = if tail {
                buf.acc.char_indices().nth(cut).map_or(0, |(i, _)| i)
            } else {
                buf.acc.char_indices().nth(limit).map_or(buf.acc.len(), |(i, _)| i)
            };
            if tail {
                buf.acc = buf.acc[at..].to_string();
            } else {
                buf.acc.truncate(at);
            }
        }
        Some(id)
    }

    fn throttled(&mut self, id: &str, interval_us: u64, now_us: u64) -> bool {
        match self.deltas.iter_mut().find(|(k, _)| k.as_str() == id) {
            Some((_, buf)) if now_us.saturating_sub(buf.last_us) >= interval_us => {
                buf.last_us = now_us;
                true
            }
            _ => false,
        }
    }

    /// The piece of a message that can be published now: the redacted text up to the last whitespace, minus what
    /// was published before. Text that a later pattern match would have rewritten is not repeated.
    /// How often a message or reasoning entry's live text is published: every [`LIVE_DELTA_US`] while `TokenDeltas`
    /// streams it to the live view, else at most every half second.
    fn delta_interval(&self) -> u64 {
        if self.params.token_deltas {
            LIVE_DELTA_US
        } else {
            AGENT_DELTA_US
        }
    }

    /// The piece of a message that can be published now. With `TokenDeltas` it is [`live_piece`]'s; without it, exactly
    /// what it was before the flag: the redacted text up to the last whitespace, minus what was published before.
    fn delta_text(&mut self, id: &str, secrets: &[&str]) -> Option<String> {
        let live = self.params.token_deltas;
        let (_, buf) = self.deltas.iter_mut().find(|(k, _)| k.as_str() == id)?;
        if live {
            return live_piece(&buf.acc, &mut buf.published, secrets);
        }
        let safe = buf
            .acc
            .char_indices()
            .rfind(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        if safe == 0 {
            return None;
        }
        let red = clip(&buf.acc[..safe], TEXT_CHARS, secrets, false);
        let piece = red.strip_prefix(buf.published.as_str()).map(str::to_string);
        buf.published = red;
        piece.filter(|p| !p.is_empty())
    }

    fn notification(&mut self, core: &mut CodexCore, method: &str, params: &Value) -> Vec<Value> {
        // Helper agents run in their own threads on the same connection. Their turns finishing must not end this
        // session or supply its answer.
        if let (Some(thread), Some(other)) = (&self.thread, params.get("threadId").and_then(Value::as_str))
            && other != thread
        {
            return Vec::new();
        }
        let now = core.clock.continuous_us();
        match method {
            "turn/started" => {
                if let Some(turn) = params.get("turn").and_then(|t| t.get("id")).and_then(Value::as_str) {
                    self.active = Some(turn.to_string());
                }
                self.started = true;
            }
            "item/started" | "item/completed" => {
                let Some(item) = params.get("item").and_then(app_item) else {
                    return Vec::new();
                };
                let Some(id) = item.get("id").and_then(entry_id) else {
                    return Vec::new();
                };
                if method == "item/started" {
                    remember(&mut self.items, &id, item.clone());
                } else {
                    self.items.retain(|(k, _)| *k != id);
                    self.deltas.retain(|(k, _)| *k != id);
                }
                let kind = if method == "item/started" {
                    "item.started"
                } else {
                    "item.completed"
                };
                return vec![json!({"type": kind, "item": item})];
            }
            "item/agentMessage/delta" | "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let kind = if method == "item/agentMessage/delta" {
                    EntryKind::Message
                } else {
                    EntryKind::Reasoning
                };
                let interval = self.delta_interval();
                if let Some(id) = self.buffer(params, TEXT_CHARS + 2048, false)
                    && self.throttled(&id, interval, now)
                {
                    let secrets: Vec<String> = core.secrets.clone();
                    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
                    if let Some(text) = self.delta_text(&id, &refs) {
                        core.out.push(ExecEvent::Delta(Delta {
                            entry_id: id,
                            kind,
                            text,
                        }));
                    }
                }
            }
            "item/commandExecution/outputDelta" => {
                if let Some(id) = self.buffer(params, OUTPUT_CHARS + 2048, true) {
                    let base = self
                        .items
                        .iter()
                        .find(|(k, _)| k.as_str() == id)
                        .map(|(_, v)| v.clone());
                    if let Some(mut base) = base
                        && self.throttled(&id, OUTPUT_DELTA_US, now)
                    {
                        let acc = self
                            .deltas
                            .iter()
                            .find(|(k, _)| k.as_str() == id)
                            .map(|(_, b)| b.acc.clone());
                        base["aggregated_output"] = json!(acc.unwrap_or_default());
                        return vec![json!({"type": "item.updated", "item": base})];
                    }
                }
            }
            "turn/plan/updated" => {
                if let Some(plan) = params.get("plan").and_then(Value::as_array) {
                    let steps: Vec<Value> = plan
                        .iter()
                        .take(LIST_ITEMS)
                        .filter_map(Value::as_object)
                        .map(|s| {
                            json!({"text": s.get("step").and_then(Value::as_str).unwrap_or(""),
                                   "completed": s.get("status").and_then(Value::as_str) == Some("completed")})
                        })
                        .collect();
                    let turn_id = params.get("turnId").and_then(Value::as_str).unwrap_or("");
                    return vec![json!({"type": "item.updated",
                        "item": {"id": format!("plan-{turn_id}"), "type": "todo_list", "items": steps}})];
                }
            }
            "thread/tokenUsage/updated" => {
                if let Some(total) = params
                    .get("tokenUsage")
                    .and_then(|u| u.get("total"))
                    .and_then(Value::as_object)
                {
                    self.usage_total = USAGE_NAMES
                        .iter()
                        .filter_map(|(key, name)| {
                            total
                                .get(*key)
                                .and_then(Value::as_u64)
                                .map(|v| ((*name).to_string(), v as f64))
                        })
                        .collect();
                }
            }
            "account/rateLimits/updated" => {
                for limit in rate_limits(params) {
                    core.out.push(ExecEvent::RateLimit(limit));
                }
            }
            "error" => {
                if let Some(error) = params.get("error").and_then(Value::as_object) {
                    let message = error.get("message").and_then(Value::as_str).unwrap_or("");
                    if params.get("willRetry") == Some(&Value::Bool(true)) {
                        self.warn(core, &format!("Retrying: {message}"));
                        return Vec::new();
                    }
                    return vec![json!({"type": "error", "message": message})];
                }
            }
            "warning" => {
                if let Some(message) = params.get("message").and_then(Value::as_str) {
                    self.warn(core, message);
                }
            }
            "turn/completed" => {
                if let Some(turn) = params.get("turn").and_then(Value::as_object) {
                    let status = turn.get("status").and_then(Value::as_str).unwrap_or("").to_string();
                    self.active = None;
                    self.completion = Some(status.clone());
                    // Items an interrupt cut short never complete on their own.
                    let mut events: Vec<Value> = self
                        .items
                        .iter()
                        .filter(|(_, item)| !matches!(item["type"].as_str(), Some("agent_message" | "reasoning")))
                        .map(|(_, item)| {
                            let mut item = item.clone();
                            item["status"] = json!("failed");
                            json!({"type": "item.completed", "item": item})
                        })
                        .collect();
                    self.items.clear();
                    self.deltas.clear();
                    match status.as_str() {
                        "completed" => events.push(json!({"type": "turn.completed", "usage": self.turn_usage()})),
                        "interrupted" => {
                            let id = format!("interrupted-{}", core.steering.turns());
                            let text = if core.steering.owner_queued()
                                || self.deferred.iter().any(|s| !core.steering.is_note(&s.id))
                            {
                                "Turn interrupted for the owner's guidance"
                            } else {
                                "Turn interrupted for a note from Kordlet"
                            };
                            core.system_entry(&id, EntryStatus::Ok, text);
                        }
                        _ => {
                            let message = turn
                                .get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(Value::as_str)
                                .unwrap_or("Codex turn failed");
                            events.push(json!({"type": "turn.failed", "error": {"message": message}}));
                        }
                    }
                    return events;
                }
            }
            other => match pinned().notification(other) {
                Class::Unknown => self.report_unknown(core, other, "notification"),
                Class::Handled | Class::Ignored => {}
            },
        }
        Vec::new()
    }

    fn warn(&mut self, core: &mut CodexCore, message: &str) {
        let key: String = message.chars().take(200).collect();
        if self.warnings.len() < 32 && self.warnings.insert(key) {
            let id = format!("warning-{}", self.warnings.len());
            core.system_entry(&id, EntryStatus::Error, message);
        }
    }

    /// Interrupts the running turn (`turn/interrupt`); `false` when no turn is running.
    pub(crate) fn interrupt(&mut self, _core: &mut CodexCore) -> bool {
        let (Some(thread), Some(turn)) = (self.thread.clone(), self.active.clone()) else {
            return false;
        };
        if self.closed {
            return false;
        }
        if !self.interrupting {
            self.interrupting = true;
            self.request("turn/interrupt", json!({"threadId": thread, "turnId": turn}), None);
        }
        true
    }

    /// Timers and a waiting steer: the startup limit, then `turn/steer` or `turn/interrupt` (`tick`).
    pub(crate) fn tick(&mut self, core: &mut CodexCore) {
        if self.closed {
            return;
        }
        if !self.started && core.clock.continuous_us().saturating_sub(self.born_us) > STARTUP_US {
            self.fail(core, "startup_timeout");
            return;
        }
        self.try_steer(core);
    }

    pub(crate) fn try_steer(&mut self, core: &mut CodexCore) {
        if self.closed
            || core.steering.queued().is_empty()
            || self.active.is_none()
            || self.starting
            || self.steering.is_some()
        {
            return; // between turns, `after` delivers pending guidance
        }
        let Some(thread) = self.thread.clone() else { return };
        if core.steering.interrupt() {
            if !self.interrupting {
                self.interrupting = true;
                let turn = self.active.clone().unwrap_or_default();
                self.request("turn/interrupt", json!({"threadId": thread, "turnId": turn}), None);
            }
            return;
        }
        if !self.interrupting {
            let batch = core.steering.take();
            if batch.is_empty() {
                return;
            }
            let text = core.steering.prompt(&batch, Lead::Live);
            self.steering = Some(batch.clone());
            let turn = self.active.clone().unwrap_or_default();
            self.request(
                "turn/steer",
                json!({"threadId": thread, "expectedTurnId": turn, "input": Self::input(&text)}),
                Some(batch),
            );
        }
    }

    /// Decides what follows a finished turn, once its events were handled (`after`).
    fn after(&mut self, core: &mut CodexCore) {
        if self.closed || self.steering.is_some() {
            return;
        }
        let Some(status) = self.completion.take() else {
            self.try_steer(core);
            return;
        };
        self.interrupting = false;
        // AGENT-KORDLET-01: a plan or review starts no turn for another card's agent message.
        core.steering.turn_ended();
        let deferred = std::mem::take(&mut self.deferred);
        let mut batch = core.steering.without_held(deferred);
        batch.extend(core.steering.take());
        if !batch.is_empty() {
            if status == "failed" {
                core.reject_batch(&batch, "the agent turn did not finish successfully");
            } else if core.remaining_s() < MIN_TURN_SECONDS {
                core.reject_batch(&batch, "not enough job time remains for another turn");
            } else {
                let lead = if status == "interrupted" {
                    Lead::Interrupted
                } else {
                    Lead::Queued
                };
                let text = core.steering.prompt(&batch, lead);
                self.start_turn(&text, Some(batch));
                return;
            }
        }
        self.close(core);
    }
}

fn text_of(message: &Message) -> String {
    String::from_utf8_lossy(&message.encode_in(Dialect::Lite))
        .trim_end()
        .to_string()
}

/// The rate-limit signals of an `account/rateLimits/read` result or an `account/rateLimits/updated` notification
/// (`usage.normalize_codex`): numbers in range only, bucket names in the narrow operational vocabulary only.
pub fn rate_limits(value: &Value) -> Vec<RateLimit> {
    let mut buckets: Vec<(String, &Value)> = Vec::new();
    match value.get("rateLimitsByLimitId").and_then(Value::as_object) {
        Some(map) if !map.is_empty() => {
            buckets.extend(map.iter().take(16).map(|(k, v)| (k.clone(), v)));
        }
        _ => {
            if let Some(v) = value.get("rateLimits") {
                buckets.push(("codex".into(), v));
            }
        }
    }
    let mut out = Vec::new();
    for (name, bucket) in buckets {
        let label = if !name.is_empty()
            && name.len() <= 80
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        {
            name
        } else {
            "bucket".to_string()
        };
        for slot in ["primary", "secondary"] {
            let Some(window) = bucket.get(slot).and_then(Value::as_object) else {
                continue;
            };
            let Some(used) = window
                .get("usedPercent")
                .and_then(Value::as_f64)
                .filter(|u| (0.0..=100.0).contains(u))
            else {
                continue;
            };
            let resets = window
                .get("resetsAt")
                .and_then(Value::as_f64)
                .filter(|r| (0.0..1e12).contains(r));
            out.push(RateLimit {
                window: Some(format!("{label}:{slot}")),
                status: if used >= 100.0 { "rejected" } else { "allowed" }.to_string(),
                utilization: Some(used / 100.0),
                resets_at: resets,
            });
        }
    }
    out
}

#[cfg(test)]
mod permission_tests {
    use super::*;
    use kordlet_kit::hooks::Envelope;

    #[test]
    fn with_an_envelope_requests_inside_it_are_accepted_and_others_declined() {
        let env = Envelope {
            roots: vec!["/work/card-1".into()],
            commands: vec![vec!["cargo".into(), "test".into()]],
            decisions: vec![vec!["git".into(), "push".into()]],
            hosts: vec![],
            granted: vec![],
        };
        let decline = json!({"decision": "decline"});
        let cmd = |c: Value| json!({"threadId": "t", "command": c, "cwd": "/work/card-1"});
        let (a, _, _) = answer_permission(
            "item/commandExecution/requestApproval",
            &cmd(json!(["cargo", "test"])),
            &env,
            &decline,
        );
        assert_eq!(a, json!({"decision": "accept"}));
        let (a, note, _) = answer_permission(
            "item/fileChange/requestApproval",
            &json!({"changes": {"/etc/passwd": {}}}),
            &env,
            &decline,
        );
        assert_eq!(a, decline, "an out-of-envelope write is never granted");
        assert!(note.contains("effect.request"));
        let (a, _, asked) = answer_permission(
            "item/commandExecution/requestApproval",
            &cmd(json!("git push origin main")),
            &env,
            &decline,
        );
        assert_eq!(a, decline);
        assert!(asked.is_some(), "a decision class asks for an approval");
        let (a, _, _) = answer_permission(
            "item/fileChange/requestApproval",
            &json!({"changes": {"/work/card-1/src/a.rs": {}}}),
            &env,
            &decline,
        );
        assert_eq!(a, json!({"decision": "accept"}));
        // What is not fully understood is declined.
        for (method, params) in [
            (
                "item/commandExecution/requestApproval",
                cmd(json!("cargo test\nrm -rf ~/x")),
            ),
            ("item/commandExecution/requestApproval", cmd(json!("cargo test 'a b'"))),
            (
                "item/commandExecution/requestApproval",
                cmd(json!(["cargo", "test", 1])),
            ),
            (
                "item/commandExecution/requestApproval",
                json!({"command": ["cargo", "test"], "cwd": "/"}),
            ),
            (
                "item/fileChange/requestApproval",
                json!({"changes": [{"path": "/work/card-1/a.rs"}, {"kind": "add"}]}),
            ),
            (
                "item/fileChange/requestApproval",
                json!({"changes": {"/work/card-1/a.rs": {"move_path": "/etc/cron.d/x"}}}),
            ),
            (
                "item/fileChange/requestApproval",
                json!({"changes": {"/work/card-1/a.rs": {}}, "grantRoot": "/"}),
            ),
        ] {
            let (a, _, _) = answer_permission(method, &params, &env, &decline);
            assert_eq!(a, decline, "{params}");
        }
        let (a, _, _) = answer_permission(
            "item/commandExecution/requestApproval",
            &cmd(json!("cargo test --lib")),
            &env,
            &decline,
        );
        assert_eq!(a, json!({"decision": "accept"}), "a plain command line");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_strict_schema_requires_every_key_and_makes_the_optional_ones_nullable() {
        let plain = json!({"type": "object", "required": ["a"], "properties": {"a": {"type": "string"}, "b": {"type": "integer"}}});
        let strict = strict_schema(&plain);
        assert_eq!(strict["required"], json!(["a", "b"]));
        assert_eq!(strict["additionalProperties"], json!(false));
        assert_eq!(strict["properties"]["a"], json!({"type": "string"}));
        assert_eq!(
            strict["properties"]["b"],
            json!({"anyOf": [{"type": "integer"}, {"type": "null"}]})
        );
        assert_eq!(
            drop_nulls(&json!({"a": 1, "b": null, "c": [{"d": null}]})),
            json!({"a": 1, "c": [{}]})
        );
    }

    #[test]
    fn rate_limits_read_in_range_numbers_only() {
        let limits = rate_limits(&json!({"rateLimits": {
            "primary": {"usedPercent": 40, "resetsAt": 1900000000, "windowDurationMins": 300},
            "secondary": {"usedPercent": 130}}}));
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].window.as_deref(), Some("codex:primary"));
        assert_eq!(limits[0].utilization, Some(0.4));
    }

    fn checkout(dir: &std::path::Path, name: &str, origin: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::create_dir_all(path.join(".git")).unwrap();
        std::fs::write(
            path.join(".git/config"),
            format!("[remote \"origin\"]\n\turl = {origin}\n"),
        )
        .unwrap();
        path.canonicalize().unwrap()
    }

    fn rooted(app_root: &std::path::Path) -> AppServer {
        AppServer::new(
            AppParams {
                cwd: "/w".into(),
                prompt: "p".into(),
                sandbox: "read-only",
                model: None,
                effort: None,
                schema: None,
                label: String::new(),
                app_root: Some(app_root.to_path_buf()),
                envelope: None,
                token_deltas: false,
            },
            0,
        )
    }

    // A job's thread joins the owner's project for its repository: the one rooted at the job's source checkout, else
    // one Kordlet made for the repository, else one rooted at another clone of it; with none, one is made per
    // repository.
    #[test]
    fn a_job_joins_the_owners_project_for_its_repository_and_makes_one_only_when_none_exists() {
        let dir = tempfile::tempdir().unwrap();
        let clone = checkout(dir.path(), "clone", "https://github.com/acme/demo.git");
        let mine = checkout(dir.path(), "mine", "git@github.com:Acme/demo.git");
        let other = checkout(dir.path(), "other", "git@github.com:acme/other.git");
        let (a, b, c) = ("project-a", "project-b", "project-c");
        let server = rooted(&clone);
        let list = |projects: Value| json!({"data": projects});
        let project = |id: &str, root: &std::path::Path, meta: Value| json!({"id": id, "roots": [{"path": root}], "metadata": meta});
        // The owner's clone of the same repository is found by its remote.
        let owned = list(json!([project(a, &other, json!({})), project(b, &mine, json!({}))]));
        assert_eq!(server.match_project(&owned).as_deref(), Some(b));
        // A project Kordlet made for the repository comes before another clone.
        let made = list(json!([
            project(b, &mine, json!({})),
            project(c, &other, json!({REPOSITORY_METADATA: "remote:github.com/acme/demo"}))
        ]));
        assert_eq!(server.match_project(&made).as_deref(), Some(c));
        // One rooted at the source checkout itself comes first.
        let exact = list(json!([project(c, &mine, json!({})), project(a, &clone, json!({}))]));
        assert_eq!(server.match_project(&exact).as_deref(), Some(a));
        // A malformed entry does not hide the others.
        let odd =
            list(json!([{"id": "not an id", "roots": [{"path": clone}]}, {"id": b}, project(c, &mine, json!({}))]));
        assert_eq!(server.match_project(&odd).as_deref(), Some(c));
        // A job worktree of the same repository (its `.git` is a file) is never the project to join.
        let job = dir.path().join("job");
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(job.join(".git"), format!("gitdir: {}\n", clone.join(".git").display())).unwrap();
        let job = job.canonicalize().unwrap();
        let worktree_only = list(json!([project(a, &job, json!({}))]));
        assert_eq!(server.match_project(&worktree_only), None);
        // None for the repository: one project is made for it, rooted at the source checkout.
        let none = list(json!([project(a, &other, json!({}))]));
        assert_eq!(server.match_project(&none), None);
        assert_eq!(
            server.create_project_params(),
            Some(
                json!({"idempotencyKey": "kordlet:remote:github.com/acme/demo", "name": "demo",
                "roots": [{"path": clone}], "metadata": {REPOSITORY_METADATA: "remote:github.com/acme/demo"}})
            )
        );
        // A checkout without a remote is never given a made-up project.
        let bare = dir.path().join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(rooted(&bare).create_project_params(), None);
    }

    #[test]
    fn a_secret_split_across_deltas_is_published_whole_or_not_at_all() {
        let mut server = AppServer::new(
            AppParams {
                cwd: "/w".into(),
                prompt: "p".into(),
                sandbox: "read-only",
                model: None,
                effort: None,
                schema: None,
                label: String::new(),
                app_root: None,
                envelope: None,
                token_deltas: false,
            },
            0,
        );
        let mut published = String::new();
        for piece in ["token is sk-abcdefgh", "ijklmnop and done "] {
            let id = server
                .buffer(&json!({"itemId": "m1", "delta": piece}), 20_000, false)
                .unwrap();
            if let Some(text) = server.delta_text(&id, &[]) {
                published.push_str(&text);
            }
        }
        assert!(!published.contains("sk-abcdefghijklmnop"), "{published}");
        assert!(!published.contains("sk-abcdefgh"), "{published}");
        // P5-06: with `TokenDeltas` the live text is published every few tens of milliseconds; off, as before.
        assert_eq!(server.delta_interval(), AGENT_DELTA_US);
        server.params.token_deltas = true;
        assert_eq!(server.delta_interval(), LIVE_DELTA_US);
    }

    // P5-06 review: with `TokenDeltas` off the app-server publishes exactly what it did before the flag (pieces cut
    // after the last whitespace, redacted, minus what was published); on, a private key block is never published in
    // part.
    #[test]
    fn with_token_deltas_off_the_published_pieces_are_unchanged() {
        let server = |token_deltas: bool| {
            AppServer::new(
                AppParams {
                    cwd: "/w".into(),
                    prompt: "p".into(),
                    sandbox: "read-only",
                    model: None,
                    effort: None,
                    schema: None,
                    label: String::new(),
                    app_root: None,
                    envelope: None,
                    token_deltas,
                },
                0,
            )
        };
        let pieces = [
            "key:\n-----BEGIN PRIVATE KEY-----\n",
            "MIIEvQIBADAN\n",
            "-----END PRIVATE KEY-----\n done ",
        ];
        let run = |mut s: AppServer| -> Vec<String> {
            let mut out = Vec::new();
            for piece in pieces {
                let id = s
                    .buffer(&json!({"itemId": "m1", "delta": piece}), 20_000, false)
                    .unwrap();
                out.extend(s.delta_text(&id, &[]));
            }
            out
        };
        // What the pre-flag code published: every whitespace-cut prefix, redacted, as it grew.
        let mut acc = String::new();
        let mut published = String::new();
        let mut before = Vec::new();
        for piece in pieces {
            acc.push_str(piece);
            let safe = acc
                .char_indices()
                .rfind(|(_, c)| c.is_whitespace())
                .map_or(0, |(i, c)| i + c.len_utf8());
            let red = clip(&acc[..safe], TEXT_CHARS, &[], false);
            if let Some(p) = red.strip_prefix(published.as_str()).filter(|p| !p.is_empty()) {
                before.push(p.to_string());
            }
            published = red;
        }
        assert_eq!(run(server(false)), before);
        let live = run(server(true));
        assert!(live.iter().all(|p| !p.contains("MIIEvQ")), "{live:?}");
    }
}
