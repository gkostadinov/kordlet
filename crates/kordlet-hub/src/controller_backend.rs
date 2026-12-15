//! The controller backend (`BUILD_PLAN` P9-03, stage H4): the hub-v1 verbs served from the records the controller
//! holds, and the client that reaches it.
//!
//! **Server side.** [`ControllerBackend`] runs one verb against a [`HubState`] and answers what the file backend
//! answers for the same tree: the same JSON, the same errors (a held claim or lock is the reference's
//! `FileExistsError` on the path the share would hold, plus `holder`, `since` and `stale`), the same exit codes. What
//! the verb changes is collected as [`HubRecordChange`]s, in the order the reference writes, and kept also when the
//! verb then fails (every agent-scoped verb refreshes the caller's registration first, as the reference does). The
//! controller journals them as one `hub` `Apply` against the revision the state was read at. Differences from the
//! file backend, all invisible to the contract: one timestamp per call, a `heartbeat` that never skips a task (there
//! is no task lock to be busy), and a queued task whose claim names nobody present is claimed over that claim (the
//! file backend sets the folder aside first). `protocol` and the host of `register` read the share's `AGENTS.md`
//! and `machines.json` as the controller last saw them; without them `protocol` fails as a missing file would and a
//! registration's host is the caller's.
//!
//! **Client side.** [`serve`] is the whole call as the controller answers it (argv in, exit code and output out).
//! [`call_remote`] sends a [`VerbRequest`] over HTTP with this machine's token. A failure is either
//! [`RemoteError::NothingSent`] (no connection, the policy refused, the controller refused the call before running
//! it), which `kordlet hub` reports as exit 75 so the shim may fall back, or [`RemoteError::Unknown`] (a timeout, a
//! broken connection or answer, a server error), where the verb may have been recorded: that is exit 3, never a
//! fallback that could do it twice.

use std::time::Duration;

use kordlet_types::api::hub::{
    HubAckRecord, HubClaim, HubMessageRecord, HubRecordChange, HubRegistration, HubResourceLock, HubState,
    HubTaskEvent, HubTaskRecord,
};
use serde::{Deserialize, Serialize};

use crate::backend::{HubBackend, Reply, change_name};
use crate::fs::layout::{HubError, Json, age_seconds, identifier, int, iso, obj, py_round, resource_dir, s};
use crate::fs::locks::STALE_AFTER_S;
use crate::fs::registry::RECENT_S;
use crate::mirror::{claim_json, event_json, lock_json, message_json, registration_json, state_json, task_json};
use crate::verbs::{Change, Verb};

/// What the controller knows of one call beyond the verb.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CallContext {
    /// The caller's `--machine`.
    pub machine: String,
    /// The caller's `--root`, as given (paths in errors and `protocol` are reported under it).
    pub root: String,
    /// The caller's host name (`channel_writer_host`, and the host when `machines.json` does not name one).
    pub host: String,
    /// The share's `AGENTS.md`, as last read.
    pub agents_md: Option<String>,
    /// The share's `machines.json`, as last read.
    pub machines: Option<Json>,
}

/// Where time and randomness come from (the system's in the controller, fixed ones in tests).
pub trait Source: Send {
    /// Now, in unix microseconds.
    fn now_us(&mut self) -> i64;
    /// `n` random bytes as lowercase hex.
    fn hex(&mut self, n: usize) -> String;
}

/// The system clock and `/dev/urandom`.
pub struct SystemSource;

impl Source for SystemSource {
    fn now_us(&mut self) -> i64 {
        crate::fs::layout::now_us()
    }
    fn hex(&mut self, n: usize) -> String {
        crate::fs::layout::hex(n)
    }
}

/// The hub-v1 verbs over the controller's records.
pub struct ControllerBackend<'a> {
    pub state: HubState,
    pub call: CallContext,
    /// What the verbs run so far changed, in order.
    pub changes: Vec<HubRecordChange>,
    source: &'a mut dyn Source,
    now: i64,
}

