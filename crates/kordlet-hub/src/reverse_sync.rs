//! Reverse sync: legacy writes found on the share (`ARCHITECTURE.md` 9.6 stages H4 and H5, `BUILD_PLAN` P9-03). A
//! frozen safety surface.
//!
//! After the controller became the authority, a session on a machine that still runs the legacy code, or the
//! degraded mode's fallback while the controller is down, can write hub-v1 files the controller does not know.
//! [`scan`] reads the tree (writing nothing) and answers what to import, skipping every file that still holds the
//! bytes the mirror wrote (so the mirror's own output is never taken for a legacy write, also while `known` lags
//! behind the mirror):
//!
//! * new registrations, and newer heartbeats of known ones;
//! * new messages and acknowledgements;
//! * new tasks that are queued or finished, without any claim (a finished hub-v1 task keeps its claim folder);
//! * new events of known tasks, and newer heartbeats of a claim the controller holds.
//!
//! Each is offered until the controller holds it. Exclusive state made behind the controller's back is never
//! imported, because it could give one task two owners: a new task that is active or blocked, a claim or a state
//! change on a known task, a resource lock the controller does not hold. Those are conflicts, reported for the owner.
//! A listing that fails fails the scan (a partial one would look clean); a record that cannot be read is listed.
//!
//! **Cutover adoption.** Until the controller serves its first exclusive verb, [`adopt`] takes the share's exclusive
//! state as it is instead: every task with its state and claim (a finished task keeps its claim folder and holds
//! nothing), every resource lock with its holder and time, stale ones too, and a lock whose folder left the share is
//! released in the records. What it read becomes the mirror's ([`Adoption::owned`]) once the records hold it, so
//! later changes of the records are mirrored over it. A claim or lock record that cannot be read is not adopted and
//! stays a conflict; a task with such a claim is not adopted at all. Adoption writes nothing to the tree.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kordlet_types::api::hub::{
    HubAckRecord, HubClaim, HubMessageRecord, HubRecordChange, HubRegistration, HubResourceLock, HubState,
    HubTaskEvent, HubTaskRecord,
};

use crate::fs::layout::{HubError, Json, identifier, read_json, resource_dir, stem};
use crate::mirror::{Adopted, Written, claim_stable, sha, state_json};

/// What a scan found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Imports {
    pub registrations: Vec<HubRegistration>,
    /// Known registrations with a newer heartbeat on the share: `(agent, heartbeat_at, status)`.
    pub heartbeats: Vec<(String, String, String)>,
    pub messages: Vec<HubMessageRecord>,
    pub acks: Vec<HubAckRecord>,
    pub tasks: Vec<HubTaskRecord>,
    /// New events of known tasks: `(task, event)`.
    pub task_events: Vec<(String, HubTaskEvent)>,
    /// Newer heartbeats of claims the controller holds: `(task, heartbeat_at)`.
    pub claim_heartbeats: Vec<(String, String)>,
    /// Exclusive state on the share that the controller does not hold (relative paths): never imported.
    pub conflicts: Vec<String>,
    /// Records that could not be read (relative paths), left as they are.
    pub unreadable: Vec<String>,
}

impl Imports {
    /// Whether there is nothing to import.
    pub fn is_empty(&self) -> bool {
        self.registrations.is_empty()
            && self.heartbeats.is_empty()
            && self.messages.is_empty()
            && self.acks.is_empty()
            && self.tasks.is_empty()
            && self.task_events.is_empty()
            && self.claim_heartbeats.is_empty()
    }
}

fn text(v: &Json) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn texts(v: &Json) -> Option<Vec<String>> {
    match v {
        Json::Arr(a) => a.iter().map(text).collect(),
        _ => None,
    }
}

fn opt_text(v: &Json) -> Option<Option<String>> {
    match v {
        Json::Null => Some(None),
        Json::Str(s) => Some(Some(s.clone())),
        _ => None,
    }
}

