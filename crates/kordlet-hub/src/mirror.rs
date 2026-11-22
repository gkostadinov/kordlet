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
//! **Releases on the share.** A claim or lock folder the mirror created or adopted (`made`) that is gone was released
//! by a file-mode client: it is reported and never created again, and reverse sync takes the release in. While the
//! cutover's adoption window is open ([`mirror_with`] with `adopting`), the share is the truth: no exclusive state is
//! written at all. A file is read again from the disk right before the mirror overwrites or removes it, and a file
//! changed in the last [`RECENT_WRITE_S`] seconds is never kept in the cache.
//!
//! **Busy folders and cost.** A folder's lock is taken only when something in it is to be written, and waited for
//! only briefly ([`BUSY_WAIT`]): a folder whose `.mutation` someone holds (a live client, or a leftover from an
//! interrupted one) is skipped for this pass and reported busy, never taken over or removed, and the pass goes on.
//! [`mirror_cached`] reads only the files that changed since its [`FileCache`] last read them.
//!
//! **The share going away (stage H5).** A pass never creates the root, and creates any other folder one level at a
//! time, each only while the channel marker is still there; files are written into folders made that way, never by
//! creating parents blindly. So a share unmounted during a pass fails the pass instead of leaving a tree on the
//! local disk where it was mounted. A folder of the mirror's that is missing because the whole share is missing is
//! not taken for a removal, and the watermark moves only when the share is still there at the end of the pass.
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

use crate::fs::layout::{
    HubError, Json, identifier, obj, opt, parse, read_json, resource_dir, s, strs, write_json, write_json_in,
};
use crate::fs::locks::{BUSY, Mutation};

/// What one mirror pass did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MirrorReport {
    pub written: usize,
    pub unchanged: usize,
    pub removed: usize,
    /// Paths (relative to the root) someone else wrote, left as they are: for reverse sync and the owner.
    pub conflicts: Vec<String>,
    /// Folders (relative to the root) whose `.mutation` lock someone held: skipped this pass, left as they are.
    pub busy: Vec<String>,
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
    /// The folders of `dirs` known to exist (created, or adopted from the share). One of them that is gone was
    /// removed on the share (a legacy release) and is never created again; a folder of `dirs` not in here was only
    /// recorded before its creation, which a crash may have cut short.
    pub made: BTreeSet<String>,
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

    /// [`Written::is_ours`], reading the file only when it changed since `cache` last read it.
    pub fn is_ours_cached(&self, root: &Path, path: &str, cache: &mut FileCache) -> bool {
        self.files
            .get(path)
            .is_some_and(|h| cache.hash(&root.join(path)).as_ref() == Some(h))
    }
}

/// What a file looked like when it was read: size, modification and change times, inode.
type Stamp = (u64, i64, i64, i64, i64, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((
            m.len(),
            i64::try_from(t.as_secs()).unwrap_or(i64::MAX),
            i64::from(t.subsec_nanos()),
            0,
            0,
            0,
        ))
    }
}

/// A file modified less than this many seconds before it is read is not kept in a [`FileCache`].
pub const RECENT_WRITE_S: i64 = 2;

/// The share's files as last read, so a pass reads (and hashes and parses) only what changed since: a file whose
/// size, times and inode are the same is taken from here. hub-v1 publishes by rename (a new inode), and a write in
/// place changes the times, so a changed file is always read again. Kept in memory for the life of the authority.
#[derive(Debug, Default)]
pub struct FileCache {
    files: std::collections::HashMap<PathBuf, (Stamp, String, Option<Json>)>,
    /// Files read (not taken from the cache) since this cache was made.
    pub reads: usize,
}