impl<'a> ControllerBackend<'a> {
    /// A backend over `state` for one caller.
    pub fn new(state: HubState, call: CallContext, source: &'a mut dyn Source) -> ControllerBackend<'a> {
        ControllerBackend {
            state,
            call,
            changes: Vec::new(),
            source,
            now: 0,
        }
    }

    fn at(&self) -> String {
        iso(self.now)
    }

    /// `event_id()` of the reference at this call's time.
    fn event_id(&mut self) -> String {
        let z = kordlet_types::time::rfc3339(kordlet_types::time::TsUs(self.now));
        let digits: String = z.chars().filter(char::is_ascii_digit).collect();
        let (date, time) = digits.split_at(8.min(digits.len()));
        format!("{date}T{time}Z-{}", self.source.hex(16))
    }

    /// A path under the caller's root, as `Path(root) / ...` prints it.
    fn path(&self, parts: &[&str]) -> String {
        let mut out = if self.call.root == "." {
            String::new()
        } else {
            crate::fs::layout::normalise_root(&self.call.root)
        };
        for part in parts {
            if !out.is_empty() && !out.ends_with('/') {
                out.push('/');
            }
            out.push_str(part);
        }
        out
    }

    fn change(&mut self, change: HubRecordChange) {
        self.state.apply(&change);
        self.changes.push(change);
    }

    fn registration(&self, agent: &str) -> Option<&HubRegistration> {
        self.state.registrations.iter().find(|r| r.id == agent)
    }

    fn task(&self, task: &str) -> Result<HubTaskRecord, HubError> {
        identifier(task)?;
        self.state
            .tasks
            .iter()
            .find(|t| t.id == task)
            .cloned()
            .ok_or_else(|| HubError::value("Unknown task"))
    }

    /// `registered(agent)`.
    fn registered(&self, agent: &str) -> Result<HubRegistration, HubError> {
        identifier(agent)?;
        self.registration(agent)
            .cloned()
            .ok_or_else(|| HubError::value(format!("Register this agent/session first: {agent}")))
    }

    /// Whether a session is present: a heartbeat under 600 s and not `offline`.
    fn recent(&self, agent: &str) -> bool {
        self.registration(agent).is_some_and(|r| {
            age_seconds(&s(&r.heartbeat_at), self.now).is_ok_and(|age| age < RECENT_S) && r.status != "offline"
        })
    }

    /// The reference's `FileExistsError` on `path`, with who holds it.
    fn held(&self, path: String, holder: &str, recorded_at: &str) -> HubError {
        let since = kordlet_types::time::parse_rfc3339(recorded_at).map(|t| t.0);
        let old = since.is_some_and(|t| self.now - t > STALE_AFTER_S * 1_000_000);
        HubError::Held {
            error: Box::new(HubError::Os {
                errno: 17,
                strerror: "File exists".into(),
                path,
            }),
            holder: s(holder),
            since: since.map_or(Json::Null, |t| s(&iso(t))),
            stale: old || !self.recent(holder),
        }
    }

    /// `touch(agent, status)`.
    fn touch(&mut self, agent: &str, status: Option<&str>) -> Result<HubRegistration, HubError> {
        let mut r = self.registered(agent)?;
        if r.machine != self.call.machine {
            return Err(HubError::value(
                "Agent ID belongs to another machine; use a distinct session ID",
            ));
        }
        r.heartbeat_at = self.at();
        if let Some(st) = status.filter(|st| !st.is_empty()) {
            r.status = st.to_string();
        }
        self.change(HubRecordChange::Registration(r.clone()));
        Ok(r)
    }

    fn summary(t: &HubTaskRecord) -> Json {
        let mut task = task_json(t);
        if let (Some(o), Json::Obj(state)) = (task.as_obj_mut(), state_json(t)) {
            o.update(&state);
            if let Some(c) = &t.claim {
                o.set("claim", claim_json(c));
            }
        }
        task
    }

    fn task_event(&mut self, t: &mut HubTaskRecord, agent: &str, kind: &str, text: &str) {
        let id = self.event_id();
        t.events.push(HubTaskEvent {
            id,
            at: self.at(),
            agent: agent.to_string(),
            machine: self.call.machine.clone(),
            kind: kind.to_string(),
            text: text.to_string(),
        });
    }

    fn register(
        &mut self,
        agent: Option<&str>,
        tool: &str,
        project: &str,
        thread: &str,
        capability: &[String],
    ) -> Result<Json, HubError> {
        let agent = match agent.filter(|a| !a.is_empty()) {
            Some(a) => a.to_string(),
            None => format!("{}-{}", self.call.machine, self.source.hex(6)),
        };
        identifier(&agent)?;
        if self.registration(&agent).is_some() {
            return Err(HubError::value(
                "Agent ID already registered; use heartbeat/resume or create a new ID",
            ));
        }
        let host = match &self.call.machines {
            None => self.call.host.clone(),
            Some(Json::Obj(machines)) => match machines.get(&self.call.machine) {
                None => self.call.host.clone(),
                Some(Json::Obj(entry)) => match entry.get("hostname") {
                    Some(Json::Str(h)) => h.clone(),
                    None => self.call.host.clone(),
                    // hub-v1 records whatever the file holds; a record keeps text only.
                    Some(other) => other.compact_ascii(),
                },
                Some(other) => {
                    return Err(HubError::Type(format!(
                        "'{}' object has no attribute 'get'",
                        other.py_type()
                    )));
                }
            },
            Some(other) => {
                return Err(HubError::Type(format!(
                    "'{}' object has no attribute 'get'",
                    other.py_type()
                )));
            }
        };
        let r = HubRegistration {
            id: agent,
            machine: self.call.machine.clone(),
            host,
            channel_writer_host: self.call.host.clone(),
            tool: tool.to_string(),
            project: project.to_string(),
            thread: thread.to_string(),
            capabilities: capability.to_vec(),
            started_at: self.at(),
            heartbeat_at: self.at(),
            status: "active".into(),
        };
        self.change(HubRecordChange::Registration(r.clone()));
        Ok(registration_json(&r))
    }

    fn agents(&self) -> Json {
        let mut out = Vec::new();
        for r in &self.state.registrations {
            let mut item = registration_json(r);
            let Ok(age) = age_seconds(&s(&r.heartbeat_at), self.now) else {
                continue;
            };
            if let Some(o) = item.as_obj_mut() {
                o.set("heartbeat_age_seconds", int(py_round(age)));
                o.set("recent", Json::Bool(age < RECENT_S && r.status != "offline"));
            }
            out.push(item);
        }
        Json::Arr(out)
    }

    fn heartbeat(&mut self, agent: &str, status: &str) -> Result<Json, HubError> {
        self.touch(agent, Some(status))?;
        let owned: Vec<HubTaskRecord> = self
            .state
            .tasks
            .iter()
            .filter(|t| {
                t.owner.as_deref() == Some(agent)
                    && matches!(t.status.as_str(), "active" | "blocked")
                    && t.claim.as_ref().is_some_and(|c| c.agent == agent)
            })
            .cloned()
            .collect();
        for mut t in owned {
            if let Some(c) = t.claim.as_mut() {
                c.heartbeat_at = self.at();
            }
            self.change(HubRecordChange::Task(t));
        }
        Ok(obj(vec![
            ("agent", s(agent)),
            ("heartbeat_at", s(&self.at())),
            ("skipped_tasks", Json::Arr(Vec::new())),
        ]))
    }

    fn send(&mut self, agent: &str, to: &str, topic: &str, task: Option<&str>, text: &str) -> Result<Json, HubError> {
        if to != "all" {
            self.registered(to)?;
        }
        let m = HubMessageRecord {
            id: self.event_id(),
            at: self.at(),
            sender: agent.to_string(),
            machine: self.call.machine.clone(),
            recipient: to.to_string(),
            topic: topic.to_string(),
            task: task.map(str::to_string),
            text: text.to_string(),
        };
        self.change(HubRecordChange::Message(m.clone()));
        Ok(message_json(&m))
    }

    fn inbox(&self, agent: &str, all: bool, limit: i64) -> Json {
        let acked = |id: &str| self.state.acks.iter().any(|a| a.agent == agent && a.message == id);
        let rows: Vec<Json> = self
            .state
            .messages
            .iter()
            .filter(|m| (m.recipient == agent || m.recipient == "all") && m.sender != agent && (all || !acked(&m.id)))
            .map(message_json)
            .collect();
        let n = rows.len();
        // Python's `items[-limit:]`.
        let start = match limit {
            0 => 0,
            l if l > 0 => n.saturating_sub(usize::try_from(l).unwrap_or(usize::MAX)),
            l => usize::try_from(l.unsigned_abs()).unwrap_or(usize::MAX).min(n),
        };
        Json::Arr(rows.into_iter().skip(start).collect())
    }

    fn ack(&mut self, agent: &str, message: &str) -> Result<Json, HubError> {
        identifier(message)?;
        let Some(m) = self.state.messages.iter().find(|m| m.id == message) else {
            return Err(HubError::Os {
                errno: 2,
                strerror: "No such file or directory".into(),
                path: self.path(&["messages", &format!("{message}.json")]),
            });
        };
        if !(m.recipient == agent || m.recipient == "all") {
            return Err(HubError::value("Message is not addressed to this agent"));
        }
        let a = HubAckRecord {
            agent: agent.to_string(),
            message: message.to_string(),
            at: self.at(),
        };
        self.change(HubRecordChange::Ack(a));
        Ok(obj(vec![("acknowledged", s(message))]))
    }

    fn create(&mut self, agent: &str, verb: &Verb) -> Json {
        let Verb::TaskCreate {
            title,
            description,
            project,
            assign,
            capability,
            authorization,
            ..
        } = verb
        else {
            return Json::Null;
        };
        let id = format!("task-{}", self.event_id());
        let mut t = HubTaskRecord {
            id,
            title: title.clone(),
            description: description.clone(),
            project: project.clone(),
            created_by: agent.to_string(),
            created_at: self.at(),
            capabilities: capability.clone(),
            assigned_to: assign.clone(),
            authorization: authorization.clone(),
            status: "queued".into(),
            owner: None,
            updated_at: self.at(),
            note: None,
            claim: None,
            events: Vec::new(),
        };
        self.task_event(&mut t, agent, "created", description);
        self.change(HubRecordChange::Task(t.clone()));
        Self::summary(&t)
    }

    fn claim(&mut self, agent: &str, task: &str) -> Result<Json, HubError> {
        let mut t = self.task(task)?;
        let assigned_ok = match t.assigned_to.as_deref() {
            None => true,
            Some(a) => a == agent || a == self.call.machine,
        };
        if !assigned_ok {
            return Err(HubError::value("Task is assigned to another agent/machine"));
        }
        if t.status != "queued" {
            return Err(HubError::value("Task is not queued"));
        }
        if let Some(c) = &t.claim {
            // Queued with a claim: what an interrupted release left. Claimed over only when the task has no owner
            // and the claim names nobody present.
            if t.owner.is_some() || self.recent(&c.agent) {
                return Err(self.held(self.path(&["tasks", task, "claim"]), &c.agent, &c.claimed_at));
            }
        }
        t.claim = Some(HubClaim {
            agent: agent.to_string(),
            machine: self.call.machine.clone(),
            claimed_at: self.at(),
            heartbeat_at: self.at(),
        });
        t.status = "active".into();
        t.owner = Some(agent.to_string());
        t.updated_at = self.at();
        self.task_event(&mut t, agent, "claimed", "Task accepted");
        self.change(HubRecordChange::Task(t.clone()));
        Ok(Self::summary(&t))
    }

    fn owner_change(
        &mut self,
        agent: &str,
        change: Change,
        task: &str,
        text: &str,
        status: &str,
    ) -> Result<Json, HubError> {
        let mut t = self.task(task)?;
        if t.claim.as_ref().is_none_or(|c| c.agent != agent) {
            return Err(HubError::value("Only the task owner may change/release this task"));
        }
        if matches!(t.status.as_str(), "done" | "cancelled") {
            return Err(HubError::value("Task is already terminal"));
        }
        let next = match change {
            Change::Complete => "done",
            Change::Release => "queued",
            Change::Update => status,
        };
        self.task_event(&mut t, agent, change_name(change), text);
        t.status = next.to_string();
        t.owner = (change != Change::Release).then(|| agent.to_string());
        t.note = Some(text.to_string());
        t.updated_at = self.at();
        if change == Change::Release {
            t.claim = None;
        }
        self.change(HubRecordChange::Task(t.clone()));
        Ok(Self::summary(&t))
    }

    fn acquire(&mut self, agent: &str, name: &str, task: Option<&str>) -> Result<Json, HubError> {
        if let Some(l) = self.state.locks.iter().find(|l| l.resource == name) {
            return Err(self.held(self.path(&["resources", &resource_dir(name)]), &l.agent, &l.at));
        }
        let l = HubResourceLock {
            resource: name.to_string(),
            agent: agent.to_string(),
            machine: self.call.machine.clone(),
            at: self.at(),
            task: task.map(str::to_string),
        };
        self.change(HubRecordChange::Lock(l.clone()));
        Ok(lock_json(&l))
    }

    fn release(&mut self, agent: &str, name: &str) -> Result<Json, HubError> {
        if !self.state.locks.iter().any(|l| l.resource == name && l.agent == agent) {
            return Err(HubError::value("Only the resource owner may release this lock"));
        }
        self.change(HubRecordChange::Unlock {
            resource: name.to_string(),
        });
        Ok(obj(vec![("released", s(name))]))
    }
}

impl HubBackend for ControllerBackend<'_> {
    fn run(&mut self, verb: &Verb) -> Result<Reply, HubError> {
        self.now = self.source.now_us();
        let value = match verb {
            Verb::Protocol => {
                let Some(text) = self.call.agents_md.clone() else {
                    return Err(HubError::Os {
                        errno: 2,
                        strerror: "No such file or directory".into(),
                        path: self.path(&["AGENTS.md"]),
                    });
                };
                obj(vec![
                    ("protocol", s(&text)),
                    ("root", s(&crate::fs::layout::normalise_root(&self.call.root))),
                ])
            }
            Verb::Register {
                agent,
                tool,
                project,
                thread,
                capability,
            } => self.register(agent.as_deref(), tool, project, thread, capability)?,
            Verb::Agents => self.agents(),
            Verb::Tasks { status } => {
                let wanted = status.as_deref().filter(|st| !st.is_empty());
                Json::Arr(
                    self.state
                        .tasks
                        .iter()
                        .filter(|t| wanted.is_none_or(|st| t.status == st))
                        .map(Self::summary)
                        .collect(),
                )
            }
            Verb::TaskShow { task } => {
                let t = self.task(task)?;
                let mut events: Vec<&HubTaskEvent> = t.events.iter().collect();
                events.sort_by(|a, b| a.id.cmp(&b.id));
                obj(vec![
                    ("task", Self::summary(&t)),
                    ("events", Json::Arr(events.into_iter().map(event_json).collect())),
                ])
            }
            other => {
                let named = other.agent().unwrap_or_default().to_string();
                let agent = self.touch(&named, None)?.id;
                match other {
                    Verb::Heartbeat { status, .. } => self.heartbeat(&agent, status)?,
                    Verb::Send {
                        to, topic, task, text, ..
                    } => self.send(&agent, to, topic, task.as_deref(), text)?,
                    Verb::Inbox { all, limit, .. } => self.inbox(&agent, *all, *limit),
                    Verb::Ack { message, .. } => self.ack(&agent, message)?,
                    Verb::TaskCreate { .. } => self.create(&agent, other),
                    Verb::Claim { task, .. } => self.claim(&agent, task)?,
                    Verb::Change {
                        change,
                        task,
                        text,
                        status,
                        ..
                    } => self.owner_change(&agent, *change, task, text, status)?,
                    Verb::Resource {
                        acquire: true,
                        resource,
                        task,
                        ..
                    } => self.acquire(&agent, resource, task.as_deref())?,
                    Verb::Resource { resource, .. } => self.release(&agent, resource)?,
                    _ => return Err(HubError::value("Unknown command")),
                }
            }
        };
        Ok(Reply {
            value,
            warnings: Vec::new(),
        })
    }
}

