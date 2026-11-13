//! The write-behind mirror (`ARCHITECTURE.md` 9.6 stage H4, `BUILD_PLAN` P9-03). A frozen safety surface.
//!
//! Once the controller is the authority, the share stays a valid hub-v1 tree that every legacy reader understands:
//! [`mirror`] writes the controller's records ([`HubState`]) as the files hub-v1 itself writes, field for field and
//! in its order, with the same temp-file-and-rename publication. A file is rewritten only when its bytes differ. The
//! mirror never creates the channel marker: a tree without the configured `channel.json` is refused.
//!
//! What it removes, it removes only when it wrote it: a claim folder or a resource lock folder that the records no
//! longer hold is removed when the mirror's own state (outside the tree) says the mirror wrote it and its record is
//! still exactly what the mirror wrote. Anything else there, a legacy write behind the controller's back, is left in
//! place and reported as a conflict for reverse sync and the owner. The watermark (the journal position the tree
//! reflects) is kept in the same state file.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kordlet_types::api::hub::{
    HubAckRecord, HubClaim, HubMessageRecord, HubRegistration, HubResourceLock, HubState, HubTaskEvent, HubTaskRecord,
};

use crate::fs::layout::{HubError, Json, obj, opt, parse, read_json, resource_dir, s, strs, write_json};

/// What one mirror pass did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MirrorReport {
    pub written: usize,
    pub unchanged: usize,
    pub removed: usize,
    /// Paths (relative to the root) the mirror would have removed but did not write: left for the owner.
    pub conflicts: Vec<String>,
}

/// `registry/<id>.json` as hub-v1 writes it.
pub fn registration_json(r: &HubRegistration) -> Json {
    obj(vec![
        ("id", s(&r.id)),
        ("machine", s(&r.machine)),
        ("host", s(&r.host)),
        ("channel_writer_host", s(&r.channel_writer_host)),
        ("tool", s(&r.tool)),
        ("project", s(&r.project)),
        ("thread", s(&r.thread)),
        ("capabilities", strs(&r.capabilities)),
        ("started_at", s(&r.started_at)),
        ("heartbeat_at", s(&r.heartbeat_at)),
        ("status", s(&r.status)),
    ])
}

/// `task.json`.
pub fn task_json(t: &HubTaskRecord) -> Json {
    obj(vec![
        ("id", s(&t.id)),
        ("title", s(&t.title)),
        ("description", s(&t.description)),
        ("project", s(&t.project)),
        ("created_by", s(&t.created_by)),
        ("created_at", s(&t.created_at)),
        ("capabilities", strs(&t.capabilities)),
        ("assigned_to", opt(t.assigned_to.as_deref())),
        ("authorization", s(&t.authorization)),
    ])
}

/// `state.json`: `note` only once an owner's change wrote one, as in hub-v1.
pub fn state_json(t: &HubTaskRecord) -> Json {
    let mut pairs = vec![
        ("status", s(&t.status)),
        ("owner", opt(t.owner.as_deref())),
        ("updated_at", s(&t.updated_at)),
    ];
    if let Some(note) = &t.note {
        pairs.push(("note", s(note)));
    }
    obj(pairs)
}

/// `claim/owner.json`.
pub fn claim_json(c: &HubClaim) -> Json {
    obj(vec![
        ("agent", s(&c.agent)),
        ("machine", s(&c.machine)),
        ("claimed_at", s(&c.claimed_at)),
        ("heartbeat_at", s(&c.heartbeat_at)),
    ])
}

/// `events/<id>.json`.
pub fn event_json(e: &HubTaskEvent) -> Json {
    obj(vec![
        ("id", s(&e.id)),
        ("at", s(&e.at)),
        ("agent", s(&e.agent)),
        ("machine", s(&e.machine)),
        ("kind", s(&e.kind)),
        ("text", s(&e.text)),
    ])
}

/// `messages/<id>.json`.
pub fn message_json(m: &HubMessageRecord) -> Json {
    obj(vec![
        ("id", s(&m.id)),
        ("at", s(&m.at)),
        ("sender", s(&m.sender)),
        ("machine", s(&m.machine)),
        ("recipient", s(&m.recipient)),
        ("topic", s(&m.topic)),
        ("task", opt(m.task.as_deref())),
        ("text", s(&m.text)),
    ])
}