impl FileCache {
    /// The hash of the file's bytes and its document (`None` when it is not JSON); `None` when it is not a
    /// readable file.
    pub fn read(&mut self, path: &Path) -> Option<(String, Option<Json>)> {
        let Some(now) = stamp(path) else {
            self.files.remove(path);
            return None;
        };
        if let Some((st, hash, doc)) = self.files.get(path)
            && *st == now
        {
            return Some((hash.clone(), doc.clone()));
        }
        let bytes = std::fs::read(path).ok()?;
        self.reads += 1;
        let hash = sha(&bytes);
        let doc = std::str::from_utf8(&bytes).ok().and_then(|t| parse(t).ok());
        // A file changed in the last seconds may change again within the times' resolution: not kept.
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        if wall - now.1 >= RECENT_WRITE_S {
            self.files.insert(path.to_path_buf(), (now, hash.clone(), doc.clone()));
        } else {
            self.files.remove(path);
        }
        Some((hash, doc))
    }

    /// The file as it is on the disk now, whatever the cache holds (before a write over it or its removal).
    pub fn fresh(&mut self, path: &Path) -> Option<(String, Option<Json>)> {
        self.files.remove(path);
        self.read(path)
    }

    /// The hash of the file's bytes.
    pub fn hash(&mut self, path: &Path) -> Option<String> {
        self.read(path).map(|(h, _)| h)
    }

    /// The file's hash and document, when it is JSON.
    pub fn doc(&mut self, path: &Path) -> Option<(String, Json)> {
        let (h, d) = self.read(path)?;
        Some((h, d?))
    }

    /// Forgets a file (after a write or a removal: the next read takes it from the disk).
    pub fn forget(&mut self, path: &Path) {
        self.files.remove(path);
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
            made: match &doc["made"] {
                Json::Arr(made) => made.iter().filter_map(|d| d.as_str().map(str::to_string)).collect(),
                // A state from before `made` was kept: every folder it recorded had been created.
                _ => dirs.iter().filter_map(|d| d.as_str().map(str::to_string)).collect(),
            },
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
            ("made", Json::Arr(st.written.made.iter().map(|d| s(d)).collect())),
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
        st.written.made.insert(dir.clone());
        if st.written.dirs.insert(dir.clone()) {
            new += 1;
        }
    }
    for (path, stable) in &adopted.claims {
        st.written.claims.insert(path.clone(), stable.clone());
    }
    if !adopted.is_empty() {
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

/// How long the mirror waits for a folder's `.mutation` lock before it reports the folder busy and moves on (a
/// leftover lock is never taken over; the write is tried again on the next pass).
pub const BUSY_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

struct Pass<'a> {
    root: &'a Path,
    st: MirrorState,
    file: PathBuf,
    report: MirrorReport,
    cache: &'a mut FileCache,
    /// Writes since the mirror's state was last saved.
    unsaved: usize,
}

/// How many writes the mirror makes before it saves its state again within a pass.
const SAVE_EVERY: usize = 200;

impl Pass<'_> {
    /// Whether the share is still there: its channel marker (checked in full when the pass began) is a file. A share
    /// that went away during the pass fails it, so nothing is created where it was and nothing is taken for a release.
    fn present(&self) -> Result<(), HubError> {
        if self.root.join("channel.json").is_file() {
            Ok(())
        } else {
            Err(HubError::value(crate::backend::NOT_THE_CHANNEL))
        }
    }