fn newer(a: &str, b: &str) -> bool {
    match (
        kordlet_types::time::parse_rfc3339(a),
        kordlet_types::time::parse_rfc3339(b),
    ) {
        (Some(x), Some(y)) => x.0 > y.0,
        _ => false,
    }
}

/// The entries of a folder, sorted; a folder that does not exist is empty, any other error fails the scan.
fn list(dir: &Path) -> Result<Vec<PathBuf>, HubError> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(HubError::io(&e, dir)),
    };
    let mut out = Vec::new();
    for e in rd {
        out.push(e.map_err(|e| HubError::io(&e, dir))?.path());
    }
    out.sort();
    Ok(out)
}

fn json_files(dir: &Path) -> Result<Vec<PathBuf>, HubError> {
    Ok(list(dir)?
        .into_iter()
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .is_some_and(|n| n.ends_with(".json") && !n.starts_with('.'))
        })
        .collect())
}

/// A registration file, when it is a complete hub-v1 registration named by its file.
pub fn parse_registration(doc: &Json, file_stem: &str) -> Option<HubRegistration> {
    let r = HubRegistration {
        id: text(&doc["id"])?,
        machine: text(&doc["machine"])?,
        host: text(&doc["host"]).unwrap_or_default(),
        channel_writer_host: text(&doc["channel_writer_host"]).unwrap_or_default(),
        tool: text(&doc["tool"]).unwrap_or_default(),
        project: text(&doc["project"]).unwrap_or_default(),
        thread: text(&doc["thread"]).unwrap_or_default(),
        capabilities: texts(&doc["capabilities"]).unwrap_or_default(),
        started_at: text(&doc["started_at"])?,
        heartbeat_at: text(&doc["heartbeat_at"])?,
        status: text(&doc["status"])?,
    };
    (r.id == file_stem && identifier(&r.id).is_ok()).then_some(r)
}

/// A message file, when it is a complete hub-v1 message named by its file (the fields the reference requires).
pub fn parse_message(doc: &Json, file_stem: &str) -> Option<HubMessageRecord> {
    let m = HubMessageRecord {
        id: text(&doc["id"])?,
        at: text(&doc["at"]).unwrap_or_default(),
        sender: text(&doc["sender"])?,
        machine: text(&doc["machine"]).unwrap_or_default(),
        recipient: text(&doc["recipient"])?,
        topic: text(&doc["topic"])?,
        task: opt_text(&doc["task"]).unwrap_or(None),
        text: text(&doc["text"])?,
    };
    (m.id == file_stem && identifier(&m.id).is_ok()).then_some(m)
}

fn parse_event(doc: &Json, file_stem: &str) -> Option<HubTaskEvent> {
    let e = HubTaskEvent {
        id: text(&doc["id"])?,
        at: text(&doc["at"])?,
        agent: text(&doc["agent"])?,
        machine: text(&doc["machine"]).unwrap_or_default(),
        kind: text(&doc["kind"])?,
        text: text(&doc["text"]).unwrap_or_default(),
    };
    (e.id == file_stem && identifier(&e.id).is_ok()).then_some(e)
}

/// A task folder's definition and state (no claim: claims are never imported), with its readable events.
fn parse_task(dir: &Path, unreadable: &mut Vec<String>, root: &Path) -> Option<HubTaskRecord> {
    let def = read_json(&dir.join("task.json")).ok()?;
    let state = read_json(&dir.join("state.json")).ok()?;
    let name = dir.file_name()?.to_string_lossy().into_owned();
    let mut events = Vec::new();
    for e in json_files(&dir.join("events")).ok()? {
        match read_json(&e).ok().and_then(|d| parse_event(&d, &stem(&e))) {
            Some(ev) => events.push(ev),
            None => unreadable.push(e.strip_prefix(root).unwrap_or(&e).to_string_lossy().into_owned()),
        }
    }
    let mut t = task_record(&def, &state, &name)?;
    t.events = events;
    Some(t)
}

