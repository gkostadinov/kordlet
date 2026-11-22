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
//! * new events of known tasks, and newer heartbeats of a claim the controller holds;
//! * releases made on the share: a claim or lock folder the mirror's (created or adopted) that is gone.
//!
//! Each is offered until the controller holds it. Exclusive state made behind the controller's back is never
//! imported, because it could give one task two owners: a new task that is active or blocked, a claim or a state
//! change on a known task, a resource lock the controller does not hold. Those are conflicts, reported for the owner.
//! A listing that fails fails the scan (a partial one would look clean); a record that cannot be read is listed.
//!
//! **A share that is down is not a release (stage H5).** A folder's absence is taken for a release only when, after
//! the scan, the channel marker still holds the configured id and what held the folder is still there
//! (`resources/`, the task's folder with its `task.json`). Otherwise the scan fails and nothing is released, so a
//! share unmounted during a scan, or a tree missing `resources/`, never releases the locks and claims the
//! controller holds. The same holds for an adoption.
//!
//! **Cutover adoption.** Until the controller serves its first exclusive verb, [`adopt`] takes the share's exclusive
//! state as it is instead: every task with its state and claim (a finished task keeps its claim folder and holds
//! nothing), every resource lock with its holder and time, stale ones too, and a lock whose folder left the share is
//! released in the records. What it read becomes the mirror's ([`Adoption::owned`]) once the records hold it, so
//! later changes of the records are mirrored over it. A claim or lock record that cannot be read is not adopted and
//! stays a conflict; a task with such a claim is not adopted at all. Adoption writes nothing to the tree. Every
//! entry of `resources/` that is neither adopted nor held is listed with the reason ([`Adoption::locks_left`]).
//!
//! **Cost.** The `_cached` forms read through a [`FileCache`], so a pass reads only the files that changed since the
//! last one. The final adoption in a verb's path uses [`Scope::Exclusive`]: the locks, the state and claim of each
//! task the records hold, the tasks they do not hold yet, and the caller's registration, nothing else.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use kordlet_types::api::hub::{
    HubAckRecord, HubClaim, HubMessageRecord, HubRecordChange, HubRegistration, HubResourceLock, HubState,
    HubTaskEvent, HubTaskRecord,
};