/// One call as the client sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerbRequest {
    pub machine: String,
    pub root: String,
    pub host: String,
    /// The verb and its flags.
    pub argv: Vec<String>,
}

/// What the call prints and returns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerbAnswer {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl From<crate::cli::Output> for VerbAnswer {
    fn from(o: crate::cli::Output) -> VerbAnswer {
        VerbAnswer {
            code: o.code,
            stdout: o.stdout,
            stderr: o.stderr,
        }
    }
}

/// What [`serve`] did: the answer, the changes to journal, and the verb and agent they belong to.
#[derive(Debug, Clone, PartialEq)]
pub struct Served {
    pub answer: VerbAnswer,
    pub changes: Vec<HubRecordChange>,
    pub verb: String,
    pub agent: Option<String>,
}

/// Runs one call against `state`, as `kordlet hub` would print it.
pub fn serve(state: &HubState, call: CallContext, argv: &[String], source: &mut dyn Source) -> Served {
    let quiet = |answer: crate::cli::Output| Served {
        answer: answer.into(),
        changes: Vec::new(),
        verb: String::new(),
        agent: None,
    };
    let verb = match crate::verbs::parse(argv) {
        Ok(v) => v,
        Err(e) => {
            return quiet(crate::cli::Output {
                code: if e.help { 0 } else { 2 },
                stdout: if e.help { e.text() } else { String::new() },
                stderr: if e.help { String::new() } else { e.text() },
            });
        }
    };
    if let Err(e) = identifier(&call.machine) {
        return quiet(crate::cli::error_output(&e, verb.name(), &[]));
    }
    let mut backend = ControllerBackend::new(state.clone(), call, source);
    let result = backend.run(&verb);
    let answer = match result {
        Ok(reply) => crate::cli::reply_output(&reply),
        Err(e) => crate::cli::error_output(&e, verb.name(), &[]),
    };
    Served {
        answer: answer.into(),
        changes: backend.changes,
        verb: verb.name().to_string(),
        agent: verb.agent().map(str::to_string),
    }
}

