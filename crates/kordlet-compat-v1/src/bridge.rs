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
//!
//! **Only the owner hands a worker over** (`ARCHITECTURE.md` 11.5, BUILD_PLAN O-4), with `kordlet admin handover`,
//! over the controller's `handover` socket ([`service`]): like the admin socket it lives in the controller's private
//! run directory and admits only a peer running as the controller's own OS user, which no agent does under the
//! custody topology (`docs/v2/security.md`). Its ops ([`admin_op`]):
//!
//! | Request | Response |
//! |---|---|
//! | `{"op": "status"}` | `{"ok": true, "bridge", "pins", "selected"}` |
//! | `{"op": "build", "workers": [...], "channel"?}` | `{"ok": true, "bridge", "pins"}` |
//! | `{"op": "select", "workers": [...]}` | `{"ok": true, "selected"}` |
//! | `{"op": "clear"}` | `{"ok": true, "selected": []}` |
//!
//! `build` pins the channel's current signed release (`fleet` by default) for the named workers, which must be
//! enrolled, builds the bridge from the pinned v1 tree of the flip and publishes it. A request names no tree: the
//! socket builds only from `<data dir>/v1-handback/source`, and only while that tree still has the digest recorded
//! when it was pinned ([`record_pinned_digest`]). A bridge from another tree is built offline
//! (`kordlet admin handover build --v1-root`), never published through the socket. Publishing offers
//! it to nobody and withdraws any earlier offer: a worker gets a bridge only once the owner selects it, and only a
//! worker the published pins name can be selected. Nothing else in Kordlet calls [`select`].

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
/// The setting holding the published bridge's pins.
pub const PINS_KEY: &str = "handover.pins";
/// The handover socket's name inside the controller's run directory.
pub const ENDPOINT_NAME: &str = "handover";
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
    /// The pins the bundle carries.
    pub pins: Pins,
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
        pins: pins.clone(),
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

/// Stores a built bridge: the bundle in the content store, its description in [`BRIDGE_KEY`] and its pins in
/// [`PINS_KEY`]. The selection is emptied in the same transaction: a new bridge is offered to nobody until the owner
/// selects again.
pub fn publish(journal: &Journal, bridge: &Bridge) -> Result<(), BridgeError> {
    journal
        .cas()
        .put(&bridge.bytes)
        .map_err(|e| BridgeError::Io(e.to_string()))?;
    let value = serde_json::to_value(&bridge.info).map_err(|e| BridgeError::Invalid(e.to_string()))?;
    let pins = serde_json::to_value(&bridge.pins).map_err(|e| BridgeError::Invalid(e.to_string()))?;
    journal
        .writer()
        .submit(move |tx| {
            tx.put_setting(SELECTED_KEY, &serde_json::json!([]))?;
            tx.put_setting(PINS_KEY, &pins)?;
            tx.put_setting(BRIDGE_KEY, &value)
        })
        .wait()
        .map(|_| ())
        .map_err(|e| BridgeError::Io(e.to_string()))
}

