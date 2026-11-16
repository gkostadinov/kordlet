//! The write-behind mirror (`ARCHITECTURE.md` 9.6 stage H4, `BUILD_PLAN` P9-03). A frozen safety surface.
//!
//! Once the controller is the authority, the share stays a valid hub-v1 tree that every legacy reader understands:
//! [`mirror`] writes the controller's records ([`HubState`]) as the files hub-v1 itself writes, field for field and
//! in its order, with the same temp-file-and-rename publication. It never creates the channel marker: a tree
//! without the configured `channel.json` is refused. Every id is checked against the hub-v1 id grammar before
//! anything is written, so no record can name a path outside its folder.
//!
//! **It touches only what it wrote.** The mirror's state, outside the tree and keyed by the channel id, records the
//! hash of every file it wrote and every claim or lock folder it created (the folder is recorded before it is
//! created, so a crash cannot leave one the mirror does not know). A file is written when it is absent or still holds
//! exactly the mirror's last bytes; anything else there was written by someone else and is left as it is and
//! reported as a conflict. A claim or lock folder that exists but was not created by the mirror is never written
//! into. A registration is the exception that keeps its author's extra keys: the record's fields are set on the
//! existing document, and only when the record's heartbeat is not older than the file's (a newer one is a legacy
//! write for reverse sync to import). A claim whose record differs only by a newer heartbeat (the owner's legacy
//! `heartbeat`) is still the mirror's.
//!
//! **Removal.** A claim or lock folder the records no longer hold is removed only when the mirror created it and its
//! record is still the mirror's; a failure is a conflict for that folder, never the end of the pass. Writes inside a
//! task folder take its `.mutation` lock and the publication hint takes `messages/.mutation`, as hub-v1 clients do;
//! the hint keeps the ids already in it. A corrupt mirror state fails the pass instead of starting from nothing.
//!
//! **Adoption.** At the cutover the files the records adopted from the share become the mirror's: [`adopt`] records
//! the hash of the bytes each was adopted from, and its claim or lock folder, as if the mirror had written them, so
//! a later change of the records is mirrored over them (temp file and rename, as always). It writes only the
//! mirror's state, never the tree; a file that changed since it was read no longer holds those bytes and stays
//! someone else's.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kordlet_types::api::hub::{
    HubAckRecord, HubClaim, HubMessageRecord, HubRegistration, HubResourceLock, HubState, HubTaskEvent, HubTaskRecord,
};

use crate::fs::layout::{HubError, Json, identifier, obj, opt, parse, read_json, resource_dir, s, strs, write_json};
use crate::fs::locks::{MUTATION_WAIT, Mutation};

/// What one mirror pass did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MirrorReport {
    pub written: usize,
    pub unchanged: usize,
    pub removed: usize,
    /// Paths (relative to the root) someone else wrote, left as they are: for reverse sync and the owner.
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

/// The bytes the mirror writes for a value.
fn bytes_of(value: &Json) -> Vec<u8> {
    let mut text = value.pretty();
    text.push('\n');
    text.into_bytes()
}

pub(crate) fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// What the mirror wrote: the hash of each file's bytes, the folders it created, and for each claim the hash of its
/// stable fields (agent, machine, claimed at), by path relative to the root.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Written {
    pub files: BTreeMap<String, String>,
    pub dirs: BTreeSet<String>,
    pub claims: BTreeMap<String, String>,
}

/// The hash of a claim record's fields other than its heartbeat.
pub(crate) fn claim_stable(doc: &Json) -> String {
    let field = |k: &str| doc[k].as_str().unwrap_or_default().to_string();
    sha(format!("{}\n{}\n{}", field("agent"), field("machine"), field("claimed_at")).as_bytes())
}

impl Written {
    /// Whether `path` (relative to the root) holds exactly the bytes the mirror last wrote there.
    pub fn is_ours(&self, root: &Path, path: &str) -> bool {
        self.files
            .get(path)
            .is_some_and(|h| std::fs::read(root.join(path)).is_ok_and(|b| &sha(&b) == h))
    }
}

