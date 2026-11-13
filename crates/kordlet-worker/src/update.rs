//! Self-update: installs a signed release as the launcher's `pending` version (`ARCHITECTURE.md` 10.3).
//!
//! When the worker is idle it asks its [`ReleaseSource`] for the published manifest. A manifest is installed only
//! when its signature verifies under the release key pinned at enrollment, its `sequence` is not below the installed
//! one (unless a signed rollback names it), it speaks a protocol this build speaks and the version never failed
//! before. Then the binary for this target is downloaded, its size and hash are checked, it is written to
//! `<install>/versions/<version>/`, it runs `self-check`, and only then is it recorded as `pending` in
//! `<install>/current.json`. The worker then exits; the launcher starts the pending version and reverts if it does not
//! commit. A worker never updates in the middle of an attempt: the caller asks only while idle.
//!
//! The launcher (`kordlet run-current`) reads the same checks from here. This file is a frozen safety surface
//! (`frozen.d/`).

use std::path::{Path, PathBuf};

use kordlet_secrets::sign::{self, PublicKey, Signature};
use kordlet_types::events::release::{
    self, Refusal, ReleaseManifest, RollbackManifest, SPOKEN_PROTOCOLS, SignedManifest, SignedRollback,
};
use serde_json::Value;

/// The launcher's state file.
pub const CURRENT_FILE: &str = "current.json";
/// The manifest kept beside each installed binary.
pub const RELEASE_FILE: &str = "release.json";
/// The largest manifest read.
pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

/// The target triple of this build.
pub fn this_target() -> String {
    let arch = std::env::consts::ARCH;
    match std::env::consts::OS {
        "macos" => format!("{arch}-apple-darwin"),
        "windows" => format!("{arch}-pc-windows-gnu"),
        "linux" => format!("{arch}-unknown-linux-musl"),
        other => format!("{arch}-unknown-{other}"),
    }
}

/// The binary of a version in an install directory.
pub fn binary(install: &Path, version: &str) -> PathBuf {
    let name = if cfg!(windows) { "kordlet.exe" } else { "kordlet" };
    install.join("versions").join(version).join(name)
}

/// Whether a signed manifest's signature verifies under `key`.
pub fn verify(signed: &SignedManifest, key: &PublicKey) -> bool {
    Signature::from_hex(&signed.signature)
        .is_some_and(|sig| sign::verify(key, sign::RELEASE, &signed.manifest.signing_bytes(), &sig))
}

/// The rollbacks whose signatures verify under `key`; the others are dropped.
pub fn verified_rollbacks(rollbacks: &[SignedRollback], key: &PublicKey) -> Vec<RollbackManifest> {
    rollbacks
        .iter()
        .filter(|r| {
            Signature::from_hex(&r.signature)
                .is_some_and(|sig| sign::verify(key, sign::RELEASE, &r.rollback.signing_bytes(), &sig))
        })
        .map(|r| r.rollback.clone())
        .collect()
}

/// What the installation knows when it decides about a manifest.
pub struct Installed<'a> {
    /// The pinned release key.
    pub key: &'a PublicKey,
    /// The sequence of the installed release.
    pub sequence: u64,
    /// Versions that failed and are never retried.
    pub failed: &'a [String],
    pub rollbacks: &'a [SignedRollback],
}

/// Decides whether `signed` may be installed, before its binary is downloaded.
pub fn accept(signed: &SignedManifest, installed: &Installed<'_>) -> Result<(), Refusal> {
    if !verify(signed, installed.key) {
        return Err(Refusal::BadSignature);
    }
    let manifest = &signed.manifest;
    if installed.failed.contains(&manifest.version) {
        return Err(Refusal::FailedBefore(manifest.version.clone()));
    }
    release::accept_sequence(
        manifest,
        installed.sequence,
        &verified_rollbacks(installed.rollbacks, installed.key),
    )?;
    if !manifest.speaks_any(SPOKEN_PROTOCOLS) {
        return Err(Refusal::NoProtocol(SPOKEN_PROTOCOLS.to_vec()));
    }
    Ok(())
}

