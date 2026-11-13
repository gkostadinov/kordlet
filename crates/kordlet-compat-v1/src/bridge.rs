//! The bridge release: Python workers hand over to the Rust worker through v1's own self-update (`ARCHITECTURE.md`
//! 11.5).
//!
//! A v1 worker installs a release when its heartbeat's `release` differs from its own digest; it downloads
//! `/api/v1/release/bundle`, checks the bundle's SHA-256 and recomputes the digest of what it extracted
//! (`swarmhub/release.py`). The bridge bundle is the complete v1 tree (`swarmhub/`, `scripts/`, `pyproject.toml`)
//! with `swarmhub/handover.py` and a pins file, `swarmhub/handover_pins.json`, naming the selected workers and the
//! SHA-256 of the `kordlet` binary per target. The existing digest check extends trust to the pins; the Rust binary
//! verifies its own signed manifest when it runs.
//!
//! Only the workers in the setting [`SELECTED_KEY`] see the bridge: for them the facade puts the bridge digest in
//! the heartbeat's `release` and serves the bridge on the release routes. Every other worker gets no release to
//! follow, so nothing happens to it. `handover.maybe_run()` does nothing unless the pins file lists the worker
//! itself. This file is a frozen safety surface (`frozen.d/`).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use kordlet_journal::Journal;
use kordlet_journal::cas::Sha256;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

/// What v1's release digest covers (`swarmhub/release.py` `ENTRIES`).
pub const ENTRIES: [&str; 3] = ["swarmhub", "scripts", "pyproject.toml"];
/// The pins file inside the bundle.
pub const PINS_FILE: &str = "swarmhub/handover_pins.json";
/// The handover script the bundle must carry.
pub const HANDOVER_FILE: &str = "swarmhub/handover.py";
/// The setting naming the workers that get the bridge.
pub const SELECTED_KEY: &str = "handover.selected";
/// The setting describing the published bridge.
pub const BRIDGE_KEY: &str = "handover.bridge";
/// v1's largest bundle (`release.MAX_BUNDLE`).
pub const MAX_BUNDLE: usize = 48 * 1024 * 1024;

/// One pinned binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedBinary {
    pub sha256: String,
    pub size: u64,
}

/// `swarmhub/handover_pins.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pins {
    /// The worker ids the handover runs on.
    pub workers: Vec<String>,
    /// The Rust release the binaries belong to.
    pub version: String,
    /// The binary per target triple.
    pub binaries: BTreeMap<String, PinnedBinary>,
    /// The release channel the binaries are downloaded from.
    #[serde(default = "fleet")]
    pub channel: String,
}

fn fleet() -> String {
    "fleet".to_string()
}

/// The published bridge, as `GET /api/v1/release` answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeInfo {
    /// The v1 digest of the bridge tree.
    pub version: String,
    pub bundle_sha256: String,
    pub size: u64,
}

/// A built bridge.
#[derive(Debug, Clone)]
pub struct Bridge {
    pub bytes: Vec<u8>,
    pub info: BridgeInfo,
}

/// Why a bridge was not built.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Io(String),
}

impl From<std::io::Error> for BridgeError {
    fn from(e: std::io::Error) -> Self {
        BridgeError::Io(e.to_string())
    }
}