/// The answer of a lock the controller refused because its Kordlet resource is held: the reference's held error,
/// naming the holder (`kordlet` for a Kordlet run, or the hub agent whose lease expired unreleased, which is
/// `stale` and released by the owner).
pub fn lease_holds(call: &CallContext, resource: &str, command: &str, holder: &str, stale: bool) -> VerbAnswer {
    let mut source = SystemSource;
    let b = ControllerBackend::new(HubState::default(), call.clone(), &mut source);
    let error = HubError::Held {
        error: Box::new(HubError::Os {
            errno: 17,
            strerror: "File exists".into(),
            path: b.path(&["resources", &resource_dir(resource)]),
        }),
        holder: s(holder),
        since: Json::Null,
        stale,
    };
    crate::cli::error_output(&error, command, &[]).into()
}

/// The changes that take legacy writes found on the share (`reverse_sync::scan`) into `state`: new registrations,
/// messages, acks and tasks as they are; a newer heartbeat (and its status) onto the registration; a task's new
/// events and its owner's newer claim heartbeat onto the task; a release made on the share (the mirror's claim or lock
/// folder gone) as released. Conflicts and unreadable files change nothing.
pub fn imported_changes(state: &HubState, imports: &crate::reverse_sync::Imports) -> Vec<HubRecordChange> {
    let mut state = state.clone();
    let mut out = Vec::new();
    let mut put = |state: &mut HubState, change: HubRecordChange| {
        state.apply(&change);
        out.push(change);
    };
    for r in &imports.registrations {
        put(&mut state, HubRecordChange::Registration(r.clone()));
    }
    for (id, heartbeat_at, status) in &imports.heartbeats {
        if let Some(mut r) = state.registrations.iter().find(|r| &r.id == id).cloned() {
            r.heartbeat_at = heartbeat_at.clone();
            r.status = status.clone();
            put(&mut state, HubRecordChange::Registration(r));
        }
    }
    for m in &imports.messages {
        put(&mut state, HubRecordChange::Message(m.clone()));
    }
    for a in &imports.acks {
        put(&mut state, HubRecordChange::Ack(a.clone()));
    }
    for t in &imports.tasks {
        put(&mut state, HubRecordChange::Task(t.clone()));
    }
    for (task, event) in &imports.task_events {
        if let Some(mut t) = state.tasks.iter().find(|t| &t.id == task).cloned()
            && !t.events.iter().any(|e| e.id == event.id)
        {
            t.events.push(event.clone());
            t.events.sort_by(|a, b| a.id.cmp(&b.id));
            put(&mut state, HubRecordChange::Task(t));
        }
    }
    // Releases made on the share (the mirror's claim or lock folder is gone): taken in as released.
    for t in &imports.released_tasks {
        if let Some(held) = state.tasks.iter().find(|k| k.id == t.id) {
            let mut t = t.clone();
            for e in &held.events {
                if !t.events.iter().any(|x| x.id == e.id) {
                    t.events.push(e.clone());
                }
            }
            t.events.sort_by(|a, b| a.id.cmp(&b.id));
            put(&mut state, HubRecordChange::Task(t));
        }
    }
    for resource in &imports.released_locks {
        if state.locks.iter().any(|l| &l.resource == resource) {
            put(
                &mut state,
                HubRecordChange::Unlock {
                    resource: resource.clone(),
                },
            );
        }
    }
    for (task, heartbeat_at) in &imports.claim_heartbeats {
        if let Some(mut t) = state.tasks.iter().find(|t| &t.id == task).cloned()
            && let Some(c) = t.claim.as_mut()
        {
            c.heartbeat_at = heartbeat_at.clone();
            put(&mut state, HubRecordChange::Task(t));
        }
    }
    out
}