/// Checks a downloaded binary for this target against an accepted manifest.
pub fn check_binary(manifest: &ReleaseManifest, bytes: &[u8]) -> Result<(), Refusal> {
    release::check_binary(manifest, &this_target(), bytes)
}

/// Where releases come from: the controller's `/api/v2/release/` in production.
pub trait ReleaseSource {
    /// The published manifest, or `None` when nothing is published.
    fn manifest(&self) -> Result<Option<SignedManifest>, String>;
    /// Signed rollbacks the controller publishes.
    fn rollbacks(&self) -> Result<Vec<SignedRollback>, String> {
        Ok(Vec::new())
    }
    /// The binary of a target.
    fn artifact(&self, triple: &str) -> Result<Vec<u8>, String>;
}

/// The controller's `/api/v2/release/` over HTTP through `kordlet-net`, with the worker's token. Blocks on the
/// runtime handle, so it is called from a plain thread.
pub struct HttpSource {
    grant: kordlet_net::LiveGrant,
    client: kordlet_net::Client,
    base: String,
    token: String,
    channel: String,
    runtime: tokio::runtime::Handle,
}

/// The largest binary downloaded.
pub const MAX_ARTIFACT_BYTES: usize = 512 * 1024 * 1024;

impl HttpSource {
    /// A source at `base` (the worker's validated controller URL) on `channel`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        grant: kordlet_net::LiveGrant,
        base: &str,
        token: String,
        channel: &str,
        allow_http_host: Option<(String, Option<u16>)>,
        ca_pem: Option<Vec<u8>>,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, kordlet_net::NetError> {
        let mut policy = kordlet_net::NetPolicy::new()
            .with_timeout(std::time::Duration::from_secs(600))
            .with_max_body(MAX_ARTIFACT_BYTES)
            .with_user_agent("kordlet-worker-update");
        if let Some((host, port)) = allow_http_host {
            policy = policy.allow_http(&host, port);
        }
        if let Some(pem) = ca_pem {
            policy = policy.with_ca_pem(pem);
        }
        Ok(HttpSource {
            grant,
            client: kordlet_net::Client::try_new(policy)?,
            base: base.trim_end_matches('/').to_string(),
            token,
            channel: channel.to_string(),
            runtime,
        })
    }

    /// GETs a release path; `None` on 404.
    fn get(&self, path: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
        let url = format!("{}{path}", self.base);
        let req = kordlet_net::Request::get(&url)
            .and_then(|r| r.bearer(&self.token))
            .map_err(|e| e.to_string())?
            .max_body(max);
        let resp = self
            .runtime
            .block_on(self.client.send(&self.grant, req))
            .map_err(|e| e.to_string())?;
        match resp.status.as_u16() {
            200 => Ok(Some(resp.body.to_vec())),
            404 => Ok(None),
            status => Err(format!("the controller answered {status}")),
        }
    }
}

impl ReleaseSource for HttpSource {
    fn manifest(&self) -> Result<Option<SignedManifest>, String> {
        let path = format!("/api/v2/release/manifest?channel={}", self.channel);
        match self.get(&path, MAX_MANIFEST_BYTES as usize)? {
            Some(body) => serde_json::from_slice(&body).map(Some).map_err(|e| e.to_string()),
            None => Ok(None),
        }
    }

    fn rollbacks(&self) -> Result<Vec<SignedRollback>, String> {
        match self.get("/api/v2/release/rollbacks", MAX_MANIFEST_BYTES as usize)? {
            Some(body) => serde_json::from_slice(&body).map_err(|e| e.to_string()),
            None => Ok(Vec::new()),
        }
    }

    fn artifact(&self, triple: &str) -> Result<Vec<u8>, String> {
        let path = format!("/api/v2/release/artifact/{triple}?channel={}", self.channel);
        self.get(&path, MAX_ARTIFACT_BYTES)?
            .ok_or_else(|| format!("the controller has no binary for {triple}"))
    }
}