/// A task's definition and state documents as a record named by its folder (no claim, no events).
fn task_record(def: &Json, state: &Json, name: &str) -> Option<HubTaskRecord> {
    let t = HubTaskRecord {
        id: text(&def["id"])?,
        title: text(&def["title"])?,
        description: text(&def["description"]).unwrap_or_default(),
        project: text(&def["project"]).unwrap_or_default(),
        created_by: text(&def["created_by"])?,
        created_at: text(&def["created_at"])?,
        capabilities: texts(&def["capabilities"]).unwrap_or_default(),
        assigned_to: opt_text(&def["assigned_to"])?,
        authorization: text(&def["authorization"])?,
        status: text(&state["status"])?,
        owner: opt_text(&state["owner"])?,
        updated_at: text(&state["updated_at"])?,
        note: text(&state["note"]),
        claim: None,
        events: Vec::new(),
    };
    (t.id == name && identifier(&t.id).is_ok()).then_some(t)
}

/// Scans the tree for legacy writes `known` does not hold, skipping what the mirror wrote. Writes nothing.
pub fn scan(root: &Path, channel_id: &str, known: &HubState, written: &Written) -> Result<Imports, HubError> {
    let marker = root.join("channel.json");
    if !(marker.is_file() && read_json(&marker)?["channel_id"].is(channel_id)) {
        return Err(HubError::value(crate::backend::NOT_THE_CHANNEL));
    }
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned();
    let ours = |p: &Path| written.is_ours(root, &rel(p));
    let mut out = Imports::default();
    for p in json_files(&root.join("registry"))? {
        if ours(&p) {
            continue;
        }
        let Some(r) = read_json(&p).ok().and_then(|d| parse_registration(&d, &stem(&p))) else {
            out.unreadable.push(rel(&p));
            continue;
        };
        match known.registrations.iter().find(|k| k.id == r.id) {
            None => out.registrations.push(r),
            Some(k) if newer(&r.heartbeat_at, &k.heartbeat_at) => {
                out.heartbeats
                    .push((r.id.clone(), r.heartbeat_at.clone(), r.status.clone()));
            }
            Some(_) => {}
        }
    }
    let messages: BTreeSet<&str> = known.messages.iter().map(|m| m.id.as_str()).collect();
    for p in json_files(&root.join("messages"))? {
        if messages.contains(stem(&p).as_str()) || ours(&p) {
            continue;
        }
        match read_json(&p).ok().and_then(|d| parse_message(&d, &stem(&p))) {
            Some(m) => out.messages.push(m),
            None => out.unreadable.push(rel(&p)),
        }
    }
    let acks: BTreeSet<(&str, &str)> = known
        .acks
        .iter()
        .map(|a| (a.agent.as_str(), a.message.as_str()))
        .collect();
    for agent_dir in list(&root.join("acks"))? {
        let agent = agent_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if identifier(&agent).is_err() || !agent_dir.is_dir() {
            continue;
        }
        for p in json_files(&agent_dir)? {
            let message = stem(&p);
            if acks.contains(&(agent.as_str(), message.as_str())) || ours(&p) || identifier(&message).is_err() {
                continue;
            }
            match read_json(&p).ok().and_then(|d| d["at"].as_str().map(str::to_string)) {
                Some(at) => out.acks.push(HubAckRecord {
                    agent: agent.clone(),
                    message,
                    at,
                }),
                None => out.unreadable.push(rel(&p)),
            }
        }
    }
    for dir in list(&root.join("tasks"))? {
        if !(dir.is_dir() && dir.join("task.json").is_file()) {
            continue;
        }
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let claim_file = dir.join("claim/owner.json");
        match known.tasks.iter().find(|t| t.id == name) {
            None => {
                let Some(t) = parse_task(&dir, &mut out.unreadable, root) else {
                    out.unreadable.push(rel(&dir));
                    continue;
                };
                match t.status.as_str() {
                    "active" | "blocked" => out.conflicts.push(format!("tasks/{name}")),
                    _ => {
                        if t.status == "queued" && claim_file.is_file() {
                            // A queued task with a claim folder: what an interrupted release or claim left.
                            out.conflicts.push(format!("tasks/{name}/claim"));
                        }
                        out.tasks.push(t);
                    }
                }
            }
            Some(k) => {
                let have: BTreeSet<&str> = k.events.iter().map(|e| e.id.as_str()).collect();
                for e in json_files(&dir.join("events"))? {
                    if have.contains(stem(&e).as_str()) || ours(&e) {
                        continue;
                    }
                    match read_json(&e).ok().and_then(|d| parse_event(&d, &stem(&e))) {
                        Some(ev) => out.task_events.push((name.clone(), ev)),
                        None => out.unreadable.push(rel(&e)),
                    }
                }
                let state_file = dir.join("state.json");
                if !ours(&state_file)
                    && let Ok(state) = read_json(&state_file)
                    && state != state_json(k)
                {
                    out.conflicts.push(format!("tasks/{name}/state.json"));
                }
                if claim_file.is_file() && !ours(&claim_file) {
                    let on_share = read_json(&claim_file).ok();
                    let agent = on_share.as_ref().and_then(|c| text(&c["agent"]));
                    match (&k.claim, agent) {
                        (Some(held), Some(a)) if held.agent == a => {
                            if let Some(hb) = on_share.as_ref().and_then(|c| text(&c["heartbeat_at"]))
                                && newer(&hb, &held.heartbeat_at)
                            {
                                out.claim_heartbeats.push((name.clone(), hb));
                            }
                        }
                        // A finished hub-v1 task keeps its claim folder; it holds nothing.
                        (None, _) if matches!(k.status.as_str(), "done" | "cancelled") => {}
                        _ => out.conflicts.push(format!("tasks/{name}/claim")),
                    }
                }
            }
        }
    }
    let held: BTreeSet<String> = known.locks.iter().map(|l| resource_dir(&l.resource)).collect();
    for dir in list(&root.join("resources"))? {
        let sha = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let owner = dir.join("owner.json");
        if owner.is_file() && !held.contains(&sha) && !ours(&owner) {
            out.conflicts.push(format!("resources/{sha}"));
        }
    }
    Ok(out)
}