/// Where the controller's hub endpoint is, and this machine's token for it.
#[derive(Debug, Clone)]
pub struct Remote {
    /// The controller's base URL.
    pub url: String,
    pub token: String,
    /// Plain HTTP allowed to this host (loopback or a configured one).
    pub allow_http: Option<(String, Option<u16>)>,
    pub timeout: Duration,
}

/// The endpoint's path under the base URL.
pub const VERB_PATH: &str = "/api/v2/hub/verb";

/// The largest verb answer read: the roster `agents` lists every session ever registered (2,048 of them, 1.1 MB, on
/// 2026-12-15), past the client's 1 MiB default, which made the listing fail as "unavailable".
pub const MAX_VERB_ANSWER: usize = 16 * 1024 * 1024;

/// Why a call to the controller has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteError {
    /// The call never reached the verb: nothing was done.
    NothingSent(String),
    /// The call may have been recorded; its answer was lost.
    Unknown(String),
}

/// Sorts a client error by whether the request can have reached the controller.
pub fn classify_net_error(e: &kordlet_net::NetError) -> RemoteError {
    use kordlet_net::NetError as N;
    match e {
        N::InvalidUrl | N::InvalidHeader | N::Policy(_) | N::Connect | N::Setup | N::Unsupported => {
            RemoteError::NothingSent(e.to_string())
        }
        _ => RemoteError::Unknown(e.to_string()),
    }
}

