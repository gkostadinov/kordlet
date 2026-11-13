//! The local read index of a hub tree: advisory, outside the tree, checked on every use.
//!
//! Reads of the read-only verbs (`agents`, `tasks`, `task-show`, the message scan of `inbox`) and the owner scan of
//! `heartbeat` go through [`Index::read`]: a file's parsed JSON is kept with its size and modification time, and
//! each use first stats the file. Any difference, a file modified within the last two seconds (a same-size rewrite
//! inside the time stamp's resolution), or a file the index does not know means the file is read again and the
//! entry rebuilt. Directory listings are always taken from the tree itself, so a file added or removed behind the
//! index is seen. Nothing that decides a write (a claim, an owner check, a state transition) reads through it.
//!
//! The index lives in a state directory given by configuration (`<state>/hub-index-<sha256(root)[..16]>.json`),
//! written with the same temp-file-and-rename as the tree; without a state directory every read goes to the tree.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::layout::{HubError, Json, Obj, now_us, parse, read_json, resource_dir};

/// A modification younger than this is never trusted from the index.
pub const FRESH_US: i64 = 2_000_000;
/// The most entries an index keeps.
pub const MAX_ENTRIES: usize = 200_000;

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    mtime_ns: i128,
    len: u64,
    value: Json,
}

/// The read index of one hub tree.
#[derive(Debug, Default)]
pub struct Index {
    file: Option<PathBuf>,
    root: PathBuf,
    entries: BTreeMap<String, Entry>,
    changed: bool,
    /// Reads served from the index in this run (for tests and diagnostics).
    pub hits: usize,
    /// Reads that went to the tree.
    pub misses: usize,
}

fn stamp(path: &Path) -> Option<(i128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let ns = match mtime.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    Some((ns, meta.len()))
}

impl Index {
    /// An index for `root` kept in `state_dir`; `None` keeps nothing between runs.
    pub fn open(root: &Path, state_dir: Option<&Path>) -> Index {
        let file = state_dir.map(|d| {
            let key = resource_dir(&root.to_string_lossy());
            d.join(format!("hub-index-{}.json", &key[..16]))
        });
        let mut index = Index {
            file: file.clone(),
            root: root.to_path_buf(),
            ..Index::default()
        };
        if let Some(Json::Obj(o)) = file
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| parse(&t).ok())
            && o.get("version") == Some(&Json::Int("1".into()))
            && o.get("root").and_then(Json::as_str) == Some(&*root.to_string_lossy())
            && let Some(Json::Obj(entries)) = o.get("entries")
        {
            for (k, v) in &entries.0 {
                let Json::Arr(parts) = v else { continue };
                if let [Json::Int(m), Json::Int(l), value] = parts.as_slice()
                    && let (Ok(mtime_ns), Ok(len)) = (m.parse(), l.parse())
                {
                    index.entries.insert(
                        k.clone(),
                        Entry {
                            mtime_ns,
                            len,
                            value: value.clone(),
                        },
                    );
                }
            }
        }
        index
    }

    fn key(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }

    /// The JSON of `path`: from the index when its size and modification time are unchanged and not fresh, from
    /// the tree otherwise (the reference's `read`, with its retries and errors).
    pub fn read(&mut self, path: &Path) -> Result<Json, HubError> {
        let key = self.key(path);
        let before = stamp(path);
        if let (Some((mtime_ns, len)), Some(e)) = (before, self.entries.get(&key))
            && e.mtime_ns == mtime_ns
            && e.len == len
            && i128::from(now_us()) * 1000 - mtime_ns > i128::from(FRESH_US) * 1000
        {
            self.hits += 1;
            return Ok(e.value.clone());
        }
        self.misses += 1;
        let value = match read_json(path) {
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
                        mtime_ns: a.0,
                        len: a.1,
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

    /// Saves the index when it changed; a failure only costs the next run a scan.
    pub fn save(&mut self) {
        let Some(file) = self.file.clone() else { return };
        if !self.changed {
            return;
        }
        let mut entries = Obj::new();
        for (k, e) in &self.entries {
            entries.0.push((
                k.clone(),
                Json::Arr(vec![
                    Json::Int(e.mtime_ns.to_string()),
                    Json::Int(e.len.to_string()),
                    e.value.clone(),
                ]),
            ));
        }
        let doc = super::layout::obj(vec![
            ("version", Json::Int("1".into())),
            ("root", Json::Str(self.root.to_string_lossy().into_owned())),
            ("entries", Json::Obj(entries)),
        ]);
        if super::layout::write_json(&file, &doc).is_ok() {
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

    fn age(path: &Path, seconds: u64) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn an_entry_changed_behind_the_index_is_detected_and_rebuilt() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("hub");
        let state = tmp.path().join("state");
        let file = root.join("tasks/t1/state.json");
        write_json(&file, &obj(vec![("status", s("queued"))])).unwrap();
        age(&file, 60);
        let mut index = Index::open(&root, Some(&state));
        assert_eq!(index.read(&file).unwrap(), obj(vec![("status", s("queued"))]));
        index.save();
        let mut index = Index::open(&root, Some(&state));
        assert_eq!(index.read(&file).unwrap(), obj(vec![("status", s("queued"))]));
        assert_eq!((index.hits, index.misses), (1, 0), "served from the saved index");
        // Changed behind it: a different size and time.
        write_json(&file, &obj(vec![("status", s("done")), ("owner", s("a"))])).unwrap();
        age(&file, 30);
        assert_eq!(index.read(&file).unwrap()["status"], s("done"));
        assert_eq!(index.misses, 1, "rebuilt from the tree");
        // A fresh rewrite is never trusted, even with the same size and an unchanged time stamp resolution.
        write_json(&file, &obj(vec![("status", s("gone")), ("owner", s("b"))])).unwrap();
        assert_eq!(index.read(&file).unwrap()["status"], s("gone"));
        std::fs::remove_file(&file).unwrap();
        assert!(
            index.read(&file).unwrap_err().not_found(),
            "a removed file is not served"
        );
    }
}