/// `claim/owner.json`: the claiming agent and when (a missing machine or heartbeat is read as empty or the claim's
/// time).
fn parse_claim(doc: &Json) -> Option<HubClaim> {
    let claimed_at = text(&doc["claimed_at"])?;
    Some(HubClaim {
        agent: text(&doc["agent"]).filter(|a| identifier(a).is_ok())?,
        machine: text(&doc["machine"]).unwrap_or_default(),
        heartbeat_at: text(&doc["heartbeat_at"]).unwrap_or_else(|| claimed_at.clone()),
        claimed_at,
    })
}

/// `resources/<sha>/owner.json`, when it names the resource of its folder.
fn parse_lock(doc: &Json, folder: &str) -> Option<HubResourceLock> {
    let l = HubResourceLock {
        resource: text(&doc["resource"]).filter(|r| !r.is_empty())?,
        agent: text(&doc["agent"]).filter(|a| identifier(a).is_ok())?,
        machine: text(&doc["machine"]).unwrap_or_default(),
        at: text(&doc["at"])?,
        task: opt_text(&doc["task"]).unwrap_or(None),
    };
    (resource_dir(&l.resource) == folder).then_some(l)
}

/// A file's bytes, hashed, and parsed; `None` when it cannot be read or is not JSON.
fn read_doc(path: &Path) -> Option<(String, Json)> {
    let bytes = std::fs::read(path).ok()?;
    let doc = crate::fs::layout::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
    Some((sha(&bytes), doc))
}