/// The mirror's own state, outside the tree.
#[derive(Debug, Clone, PartialEq, Default)]
struct MirrorState {
    watermark: u64,
    written: Written,
}

fn state_file(state_dir: &Path, channel_id: &str) -> PathBuf {
    let key = resource_dir(channel_id);
    state_dir.join(format!("hub-mirror-{}.json", &key[..16]))
}

fn load_state(file: &Path) -> Result<MirrorState, HubError> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MirrorState::default()),
        Err(e) => return Err(HubError::io(&e, file)),
    };
    let doc = parse(&text)
        .map_err(|e| HubError::value(format!("the mirror's state is corrupt ({e}); refusing to mirror")))?;
    let Json::Obj(files) = &doc["files"] else {
        return Err(HubError::value("the mirror's state is corrupt; refusing to mirror"));
    };
    let Json::Arr(dirs) = &doc["dirs"] else {
        return Err(HubError::value("the mirror's state is corrupt; refusing to mirror"));
    };
    let claims = match &doc["claims"] {
        Json::Obj(o) => {
            o.0.iter()
                .filter_map(|(k, v)| v.as_str().map(|h| (k.clone(), h.to_string())))
                .collect()
        }
        _ => BTreeMap::new(),
    };
    Ok(MirrorState {
        watermark: match &doc["watermark"] {
            Json::Int(n) => n.parse().unwrap_or(0),
            _ => 0,
        },
        written: Written {
            files: files
                .0
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|h| (k.clone(), h.to_string())))
                .collect(),
            dirs: dirs.iter().filter_map(|d| d.as_str().map(str::to_string)).collect(),
            claims,
        },
    })
}

fn save_state(file: &Path, st: &MirrorState) -> Result<(), HubError> {
    let files = crate::fs::layout::Obj(st.written.files.iter().map(|(k, v)| (k.clone(), s(v))).collect());
    let claims = crate::fs::layout::Obj(st.written.claims.iter().map(|(k, v)| (k.clone(), s(v))).collect());
    write_json(
        file,
        &obj(vec![
            ("version", Json::Int("2".into())),
            ("watermark", Json::Int(st.watermark.to_string())),
            ("files", Json::Obj(files)),
            ("dirs", Json::Arr(st.written.dirs.iter().map(|d| s(d)).collect())),
            ("claims", Json::Obj(claims)),
        ]),
    )
}

/// The watermark a tree was last mirrored to (0 when never) and what the mirror wrote there.
pub fn written(state_dir: &Path, channel_id: &str) -> Result<(u64, Written), HubError> {
    let st = load_state(&state_file(state_dir, channel_id))?;
    Ok((st.watermark, st.written))
}

/// What the mirror takes over at the cutover, by path relative to the root: each file with the hash of the bytes the
/// records were adopted from, the claim and lock folders, and each claim file's stable hash.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Adopted {
    pub files: Vec<(String, String)>,
    pub dirs: Vec<String>,
    pub claims: Vec<(String, String)>,
}

impl Adopted {
    /// Whether there is nothing to take over.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty() && self.claims.is_empty()
    }
}

/// Records `adopted` in the mirror's state as the mirror's own (the tree is not touched). Answers how many files and
/// folders were new to it.
pub fn adopt(state_dir: &Path, channel_id: &str, adopted: &Adopted) -> Result<usize, HubError> {
    let file = state_file(state_dir, channel_id);
    let mut st = load_state(&file)?;
    let mut new = 0;
    for (path, hash) in &adopted.files {
        if st.written.files.insert(path.clone(), hash.clone()).as_ref() != Some(hash) {
            new += 1;
        }
    }
    for dir in &adopted.dirs {
        if st.written.dirs.insert(dir.clone()) {
            new += 1;
        }
    }
    for (path, stable) in &adopted.claims {
        st.written.claims.insert(path.clone(), stable.clone());
    }
    if new > 0 || !adopted.claims.is_empty() {
        save_state(&file, &st)?;
    }
    Ok(new)
}