/// `acks/<agent>/<message>.json`.
pub fn ack_json(a: &HubAckRecord) -> Json {
    obj(vec![("agent", s(&a.agent)), ("at", s(&a.at))])
}

/// `resources/<sha>/owner.json`.
pub fn lock_json(l: &HubResourceLock) -> Json {
    obj(vec![
        ("resource", s(&l.resource)),
        ("agent", s(&l.agent)),
        ("machine", s(&l.machine)),
        ("at", s(&l.at)),
        ("task", opt(l.task.as_deref())),
    ])
}

/// The mirror's own state, outside the tree.
#[derive(Debug, Clone, PartialEq, Default)]
struct MirrorState {
    watermark: u64,
    claims: BTreeSet<String>,
    locks: BTreeSet<String>,
}

fn state_file(state_dir: &Path, root: &Path) -> PathBuf {
    let key = resource_dir(&root.to_string_lossy());
    state_dir.join(format!("hub-mirror-{}.json", &key[..16]))
}

fn load_state(file: &Path) -> MirrorState {
    let Ok(doc) = std::fs::read_to_string(file)
        .map_err(|_| ())
        .and_then(|t| parse(&t).map_err(|_| ()))
    else {
        return MirrorState::default();
    };
    let set = |k: &str| -> BTreeSet<String> {
        match &doc[k] {
            Json::Arr(a) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => BTreeSet::new(),
        }
    };
    MirrorState {
        watermark: match &doc["watermark"] {
            Json::Int(n) => n.parse().unwrap_or(0),
            _ => 0,
        },
        claims: set("claims"),
        locks: set("locks"),
    }
}

fn save_state(file: &Path, st: &MirrorState) -> Result<(), HubError> {
    let list = |set: &BTreeSet<String>| Json::Arr(set.iter().map(|v| s(v)).collect());
    write_json(
        file,
        &obj(vec![
            ("version", Json::Int("1".into())),
            ("watermark", Json::Int(st.watermark.to_string())),
            ("claims", list(&st.claims)),
            ("locks", list(&st.locks)),
        ]),
    )
}

/// The watermark a tree was last mirrored to (0 when never).
pub fn watermark(root: &Path, state_dir: &Path) -> u64 {
    load_state(&state_file(state_dir, root)).watermark
}

struct Writer {
    report: MirrorReport,
}

impl Writer {
    /// Writes `value` to `path` only when the bytes differ.
    fn put(&mut self, path: &Path, value: &Json) -> Result<(), HubError> {
        let mut want = value.pretty();
        want.push('\n');
        if std::fs::read(path).is_ok_and(|have| have == want.as_bytes()) {
            self.report.unchanged += 1;
            return Ok(());
        }
        write_json(path, value)?;
        self.report.written += 1;
        Ok(())
    }

    fn dir(&mut self, path: &Path) -> Result<(), HubError> {
        std::fs::create_dir_all(path).map_err(|e| HubError::io(&e, path))
    }

    /// Removes `dir/owner.json` and `dir` when the record there is exactly `written`; a conflict otherwise.
    fn remove_own(&mut self, root: &Path, dir: &Path, written: Option<&Json>) -> Result<bool, HubError> {
        let file = dir.join("owner.json");
        let rel = dir.strip_prefix(root).unwrap_or(dir).to_string_lossy().into_owned();
        let ours = match (read_json(&file), written) {
            (Ok(have), Some(w)) => &have == w,
            _ => false,
        };
        if !ours {
            self.report.conflicts.push(rel);
            return Ok(false);
        }
        std::fs::remove_file(&file).map_err(|e| HubError::io(&e, &file))?;
        std::fs::remove_dir(dir).map_err(|e| HubError::io(&e, dir))?;
        self.report.removed += 1;
        Ok(true)
    }
}

