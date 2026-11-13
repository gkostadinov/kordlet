//! The local read index of a hub tree: advisory, outside the tree, checked on every use.
//!
//! Reads of the read-only verbs (`agents`, `tasks`, `task-show`, the message scan of `inbox`) and the owner scan of
//! `heartbeat` go through [`Index::read`]: a file's parsed JSON is kept with its stamp (size, modification time and,
//! on Unix, the file id and change time), and each use first stats the file. Every write in a hub tree is a temp
//! file renamed into place, so a rewrite gets a new file id even when its size and time stamp do not change. Any
//! difference, a modification within the last [`FRESH_US`] (a clock or time-stamp resolution that cannot tell), or
//! a file the index does not know means the file is read again and the entry rebuilt. Directory listings are always
//! taken from the tree itself, so a file added or removed behind the index is seen. Nothing that decides a write (a
//! claim, an owner check, a state transition) reads through it: the heartbeat's owner scan only chooses which tasks
//! to lock, and re-reads them under the lock.
//!
//! The index lives in a state directory given by configuration (`<state>/hub-index-<sha256(root)[..16]>.json`,
//! private: the file 0600 in a 0700 directory, since it holds message text), is loaded on the first read only (a
//! `send` or `claim` never touches it), and drops entries not used for a week. Without a state directory every read
//! goes to the tree.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::layout::{HubError, Json, Obj, now_us, parse, read_json, read_json_once, resource_dir};

/// A modification younger than this is never trusted from the index.
pub const FRESH_US: i64 = 10_000_000;
/// The most entries an index keeps.
pub const MAX_ENTRIES: usize = 100_000;
/// An entry not used for this long is dropped.
pub const UNUSED_US: i64 = 7 * 86_400 * 1_000_000;

/// What identifies one version of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    mtime_ns: i128,
    len: u64,
    /// The file id and change time (Unix); 0 elsewhere.
    ino: u64,
    ctime_ns: i128,
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    stamp: Stamp,
    used_us: i64,
    value: Json,
}

/// The read index of one hub tree.
#[derive(Debug, Default)]
pub struct Index {
    file: Option<PathBuf>,
    root: PathBuf,
    loaded: bool,
    entries: BTreeMap<String, Entry>,
    changed: bool,
    /// Reads served from the index in this run (for tests and diagnostics).
    pub hits: usize,
    /// Reads that went to the tree.
    pub misses: usize,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    let ns = |t: std::time::SystemTime| match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    #[cfg(unix)]
    let (ino, ctime_ns) = {
        use std::os::unix::fs::MetadataExt;
        (
            meta.ino(),
            i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        )
    };
    #[cfg(not(unix))]
    let (ino, ctime_ns) = (0u64, 0i128);
    Some(Stamp {
        mtime_ns: ns(meta.modified().ok()?),
        len: meta.len(),
        ino,
        ctime_ns,
    })
}

fn num(v: &Json) -> Option<i128> {
    match v {
        Json::Int(n) => n.parse().ok(),
        _ => None,
    }
}

impl Index {
    /// An index for `root` kept in `state_dir`; `None` keeps nothing between runs. Nothing is read yet.
    pub fn open(root: &Path, state_dir: Option<&Path>) -> Index {
        let file = state_dir.map(|d| {
            let key = resource_dir(&root.to_string_lossy());
            d.join(format!("hub-index-{}.json", &key[..16]))
        });
        Index {
            file,
            root: root.to_path_buf(),
            ..Index::default()
        }
    }

    fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(file) = &self.file else { return };
        let Some(Json::Obj(o)) = std::fs::read_to_string(file).ok().and_then(|t| parse(&t).ok()) else {
            return;
        };
        if o.get("version") != Some(&Json::Int("2".into()))
            || o.get("root").and_then(Json::as_str) != Some(&*self.root.to_string_lossy())
        {
            return;
        }
        let Some(Json::Obj(entries)) = o.get("entries") else {
            return;
        };
        let now = now_us();
        for (k, v) in &entries.0 {
            let Json::Arr(parts) = v else { continue };
            let [m, l, i, c, u, value] = parts.as_slice() else {
                continue;
            };
            let (Some(mtime_ns), Some(len), Some(ino), Some(ctime_ns), Some(used)) =
                (num(m), num(l), num(i), num(c), num(u))
            else {
                continue;
            };
            let used_us = i64::try_from(used).unwrap_or(0);
            if now - used_us > UNUSED_US {
                self.changed = true;
                continue;
            }
            self.entries.insert(
                k.clone(),
                Entry {
                    stamp: Stamp {
                        mtime_ns,
                        len: u64::try_from(len).unwrap_or(0),
                        ino: u64::try_from(ino).unwrap_or(0),
                        ctime_ns,
                    },
                    used_us,
                    value: value.clone(),
                },
            );
        }
    }

    fn key(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }

    /// The JSON of `path`: from the index when its stamp is unchanged and not fresh, from the tree otherwise (the
    /// reference's `read`, with its retries and errors).
    pub fn read(&mut self, path: &Path) -> Result<Json, HubError> {
        self.read_with(path, true)
    }

    /// [`Index::read`] without the reference's retries: an unreadable file is an error at once.
    pub fn read_once(&mut self, path: &Path) -> Result<Json, HubError> {
        self.read_with(path, false)
    }

    fn read_with(&mut self, path: &Path, retry: bool) -> Result<Json, HubError> {
        self.load();
        let key = self.key(path);
        let now = now_us();
        let before = stamp(path);
        let fresh = |s: &Stamp| i128::from(now) * 1000 - s.mtime_ns <= i128::from(FRESH_US) * 1000;
        if let Some(b) = before
            && !fresh(&b)
            && let Some(e) = self.entries.get_mut(&key)
            && e.stamp == b
        {
            self.hits += 1;
            if now - e.used_us > 3_600_000_000 {
                e.used_us = now;
                self.changed = true;
            }
            return Ok(e.value.clone());
        }
        self.misses += 1;
        let value = match if retry { read_json(path) } else { read_json_once(path) } {
            Ok(v) => v,
            Err(e) => {
                if self.entries.remove(&key).is_some() {
                    self.changed = true;
                }
                return Err(e);
            }
        };
        // Kept only when the file did not change while it was read.
        match (before, stamp(path)) {
            (Some(b), Some(a)) if a == b && self.entries.len() < MAX_ENTRIES => {
                self.entries.insert(
                    key,
                    Entry {
                        stamp: a,
                        used_us: now,
                        value: value.clone(),
                    },
                );
                self.changed = true;
            }
            _ => {
                if self.entries.remove(&key).is_some() {
                    self.changed = true;
                }
            }
        }
        Ok(value)
    }

    /// Saves the index when it changed (privately); a failure only costs the next run a scan.
    pub fn save(&mut self) {
        let Some(file) = self.file.clone() else { return };
        if !self.changed {
            return;
        }
        let mut entries = Obj::new();
        for (k, e) in &self.entries {
            let n = |v: i128| Json::Int(v.to_string());
            entries.0.push((
                k.clone(),
                Json::Arr(vec![
                    n(e.stamp.mtime_ns),
                    n(i128::from(e.stamp.len)),
                    n(i128::from(e.stamp.ino)),
                    n(e.stamp.ctime_ns),
                    n(i128::from(e.used_us)),
                    e.value.clone(),
                ]),
            ));
        }
        let doc = super::layout::obj(vec![
            ("version", Json::Int("2".into())),
            ("root", Json::Str(self.root.to_string_lossy().into_owned())),
            ("entries", Json::Obj(entries)),
        ]);
        if let Some(dir) = file.parent() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if builder.create(dir).is_err() {
                return;
            }
        }
        if super::layout::write_json(&file, &doc).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
            }
            self.changed = false;
        }
    }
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
    use super::*;
    use crate::fs::layout::{obj, s, write_json};

    fn set_mtime(path: &Path, t: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn ago(seconds: u64) -> std::time::SystemTime {
        std::time::SystemTime::now() - std::time::Duration::from_secs(seconds)
    }

    #[test]
    fn an_entry_changed_behind_the_index_is_detected_and_rebuilt() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("hub");
        let state = tmp.path().join("state");
        let file = root.join("tasks/t1/state.json");
        write_json(&file, &obj(vec![("status", s("queued"))])).unwrap();
        let mut index = Index::open(&root, Some(&state));
        assert_eq!(index.read(&file).unwrap()["status"], s("queued"));
        index.save();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&state), 0o700);
            let saved = std::fs::read_dir(&state).unwrap().next().unwrap().unwrap().path();
            assert_eq!(mode(&saved), 0o600, "the index holds message text: private");
        }
        // Freshly written: never served from the index, even with an identical stamp.
        let mut index = Index::open(&root, Some(&state));
        index.read(&file).unwrap();
        assert_eq!(
            (index.hits, index.misses),
            (0, 1),
            "a file modified seconds ago is read again"
        );
        // A same-length rewrite behind the index, its time set back to the cached one: the file id gives it away.
        set_mtime(&file, ago(60));
        let mut index = Index::open(&root, Some(&state));
        index.read(&file).unwrap();
        index.save();
        let mut index = Index::open(&root, Some(&state));
        assert_eq!(index.read(&file).unwrap()["status"], s("queued"));
        assert_eq!(
            (index.hits, index.misses),
            (1, 0),
            "an old, unchanged file is served from the saved index"
        );
        let cached = std::fs::metadata(&file).unwrap().modified().unwrap();
        write_json(&file, &obj(vec![("status", s("active"))])).unwrap();
        set_mtime(&file, cached);
        #[cfg(unix)]
        {
            assert_eq!(
                index.read(&file).unwrap()["status"],
                s("active"),
                "same size, same time, new file id"
            );
            assert_eq!(index.misses, 1);
        }
        std::fs::remove_file(&file).unwrap();
        assert!(
            index.read(&file).unwrap_err().not_found(),
            "a removed file is not served"
        );
    }

    #[test]
    fn nothing_is_loaded_until_a_read_and_old_entries_are_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("hub");
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let key = resource_dir(&root.to_string_lossy());
        let saved = state.join(format!("hub-index-{}.json", &key[..16]));
        let old = now_us() - UNUSED_US - 1;
        std::fs::write(
            &saved,
            format!(
                "{{\"version\": 2, \"root\": \"{}\", \"entries\": {{\"gone.json\": [1, 2, 3, 4, {old}, null]}}}}",
                root.to_string_lossy()
            ),
        )
        .unwrap();
        let mut index = Index::open(&root, Some(&state));
        assert!(!index.loaded, "opening reads nothing");
        assert!(index.read(&root.join("missing.json")).is_err());
        assert!(index.entries.is_empty(), "an entry unused for a week is dropped");
    }
}
