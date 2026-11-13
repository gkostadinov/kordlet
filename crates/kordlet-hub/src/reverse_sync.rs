//! Reverse sync: legacy writes found on the share (`ARCHITECTURE.md` 9.6 stages H4 and H5, `BUILD_PLAN` P9-03). A
//! frozen safety surface.
//!
//! After the controller became the authority, a session on a machine that still runs the legacy code, or the
//! degraded mode's fallback while the controller is down, can write hub-v1 files the controller does not know.
//! [`scan`] reads the tree (writing nothing) and answers what to import: new registrations and newer heartbeats of
//! known ones, new messages, new acknowledgements and new tasks with their events. Each is offered once: once the
//! controller holds it, the next scan no longer offers it. Exclusive state made behind the controller's back (a
//! claim or a resource lock the controller's records do not hold) is never imported: it is a conflict, reported for
//! the owner, because importing it could give one task two owners.

use std::collections::BTreeSet;
use std::path::Path;

use kordlet_types::api::hub::{
    HubAckRecord, HubClaim, HubMessageRecord, HubRegistration, HubState, HubTaskEvent, HubTaskRecord,
};

use crate::fs::layout::{HubError, Json, glob_json, read_json, resource_dir, stem};

/// What a scan found to import.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Imports {
    pub registrations: Vec<HubRegistration>,
    /// Known registrations with a newer heartbeat on the share: `(agent, heartbeat_at, status)`.
    pub heartbeats: Vec<(String, String, String)>,
    pub messages: Vec<HubMessageRecord>,
    pub acks: Vec<HubAckRecord>,
    pub tasks: Vec<HubTaskRecord>,
    /// Exclusive state on the share that the records do not hold (relative paths): never imported.
    pub conflicts: Vec<String>,
}