/// Mirrors `state` into the tree at `root` and records `watermark`. `previous` is the state the last pass wrote (to
/// recognise the claim and lock records the mirror itself wrote); `None` on a first pass.
pub fn mirror(
    root: &Path,
    channel_id: &str,
    state: &HubState,
    previous: Option<&HubState>,
    watermark: u64,
    state_dir: &Path,
) -> Result<MirrorReport, HubError> {
    let marker = root.join("channel.json");
    if !(marker.is_file() && read_json(&marker)?["channel_id"].is(channel_id)) {
        return Err(HubError::value(crate::backend::NOT_THE_CHANNEL));
    }
    let file = state_file(state_dir, root);
    let mut own = load_state(&file);
    let mut w = Writer {
        report: MirrorReport::default(),
    };
    for r in &state.registrations {
        w.dir(&root.join("registry").join(format!("{}.registration", r.id)))?;
        w.put(
            &root.join("registry").join(format!("{}.json", r.id)),
            &registration_json(r),
        )?;
    }
    let held_claims: BTreeSet<String> = state
        .tasks
        .iter()
        .filter(|t| t.claim.is_some())
        .map(|t| t.id.clone())
        .collect();
    for t in &state.tasks {
        let dir = root.join("tasks").join(&t.id);
        w.dir(&dir.join("events"))?;
        w.dir(&dir.join("artifacts"))?;
        w.put(&dir.join("state.json"), &state_json(t))?;
        for e in &t.events {
            w.put(&dir.join("events").join(format!("{}.json", e.id)), &event_json(e))?;
        }
        // task.json last, as hub-v1 publishes a task.
        w.put(&dir.join("task.json"), &task_json(t))?;
        if let Some(c) = &t.claim {
            w.dir(&dir.join("claim"))?;
            w.put(&dir.join("claim/owner.json"), &claim_json(c))?;
            own.claims.insert(t.id.clone());
        }
    }
    // Claims the records released: removed only when the mirror wrote them.
    let released: Vec<String> = own
        .claims
        .iter()
        .filter(|id| !held_claims.contains(*id))
        .cloned()
        .collect();
    for id in released {
        let dir = root.join("tasks").join(&id).join("claim");
        let written = previous
            .and_then(|p| p.tasks.iter().find(|t| t.id == id))
            .and_then(|t| t.claim.as_ref())
            .map(claim_json);
        if !dir.exists() || w.remove_own(root, &dir, written.as_ref())? {
            own.claims.remove(&id);
        }
    }
    let mut ids: Vec<&str> = Vec::new();
    for m in &state.messages {
        w.put(&root.join("messages").join(format!("{}.json", m.id)), &message_json(m))?;
        ids.push(&m.id);
    }
    if let Some(newest) = state.messages.iter().max_by(|a, b| a.id.cmp(&b.id)) {
        ids.sort_unstable();
        let keep = &ids[ids.len().saturating_sub(crate::fs::messages::HINT_IDS)..];
        w.put(
            &root.join("messages/_published.index"),
            &obj(vec![
                ("version", Json::Int("1".into())),
                ("ids", Json::Arr(keep.iter().map(|i| s(i)).collect())),
                ("updated_at", s(&newest.at)),
            ]),
        )?;
    }
    for a in &state.acks {
        w.put(
            &root.join("acks").join(&a.agent).join(format!("{}.json", a.message)),
            &ack_json(a),
        )?;
    }
    let held_locks: BTreeSet<String> = state.locks.iter().map(|l| resource_dir(&l.resource)).collect();
    for l in &state.locks {
        let dir = root.join("resources").join(resource_dir(&l.resource));
        w.dir(&dir)?;
        w.put(&dir.join("owner.json"), &lock_json(l))?;
        own.locks.insert(resource_dir(&l.resource));
    }
    let released: Vec<String> = own.locks.iter().filter(|d| !held_locks.contains(*d)).cloned().collect();
    for sha in released {
        let dir = root.join("resources").join(&sha);
        let written = previous
            .and_then(|p| p.locks.iter().find(|l| resource_dir(&l.resource) == sha))
            .map(lock_json);
        if !dir.exists() || w.remove_own(root, &dir, written.as_ref())? {
            own.locks.remove(&sha);
        }
    }
    own.watermark = watermark;
    save_state(&file, &own)?;
    Ok(w.report)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