/// Checks every id of the records against the hub-v1 grammar (and resource names for emptiness).
fn check_ids(state: &HubState) -> Result<(), HubError> {
    let id = |v: &str| identifier(v).map(|_| ());
    for r in &state.registrations {
        id(&r.id)?;
    }
    for t in &state.tasks {
        id(&t.id)?;
        for e in &t.events {
            id(&e.id)?;
        }
    }
    for m in &state.messages {
        id(&m.id)?;
    }
    for a in &state.acks {
        id(&a.agent)?;
        id(&a.message)?;
    }
    if state.locks.iter().any(|l| l.resource.is_empty()) {
        return Err(HubError::value("a resource lock names no resource"));
    }
    Ok(())
}

struct Pass<'a> {
    root: &'a Path,
    st: MirrorState,
    file: PathBuf,
    report: MirrorReport,
}

impl Pass<'_> {
    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }

    fn conflict(&mut self, path: &Path) {
        let rel = self.rel(path);
        if !self.report.conflicts.contains(&rel) {
            self.report.conflicts.push(rel);
        }
    }

    /// Writes `value` when the file is absent or holds the mirror's last bytes; a conflict when someone else wrote it.
    fn put(&mut self, path: &Path, value: &Json) -> Result<(), HubError> {
        let rel = self.rel(path);
        let want = bytes_of(value);
        match std::fs::read(path) {
            Ok(have) if have == want => {
                self.report.unchanged += 1;
                self.st.written.files.insert(rel, sha(&want));
                return Ok(());
            }
            Ok(have) if self.st.written.files.get(&rel) != Some(&sha(&have)) => {
                self.conflict(path);
                return Ok(());
            }
            _ => {}
        }
        write_json(path, value)?;
        self.st.written.files.insert(rel, sha(&want));
        self.report.written += 1;
        Ok(())
    }

    /// A registration: the record's fields set on the existing document (its author's extra keys kept), unless the
    /// file's heartbeat is newer than the record's.
    fn put_registration(&mut self, path: &Path, r: &HubRegistration) -> Result<(), HubError> {
        let mut doc = registration_json(r);
        if let Ok(Json::Obj(existing)) = read_json(path) {
            let file_hb = existing
                .get("heartbeat_at")
                .and_then(Json::as_str)
                .and_then(kordlet_types::time::parse_rfc3339);
            let record_hb = kordlet_types::time::parse_rfc3339(&r.heartbeat_at);
            if let (Some(f), Some(rec)) = (file_hb, record_hb)
                && f.0 > rec.0
            {
                self.report.unchanged += 1;
                return Ok(());
            }
            let mut merged = existing;
            if let Json::Obj(fields) = &doc {
                merged.update(fields);
            }
            doc = Json::Obj(merged);
        }
        let rel = self.rel(path);
        let want = bytes_of(&doc);
        if std::fs::read(path).is_ok_and(|have| have == want) {
            self.report.unchanged += 1;
        } else {
            write_json(path, &doc)?;
            self.report.written += 1;
        }
        self.st.written.files.insert(rel, sha(&want));
        Ok(())
    }

    /// A claim or lock folder: created by the mirror (recorded before it exists), or one the mirror created
    /// earlier. `false` when someone else's folder is there.
    fn own_dir(&mut self, dir: &Path) -> Result<bool, HubError> {
        let rel = self.rel(dir);
        if self.st.written.dirs.contains(&rel) {
            if !dir.exists() {
                std::fs::create_dir(dir).map_err(|e| HubError::io(&e, dir))?;
            }
            return Ok(true);
        }
        if dir.exists() {
            self.conflict(dir);
            return Ok(false);
        }
        self.st.written.dirs.insert(rel.clone());
        save_state(&self.file, &self.st)?;
        match std::fs::create_dir(dir) {
            Ok(()) => Ok(true),
            Err(e) => {
                self.st.written.dirs.remove(&rel);
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    self.conflict(dir);
                    Ok(false)
                } else {
                    Err(HubError::io(&e, dir))
                }
            }
        }
    }

    /// Removes a claim or lock folder the mirror created whose record is still the mirror's; a conflict otherwise,
    /// and for any failure.
    fn remove_own(&mut self, dir: &Path, heartbeat_may_differ: bool) -> bool {
        let rel = self.rel(dir);
        if !dir.exists() {
            self.st.written.dirs.remove(&rel);
            return true;
        }
        let file = dir.join("owner.json");
        let file_rel = self.rel(&file);
        let ours = self.st.written.dirs.contains(&rel)
            && (self.st.written.is_ours(self.root, &file_rel)
                || (heartbeat_may_differ && self.same_but_heartbeat(&file, &file_rel)));
        if !ours {
            self.conflict(dir);
            return false;
        }
        // Only a folder that holds nothing but its record: anything else there is someone's, and the record stays.
        let only_record = std::fs::read_dir(dir).is_ok_and(|rd| {
            rd.flatten().map(|e| e.file_name()).collect::<Vec<_>>() == vec![std::ffi::OsString::from("owner.json")]
        });
        if !only_record {
            self.conflict(dir);
            return false;
        }
        let removed = std::fs::remove_file(&file).is_ok() && std::fs::remove_dir(dir).is_ok();
        if removed {
            self.st.written.dirs.remove(&rel);
            self.st.written.files.remove(&file_rel);
            self.st.written.claims.remove(&file_rel);
            self.report.removed += 1;
        } else {
            self.conflict(dir);
        }
        removed
    }

    /// A claim record that differs from the mirror's only by its heartbeat (the owner's legacy `heartbeat`).
    fn same_but_heartbeat(&self, file: &Path, file_rel: &str) -> bool {
        read_json(file).is_ok_and(|doc| self.st.written.claims.get(file_rel) == Some(&claim_stable(&doc)))
    }

    /// A claim record in the mirror's own folder: written when absent, the mirror's, or the same claim with an older
    /// heartbeat; a newer heartbeat on the share is kept (reverse sync imports it); anything else is a conflict.
    fn put_claim(&mut self, path: &Path, c: &HubClaim) -> Result<(), HubError> {
        let rel = self.rel(path);
        let value = claim_json(c);
        let same_claim = self.same_but_heartbeat(path, &rel);
        if path.exists() && !self.st.written.is_ours(self.root, &rel) && !same_claim {
            self.conflict(path);
            return Ok(());
        }
        if same_claim
            && let Ok(have) = read_json(path)
            && let (Some(f), Some(r)) = (
                have["heartbeat_at"]
                    .as_str()
                    .and_then(kordlet_types::time::parse_rfc3339),
                kordlet_types::time::parse_rfc3339(&c.heartbeat_at),
            )
            && f.0 > r.0
        {
            self.report.unchanged += 1;
            return Ok(());
        }
        let want = bytes_of(&value);
        if std::fs::read(path).is_ok_and(|h| h == want) {
            self.report.unchanged += 1;
        } else {
            write_json(path, &value)?;
            self.report.written += 1;
        }
        self.st.written.files.insert(rel.clone(), sha(&want));
        self.st.written.claims.insert(rel, claim_stable(&value));
        Ok(())
    }
}