    /// Creates `dir` and the folders between it and the root, one at a time and never the root itself, each only
    /// while the share is still there.
    fn make_dirs(&self, dir: &Path) -> Result<(), HubError> {
        let rel = dir
            .strip_prefix(self.root)
            .map_err(|_| HubError::value("a mirror folder outside the tree"))?;
        let mut at = self.root.to_path_buf();
        for part in rel.components() {
            at.push(part);
            if at.is_dir() {
                continue;
            }
            self.present()?;
            match std::fs::create_dir(&at) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && at.is_dir() => {}
                Err(e) => return Err(HubError::io(&e, &at)),
            }
        }
        Ok(())
    }

    /// Writes a file of the tree (temp file and rename) into a folder made by [`Pass::make_dirs`], never by creating
    /// parents blindly, which would build a tree where a share that went away was mounted.
    fn write(&self, path: &Path, value: &Json) -> Result<(), HubError> {
        if let Some(parent) = path.parent() {
            self.make_dirs(parent)?;
        }
        write_json_in(path, value)
    }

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

    /// Counts a write, saving the mirror's state every [`SAVE_EVERY`] of them.
    fn wrote(&mut self) -> Result<(), HubError> {
        self.report.written += 1;
        self.unsaved += 1;
        if self.unsaved >= SAVE_EVERY {
            save_state(&self.file, &self.st)?;
            self.unsaved = 0;
        }
        Ok(())
    }

    /// Takes a folder's `.mutation` lock for a short while; `None` when someone holds it (a live client or a
    /// leftover): the folder is reported busy and left as it is.
    fn take(&mut self, dir: &Path) -> Result<Option<Mutation>, HubError> {
        match Mutation::take(dir, BUSY_WAIT) {
            Ok(m) => Ok(Some(m)),
            Err(e) if e == HubError::value(BUSY) => {
                let rel = self.rel(dir);
                if !self.report.busy.contains(&rel) {
                    self.report.busy.push(rel);
                }
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether `path` already holds exactly the bytes of `value`.
    fn settled(&mut self, path: &Path, value: &Json) -> bool {
        let want = sha(&bytes_of(value));
        self.cache.hash(path).as_ref() == Some(&want)
    }

    /// Writes `value` when the file is absent or holds the mirror's last bytes; a conflict when someone else wrote it.
    /// The file is read again from the disk right before it is overwritten.
    fn put(&mut self, path: &Path, value: &Json) -> Result<(), HubError> {
        let rel = self.rel(path);
        let want = sha(&bytes_of(value));
        if self.cache.hash(path).as_ref() == Some(&want) {
            self.report.unchanged += 1;
            self.st.written.files.insert(rel, want);
            return Ok(());
        }
        match self.cache.fresh(path).map(|(h, _)| h) {
            Some(have) if have == want => {
                self.report.unchanged += 1;
                self.st.written.files.insert(rel, want);
                return Ok(());
            }
            Some(have) if self.st.written.files.get(&rel) != Some(&have) => {
                self.conflict(path);
                return Ok(());
            }
            _ => {}
        }
        self.write(path, value)?;
        self.cache.forget(path);
        self.st.written.files.insert(rel, want);
        self.wrote()
    }

    /// A registration: the record's fields set on the existing document (its author's extra keys kept), unless the
    /// file's heartbeat is newer than the record's.
    fn put_registration(&mut self, path: &Path, r: &HubRegistration) -> Result<(), HubError> {
        let merged = |existing: Option<&(String, Json)>| -> Option<Json> {
            let mut doc = registration_json(r);
            if let Some((_, Json::Obj(existing))) = existing {
                let file_hb = existing
                    .get("heartbeat_at")
                    .and_then(Json::as_str)
                    .and_then(kordlet_types::time::parse_rfc3339);
                let record_hb = kordlet_types::time::parse_rfc3339(&r.heartbeat_at);
                if let (Some(f), Some(rec)) = (file_hb, record_hb)
                    && f.0 > rec.0
                {
                    return None;
                }
                let mut merged = existing.clone();
                if let Json::Obj(fields) = &doc {
                    merged.update(fields);
                }
                doc = Json::Obj(merged);
            }
            Some(doc)
        };
        let rel = self.rel(path);
        let cached = self.cache.doc(path);
        let Some(doc) = merged(cached.as_ref()) else {
            self.report.unchanged += 1;
            return Ok(());
        };
        let want = sha(&bytes_of(&doc));
        if cached.as_ref().is_some_and(|(have, _)| *have == want) {
            self.report.unchanged += 1;
            self.st.written.files.insert(rel, want);
            return Ok(());
        }
        // Read again right before the write: the registration's owner may have just written it.
        let fresh = self.cache.fresh(path).and_then(|(h, d)| Some((h, d?)));
        let Some(doc) = merged(fresh.as_ref()) else {
            self.report.unchanged += 1;
            return Ok(());
        };
        let want = sha(&bytes_of(&doc));
        if fresh.as_ref().is_some_and(|(have, _)| *have == want) {
            self.report.unchanged += 1;
        } else {
            self.write(path, &doc)?;
            self.cache.forget(path);
            self.wrote()?;
        }
        self.st.written.files.insert(rel, want);
        Ok(())
    }

    /// A claim or lock folder: created by the mirror (recorded before it exists), or one the mirror created or
    /// adopted earlier. `false` when someone else's folder is there, and when a folder the mirror's was is gone: it
    /// was released on the share, and is never created again (reverse sync takes the release in).
    fn own_dir(&mut self, dir: &Path) -> Result<bool, HubError> {
        let rel = self.rel(dir);
        if self.st.written.dirs.contains(&rel) {
            if dir.exists() {
                self.st.written.made.insert(rel);
                return Ok(true);
            }
            if self.st.written.made.contains(&rel) {
                self.conflict(dir);
                return Ok(false);
            }
            // Recorded but never created (a crash between the two): created now.
            std::fs::create_dir(dir).map_err(|e| HubError::io(&e, dir))?;
            self.st.written.made.insert(rel);
            return Ok(true);
        }
        if dir.exists() {
            self.conflict(dir);
            return Ok(false);
        }
        self.st.written.dirs.insert(rel.clone());
        save_state(&self.file, &self.st)?;
        match std::fs::create_dir(dir) {
            Ok(()) => {
                self.st.written.made.insert(rel);
                Ok(true)
            }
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

    /// Forgets a folder (and its record) as the mirror's, leaving it on the share.
    fn forget_dir(&mut self, rel: &str) {
        let file_rel = format!("{rel}/owner.json");
        self.st.written.dirs.remove(rel);
        self.st.written.made.remove(rel);
        self.st.written.files.remove(&file_rel);
        self.st.written.claims.remove(&file_rel);
    }

    /// Removes a claim or lock folder the mirror created whose record is still the mirror's; a conflict otherwise,
    /// and for any failure. The record is read again from the disk right before.
    fn remove_own(&mut self, dir: &Path, heartbeat_may_differ: bool) -> bool {
        let rel = self.rel(dir);
        if !dir.exists() {
            // Gone because the whole share is gone is not a removal: the folder stays the mirror's, and the pass
            // fails at its end.
            if self.present().is_err() {
                self.conflict(dir);
                return false;
            }
            self.forget_dir(&rel);
            return true;
        }
        let file = dir.join("owner.json");
        let file_rel = self.rel(&file);
        self.cache.forget(&file);
        let ours = self.st.written.dirs.contains(&rel)
            && (self.st.written.is_ours_cached(self.root, &file_rel, self.cache)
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
        self.cache.forget(&file);
        if removed {
            self.forget_dir(&rel);
            self.report.removed += 1;
        } else {
            self.conflict(dir);
        }
        removed
    }

    /// A claim record that differs from the mirror's only by its heartbeat (the owner's legacy `heartbeat`).
    fn same_but_heartbeat(&mut self, file: &Path, file_rel: &str) -> bool {
        self.cache
            .doc(file)
            .is_some_and(|(_, doc)| self.st.written.claims.get(file_rel) == Some(&claim_stable(&doc)))
    }

    /// A claim record in the mirror's own folder: written when absent, the mirror's, or the same claim with an older
    /// heartbeat; a newer heartbeat on the share is kept (reverse sync imports it); anything else is a conflict.
    fn put_claim(&mut self, path: &Path, c: &HubClaim) -> Result<(), HubError> {
        let rel = self.rel(path);
        let value = claim_json(c);
        let want = sha(&bytes_of(&value));
        if self.cache.hash(path).as_ref() == Some(&want) {
            self.report.unchanged += 1;
            self.st.written.files.insert(rel.clone(), want);
            self.st.written.claims.insert(rel, claim_stable(&value));
            return Ok(());
        }
        // Read again right before anything is decided over it.
        self.cache.forget(path);
        let same_claim = self.same_but_heartbeat(path, &rel);
        if path.exists() && !self.st.written.is_ours_cached(self.root, &rel, self.cache) && !same_claim {
            self.conflict(path);
            return Ok(());
        }
        if same_claim
            && let Some((_, have)) = self.cache.doc(path)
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
        if self.cache.hash(path).as_ref() == Some(&want) {
            self.report.unchanged += 1;
        } else {
            self.write(path, &value)?;
            self.cache.forget(path);
            self.wrote()?;
        }
        self.st.written.files.insert(rel.clone(), want);
        self.st.written.claims.insert(rel, claim_stable(&value));
        Ok(())
    }

    /// A task folder whose files and claim already hold exactly the record: recorded as the mirror's, nothing taken.
    fn task_settled(&mut self, dir: &Path, files: &[(PathBuf, Json)], t: &HubTaskRecord) -> bool {
        if let Some(c) = &t.claim {
            let claim_dir = dir.join("claim");
            if !self.st.written.dirs.contains(&self.rel(&claim_dir))
                || !self.settled(&claim_dir.join("owner.json"), &claim_json(c))
            {
                return false;
            }
        }
        if !files.iter().all(|(f, v)| self.settled(f, v)) {
            return false;
        }
        for (f, v) in files {
            let rel = self.rel(f);
            self.st.written.files.insert(rel, sha(&bytes_of(v)));
            self.report.unchanged += 1;
        }
        if let Some(c) = &t.claim {
            let value = claim_json(c);
            let rel = self.rel(&dir.join("claim/owner.json"));
            self.st.written.files.insert(rel.clone(), sha(&bytes_of(&value)));
            self.st.written.claims.insert(rel, claim_stable(&value));
            self.report.unchanged += 1;
        }
        true
    }
}

/// The publication hint as it would be written over what the file holds now.
fn hint(index: Option<Json>, state: &HubState) -> Json {
    let mut ids: Vec<String> = match index {
        Some(doc) => match &doc["ids"] {
            Json::Arr(a) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    };
    let mut ours: Vec<&HubMessageRecord> = state.messages.iter().collect();
    ours.sort_by(|a, b| a.id.cmp(&b.id));
    let mut have: BTreeSet<String> = ids.iter().cloned().collect();
    for m in &ours {
        if have.insert(m.id.clone()) {
            ids.push(m.id.clone());
        }
    }
    let keep = ids.split_off(ids.len().saturating_sub(crate::fs::messages::HINT_IDS));
    let newest = ours.last().map(|m| m.at.clone()).unwrap_or_default();
    obj(vec![
        ("version", Json::Int("1".into())),
        ("ids", Json::Arr(keep.iter().map(|i| s(i)).collect())),
        ("updated_at", s(&newest)),
    ])
}

/// Mirrors `state` into the tree at `root` and records `watermark`.
pub fn mirror(
    root: &Path,
    channel_id: &str,
    state: &HubState,
    watermark: u64,
    state_dir: &Path,
) -> Result<MirrorReport, HubError> {
    mirror_cached(root, channel_id, state, watermark, state_dir, &mut FileCache::default())
}

/// [`mirror`], reading only the files that changed since `cache` last read them, and taking a task folder's lock
/// only when something in it is to be written. A folder whose `.mutation` lock someone holds is skipped and
/// reported busy, never taken over.
pub fn mirror_cached(
    root: &Path,
    channel_id: &str,
    state: &HubState,
    watermark: u64,
    state_dir: &Path,
    cache: &mut FileCache,
) -> Result<MirrorReport, HubError> {
    mirror_with(root, channel_id, state, watermark, state_dir, cache, false)
}

/// [`mirror_cached`]; with `adopting` (the cutover's adoption window is open, the share is the truth) it writes no
/// exclusive state: no task folder that exists on the share is written into, and no claim or lock folder is
/// created, written or removed. Registrations, messages, acknowledgements and tasks new to the share are written.
pub fn mirror_with(
    root: &Path,
    channel_id: &str,
    state: &HubState,
    watermark: u64,
    state_dir: &Path,
    cache: &mut FileCache,
    adopting: bool,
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
        cache,
        unsaved: 0,
    };
    for r in &state.registrations {
        let path = root.join("registry").join(format!("{}.json", r.id));
        if p.cache.hash(&path).is_none() {
            let reservation = root.join("registry").join(format!("{}.registration", r.id));
            p.make_dirs(&reservation)?;
        }
        p.put_registration(&path, r)?;
    }
    let held_claims: BTreeSet<String> = state
        .tasks
        .iter()
        .filter(|t| t.claim.is_some())
        .map(|t| t.id.clone())
        .collect();
    let finished: BTreeSet<&str> = state
        .tasks
        .iter()
        .filter(|t| matches!(t.status.as_str(), "done" | "cancelled"))
        .map(|t| t.id.as_str())
        .collect();
    for t in &state.tasks {
        let dir = root.join("tasks").join(&t.id);
        let fresh = !dir.exists();
        if adopting && !fresh {
            continue;
        }
        // task.json last, as hub-v1 publishes a task.
        let mut files = vec![(dir.join("state.json"), state_json(t))];
        for e in &t.events {
            files.push((dir.join("events").join(format!("{}.json", e.id)), event_json(e)));
        }
        files.push((dir.join("task.json"), task_json(t)));
        if !fresh && p.task_settled(&dir, &files, t) {
            continue;
        }
        for sub in ["events", "artifacts"] {
            p.make_dirs(&dir.join(sub))?;
        }
        // Inside a task folder, as hub-v1 clients do: under its `.mutation` lock.
        let _lock = if fresh {
            None
        } else {
            match p.take(&dir)? {
                Some(lock) => Some(lock),
                None => continue,
            }
        };
        for (f, v) in &files {
            p.put(f, v)?;
        }
        if let Some(c) = &t.claim
            && !adopting
        {
            let claim_dir = dir.join("claim");
            if p.own_dir(&claim_dir)? {
                p.put_claim(&claim_dir.join("owner.json"), c)?;
            }
        }
    }
    // Claims the records released: removed only when the mirror created them and their record is still its own. A
    // finished task keeps its claim folder, as hub-v1 leaves it.
    let released: Vec<String> = if adopting {
        Vec::new()
    } else {
        p.st.written
            .dirs
            .iter()
            .filter_map(|d| {
                d.strip_prefix("tasks/")
                    .and_then(|r| r.strip_suffix("/claim"))
                    .map(str::to_string)
            })
            .filter(|id| !held_claims.contains(id))
            .collect()
    };
    for id in released {
        if finished.contains(id.as_str()) {
            p.forget_dir(&format!("tasks/{id}/claim"));
            continue;
        }
        let dir = root.join("tasks").join(&id);
        let _lock = if dir.exists() {
            match p.take(&dir)? {
                Some(lock) => Some(lock),
                None => continue,
            }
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
        let index = folder.join("_published.index");
        // The ids already in the hint stay (legacy messages not imported yet); the records' ids are added. The hint
        // is shared by design: written under the lock whoever wrote it last, and only when it would change.
        let value = hint(p.cache.doc(&index).map(|(_, d)| d), state);
        if p.settled(&index, &value) {
            p.report.unchanged += 1;
            p.st.written
                .files
                .insert("messages/_published.index".into(), sha(&bytes_of(&value)));
        } else if let Some(_lock) = p.take(&folder)? {
            p.cache.forget(&index);
            let value = hint(read_json(&index).ok(), state);
            p.write(&index, &value)?;
            p.cache.forget(&index);
            p.wrote()?;
            p.st.written
                .files
                .insert("messages/_published.index".into(), sha(&bytes_of(&value)));
        }
    }
    for a in &state.acks {
        p.put(
            &root.join("acks").join(&a.agent).join(format!("{}.json", a.message)),
            &ack_json(a),
        )?;
    }
    if !adopting {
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
    }
    // A share that went away during the pass: the watermark does not move (what was written is found again).
    p.present()?;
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