/// Why an update did not happen.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("{0}")]
    Refused(#[from] Refusal),
    #[error("the release source: {0}")]
    Source(String),
    #[error("the new version's self-check failed: {0}")]
    SelfCheck(String),
    #[error("{0}")]
    Io(String),
}

impl From<std::io::Error> for UpdateError {
    fn from(e: std::io::Error) -> Self {
        UpdateError::Io(e.to_string())
    }
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// Nothing newer is published (or the published one is the installed one).
    UpToDate,
    /// The version is installed and recorded as `pending`; the worker should exit.
    Staged { version: String },
}

/// The launcher state the updater reads and changes: `current`, `pending` and `failed` of `current.json`. Fields it
/// does not know are kept.
fn load_state(install: &Path) -> Result<Value, UpdateError> {
    match std::fs::read(install.join(CURRENT_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| UpdateError::Io(format!("current.json: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Default::default())),
        Err(e) => Err(e.into()),
    }
}

/// The manifest of an installed version, if it kept one.
pub fn installed_manifest(install: &Path, version: &str) -> Option<ReleaseManifest> {
    let path = install.join("versions").join(version).join(RELEASE_FILE);
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let signed: SignedManifest = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some(signed.manifest)
}

/// Checks the source and, when a newer accepted release is there, stages it. `self_check` runs the new binary's
/// `self-check` and answers whether it passed.
pub fn check(
    install: &Path,
    key: &PublicKey,
    source: &dyn ReleaseSource,
    self_check: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<Checked, UpdateError> {
    let Some(signed) = source.manifest().map_err(UpdateError::Source)? else {
        return Ok(Checked::UpToDate);
    };
    let state = load_state(install)?;
    let current = state.get("current").and_then(Value::as_str).map(str::to_string);
    if current.as_deref() == Some(signed.manifest.version.as_str())
        || state.get("pending").and_then(Value::as_str) == Some(signed.manifest.version.as_str())
    {
        return Ok(Checked::UpToDate);
    }
    let failed: Vec<String> = state
        .get("failed")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let sequence = current
        .as_deref()
        .and_then(|v| installed_manifest(install, v))
        .map_or(0, |m| m.sequence);
    let rollbacks = if signed.manifest.sequence < sequence {
        source.rollbacks().map_err(UpdateError::Source)?
    } else {
        Vec::new()
    };
    accept(
        &signed,
        &Installed {
            key,
            sequence,
            failed: &failed,
            rollbacks: &rollbacks,
        },
    )?;
    let bytes = source.artifact(&this_target()).map_err(UpdateError::Source)?;
    check_binary(&signed.manifest, &bytes)?;
    let version = signed.manifest.version.clone();
    let path = install_binary(install, &signed, &bytes)?;
    if let Err(e) = self_check(&path) {
        return Err(UpdateError::SelfCheck(e));
    }
    set_pending(install, &version)?;
    Ok(Checked::Staged { version })
}

/// Writes the binary (executable) and its manifest under `versions/<version>/`.
fn install_binary(install: &Path, signed: &SignedManifest, bytes: &[u8]) -> Result<PathBuf, UpdateError> {
    let version = &signed.manifest.version;
    if version.is_empty() || version.contains(['/', '\\']) || version.starts_with('.') {
        return Err(UpdateError::Io(format!("version {version:?} is not a directory name")));
    }
    let path = binary(install, version);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    kordlet_proc::atomic_write(&path, bytes, false)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    let manifest = serde_json::to_vec_pretty(signed).map_err(|e| UpdateError::Io(e.to_string()))?;
    kordlet_proc::atomic_write(
        &install.join("versions").join(version).join(RELEASE_FILE),
        &manifest,
        false,
    )?;
    Ok(path)
}

/// Records `version` as `pending` in `current.json`, keeping every other field.
pub fn set_pending(install: &Path, version: &str) -> Result<(), UpdateError> {
    let mut state = load_state(install)?;
    if let Value::Object(map) = &mut state {
        map.insert("pending".into(), Value::String(version.to_string()));
    }
    let bytes = serde_json::to_vec_pretty(&state).map_err(|e| UpdateError::Io(e.to_string()))?;
    kordlet_proc::atomic_write(&install.join(CURRENT_FILE), &bytes, false)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use kordlet_secrets::sign::Signer;
    use kordlet_types::events::release::ReleaseTarget;
    use serde_json::json;

    use super::*;

    pub(crate) fn manifest(version: &str, sequence: u64, binary: &[u8]) -> ReleaseManifest {
        ReleaseManifest {
            version: version.into(),
            sequence,
            targets: BTreeMap::from([(
                this_target(),
                ReleaseTarget {
                    sha256: kordlet_types::hash::sha256_hex(binary),
                    size: binary.len() as u64,
                },
            )]),
            min_launcher: "0.0.0".into(),
            protocols: vec![1],
        }
    }

    pub(crate) fn signed(signer: &Signer, manifest: ReleaseManifest) -> SignedManifest {
        let signature = signer.sign(sign::RELEASE, &manifest.signing_bytes()).to_hex();
        SignedManifest { manifest, signature }
    }

    struct Source {
        manifest: Option<SignedManifest>,
        rollbacks: Vec<SignedRollback>,
        binary: Vec<u8>,
        downloads: Cell<usize>,
    }

    impl ReleaseSource for Source {
        fn manifest(&self) -> Result<Option<SignedManifest>, String> {
            Ok(self.manifest.clone())
        }
        fn rollbacks(&self) -> Result<Vec<SignedRollback>, String> {
            Ok(self.rollbacks.clone())
        }
        fn artifact(&self, _triple: &str) -> Result<Vec<u8>, String> {
            self.downloads.set(self.downloads.get() + 1);
            Ok(self.binary.clone())
        }
    }

    fn source(manifest: Option<SignedManifest>, binary: &[u8]) -> Source {
        Source {
            manifest,
            rollbacks: Vec::new(),
            binary: binary.to_vec(),
            downloads: Cell::new(0),
        }
    }

    fn installed_at(install: &Path, signer: &Signer, version: &str, sequence: u64) {
        let s = signed(signer, manifest(version, sequence, b"old"));
        install_binary(install, &s, b"old").unwrap();
        let state = json!({"current": version, "committed": version, "previous": null, "pending": null,
                           "failed": ["2.0.9"], "backup": null});
        std::fs::write(install.join(CURRENT_FILE), serde_json::to_vec(&state).unwrap()).unwrap();
    }

    fn passes(_: &Path) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn a_newer_signed_release_is_downloaded_checked_installed_and_left_pending() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_seed(&[1; 32]);
        installed_at(dir.path(), &signer, "2.0.1", 1);
        let src = source(
            Some(signed(&signer, manifest("2.0.2", 2, b"new binary"))),
            b"new binary",
        );
        let got = check(dir.path(), &signer.public_key(), &src, &passes).unwrap();
        assert_eq!(
            got,
            Checked::Staged {
                version: "2.0.2".into()
            }
        );
        assert_eq!(std::fs::read(binary(dir.path(), "2.0.2")).unwrap(), b"new binary");
        let state: Value = serde_json::from_slice(&std::fs::read(dir.path().join(CURRENT_FILE)).unwrap()).unwrap();
        assert_eq!(state["pending"], "2.0.2");
        assert_eq!(state["current"], "2.0.1", "the launcher, not the updater, switches");
        assert_eq!(state["failed"], json!(["2.0.9"]), "other fields are kept");
        // Asked again, nothing more happens.
        assert_eq!(
            check(dir.path(), &signer.public_key(), &src, &passes).unwrap(),
            Checked::UpToDate
        );
    }

    #[test]
    fn a_tampered_or_older_or_failed_release_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_seed(&[1; 32]);
        let key = signer.public_key();
        installed_at(dir.path(), &signer, "2.0.5", 5);
        let mut tampered = signed(&signer, manifest("2.0.6", 6, b"good"));
        tampered
            .manifest
            .targets
            .values_mut()
            .for_each(|t| t.sha256 = kordlet_types::hash::sha256_hex(b"evil"));
        let src = source(Some(tampered), b"evil");
        assert!(matches!(
            check(dir.path(), &key, &src, &passes),
            Err(UpdateError::Refused(Refusal::BadSignature))
        ));
        assert_eq!(src.downloads.get(), 0);
        let older = source(Some(signed(&signer, manifest("2.0.4", 4, b"x"))), b"x");
        assert!(matches!(
            check(dir.path(), &key, &older, &passes),
            Err(UpdateError::Refused(Refusal::LowerSequence { .. }))
        ));
        let failed = source(Some(signed(&signer, manifest("2.0.9", 9, b"x"))), b"x");
        assert!(matches!(
            check(dir.path(), &key, &failed, &passes),
            Err(UpdateError::Refused(Refusal::FailedBefore(_)))
        ));
        // A correctly signed manifest whose binary was swapped in transit.
        let swapped = source(Some(signed(&signer, manifest("2.0.6", 6, b"good"))), b"evil");
        assert!(matches!(
            check(dir.path(), &key, &swapped, &passes),
            Err(UpdateError::Refused(Refusal::WrongHash | Refusal::WrongSize { .. }))
        ));
        assert!(!binary(dir.path(), "2.0.6").exists());
        let state: Value = serde_json::from_slice(&std::fs::read(dir.path().join(CURRENT_FILE)).unwrap()).unwrap();
        assert!(state["pending"].is_null());
    }

    #[test]
    fn a_signed_rollback_lets_an_older_release_in_and_a_failed_self_check_never_sets_pending() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_seed(&[1; 32]);
        let key = signer.public_key();
        installed_at(dir.path(), &signer, "2.0.5", 5);
        let rollback = RollbackManifest {
            to_sequence: 4,
            to_version: "2.0.4".into(),
            reason: "regression".into(),
        };
        let mut src = source(Some(signed(&signer, manifest("2.0.4", 4, b"older"))), b"older");
        src.rollbacks = vec![SignedRollback {
            signature: signer.sign(sign::RELEASE, &rollback.signing_bytes()).to_hex(),
            rollback,
        }];
        let broken = |_: &Path| Err("cannot open state".to_string());
        assert!(matches!(
            check(dir.path(), &key, &src, &broken),
            Err(UpdateError::SelfCheck(_))
        ));
        let state: Value = serde_json::from_slice(&std::fs::read(dir.path().join(CURRENT_FILE)).unwrap()).unwrap();
        assert!(state["pending"].is_null());
        assert_eq!(
            check(dir.path(), &key, &src, &passes).unwrap(),
            Checked::Staged {
                version: "2.0.4".into()
            }
        );
        let mut forged = src;
        forged.rollbacks[0].signature = Signer::from_seed(&[9; 32])
            .sign(sign::RELEASE, &forged.rollbacks[0].rollback.signing_bytes())
            .to_hex();
        // Back to 2.0.5 installed with nothing pending: a rollback signed by another key does not count.
        std::fs::remove_dir_all(dir.path().join("versions/2.0.4")).unwrap();
        installed_at(dir.path(), &signer, "2.0.5", 5);
        assert!(matches!(
            check(dir.path(), &key, &forged, &passes),
            Err(UpdateError::Refused(Refusal::LowerSequence { .. }))
        ));
    }

    #[test]
    fn a_version_name_cannot_leave_the_versions_directory() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_seed(&[1; 32]);
        let src = source(Some(signed(&signer, manifest("../escape", 1, b"x"))), b"x");
        assert!(matches!(
            check(dir.path(), &signer.public_key(), &src, &passes),
            Err(UpdateError::Io(_))
        ));
    }
}