/// Mirrors `state` into the tree at `root` and records `watermark`.
pub fn mirror(
    root: &Path,
    channel_id: &str,
    state: &HubState,
    watermark: u64,
    state_dir: &Path,
) -> Result<MirrorReport, HubError> {
    let marker = root.join("channel.json");
    if !(marker.is_file() && read_json(&marker)?["channel_id"].is(channel_id)) {
        return Err(HubError::value(crate::backend::NOT_THE_CHANNEL));
    }
    check_ids(state)?;
    let file = state_file(state_dir, channel_id);
    let st = load_state(&file)?;
    let mut p = Pass {
        root,
        st,
        file: file.clone(),
        report: MirrorReport::default(),
    };
    for r in &state.registrations {
        let reservation = root.join("registry").join(format!("{}.registration", r.id));
        std::fs::create_dir_all(&reservation).map_err(|e| HubError::io(&e, &reservation))?;
        p.put_registration(&root.join("registry").join(format!("{}.json", r.id)), r)?;
    }
    let held_claims: BTreeSet<String> = state
        .tasks
        .iter()
        .filter(|t| t.claim.is_some())
        .map(|t| t.id.clone())
        .collect();
    for t in &state.tasks {
        let dir = root.join("tasks").join(&t.id);
        let fresh = !dir.exists();
        for sub in ["events", "artifacts"] {
            std::fs::create_dir_all(dir.join(sub)).map_err(|e| HubError::io(&e, &dir))?;
        }
        // Inside a task folder, as hub-v1 clients do: under its `.mutation` lock.
        let _lock = if fresh {
            None
        } else {
            Some(Mutation::take(&dir, MUTATION_WAIT)?)
        };
        p.put(&dir.join("state.json"), &state_json(t))?;
        for e in &t.events {
            p.put(&dir.join("events").join(format!("{}.json", e.id)), &event_json(e))?;
        }
        // task.json last, as hub-v1 publishes a task.
        p.put(&dir.join("task.json"), &task_json(t))?;
        if let Some(c) = &t.claim {
            let claim_dir = dir.join("claim");
            if p.own_dir(&claim_dir)? {
                p.put_claim(&claim_dir.join("owner.json"), c)?;
            }
        }
    }
    // Claims the records released: removed only when the mirror created them and their record is still its own.
    let released: Vec<String> =
        p.st.written
            .dirs
            .iter()
            .filter_map(|d| {
                d.strip_prefix("tasks/")
                    .and_then(|r| r.strip_suffix("/claim"))
                    .map(str::to_string)
            })
            .filter(|id| !held_claims.contains(id))
            .collect();
    for id in released {
        let dir = root.join("tasks").join(&id);
        let _lock = if dir.exists() {
            Some(Mutation::take(&dir, MUTATION_WAIT)?)
        } else {
            None
        };
        p.remove_own(&dir.join("claim"), true);
    }
    for m in &state.messages {
        p.put(&root.join("messages").join(format!("{}.json", m.id)), &message_json(m))?;
    }
    if !state.messages.is_empty() {
        let folder = root.join("messages");
        let _lock = Mutation::take(&folder, MUTATION_WAIT)?;
        let index = folder.join("_published.index");
        // The ids already in the hint stay (legacy messages not imported yet); the records' ids are added.
        let mut ids: Vec<String> = match read_json(&index) {
            Ok(doc) => match &doc["ids"] {
                Json::Arr(a) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        let mut ours: Vec<&HubMessageRecord> = state.messages.iter().collect();
        ours.sort_by(|a, b| a.id.cmp(&b.id));
        for m in &ours {
            if !ids.contains(&m.id) {
                ids.push(m.id.clone());
            }
        }
        let keep = ids.split_off(ids.len().saturating_sub(crate::fs::messages::HINT_IDS));
        let newest = ours.last().map(|m| m.at.clone()).unwrap_or_default();
        let value = obj(vec![
            ("version", Json::Int("1".into())),
            ("ids", Json::Arr(keep.iter().map(|i| s(i)).collect())),
            ("updated_at", s(&newest)),
        ]);
        // The hint is shared by design: written under the lock whoever wrote it last.
        let want = bytes_of(&value);
        if std::fs::read(&index).is_ok_and(|h| h == want) {
            p.report.unchanged += 1;
        } else {
            write_json(&index, &value)?;
            p.report.written += 1;
        }
        p.st.written
            .files
            .insert("messages/_published.index".into(), sha(&want));
    }
    for a in &state.acks {
        p.put(
            &root.join("acks").join(&a.agent).join(format!("{}.json", a.message)),
            &ack_json(a),
        )?;
    }
    let held_locks: BTreeSet<String> = state
        .locks
        .iter()
        .map(|l| format!("resources/{}", resource_dir(&l.resource)))
        .collect();
    for l in &state.locks {
        let dir = root.join("resources").join(resource_dir(&l.resource));
        if p.own_dir(&dir)? {
            p.put(&dir.join("owner.json"), &lock_json(l))?;
        }
    }
    let released: Vec<String> =
        p.st.written
            .dirs
            .iter()
            .filter(|d| d.starts_with("resources/") && !held_locks.contains(*d))
            .cloned()
            .collect();
    for rel in released {
        p.remove_own(&root.join(&rel), false);
    }
    p.st.watermark = watermark;
    save_state(&file, &p.st)?;
    Ok(p.report)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