/// Sorts a refusal by its status: the controller refuses a call it does not run with a 4xx; a 5xx may come after.
pub fn classify_status(status: u16) -> RemoteError {
    let text = format!("the controller answered with status {status}");
    if (400..500).contains(&status) {
        RemoteError::NothingSent(text)
    } else {
        RemoteError::Unknown(text)
    }
}

/// Sends one call to the controller.
pub fn call_remote(
    grant: &kordlet_net::LiveGrant,
    remote: &Remote,
    req: &VerbRequest,
) -> Result<VerbAnswer, RemoteError> {
    let setup = |e: String| RemoteError::NothingSent(e);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| setup(e.to_string()))?;
    runtime.block_on(async {
        let mut policy = kordlet_net::NetPolicy::new();
        if let Some((host, port)) = &remote.allow_http {
            policy = policy.allow_http(host, *port);
        }
        let client = kordlet_net::Client::try_new(policy).map_err(|e| classify_net_error(&e))?;
        let body = serde_json::to_value(req).map_err(|e| setup(e.to_string()))?;
        let request = kordlet_net::Request::post(&format!("{}{VERB_PATH}", remote.url.trim_end_matches('/')))
            .and_then(|r| r.bearer(&remote.token))
            .map_err(|e| classify_net_error(&e))?
            .json(&body)
            .max_body(MAX_VERB_ANSWER)
            .timeout(remote.timeout);
        let response = client.send(grant, request).await.map_err(|e| classify_net_error(&e))?;
        if !response.is_success() {
            return Err(classify_status(response.status.as_u16()));
        }
        response
            .json::<VerbAnswer>()
            .map_err(|e| RemoteError::Unknown(e.to_string()))
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::cli::{HubConfig, Output, run};

    const CHANNEL: &str = "example-v1";

    fn tree(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        for d in ["registry", "tasks", "messages", "acks", "resources"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("channel.json"),
            format!("{{\"channel_id\": \"{CHANNEL}\"}}\n"),
        )
        .unwrap();
        std::fs::write(root.join("machines.json"), "{\"m1\": {\"hostname\": \"host-m1\"}}\n").unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Example hub protocol\n").unwrap();
    }

    /// Timestamps become `<ts>`, generated ids `<idN>` in order of appearance, ages `<age>`.
    fn mask(text: &str, ids: &mut Vec<String>) -> String {
        let b: Vec<char> = text.chars().collect();
        let digits = |at: usize, n: usize| b.len() >= at + n && b[at..at + n].iter().all(char::is_ascii_digit);
        let hexes = |at: usize, n: usize| b.len() >= at + n && b[at..at + n].iter().all(char::is_ascii_hexdigit);
        let mut out = String::new();
        let mut i = 0;
        while i < b.len() {
            if digits(i, 8)
                && b.get(i + 8) == Some(&'T')
                && digits(i + 9, 12)
                && b.get(i + 22) == Some(&'-')
                && hexes(i + 23, 32)
            {
                let found: String = b[i..i + 55].iter().collect();
                let n = ids.iter().position(|x| *x == found).unwrap_or_else(|| {
                    ids.push(found);
                    ids.len() - 1
                });
                out.push_str(&format!("<id{n}>"));
                i += 55;
                continue;
            }
            if digits(i, 4) && b.get(i + 4) == Some(&'-') && b.get(i + 10) == Some(&'T') && b.get(i + 13) == Some(&':')
            {
                let mut j = i + 19;
                if b.get(j) == Some(&'.') {
                    j += 1;
                    while b.get(j).is_some_and(char::is_ascii_digit) {
                        j += 1;
                    }
                }
                if b[j..].starts_with(&['+', '0', '0', ':', '0', '0']) {
                    out.push_str("<ts>");
                    i = j + 6;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        let key = "\"heartbeat_age_seconds\": ";
        let mut masked = String::new();
        let mut rest = out.as_str();
        while let Some(at) = rest.find(key) {
            masked.push_str(&rest[..at + key.len()]);
            let tail = &rest[at + key.len()..];
            let end = tail.find(|c: char| !c.is_ascii_digit()).unwrap_or(tail.len());
            masked.push_str("<age>");
            rest = &tail[end..];
        }
        masked.push_str(rest);
        masked
    }

    /// The id a reply's JSON names under `key` (`id`, or `task.id`).
    fn id_of(out: &Output) -> String {
        let doc = crate::fs::layout::parse(&out.stdout).unwrap_or(Json::Null);
        doc["id"].as_str().map(str::to_string).unwrap_or_default()
    }

    /// A scenario of every verb, with its errors, as a list of (machine, argv); `$T` and `$M` are the task and
    /// message the scenario created.
    const SCENARIO: &[(&str, &[&str])] = &[
        ("m1", &["protocol"]),
        (
            "m1",
            &[
                "register",
                "--agent",
                "a1",
                "--tool",
                "claude",
                "--project",
                "demo",
                "--thread",
                "t1",
            ],
        ),
        ("m1", &["register", "--agent", "a1", "--tool", "claude"]),
        (
            "m2",
            &["register", "--agent", "b2", "--tool", "codex", "--capability", "rust"],
        ),
        ("m1", &["agents"]),
        (
            "m1",
            &[
                "task-create",
                "--agent",
                "a1",
                "--title",
                "T",
                "--description",
                "D",
                "--project",
                "demo",
                "--authorization",
                "owner",
            ],
        ),
        ("m1", &["tasks"]),
        ("m2", &["claim", "--agent", "b2", "--task", "$T"]),
        ("m1", &["claim", "--agent", "a1", "--task", "$T"]),
        ("m2", &["heartbeat", "--agent", "b2", "--status", "working"]),
        (
            "m2",
            &[
                "task-update",
                "--agent",
                "b2",
                "--task",
                "$T",
                "--status",
                "blocked",
                "--text",
                "waiting",
            ],
        ),
        ("m1", &["complete", "--agent", "a1", "--task", "$T", "--text", "x"]),
        (
            "m1",
            &[
                "send", "--agent", "a1", "--to", "b2", "--topic", "general", "--text", "hi",
            ],
        ),
        ("m1", &["send", "--agent", "a1", "--to", "zz", "--text", "x"]),
        ("m2", &["inbox", "--agent", "b2"]),
        ("m1", &["ack", "--agent", "a1", "--message", "$M"]),
        ("m2", &["ack", "--agent", "b2", "--message", "$M"]),
        ("m2", &["inbox", "--agent", "b2"]),
        ("m2", &["inbox", "--agent", "b2", "--all", "--limit", "1"]),
        ("m1", &["resource-acquire", "--agent", "a1", "--resource", "demo:main"]),
        ("m2", &["resource-acquire", "--agent", "b2", "--resource", "demo:main"]),
        ("m2", &["resource-release", "--agent", "b2", "--resource", "demo:main"]),
        ("m1", &["resource-release", "--agent", "a1", "--resource", "demo:main"]),
        ("m2", &["release", "--agent", "b2", "--task", "$T", "--text", "handoff"]),
        ("m1", &["claim", "--agent", "a1", "--task", "$T"]),
        ("m1", &["complete", "--agent", "a1", "--task", "$T", "--text", "done"]),
        ("m1", &["task-show", "--task", "$T"]),
        ("m1", &["task-show", "--task", "task-missing"]),
        ("m2", &["heartbeat", "--agent", "a1", "--status", "idle"]),
        ("m1", &["heartbeat", "--agent", "zz"]),
        ("m1", &["tasks", "--status", "done"]),
    ];

    fn play(mut call: impl FnMut(&str, &[String]) -> Output) -> Vec<String> {
        let (mut task, mut message) = (String::new(), String::new());
        let mut ids = Vec::new();
        let mut out = Vec::new();
        for (machine, args) in SCENARIO {
            let argv: Vec<String> = args
                .iter()
                .map(|a| match *a {
                    "$T" => task.clone(),
                    "$M" => message.clone(),
                    other => other.to_string(),
                })
                .collect();
            let o = call(machine, &argv);
            match argv[0].as_str() {
                "task-create" => task = id_of(&o),
                "send" if o.code == 0 => message = id_of(&o),
                _ => {}
            }
            out.push(format!(
                "{} {}\n=> {}\n{}{}",
                machine,
                mask(&argv.join(" "), &mut ids),
                o.code,
                mask(&o.stdout, &mut ids),
                mask(&o.stderr, &mut ids)
            ));
        }
        out
    }

    #[test]
    fn every_verb_answers_as_the_file_backend_does_and_the_mirror_reads_back_the_same() {
        let tmp = tempfile::tempdir().unwrap();
        let file_root = tmp.path().join("file").join("hub");
        tree(&file_root);
        let config = HubConfig {
            channel_id: Some(CHANNEL.into()),
            ..HubConfig::default()
        };
        // The same root text for both, so paths in errors are the same.
        let root_text = file_root.to_string_lossy().into_owned();
        let by_file = play(|machine, argv| run(&config, Some(&root_text), Some(machine), argv));

        let mut state = HubState::default();
        let mut source = SystemSource;
        let by_controller = play(|machine, argv| {
            let call = CallContext {
                machine: machine.into(),
                root: root_text.clone(),
                host: crate::fs::registry::hostname(),
                agents_md: Some("# Example hub protocol\n".into()),
                machines: crate::fs::layout::parse("{\"m1\": {\"hostname\": \"host-m1\"}}").ok(),
            };
            let served = serve(&state, call, argv, &mut source);
            for c in &served.changes {
                state.apply(c);
            }
            state.sort();
            Output {
                code: served.answer.code,
                stdout: served.answer.stdout,
                stderr: served.answer.stderr,
            }
        });
        for (f, c) in by_file.iter().zip(&by_controller) {
            assert_eq!(f, c);
        }
        assert_eq!(by_file.len(), by_controller.len());

        // The controller's records mirrored into a fresh tree read back as the file backend's own tree.
        let mirror_root = tmp.path().join("mirror").join("hub");
        std::fs::create_dir_all(&mirror_root).unwrap();
        std::fs::write(
            mirror_root.join("channel.json"),
            format!("{{\"channel_id\": \"{CHANNEL}\"}}\n"),
        )
        .unwrap();
        crate::mirror::mirror(&mirror_root, CHANNEL, &state, 1, &tmp.path().join("state")).unwrap();
        let mirror_text = mirror_root.to_string_lossy().into_owned();
        let task_of = |root: &str| {
            let out = run(&config, Some(root), Some("m1"), &["tasks".to_string()]);
            let Json::Arr(tasks) = crate::fs::layout::parse(&out.stdout).unwrap() else {
                panic!("{out:?}");
            };
            tasks[0]["id"].as_str().unwrap().to_string()
        };
        let reads = |task: String| -> Vec<Vec<String>> {
            vec![
                vec!["agents".into()],
                vec!["tasks".into()],
                vec!["task-show".into(), "--task".into(), task],
                vec!["inbox".into(), "--agent".into(), "b2".into(), "--all".into()],
            ]
        };
        let pairs = reads(task_of(&root_text)).into_iter().zip(reads(task_of(&mirror_text)));
        for (on_file_argv, on_mirror_argv) in pairs {
            let on_file = run(&config, Some(&root_text), Some("m2"), &on_file_argv);
            let on_mirror = run(&config, Some(&mirror_text), Some("m2"), &on_mirror_argv);
            assert_eq!(on_file.code, 0, "{on_file:?}");
            let (mut a, mut b) = (Vec::new(), Vec::new());
            assert_eq!(
                mask(&on_file.stdout, &mut a),
                mask(&on_mirror.stdout, &mut b),
                "{on_file_argv:?}"
            );
        }
    }

    #[test]
    fn a_call_the_controller_cannot_parse_changes_nothing() {
        let mut source = SystemSource;
        let call = CallContext {
            machine: "m1".into(),
            root: "/hub".into(),
            ..CallContext::default()
        };
        let served = serve(&HubState::default(), call.clone(), &["nope".to_string()], &mut source);
        assert_eq!(served.answer.code, 2);
        assert!(served.changes.is_empty());
        let bad_machine = CallContext {
            machine: "../m1".into(),
            ..call.clone()
        };
        let served = serve(&HubState::default(), bad_machine, &["agents".to_string()], &mut source);
        assert_eq!(served.answer.code, 2);
        // An unregistered caller changes nothing; a protocol without the share's file fails as a missing file.
        let served = serve(
            &HubState::default(),
            call.clone(),
            &["protocol".to_string()],
            &mut source,
        );
        assert_eq!(served.answer.code, 2);
        assert!(served.answer.stderr.contains("/hub/AGENTS.md"), "{:?}", served.answer);
        let held = lease_holds(&call, "demo:main", "resource-acquire", "kordlet", false);
        assert_eq!(held.code, 2);
        assert!(held.stderr.contains("\"holder\": \"kordlet\""), "{held:?}");
        assert!(held.stderr.contains(&resource_dir("demo:main")));
        // A call that never ran may fall back; one whose answer was lost may not.
        use kordlet_net::NetError;
        assert!(matches!(
            classify_net_error(&NetError::Connect),
            RemoteError::NothingSent(_)
        ));
        for lost in [NetError::Timeout, NetError::Transport, NetError::Decode] {
            assert!(matches!(classify_net_error(&lost), RemoteError::Unknown(_)), "{lost:?}");
        }
        assert!(matches!(classify_status(404), RemoteError::NothingSent(_)));
        assert!(matches!(classify_status(401), RemoteError::NothingSent(_)));
        assert!(matches!(classify_status(500), RemoteError::Unknown(_)));
    }
}
