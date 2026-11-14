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

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kordlet_types::api::hub::{HubAckRecord, HubMessageRecord, HubRegistration, HubState, HubTaskEvent, HubTaskRecord};

use crate::fs::layout::{HubError, Json, identifier, read_json, resource_dir, stem};
use crate::mirror::{Written, state_json};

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
        events,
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

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