/// What one adopted file holds.
#[derive(Debug, Clone, PartialEq)]
enum Held {
    Registration(HubRegistration),
    Message(HubMessageRecord),
    Ack(HubAckRecord),
    TaskDef(Box<HubTaskRecord>),
    TaskState(Box<HubTaskRecord>),
    Event(String, HubTaskEvent),
    /// Task, claim, and the hash of the claim's stable fields.
    Claim(String, HubClaim, String),
    Lock(HubResourceLock),
}

/// A file the adoption read: its path relative to the root, the hash of its bytes, and what it holds.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    path: String,
    hash: String,
    held: Held,
}

/// What one adoption scan found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Adoption {
    /// The ordinary legacy imports, without what the adoption takes; its conflicts are what stays a conflict.
    pub imports: Imports,
    /// The adoption's own changes: tasks put as the share holds them, locks taken or released as the share holds
    /// them.
    pub changes: Vec<HubRecordChange>,
    candidates: Vec<Candidate>,
}

impl Adoption {
    /// Every change to journal, the ordinary imports first: what makes `known` hold the share as it is.
    pub fn all_changes(&self, known: &HubState) -> Vec<HubRecordChange> {
        let mut out = crate::controller_backend::imported_changes(known, &self.imports);
        out.extend(self.changes.iter().cloned());
        out
    }

    /// The files (and claim and lock folders) the mirror takes over: those that hold exactly what `records` holds.
    /// Called with the records as journaled, so nothing the records do not hold becomes the mirror's.
    pub fn owned(&self, records: &HubState) -> Adopted {
        let mut out = Adopted::default();
        let task = |id: &str| records.tasks.iter().find(|t| t.id == id);
        for c in &self.candidates {
            let mine = match &c.held {
                Held::Registration(r) => records.registrations.iter().any(|k| k == r),
                Held::Message(m) => records.messages.contains(m),
                Held::Ack(a) => records.acks.contains(a),
                Held::TaskDef(t) => task(&t.id).is_some_and(|k| {
                    HubTaskRecord {
                        status: String::new(),
                        owner: None,
                        updated_at: String::new(),
                        note: None,
                        claim: None,
                        events: Vec::new(),
                        ..k.clone()
                    } == HubTaskRecord {
                        status: String::new(),
                        owner: None,
                        updated_at: String::new(),
                        note: None,
                        claim: None,
                        events: Vec::new(),
                        ..t.as_ref().clone()
                    }
                }),
                Held::TaskState(t) => task(&t.id).is_some_and(|k| {
                    (&k.status, &k.owner, &k.updated_at, &k.note) == (&t.status, &t.owner, &t.updated_at, &t.note)
                }),
                Held::Event(id, e) => task(id).is_some_and(|k| k.events.contains(e)),
                Held::Claim(id, cl, stable) => {
                    let held = task(id).and_then(|k| k.claim.as_ref()).is_some_and(|k| {
                        (&k.agent, &k.machine, &k.claimed_at) == (&cl.agent, &cl.machine, &cl.claimed_at)
                    });
                    if held {
                        out.dirs.push(format!("tasks/{id}/claim"));
                        out.claims.push((c.path.clone(), stable.clone()));
                    }
                    held
                }
                Held::Lock(l) => {
                    let held = records.locks.contains(l);
                    if held {
                        out.dirs.push(format!("resources/{}", resource_dir(&l.resource)));
                    }
                    held
                }
            };
            if mine {
                out.files.push((c.path.clone(), c.hash.clone()));
            }
        }
        out
    }
}

/// How many locks of `state` the file backend calls stale at `now_us`: older than a day, or held by nobody present.
pub fn stale_locks(state: &HubState, now_us: i64) -> usize {
    let present = |agent: &str| {
        state.registrations.iter().any(|r| {
            r.id == agent
                && r.status != "offline"
                && crate::fs::layout::age_seconds(&crate::fs::layout::s(&r.heartbeat_at), now_us)
                    .is_ok_and(|age| age < crate::fs::registry::RECENT_S)
        })
    };
    state
        .locks
        .iter()
        .filter(|l| {
            let old = kordlet_types::time::parse_rfc3339(&l.at)
                .is_none_or(|t| now_us - t.0 > crate::fs::locks::STALE_AFTER_S * 1_000_000);
            old || !present(&l.agent)
        })
        .count()
}