use crate::fs::layout::{HubError, Json, identifier, read_json, resource_dir, stem};
use crate::mirror::{Adopted, FileCache, Written, claim_stable, state_json};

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
    /// Locks the controller holds whose folder, the mirror's, is gone from the share: released there.
    pub released_locks: Vec<String>,
    /// Tasks whose claim folder, the mirror's, is gone from the share: released there, taken in with the share's
    /// state (or the record's, without its claim, when the state cannot be read).
    pub released_tasks: Vec<HubTaskRecord>,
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
            && self.released_locks.is_empty()
            && self.released_tasks.is_empty()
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
fn parse_task(dir: &Path, unreadable: &mut Vec<String>, root: &Path, cache: &mut FileCache) -> Option<HubTaskRecord> {
    let (_, def) = cache.doc(&dir.join("task.json"))?;
    let (_, state) = cache.doc(&dir.join("state.json"))?;
    let name = dir.file_name()?.to_string_lossy().into_owned();
    let mut events = Vec::new();
    for e in json_files(&dir.join("events")).ok()? {
        match cache.doc(&e).and_then(|(_, d)| parse_event(&d, &stem(&e))) {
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

fn check_channel(root: &Path, channel_id: &str) -> Result<(), HubError> {
    let marker = root.join("channel.json");
    if !(marker.is_file() && read_json(&marker)?["channel_id"].is(channel_id)) {
        return Err(HubError::value(crate::backend::NOT_THE_CHANNEL));
    }
    Ok(())
}

/// Before a folder's absence is taken for a release made on the share: the share is still the channel, and what
/// held the folder is still there (`resources/`, and each released task's folder with its `task.json`). A share that
/// went away during the scan, or a tree missing the folder that held them, is the share being unavailable: nothing
/// is released.
fn still_there(root: &Path, channel_id: &str, locks: &[String], tasks: &[HubTaskRecord]) -> Result<(), HubError> {
    check_channel(root, channel_id)?;
    let gone = (!locks.is_empty() && !root.join("resources").is_dir())
        || tasks
            .iter()
            .any(|t| !root.join("tasks").join(&t.id).join("task.json").is_file());
    if gone {
        return Err(HubError::value(crate::backend::NOT_THE_CHANNEL));
    }
    Ok(())
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Scans the tree for legacy writes `known` does not hold, skipping what the mirror wrote. Writes nothing.
pub fn scan(root: &Path, channel_id: &str, known: &HubState, written: &Written) -> Result<Imports, HubError> {
    scan_cached(root, channel_id, known, written, &mut FileCache::default())
}

/// [`scan`], reading only the files that changed since `cache` last read them.
pub fn scan_cached(
    root: &Path,
    channel_id: &str,
    known: &HubState,
    written: &Written,
    cache: &mut FileCache,
) -> Result<Imports, HubError> {
    check_channel(root, channel_id)?;
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned();
    let mut out = Imports::default();
    let registrations: HashMap<&str, &HubRegistration> =
        known.registrations.iter().map(|r| (r.id.as_str(), r)).collect();
    for p in json_files(&root.join("registry"))? {
        if written.is_ours_cached(root, &rel(&p), cache) {
            continue;
        }
        let Some(r) = cache.doc(&p).and_then(|(_, d)| parse_registration(&d, &stem(&p))) else {
            out.unreadable.push(rel(&p));
            continue;
        };
        match registrations.get(r.id.as_str()) {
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
        if messages.contains(stem(&p).as_str()) || written.is_ours_cached(root, &rel(&p), cache) {
            continue;
        }
        match cache.doc(&p).and_then(|(_, d)| parse_message(&d, &stem(&p))) {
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
        let agent = name_of(&agent_dir);
        if identifier(&agent).is_err() || !agent_dir.is_dir() {
            continue;
        }
        for p in json_files(&agent_dir)? {
            let message = stem(&p);
            if acks.contains(&(agent.as_str(), message.as_str()))
                || identifier(&message).is_err()
                || written.is_ours_cached(root, &rel(&p), cache)
            {
                continue;
            }
            match cache.doc(&p).and_then(|(_, d)| d["at"].as_str().map(str::to_string)) {
                Some(at) => out.acks.push(HubAckRecord {
                    agent: agent.clone(),
                    message,
                    at,
                }),
                None => out.unreadable.push(rel(&p)),
            }
        }
    }
    let tasks: HashMap<&str, &HubTaskRecord> = known.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    for dir in list(&root.join("tasks"))? {
        if !(dir.is_dir() && dir.join("task.json").is_file()) {
            continue;
        }
        let name = name_of(&dir);
        let claim_file = dir.join("claim/owner.json");
        match tasks.get(name.as_str()) {
            None => {
                let Some(t) = parse_task(&dir, &mut out.unreadable, root, cache) else {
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
                    if have.contains(stem(&e).as_str()) || written.is_ours_cached(root, &rel(&e), cache) {
                        continue;
                    }
                    match cache.doc(&e).and_then(|(_, d)| parse_event(&d, &stem(&e))) {
                        Some(ev) => out.task_events.push((name.clone(), ev)),
                        None => out.unreadable.push(rel(&e)),
                    }
                }
                let state_file = dir.join("state.json");
                if !written.is_ours_cached(root, &rel(&state_file), cache)
                    && let Some((_, state)) = cache.doc(&state_file)
                    && state != state_json(k)
                {
                    out.conflicts.push(format!("tasks/{name}/state.json"));
                }
                let claim_rel = format!("tasks/{name}/claim");
                if k.claim.is_some()
                    && written.made.contains(&claim_rel)
                    && !dir.join("claim").try_exists().map_err(|e| HubError::io(&e, &dir))?
                {
                    // The mirror's claim folder is gone: the claim was released on the share.
                    let mut t = (*k).clone();
                    t.claim = None;
                    if !written.is_ours_cached(root, &rel(&state_file), cache)
                        && let Some((_, state)) = cache.doc(&state_file)
                        && let Some(share) = task_record(&crate::mirror::task_json(k), &state, &name)
                    {
                        t.status = share.status;
                        t.owner = share.owner;
                        t.updated_at = share.updated_at;
                        t.note = share.note;
                    }
                    out.released_tasks.push(t);
                }
                if claim_file.is_file() && !written.is_ours_cached(root, &rel(&claim_file), cache) {
                    let on_share = cache.doc(&claim_file).map(|(_, d)| d);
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
    let mut folders: BTreeSet<String> = BTreeSet::new();
    for dir in list(&root.join("resources"))? {
        let sha = name_of(&dir);
        let owner = dir.join("owner.json");
        if owner.is_file() && !held.contains(&sha) && !written.is_ours_cached(root, &rel(&owner), cache) {
            out.conflicts.push(format!("resources/{sha}"));
        }
        folders.insert(sha);
    }
    // A lock folder that was the mirror's and is gone was released on the share.
    for l in &known.locks {
        let sha = resource_dir(&l.resource);
        if !folders.contains(&sha) && written.made.contains(&format!("resources/{sha}")) {
            out.released_locks.push(l.resource.clone());
        }
    }
    if !(out.released_locks.is_empty() && out.released_tasks.is_empty()) {
        still_there(root, channel_id, &out.released_locks, &out.released_tasks)?;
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

/// `resources/<sha>/owner.json`, when it names the resource of its folder; why not otherwise.
fn parse_lock(doc: &Json, folder: &str) -> Result<HubResourceLock, &'static str> {
    let l = (|| {
        Some(HubResourceLock {
            resource: text(&doc["resource"]).filter(|r| !r.is_empty())?,
            agent: text(&doc["agent"]).filter(|a| identifier(a).is_ok())?,
            machine: text(&doc["machine"]).unwrap_or_default(),
            at: text(&doc["at"])?,
            task: opt_text(&doc["task"]).unwrap_or(None),
        })
    })()
    .ok_or("owner.json lacks a resource, a valid agent or its time")?;
    if resource_dir(&l.resource) == folder {
        Ok(l)
    } else {
        Err("owner.json names a resource of another folder")
    }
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

/// How much of the share an adoption reads.
#[derive(Debug, Clone, PartialEq)]
pub enum Scope {
    /// Everything: the ordinary imports with the exclusive state (a sync pass).
    Full,
    /// Only what can hold exclusive state: every lock, the state and claim of each task the records hold, every task
    /// they do not hold yet, and the registrations of the named agents (the final adoption, in a verb's path).
    Exclusive { agents: Vec<String> },
}

/// What one adoption scan found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Adoption {
    /// The ordinary legacy imports, without what the adoption takes; its conflicts are what stays a conflict.
    pub imports: Imports,
    /// The adoption's own changes: tasks put as the share holds them, locks taken or released as the share holds
    /// them.
    pub changes: Vec<HubRecordChange>,
    /// Every entry of `resources/` neither adopted nor already held by the records: `(folder, why)`.
    pub locks_left: Vec<(String, String)>,
    /// Tasks whose folder holds a `.mutation` lock (a live client's, or a leftover); read only by a full scan.
    pub busy_tasks: Vec<String>,
    /// What a file-mode client may be writing right now, with its age in seconds: a `.mutation` lock on a task that
    /// is not finished, a claim folder without a readable record, a lock folder without `owner.json`. The window is
    /// not closed while one of them is young (the authority decides how young).
    pub in_flux: Vec<(String, u64)>,
    candidates: Vec<Candidate>,
}

fn task_fields(t: &HubTaskRecord) -> HubTaskRecord {
    HubTaskRecord {
        status: String::new(),
        owner: None,
        updated_at: String::new(),
        note: None,
        claim: None,
        events: Vec::new(),
        ..t.clone()
    }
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
        let registrations: HashMap<&str, &HubRegistration> =
            records.registrations.iter().map(|r| (r.id.as_str(), r)).collect();
        let tasks: HashMap<&str, &HubTaskRecord> = records.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
        let messages: HashMap<&str, &HubMessageRecord> = records.messages.iter().map(|m| (m.id.as_str(), m)).collect();
        let acks: HashMap<(&str, &str), &HubAckRecord> = records
            .acks
            .iter()
            .map(|a| ((a.agent.as_str(), a.message.as_str()), a))
            .collect();
        let locks: HashMap<&str, &HubResourceLock> = records.locks.iter().map(|l| (l.resource.as_str(), l)).collect();
        let mut out = Adopted::default();
        for c in &self.candidates {
            let mine = match &c.held {
                Held::Registration(r) => registrations.get(r.id.as_str()).is_some_and(|k| *k == r),
                Held::Message(m) => messages.get(m.id.as_str()).is_some_and(|k| *k == m),
                Held::Ack(a) => acks
                    .get(&(a.agent.as_str(), a.message.as_str()))
                    .is_some_and(|k| *k == a),
                Held::TaskDef(t) => tasks
                    .get(t.id.as_str())
                    .is_some_and(|k| task_fields(k) == task_fields(t)),
                Held::TaskState(t) => tasks.get(t.id.as_str()).is_some_and(|k| {
                    (&k.status, &k.owner, &k.updated_at, &k.note) == (&t.status, &t.owner, &t.updated_at, &t.note)
                }),
                Held::Event(id, e) => tasks.get(id.as_str()).is_some_and(|k| k.events.contains(e)),
                Held::Claim(id, cl, stable) => {
                    let held = tasks.get(id.as_str()).and_then(|k| k.claim.as_ref()).is_some_and(|k| {
                        (&k.agent, &k.machine, &k.claimed_at) == (&cl.agent, &cl.machine, &cl.claimed_at)
                    });
                    if held {
                        out.dirs.push(format!("tasks/{id}/claim"));
                        out.claims.push((c.path.clone(), stable.clone()));
                    }
                    held
                }
                Held::Lock(l) => {
                    let held = locks.get(l.resource.as_str()).is_some_and(|k| *k == l);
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
    let present: BTreeSet<&str> = state
        .registrations
        .iter()
        .filter(|r| {
            r.status != "offline"
                && crate::fs::layout::age_seconds(&crate::fs::layout::s(&r.heartbeat_at), now_us)
                    .is_ok_and(|age| age < crate::fs::registry::RECENT_S)
        })
        .map(|r| r.id.as_str())
        .collect();
    state
        .locks
        .iter()
        .filter(|l| {
            let old = kordlet_types::time::parse_rfc3339(&l.at)
                .is_none_or(|t| now_us - t.0 > crate::fs::locks::STALE_AFTER_S * 1_000_000);
            old || !present.contains(l.agent.as_str())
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
    adopt_cached(
        root,
        channel_id,
        known,
        written,
        &Scope::Full,
        &mut FileCache::default(),
    )
}

/// [`adopt`] over `scope`, reading only the files that changed since `cache` last read them.
pub fn adopt_cached(
    root: &Path,
    channel_id: &str,
    known: &HubState,
    written: &Written,
    scope: &Scope,
    cache: &mut FileCache,
) -> Result<Adoption, HubError> {
    let full = matches!(scope, Scope::Full);
    let mut imports = if full {
        scan_cached(root, channel_id, known, written, cache)?
    } else {
        check_channel(root, channel_id)?;
        Imports::default()
    };
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned();
    let mut out = Adoption::default();
    let mut adopted: BTreeSet<String> = BTreeSet::new();
    let registrations: HashMap<&str, &HubRegistration> =
        known.registrations.iter().map(|r| (r.id.as_str(), r)).collect();

    let mut registry_files = Vec::new();
    match scope {
        Scope::Full => registry_files = json_files(&root.join("registry"))?,
        Scope::Exclusive { agents } => {
            for agent in agents.iter().filter(|a| identifier(a).is_ok()) {
                let p = root.join("registry").join(format!("{agent}.json"));
                if let Some(r) = cache.doc(&p).and_then(|(_, d)| parse_registration(&d, agent)) {
                    match registrations.get(agent.as_str()) {
                        None => imports.registrations.push(r),
                        Some(k) if newer(&r.heartbeat_at, &k.heartbeat_at) => {
                            imports
                                .heartbeats
                                .push((r.id.clone(), r.heartbeat_at.clone(), r.status.clone()));
                        }
                        Some(_) => {}
                    }
                    registry_files.push(p);
                }
            }
        }
    }
    for p in registry_files {
        if written.is_ours_cached(root, &rel(&p), cache) {
            continue;
        }
        if let Some((hash, doc)) = cache.doc(&p)
            && let Some(r) = parse_registration(&doc, &stem(&p))
        {
            out.candidates.push(Candidate {
                path: rel(&p),
                hash,
                held: Held::Registration(r),
            });
        }
    }
    if full {
        for p in json_files(&root.join("messages"))? {
            if written.is_ours_cached(root, &rel(&p), cache) {
                continue;
            }
            if let Some((hash, doc)) = cache.doc(&p)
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
            let agent = name_of(&agent_dir);
            if identifier(&agent).is_err() || !agent_dir.is_dir() {
                continue;
            }
            for p in json_files(&agent_dir)? {
                if written.is_ours_cached(root, &rel(&p), cache) {
                    continue;
                }
                if let Some((hash, doc)) = cache.doc(&p)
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
    }

    let tasks: HashMap<&str, &HubTaskRecord> = known.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut adopted_tasks: BTreeSet<String> = BTreeSet::new();
    for dir in list(&root.join("tasks"))? {
        let name = name_of(&dir);
        let k = tasks.get(name.as_str()).copied();
        // A task the records hold changes only in its state and claim: the exclusive scope reads only those.
        let quick = !full && k.is_some();
        if quick && k.is_some_and(|k| matches!(k.status.as_str(), "done" | "cancelled")) {
            // A finished task no one can change: nothing exclusive to read again.
            continue;
        }
        if !quick && !(dir.is_dir() && dir.join("task.json").is_file()) {
            continue;
        }
        let mutation = age_of(&dir.join(".mutation"));
        if full && mutation.is_some() {
            out.busy_tasks.push(name.clone());
        }
        let (def_file, state_file) = (dir.join("task.json"), dir.join("state.json"));
        let Some((state_hash, state)) = cache.doc(&state_file) else {
            continue;
        };
        if let Some(age) = mutation
            && !matches!(text(&state["status"]).as_deref(), Some("done" | "cancelled"))
        {
            out.in_flux.push((format!("tasks/{name}/.mutation"), age));
        }
        let mut event_files = Vec::new();
        let (mut share, def_hash) = match (quick, k) {
            (true, Some(k)) => {
                let Some(t) = task_record(&crate::mirror::task_json(k), &state, &name) else {
                    continue;
                };
                (t, None)
            }
            _ => {
                let Some((def_hash, def)) = cache.doc(&def_file) else {
                    continue;
                };
                let Some(mut t) = task_record(&def, &state, &name) else {
                    continue;
                };
                for e in json_files(&dir.join("events"))? {
                    if let Some((hash, doc)) = cache.doc(&e)
                        && let Some(ev) = parse_event(&doc, &stem(&e))
                    {
                        t.events.push(ev.clone());
                        event_files.push((rel(&e), hash, ev));
                    }
                }
                (t, Some(def_hash))
            }
        };
        let claim_dir = dir.join("claim");
        let claim_file = claim_dir.join("owner.json");
        let claim = if claim_dir.try_exists().map_err(|e| HubError::io(&e, &claim_dir))? {
            match cache
                .doc(&claim_file)
                .and_then(|(h, d)| Some((h, parse_claim(&d)?, claim_stable(&d))))
            {
                Some(c) => Some(c),
                None => {
                    // A claim no one can read: the task is not adopted, the claim stays a conflict (and, while it is
                    // young, a claim being written).
                    push_once(&mut imports.conflicts, format!("tasks/{name}/claim"));
                    if let Some(age) = age_of(&claim_dir) {
                        out.in_flux.push((format!("tasks/{name}/claim"), age));
                    }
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
        let put = match k {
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
                    written.is_ours_cached(root, &rel(&claim_file), cache)
                } else {
                    !written.dirs.contains(&format!("tasks/{name}/claim"))
                };
                let def_is_ours = quick || written.is_ours_cached(root, &rel(&def_file), cache);
                exclusive(&share) != exclusive(k)
                    && !(def_is_ours && written.is_ours_cached(root, &rel(&state_file), cache) && claim_is_ours)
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
        if let Some(hash) = def_hash {
            out.candidates.push(Candidate {
                path: rel(&def_file),
                hash,
                held: Held::TaskDef(boxed.clone()),
            });
        }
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

    let held: HashMap<String, &HubResourceLock> = known.locks.iter().map(|l| (resource_dir(&l.resource), l)).collect();
    let mut folders: BTreeSet<String> = BTreeSet::new();
    for dir in list(&root.join("resources"))? {
        let folder = name_of(&dir);
        folders.insert(folder.clone());
        let owner = dir.join("owner.json");
        let left = |why: &str| (folder.clone(), why.to_string());
        if folder.starts_with('.') || !dir.is_dir() {
            out.locks_left.push(left("not a lock folder"));
            continue;
        }
        if !owner.is_file() {
            if let Some(age) = age_of(&dir) {
                out.in_flux.push((format!("resources/{folder}"), age));
            }
            if !held.contains_key(&folder) {
                out.locks_left
                    .push(left("no owner.json (an acquire or release that did not finish)"));
            }
            continue;
        }
        if written.is_ours_cached(root, &rel(&owner), cache) {
            continue;
        }
        let read = match cache.doc(&owner) {
            Some((hash, doc)) => parse_lock(&doc, &folder).map(|l| (hash, l)),
            None => Err("owner.json cannot be read"),
        };
        let (hash, l) = match read {
            Ok(r) => r,
            Err(why) => {
                // Not adopted; still a conflict.
                push_once(&mut imports.unreadable, rel(&owner));
                if !held.contains_key(&folder) {
                    out.locks_left.push(left(why));
                }
                continue;
            }
        };
        match held.get(&folder) {
            Some(k) if **k == l => {}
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
    // A lock the records hold whose folder left the share was released there (while the share is still there).
    let left: Vec<String> = known
        .locks
        .iter()
        .filter(|k| !folders.contains(&resource_dir(&k.resource)))
        .map(|k| k.resource.clone())
        .collect();
    if !left.is_empty() {
        still_there(root, channel_id, &left, &[])?;
    }
    for resource in left {
        out.changes.push(HubRecordChange::Unlock { resource });
    }
    imports.conflicts.retain(|c| !adopted.contains(c));
    // The adoption takes releases on the share in itself.
    imports.released_locks.clear();
    imports.released_tasks.clear();
    out.imports = imports;
    Ok(out)
}

/// How long ago a file or folder was last modified, in seconds; `None` when it does not exist.
fn age_of(path: &Path) -> Option<u64> {
    let modified = std::fs::symlink_metadata(path).ok()?.modified().ok()?;
    Some(
        std::time::SystemTime::now()
            .duration_since(modified)
            .map_or(0, |d| d.as_secs()),
    )
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