/// The files of a v1 tree as v1 counts them: relative path, bytes, executable bit. Caches and compiled files are
/// left out, as `release._files` does.
pub fn tree_files(root: &Path) -> Result<Vec<(String, Vec<u8>, bool)>, BridgeError> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>, bool)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if entry.file_name() != "__pycache__" {
                    walk(root, &path, out)?;
                }
            } else if kind.is_file() {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
                if ext == "pyc" || ext == "pyo" {
                    continue;
                }
                let rel = path
                    .strip_prefix(root)
                    .map_err(std::io::Error::other)?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, std::fs::read(&path)?, executable(&path)));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for entry in ENTRIES {
        let path = root.join(entry);
        if path.is_file() {
            out.push((entry.to_string(), std::fs::read(&path)?, executable(&path)));
        } else if path.is_dir() {
            walk(root, &path, &mut out)?;
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// v1's `compute_version` over files sorted by relative path.
pub fn compute_version(files: &[(String, Vec<u8>, bool)]) -> String {
    let mut digest = sha2::Sha256::new();
    for (rel, bytes, _) in files {
        digest.update(rel.as_bytes());
        digest.update([0u8]);
        digest.update(sha2::Sha256::digest(bytes));
    }
    hex::encode(digest.finalize())
}

/// Builds the bridge from the v1 tree at `v1_root` (which must carry `swarmhub/handover.py`) and `pins`.
pub fn build(v1_root: &Path, pins: &Pins) -> Result<Bridge, BridgeError> {
    if pins.workers.is_empty() || pins.binaries.is_empty() {
        return Err(BridgeError::Invalid("the pins name no worker or no binary".into()));
    }
    let mut files: Vec<(String, Vec<u8>, bool)> = tree_files(v1_root)?
        .into_iter()
        .filter(|(rel, _, _)| rel != PINS_FILE)
        .collect();
    if !files.iter().any(|(rel, _, _)| rel == HANDOVER_FILE) {
        return Err(BridgeError::Invalid(format!(
            "{} has no {HANDOVER_FILE}",
            v1_root.display()
        )));
    }
    let pins_text = serde_json::to_vec_pretty(pins).map_err(|e| BridgeError::Invalid(e.to_string()))?;
    files.push((PINS_FILE.to_string(), pins_text, false));
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let version = compute_version(&files);
    let bytes = bundle(&files)?;
    if bytes.len() > MAX_BUNDLE {
        return Err(BridgeError::Invalid("the bridge is larger than v1 accepts".into()));
    }
    Ok(Bridge {
        info: BridgeInfo {
            version,
            bundle_sha256: hex::encode(sha2::Sha256::digest(&bytes)),
            size: bytes.len() as u64,
        },
        bytes,
    })
}

/// A reproducible tar.gz: sorted entries, time 0, modes 0755 or 0644, gzip time 0.
fn bundle(files: &[(String, Vec<u8>, bool)]) -> Result<Vec<u8>, BridgeError> {
    let mut archive = tar::Builder::new(Vec::new());
    for (rel, bytes, exec) in files {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mtime(0);
        header.set_mode(if *exec { 0o755 } else { 0o644 });
        header.set_entry_type(tar::EntryType::Regular);
        archive.append_data(&mut header, rel, bytes.as_slice())?;
    }
    let raw = archive.into_inner()?;
    let mut gz = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::default());
    gz.write_all(&raw)?;
    Ok(gz.finish()?)
}

/// Stores a built bridge: the bundle in the content store, its description in [`BRIDGE_KEY`].
pub fn publish(journal: &Journal, bridge: &Bridge) -> Result<(), BridgeError> {
    journal
        .cas()
        .put(&bridge.bytes)
        .map_err(|e| BridgeError::Io(e.to_string()))?;
    let value = serde_json::to_value(&bridge.info).map_err(|e| BridgeError::Invalid(e.to_string()))?;
    journal
        .writer()
        .submit(move |tx| tx.put_setting(BRIDGE_KEY, &value))
        .wait()
        .map(|_| ())
        .map_err(|e| BridgeError::Io(e.to_string()))
}

/// Chooses the workers that get the bridge (an empty list stops offering it).
pub fn select(journal: &Journal, workers: &[String]) -> Result<(), BridgeError> {
    let value = serde_json::to_value(workers).map_err(|e| BridgeError::Invalid(e.to_string()))?;
    journal
        .writer()
        .submit(move |tx| tx.put_setting(SELECTED_KEY, &value))
        .wait()
        .map(|_| ())
        .map_err(|e| BridgeError::Io(e.to_string()))
}

/// The bridge a worker is offered: the published one when the worker is selected.
pub fn offer(journal: &Journal, worker: &str) -> Option<BridgeInfo> {
    let read = journal.readers();
    let selected: Vec<String> = read
        .setting(SELECTED_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if !selected.iter().any(|w| w == worker) {
        return None;
    }
    read.setting(BRIDGE_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// The bundle bytes of an offered bridge.
pub fn bundle_bytes(journal: &Journal, info: &BridgeInfo) -> Option<Vec<u8>> {
    let digest = Sha256::from_hex(&info.bundle_sha256)?;
    journal.cas().get(&digest).ok().flatten()
}

/// Where a bridge build reads the v1 tree from by default: the pinned copy of the flip.
pub fn default_root(data_dir: &Path) -> PathBuf {
    data_dir.join(crate::flip::PINNED_SOURCE)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}