fn setting<T: serde::de::DeserializeOwned>(journal: &Journal, key: &str) -> Option<T> {
    journal
        .readers()
        .setting(key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// The pins of the published bridge.
pub fn published_pins(journal: &Journal) -> Option<Pins> {
    setting(journal, PINS_KEY)
}

/// The workers the bridge is offered to.
pub fn selected(journal: &Journal) -> Vec<String> {
    setting(journal, SELECTED_KEY).unwrap_or_default()
}

/// Chooses the workers that get the bridge (an empty list stops offering it). Every worker named must be one the
/// published bridge's pins list: a bridge whose pins do not name a worker would update its tree for nothing.
pub fn select(journal: &Journal, workers: &[String]) -> Result<(), BridgeError> {
    let value = serde_json::to_value(workers).map_err(|e| BridgeError::Invalid(e.to_string()))?;
    let names = workers.to_vec();
    // The pins are checked in the writer's transaction, so a bridge published meanwhile is the one checked.
    journal
        .writer()
        .submit(move |tx| {
            if !names.is_empty() {
                let pins: Option<Pins> = tx.setting(PINS_KEY)?.and_then(|v| serde_json::from_value(v).ok());
                let Some(pins) = pins else {
                    return Ok(Err("no bridge is published: build one first".to_string()));
                };
                if let Some(w) = names.iter().find(|w| !pins.workers.contains(w)) {
                    return Ok(Err(format!(
                        "the published bridge does not pin worker {w}; build one that does"
                    )));
                }
            }
            tx.put_setting(SELECTED_KEY, &value)?;
            Ok(Ok(()))
        })
        .wait()
        .map_err(|e| BridgeError::Io(e.to_string()))?
        .value
        .map_err(BridgeError::Invalid)
}

/// The bridge a worker is offered: the published one when the worker is selected. Both settings are read in one
/// read transaction, so a bridge published between the two reads is never offered under an older selection.
pub fn offer(journal: &Journal, worker: &str) -> Option<BridgeInfo> {
    let (selected, bridge) = journal
        .readers()
        .with(|c| {
            let tx = c.unchecked_transaction()?;
            let selected = kordlet_journal::settings::get(&tx, SELECTED_KEY)?;
            let bridge = kordlet_journal::settings::get(&tx, BRIDGE_KEY)?;
            tx.finish()?;
            Ok((selected, bridge))
        })
        .ok()?;
    let selected: Vec<String> = selected
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if !selected.iter().any(|w| w == worker) {
        return None;
    }
    bridge.and_then(|v| serde_json::from_value(v).ok())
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

/// Where the digest of the pinned tree is recorded, beside it.
pub fn pinned_digest_path(data_dir: &Path) -> PathBuf {
    data_dir.join(format!("{}.digest", crate::flip::PINNED_SOURCE))
}

/// Records the v1 digest of the pinned tree (`compute_version` of what it holds), as `kordlet admin flip --pin` does
/// right after pinning. Answers the digest.
pub fn record_pinned_digest(data_dir: &Path) -> Result<String, BridgeError> {
    let digest = compute_version(&tree_files(&default_root(data_dir))?);
    kordlet_proc::atomic_write(&pinned_digest_path(data_dir), digest.as_bytes(), true)
        .map_err(|e| BridgeError::Io(e.to_string()))?;
    Ok(digest)
}

/// The pinned tree, when it still has the digest recorded when it was pinned.
pub fn checked_pinned_root(data_dir: &Path) -> Result<PathBuf, BridgeError> {
    let root = default_root(data_dir);
    let recorded = std::fs::read_to_string(pinned_digest_path(data_dir)).map_err(|_| {
        BridgeError::Invalid(
            "no digest of the pinned v1 tree was recorded when it was pinned: check the tree, then record it with \
             `kordlet admin handover record-pin`"
                .into(),
        )
    })?;
    let now = compute_version(&tree_files(&root)?);
    if recorded.trim() != now {
        return Err(BridgeError::Invalid(
            "the pinned v1 tree changed since it was pinned; no bridge is built from it".into(),
        ));
    }
    Ok(root)
}

/// The pins of a bridge for `workers`: the channel's current signed release, its version and one binary per target.
pub fn pins_from_release(journal: &Journal, workers: &[String], channel: &str) -> Result<Pins, BridgeError> {
    let signed = kordlet_controller::release::manifest(journal, channel)
        .map_err(|e| BridgeError::Io(e.to_string()))?
        .ok_or_else(|| BridgeError::Invalid(format!("no {channel} release is published to pin")))?;
    Ok(Pins {
        workers: workers.to_vec(),
        version: signed.manifest.version.clone(),
        binaries: signed
            .manifest
            .targets
            .iter()
            .map(|(triple, t)| {
                (
                    triple.clone(),
                    PinnedBinary {
                        sha256: t.sha256.clone(),
                        size: t.size,
                    },
                )
            })
            .collect(),
        channel: channel.to_string(),
    })
}

fn names(req: &serde_json::Value) -> Result<Vec<String>, BridgeError> {
    let list = req
        .get("workers")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| BridgeError::Invalid("workers is a list of worker ids".into()))?;
    let mut out = Vec::new();
    for w in list {
        let w = w
            .as_str()
            .filter(|w| !w.is_empty() && w.len() <= 128)
            .ok_or_else(|| BridgeError::Invalid("workers is a list of worker ids".into()))?;
        if !out.iter().any(|o: &String| o == w) {
            out.push(w.to_string());
        }
    }
    Ok(out)
}

/// One request of the handover socket (the table in the module docs). `enrolled` says whether a worker id is an
/// enrolled worker of this controller.
pub fn admin_op(journal: &Journal, enrolled: &dyn Fn(&str) -> bool, req: &serde_json::Value) -> serde_json::Value {
    use serde_json::json;
    let fail = |e: &dyn std::fmt::Display| json!({"ok": false, "error": e.to_string()});
    let state = |journal: &Journal| {
        json!({"ok": true,
            "bridge": setting::<BridgeInfo>(journal, BRIDGE_KEY),
            "pins": published_pins(journal),
            "selected": selected(journal)})
    };
    match req.get("op").and_then(serde_json::Value::as_str) {
        Some("status") => state(journal),
        Some("build") => {
            let workers = match names(req) {
                Ok(w) if !w.is_empty() => w,
                Ok(_) => return fail(&"name the workers the bridge is for"),
                Err(e) => return fail(&e),
            };
            if let Some(w) = workers.iter().find(|w| !enrolled(w)) {
                return fail(&format!("{w} is not an enrolled worker of this controller"));
            }
            let channel = req
                .get("channel")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("fleet");
            if req.get("v1_root").is_some() {
                return fail(&"the handover socket builds only from the flip's pinned v1 tree");
            }
            let built = checked_pinned_root(journal.dir())
                .and_then(|root| pins_from_release(journal, &workers, channel).map(|pins| (root, pins)))
                .and_then(|(root, pins)| build(&root, &pins))
                .and_then(|bridge| publish(journal, &bridge).map(|()| bridge));
            match built {
                Ok(_) => state(journal),
                Err(e) => fail(&e),
            }
        }
        Some("select") => match names(req).and_then(|w| select(journal, &w).map(|()| w)) {
            Ok(_) => state(journal),
            Err(e) => fail(&e),
        },
        Some("clear") => match select(journal, &[]) {
            Ok(()) => state(journal),
            Err(e) => fail(&e),
        },
        _ => fail(&"unknown handover op: status, build, select or clear"),
    }
}

/// The handover socket of a run directory.
pub fn endpoint(run_dir: &Path) -> kordlet_net::ipc::Endpoint {
    kordlet_net::ipc::Endpoint::in_dir(run_dir, ENDPOINT_NAME)
}

/// Sends one request to the handover socket in `run_dir` (`kordlet admin handover`).
pub fn call(run_dir: &Path, req: &serde_json::Value) -> Result<serde_json::Value, kordlet_net::ipc::IpcError> {
    kordlet_net::ipc::call_within(&endpoint(run_dir), req, std::time::Duration::from_secs(120))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: serves the handover socket in the controller's run directory, for a peer running as the
/// controller's own OS user only. `None` without a run directory, or when the socket cannot be bound.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let dir = deps.config.run_dir.clone()?;
    let listener = match kordlet_net::ipc::bind(&endpoint(&dir)) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "could not bind the handover socket; `kordlet admin handover` is unavailable");
            return None;
        }
    };
    let stopper = listener.stopper();
    let handle = deps.handle.clone();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("kordlet-handover-sock".into())
        .spawn(move || {
            kordlet_net::ipc::serve(
                listener,
                kordlet_net::ipc::PeerRule::same_user(),
                move |_peer: &kordlet_proc::PeerCred, req: serde_json::Value| {
                    let live = handle.live();
                    let enrolled = |w: &str| kordlet_domain::View::worker(&*live, w).is_some();
                    admin_op(handle.journal(), &enrolled, &req)
                },
            );
            let _ = done_tx.send(());
        });
    let thread = match spawned {
        Ok(t) => std::sync::Mutex::new(Some(t)),
        Err(e) => {
            tracing::error!(error = %e, "could not start the handover socket thread");
            return None;
        }
    };
    deps.handle.on_shutdown(Box::new(move || {
        stopper.stop();
        let t = thread.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(t) = t {
            let _ = t.join();
        }
    }));
    let task = tokio::spawn(async move {
        let _ = done_rx.await;
    });
    Some(kordlet_controller::ServiceHandle {
        name: "handover",
        state: None,
        task,
    })
}
