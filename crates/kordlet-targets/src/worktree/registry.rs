//! The registries of checkouts this worker made: `job-worktrees.json` for the worker's own job worktrees and
//! `app-worktrees.json` for worktrees placed inside an owner's checkout. Both are JSON objects keyed by the
//! worktree path, in the format of v1's state directory, so a state directory written by one is read by the other.
//!
//! Ported from `swarmhub/worker.py:882-914` (`_registry`, `_record_worktree`, `_forget_worktree`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The registry of the worker's own job worktrees.
pub const JOB_WORKTREES: &str = "job-worktrees.json";
/// The registry of worktrees placed in an owner's checkout.
pub const APP_WORKTREES: &str = "app-worktrees.json";
/// The registry of warm worktrees (`WarmWorktrees`): card worktrees and gate checkouts of the projects' bare mirrors.
pub const WARM_WORKTREES: &str = "warm-worktrees.json";

/// What is recorded about one worktree. Unknown fields are kept so a newer or older writer loses nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Seconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<f64>,
    /// Seconds since the epoch; `None` while the job runs. The retention clock starts here.
    #[serde(default)]
    pub finished_at: Option<f64>,
    /// A checkout with uncommitted changes is retained: listed, never removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained: Option<bool>,
    /// The owner's checkout, for `app-worktrees.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Further fields: `branch`, the attempt's branch, which a warm worktree's entry always records and a job
    /// worktree's only when it is not the one its folder name gives (one built at an earlier attempt's path,
    /// `LeadSession`).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One state directory's registries. Reads and writes are serialised by a mutex and written atomically.
#[derive(Debug)]
pub struct Registry {
    dir: PathBuf,
    guard: Mutex<()>,
}

impl Registry {
    /// The registries under `state`.
    pub fn new(state: &Path) -> Self {
        Registry {
            dir: state.to_path_buf(),
            guard: Mutex::new(()),
        }
    }

    /// The state directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every entry of a registry; an unreadable, symlinked or malformed file reads as empty, and a malformed entry
    /// is skipped.
    pub fn load(&self, name: &str) -> BTreeMap<String, Entry> {
        let _held = lock(&self.guard);
        self.read(name)
    }

    fn read(&self, name: &str) -> BTreeMap<String, Entry> {
        let path = self.dir.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return BTreeMap::new();
        };
        if !meta.is_file() || meta.len() > 64 << 20 {
            return BTreeMap::new();
        }
        let Ok(Value::Object(map)) = std::fs::read_to_string(&path)
            .map_err(|_| ())
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|_| ()))
        else {
            return BTreeMap::new();
        };
        map.into_iter()
            .filter_map(|(key, value)| serde_json::from_value::<Entry>(value).ok().map(|entry| (key, entry)))
            .collect()
    }

    fn write(&self, name: &str, entries: &BTreeMap<String, Entry>) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(entries).map_err(std::io::Error::other)?;
        kordlet_proc::atomic_write(&self.dir.join(name), &bytes, true)
    }

    /// Creates or updates the entry of `path`: `update` sees the existing entry (or an empty one) and changes it.
    pub fn record(&self, name: &str, path: &Path, update: impl FnOnce(&mut Entry)) -> std::io::Result<()> {
        let _held = lock(&self.guard);
        let mut entries = self.read(name);
        update(entries.entry(path.to_string_lossy().into_owned()).or_default());
        self.write(name, &entries)
    }

    /// Drops the entry of `path`.
    pub fn forget(&self, name: &str, path: &str) -> std::io::Result<()> {
        let _held = lock(&self.guard);
        let mut entries = self.read(name);
        if entries.remove(path).is_some() {
            self.write(name, &entries)?;
        }
        Ok(())
    }

    /// Starts the retention clock of every unfinished entry of a job. Returns the paths of the job's entries, and
    /// whether any entry changed.
    pub fn finish_job(&self, name: &str, job_id: &str, now_s: f64) -> std::io::Result<(bool, Vec<(PathBuf, Entry)>)> {
        let _held = lock(&self.guard);
        let mut entries = self.read(name);
        let mut changed = false;
        for entry in entries.values_mut() {
            if entry.job_id.as_deref() == Some(job_id) && entry.finished_at.is_none() {
                entry.finished_at = Some(now_s);
                changed = true;
            }
        }
        if changed {
            self.write(name, &entries)?;
        }
        let mine = entries
            .into_iter()
            .filter(|(_, entry)| entry.job_id.as_deref() == Some(job_id))
            .map(|(path, entry)| (PathBuf::from(path), entry))
            .collect();
        Ok((changed, mine))
    }
}

fn lock(mutex: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_round_trip_and_keep_fields_they_do_not_know() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(JOB_WORKTREES),
            r#"{"/w/a":{"job_id":"j1","stage":"plan","created_at":5.5,"finished_at":null,"future":{"x":1}},"/w/bad":7}"#,
        )
        .unwrap();
        let registry = Registry::new(dir.path());
        assert_eq!(registry.load(JOB_WORKTREES).len(), 1);
        registry
            .record(JOB_WORKTREES, Path::new("/w/a"), |e| e.retained = Some(true))
            .unwrap();
        let (changed, mine) = registry.finish_job(JOB_WORKTREES, "j1", 9.0).unwrap();
        assert!(changed && mine.len() == 1);
        let text = std::fs::read_to_string(dir.path().join(JOB_WORKTREES)).unwrap();
        assert!(text.contains("\"future\"") && text.contains("\"finished_at\":9.0"));
        registry.forget(JOB_WORKTREES, "/w/a").unwrap();
        assert!(registry.load(JOB_WORKTREES).is_empty());
    }
}