fn push_once(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

/// The share's exclusive state taken as it is (the cutover's adoption window), with the ordinary legacy imports.
/// Reads the tree, writes nothing. A listing that fails fails the scan.
pub fn adopt(root: &Path, channel_id: &str, known: &HubState, written: &Written) -> Result<Adoption, HubError> {
    let mut imports = scan(root, channel_id, known, written)?;
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned();
    let ours = |p: &Path| written.is_ours(root, &rel(p));
    let mut out = Adoption::default();
    let mut adopted: BTreeSet<String> = BTreeSet::new();

    for p in json_files(&root.join("registry"))? {
        if ours(&p) {
            continue;
        }
        if let Some((hash, doc)) = read_doc(&p)
            && let Some(r) = parse_registration(&doc, &stem(&p))
        {
            out.candidates.push(Candidate {
                path: rel(&p),
                hash,
                held: Held::Registration(r),
            });
        }
    }
    for p in json_files(&root.join("messages"))? {
        if ours(&p) {
            continue;
        }
        if let Some((hash, doc)) = read_doc(&p)
            && let Some(m) = parse_message(&doc, &stem(&p))
        {
            out.candidates.push(Candidate {
                path: rel(&p),
                hash,
                held: Held::Message(m),
            });
        }
    }
    for agent_dir in list(&root.join("acks"))? {
        let agent = agent_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if identifier(&agent).is_err() || !agent_dir.is_dir() {
            continue;
        }
        for p in json_files(&agent_dir)? {
            if ours(&p) {
                continue;
            }
            if let Some((hash, doc)) = read_doc(&p)
                && let Some(at) = text(&doc["at"])
            {
                out.candidates.push(Candidate {
                    path: rel(&p),
                    hash,
                    held: Held::Ack(HubAckRecord {
                        agent: agent.clone(),
                        message: stem(&p),
                        at,
                    }),
                });
            }
        }
    }

    let mut adopted_tasks: BTreeSet<String> = BTreeSet::new();
    for dir in list(&root.join("tasks"))? {
        if !(dir.is_dir() && dir.join("task.json").is_file()) {
            continue;
        }
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (def_file, state_file) = (dir.join("task.json"), dir.join("state.json"));
        let (Some((def_hash, def)), Some((state_hash, state))) = (read_doc(&def_file), read_doc(&state_file)) else {
            continue;
        };
        let Some(mut share) = task_record(&def, &state, &name) else {
            continue;
        };
        let mut event_files = Vec::new();
        for e in json_files(&dir.join("events"))? {
            if let Some((hash, doc)) = read_doc(&e)
                && let Some(ev) = parse_event(&doc, &stem(&e))
            {
                share.events.push(ev.clone());
                event_files.push((rel(&e), hash, ev));
            }
        }
        let claim_dir = dir.join("claim");
        let claim_file = claim_dir.join("owner.json");
        let claim = if claim_dir.try_exists().map_err(|e| HubError::io(&e, &claim_dir))? {
            match read_doc(&claim_file).and_then(|(h, d)| Some((h, parse_claim(&d)?, claim_stable(&d)))) {
                Some(c) => Some(c),
                None => {
                    // A claim no one can read: the task is not adopted, the claim stays a conflict.
                    push_once(&mut imports.conflicts, format!("tasks/{name}/claim"));
                    continue;
                }
            }
        } else {
            None
        };
        // A finished hub-v1 task keeps its claim folder; it holds nothing.
        let finished = matches!(share.status.as_str(), "done" | "cancelled");
        share.claim = if finished {
            None
        } else {
            claim.as_ref().map(|c| c.1.clone())
        };
        let put = match known.tasks.iter().find(|t| t.id == name) {
            None => true,
            Some(k) => {
                for e in &k.events {
                    if !share.events.iter().any(|x| x.id == e.id) {
                        share.events.push(e.clone());
                    }
                }
                // The same claim keeps the newer heartbeat.
                if let (Some(c), Some(h)) = (share.claim.as_mut(), &k.claim)
                    && (&c.agent, &c.machine, &c.claimed_at) == (&h.agent, &h.machine, &h.claimed_at)
                    && newer(&h.heartbeat_at, &c.heartbeat_at)
                {
                    c.heartbeat_at = h.heartbeat_at.clone();
                }
                let exclusive = |t: &HubTaskRecord| HubTaskRecord {
                    events: Vec::new(),
                    claim: t.claim.as_ref().map(|c| HubClaim {
                        heartbeat_at: String::new(),
                        ..c.clone()
                    }),
                    ..t.clone()
                };
                // Different from the records and not the mirror's own (lagging) output: someone changed it.
                let claim_is_ours = if claim.is_some() {
                    ours(&claim_file)
                } else {
                    !written.dirs.contains(&format!("tasks/{name}/claim"))
                };
                exclusive(&share) != exclusive(k) && !(ours(&def_file) && ours(&state_file) && claim_is_ours)
            }
        };
        share.events.sort_by(|a, b| a.id.cmp(&b.id));
        if put {
            adopted_tasks.insert(name.clone());
            for c in ["", "/claim", "/state.json"] {
                adopted.insert(format!("tasks/{name}{c}"));
            }
            out.changes.push(HubRecordChange::Task(share.clone()));
        }
        let boxed = Box::new(share);
        out.candidates.push(Candidate {
            path: rel(&def_file),
            hash: def_hash,
            held: Held::TaskDef(boxed.clone()),
        });
        out.candidates.push(Candidate {
            path: rel(&state_file),
            hash: state_hash,
            held: Held::TaskState(boxed),
        });
        for (path, hash, ev) in event_files {
            out.candidates.push(Candidate {
                path,
                hash,
                held: Held::Event(name.clone(), ev),
            });
        }
        if let (false, Some((hash, c, stable))) = (finished, claim) {
            out.candidates.push(Candidate {
                path: rel(&claim_file),
                hash,
                held: Held::Claim(name.clone(), c, stable),
            });
        }
    }
    imports.tasks.retain(|t| !adopted_tasks.contains(&t.id));
    imports.task_events.retain(|(t, _)| !adopted_tasks.contains(t));
    imports.claim_heartbeats.retain(|(t, _)| !adopted_tasks.contains(t));

    let mut folders: BTreeSet<String> = BTreeSet::new();
    for dir in list(&root.join("resources"))? {
        let folder = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        folders.insert(folder.clone());
        let owner = dir.join("owner.json");
        if !owner.is_file() || ours(&owner) {
            continue;
        }
        let Some((hash, l)) = read_doc(&owner).and_then(|(h, d)| Some((h, parse_lock(&d, &folder)?))) else {
            // A lock no one can read: not adopted, still a conflict.
            push_once(&mut imports.unreadable, rel(&owner));
            continue;
        };
        match known.locks.iter().find(|k| k.resource == l.resource) {
            Some(k) if k == &l => {}
            Some(k) => {
                out.changes.push(HubRecordChange::Unlock {
                    resource: k.resource.clone(),
                });
                out.changes.push(HubRecordChange::Lock(l.clone()));
            }
            None => out.changes.push(HubRecordChange::Lock(l.clone())),
        }
        adopted.insert(format!("resources/{folder}"));
        out.candidates.push(Candidate {
            path: rel(&owner),
            hash,
            held: Held::Lock(l),
        });
    }
    // A lock the records hold whose folder left the share was released there.
    for k in &known.locks {
        if !folders.contains(&resource_dir(&k.resource)) {
            out.changes.push(HubRecordChange::Unlock {
                resource: k.resource.clone(),
            });
        }
    }
    imports.conflicts.retain(|c| !adopted.contains(c));
    out.imports = imports;
    Ok(out)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