impl Imports {
    /// Whether there is nothing to import.
    pub fn is_empty(&self) -> bool {
        self.registrations.is_empty()
            && self.heartbeats.is_empty()
            && self.messages.is_empty()
            && self.acks.is_empty()
            && self.tasks.is_empty()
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
    (r.id == file_stem && crate::fs::layout::identifier(&r.id).is_ok()).then_some(r)
}

/// A message file, when it is a complete hub-v1 message named by its file.
pub fn parse_message(doc: &Json, file_stem: &str) -> Option<HubMessageRecord> {
    let m = HubMessageRecord {
        id: text(&doc["id"])?,
        at: text(&doc["at"])?,
        sender: text(&doc["sender"])?,
        machine: text(&doc["machine"]).unwrap_or_default(),
        recipient: text(&doc["recipient"])?,
        topic: text(&doc["topic"])?,
        task: opt_text(&doc["task"]).unwrap_or(None),
        text: text(&doc["text"])?,
    };
    (m.id == file_stem).then_some(m)
}

/// A task folder, when its definition and state are complete.
pub fn parse_task(dir: &Path) -> Option<HubTaskRecord> {
    let def = read_json(&dir.join("task.json")).ok()?;
    let state = read_json(&dir.join("state.json")).ok()?;
    let name = dir.file_name()?.to_string_lossy().into_owned();
    let claim = read_json(&dir.join("claim/owner.json")).ok().and_then(|c| {
        Some(HubClaim {
            agent: text(&c["agent"])?,
            machine: text(&c["machine"]).unwrap_or_default(),
            claimed_at: text(&c["claimed_at"]).unwrap_or_default(),
            heartbeat_at: text(&c["heartbeat_at"]).unwrap_or_default(),
        })
    });
    let mut events = Vec::new();
    for e in glob_json(&dir.join("events")) {
        let doc = read_json(&e).ok()?;
        events.push(HubTaskEvent {
            id: text(&doc["id"])?,
            at: text(&doc["at"])?,
            agent: text(&doc["agent"])?,
            machine: text(&doc["machine"]).unwrap_or_default(),
            kind: text(&doc["kind"])?,
            text: text(&doc["text"]).unwrap_or_default(),
        });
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
        claim,
        events,
    };
    (t.id == name).then_some(t)
}

/// Scans the tree for legacy writes `known` does not hold. Writes nothing.
pub fn scan(root: &Path, channel_id: &str, known: &HubState) -> Result<Imports, HubError> {
    let marker = root.join("channel.json");
    if !(marker.is_file() && read_json(&marker)?["channel_id"].is(channel_id)) {
        return Err(HubError::value(crate::backend::NOT_THE_CHANNEL));
    }
    let mut out = Imports::default();
    for p in glob_json(&root.join("registry")) {
        let Some(r) = read_json(&p).ok().and_then(|d| parse_registration(&d, &stem(&p))) else {
            continue;
        };
        match known.registrations.iter().find(|k| k.id == r.id) {
            None => out.registrations.push(r),
            Some(k) => {
                let newer = match (
                    kordlet_types::time::parse_rfc3339(&r.heartbeat_at),
                    kordlet_types::time::parse_rfc3339(&k.heartbeat_at),
                ) {
                    (Some(a), Some(b)) => a.0 > b.0,
                    _ => false,
                };
                if newer {
                    out.heartbeats
                        .push((r.id.clone(), r.heartbeat_at.clone(), r.status.clone()));
                }
            }
        }
    }
    let messages: BTreeSet<&str> = known.messages.iter().map(|m| m.id.as_str()).collect();
    for p in glob_json(&root.join("messages")) {
        if messages.contains(stem(&p).as_str()) {
            continue;
        }
        if let Some(m) = read_json(&p).ok().and_then(|d| parse_message(&d, &stem(&p))) {
            out.messages.push(m);
        }
    }
    let acks: BTreeSet<(&str, &str)> = known
        .acks
        .iter()
        .map(|a| (a.agent.as_str(), a.message.as_str()))
        .collect();
    let mut agents: Vec<_> = std::fs::read_dir(root.join("acks"))
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    agents.sort_by_key(std::fs::DirEntry::file_name);
    for agent in agents {
        let name = agent.file_name().to_string_lossy().into_owned();
        if crate::fs::layout::identifier(&name).is_err() {
            continue;
        }
        for p in glob_json(&agent.path()) {
            let message = stem(&p);
            if acks.contains(&(name.as_str(), message.as_str())) {
                continue;
            }
            if let Some(at) = read_json(&p).ok().and_then(|d| d["at"].as_str().map(str::to_string)) {
                out.acks.push(HubAckRecord {
                    agent: name.clone(),
                    message,
                    at,
                });
            }
        }
    }
    let mut dirs: Vec<_> = std::fs::read_dir(root.join("tasks"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("task.json").is_file())
        .collect();
    dirs.sort();
    for dir in dirs {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match known.tasks.iter().find(|t| t.id == name) {
            None => {
                if let Some(t) = parse_task(&dir) {
                    out.tasks.push(t);
                }
            }
            Some(k) => {
                // A claim on the share that the records do not hold: exclusive state made behind the controller.
                let on_share = read_json(&dir.join("claim/owner.json"))
                    .ok()
                    .and_then(|c| text(&c["agent"]));
                if on_share.is_some() && on_share.as_deref() != k.claim.as_ref().map(|c| c.agent.as_str()) {
                    out.conflicts.push(format!("tasks/{name}/claim"));
                }
            }
        }
    }
    let held: BTreeSet<String> = known.locks.iter().map(|l| resource_dir(&l.resource)).collect();
    let mut locks: Vec<_> = std::fs::read_dir(root.join("resources"))
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    locks.sort_by_key(std::fs::DirEntry::file_name);
    for l in locks {
        let sha = l.file_name().to_string_lossy().into_owned();
        if l.path().join("owner.json").is_file() && !held.contains(&sha) {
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
