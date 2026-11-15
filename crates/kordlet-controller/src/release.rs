//! The release service: publishes signed releases on two channels and signs fleet releases only under custody
//! (`ARCHITECTURE.md` 10.2, 10.3).
//!
//! - `staging` releases are signed elsewhere with the staging key that only the staging controller and the canary
//!   worker trust, and published here as they are.
//! - `fleet` releases are signed here and nowhere else, by the custody port ([`Custody`]), and only when: custody
//!   isolation is `isolated`; the build attestation is of a commit on `main` whose `cargo xtask ci` passed; an
//!   independent rebuild by another builder produced the same hashes; every target's hash equals both; and an
//!   approved `release_sign` approval is bound to the manifest's hash, unless the private setting
//!   `rollout.build_mode` is true while the compat window is open (build mode skips the tap and nothing else).
//!
//! Publishing checks every binary against its manifest entry and puts it in the content-addressed store. The
//! published manifest of a channel is a setting; `release.published` and `release.signing_refused` are journaled.
//!
//! **Custody isolation fact.** At start the service computes `custody_isolation` from the local check (the custody
//! store and the eval directory against the uid agents run as), journals `release.custody_checked` when it changed
//! and keeps it in the setting [`CUSTODY_KEY`]; it does so only once this controller holds the write authority. On a host where agents run as the controller's own user it is
//! `shared_user`, and fleet signing is refused.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kordlet_journal::Journal;
use kordlet_journal::cas::Sha256;
use kordlet_journal::settings::COMPAT_WINDOW_OPEN;
use kordlet_secrets::custody::{CustodyCheck, CustodyIsolation};
use kordlet_types::events::release::{
    CustodyChecked, Published, ReleaseEvent, ReleaseManifest, SignedManifest, SignedRollback, SigningRefused,
};
use kordlet_types::{Event, NewEvent, TsUs};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The channels.
pub const CHANNELS: [&str; 2] = ["staging", "fleet"];
/// The stream of release events.
pub const STREAM: &str = "release";
/// The setting that holds the custody isolation fact.
pub const CUSTODY_KEY: &str = "release.custody_isolation";
/// The private setting that turns on build mode.
pub const BUILD_MODE_KEY: &str = "rollout.build_mode";
/// The setting that holds the published signed rollbacks.
pub const ROLLBACKS_KEY: &str = "release.rollbacks";
/// The approval kind a fleet release needs.
pub const APPROVAL_KIND: &str = "release_sign";
/// The largest binary published.
pub const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

/// The setting that holds a channel's published manifest.
pub fn channel_key(channel: &str) -> String {
    format!("release.channel.{channel}")
}

/// Why a release was not published or signed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    #[error("unknown channel {0:?}")]
    Channel(String),
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Storage(String),
}

impl From<kordlet_journal::JournalError> for ReleaseError {
    fn from(e: kordlet_journal::JournalError) -> Self {
        ReleaseError::Storage(e.to_string())
    }
}

/// What a builder attests about one build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    pub commit: String,
    pub branch: String,
    /// Whether `cargo xtask ci` passed on this commit.
    pub ci_passed: bool,
    /// Who built it (a builder id); the independent rebuild must name another.
    pub builder: String,
    /// The sha256 of each target's binary.
    pub hashes: BTreeMap<String, String>,
}

/// A request to sign a fleet release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignRequest {
    pub manifest: ReleaseManifest,
    pub build: Attestation,
    pub rebuild: Attestation,
    /// Where each target's binary is, on the controller host.
    pub artifacts: BTreeMap<String, PathBuf>,
}

/// The custody store: its isolation, and the fleet key that signs inside it.
pub trait Custody {
    fn isolation(&self) -> CustodyIsolation;
    /// Signs `bytes` under `kordlet/release/v1` with the fleet key; answers the signature in hex.
    fn sign(&self, bytes: &[u8]) -> Result<String, String>;
}

/// Answers whether an approval of `kind` bound to `subject` is approved.
pub trait Approvals {
    fn approved(&self, kind: &str, subject: &str) -> bool;
}

/// No approvals system: nothing is approved.
pub struct NoApprovals;

impl Approvals for NoApprovals {
    fn approved(&self, _kind: &str, _subject: &str) -> bool {
        false
    }
}

/// The production custody port until the custody process holds a fleet key: the isolation the local check found,
/// and no key, so every fleet signing is refused.
pub struct LocalCustody(pub CustodyCheck);

impl Custody for LocalCustody {
    fn isolation(&self) -> CustodyIsolation {
        self.0.isolation
    }

    fn sign(&self, _bytes: &[u8]) -> Result<String, String> {
        Err("the custody store holds no fleet key".to_string())
    }
}

fn check_channel(channel: &str) -> Result<(), ReleaseError> {
    if CHANNELS.contains(&channel) {
        Ok(())
    } else {
        Err(ReleaseError::Channel(channel.to_string()))
    }
}

/// The published manifest of a channel.
pub fn manifest(journal: &Journal, channel: &str) -> Result<Option<SignedManifest>, ReleaseError> {
    check_channel(channel)?;
    Ok(journal
        .readers()
        .setting(&channel_key(channel))?
        .and_then(|v| serde_json::from_value(v).ok()))
}

/// The published binary of a channel's target.
pub fn artifact(journal: &Journal, channel: &str, triple: &str) -> Result<Option<Vec<u8>>, ReleaseError> {
    let Some(signed) = manifest(journal, channel)? else {
        return Ok(None);
    };
    let Some(target) = signed.manifest.target(triple) else {
        return Ok(None);
    };
    let Some(digest) = Sha256::from_hex(&target.sha256) else {
        return Ok(None);
    };
    Ok(journal.cas().get(&digest)?)
}

/// The published signed rollbacks.
pub fn rollbacks(journal: &Journal) -> Result<Vec<SignedRollback>, ReleaseError> {
    Ok(journal
        .readers()
        .setting(ROLLBACKS_KEY)?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Checks each target's binary against the manifest and puts it in the store.
fn store_artifacts(
    journal: &Journal,
    manifest: &ReleaseManifest,
    artifacts: &BTreeMap<String, PathBuf>,
) -> Result<(), ReleaseError> {
    if manifest.targets.is_empty() {
        return Err(ReleaseError::Refused("the manifest names no target".into()));
    }
    for (triple, target) in &manifest.targets {
        let path = artifacts
            .get(triple)
            .ok_or_else(|| ReleaseError::Refused(format!("no binary for {triple}")))?;
        let size = std::fs::metadata(path)
            .map_err(|e| ReleaseError::Refused(format!("cannot read the binary for {triple}: {}", e.kind())))?
            .len();
        if size != target.size || size > MAX_ARTIFACT_BYTES {
            return Err(ReleaseError::Refused(format!(
                "the binary for {triple} is {size} bytes, the manifest says {}",
                target.size
            )));
        }
        let want = Sha256::from_hex(&target.sha256)
            .ok_or_else(|| ReleaseError::Refused(format!("the hash of {triple} is not hex")))?;
        journal
            .cas()
            .put_link_verified(path, &want)
            .map_err(|_| ReleaseError::Refused(format!("the binary for {triple} does not have the manifest's hash")))?;
    }
    Ok(())
}

fn journal_event(journal: &Journal, event: ReleaseEvent, actor: &str, now: TsUs) -> Result<(), ReleaseError> {
    let actor = actor.to_string();
    journal
        .writer()
        .submit(move |tx| {
            tx.append(
                vec![NewEvent {
                    stream: STREAM.to_string(),
                    event: Event::Release(event),
                    actor,
                    cause: None,
                    corr: None,
                }],
                now,
            )
            .map(|_| ())
        })
        .wait()
        .map_err(|e| ReleaseError::Storage(e.to_string()))?;
    Ok(())
}

fn publish_unchecked(
    journal: &Journal,
    channel: &str,
    signed: &SignedManifest,
    build_mode: bool,
    actor: &str,
    now: TsUs,
) -> Result<(), ReleaseError> {
    let value = serde_json::to_value(signed).map_err(|e| ReleaseError::Storage(e.to_string()))?;
    let event = Published {
        channel: channel.to_string(),
        version: signed.manifest.version.clone(),
        sequence: signed.manifest.sequence,
        manifest_sha256: signed.manifest.sha256(),
        build_mode,
    };
    let key = channel_key(channel);
    let actor = actor.to_string();
    journal
        .writer()
        .submit(move |tx| {
            tx.put_setting(&key, &value)?;
            tx.append(
                vec![NewEvent {
                    stream: STREAM.to_string(),
                    event: Event::Release(ReleaseEvent::Published(event)),
                    actor,
                    cause: None,
                    corr: None,
                }],
                now,
            )
            .map(|_| ())
        })
        .wait()
        .map_err(|e| ReleaseError::Storage(e.to_string()))?;
    Ok(())
}

/// Publishes a staging release signed elsewhere, after checking its binaries. A fleet release is published only by
/// [`sign_fleet`].
pub fn publish_staging(
    journal: &Journal,
    signed: &SignedManifest,
    artifacts: &BTreeMap<String, PathBuf>,
    actor: &str,
    now: TsUs,
) -> Result<(), ReleaseError> {
    store_artifacts(journal, &signed.manifest, artifacts)?;
    publish_unchecked(journal, "staging", signed, false, actor, now)
}

/// Whether build mode may skip the approval: the setting is true and the compat window is open.
pub fn build_mode(journal: &Journal) -> Result<bool, ReleaseError> {
    let read = journal.readers();
    Ok(read.setting(BUILD_MODE_KEY)? == Some(Value::Bool(true))
        && read.setting(COMPAT_WINDOW_OPEN)? == Some(Value::Bool(true)))
}

/// Every reason a fleet request fails its checks, before any approval or signing.
fn fleet_checks(req: &SignRequest, custody: &dyn Custody) -> Result<(), String> {
    if custody.isolation() != CustodyIsolation::Isolated {
        return Err("custody isolation is shared_user: fleet releases are not signed on this host".into());
    }
    let build = &req.build;
    if build.branch != "main" || !build.ci_passed {
        return Err("the build is not of a commit on main whose cargo xtask ci passed".into());
    }
    if req.rebuild.builder == build.builder || req.rebuild.builder.is_empty() {
        return Err("the rebuild is not independent of the build".into());
    }
    if req.rebuild.commit != build.commit {
        return Err("the rebuild is of another commit".into());
    }
    for (triple, target) in &req.manifest.targets {
        let built = build.hashes.get(triple);
        let rebuilt = req.rebuild.hashes.get(triple);
        if built != Some(&target.sha256) || rebuilt != Some(&target.sha256) {
            return Err(format!(
                "the hash of {triple} differs between the manifest, the build and the rebuild"
            ));
        }
    }
    Ok(())
}

/// Signs and publishes a fleet release, or refuses and journals why.
pub fn sign_fleet(
    journal: &Journal,
    req: &SignRequest,
    custody: &dyn Custody,
    approvals: &dyn Approvals,
    actor: &str,
    now: TsUs,
) -> Result<SignedManifest, ReleaseError> {
    let sha = req.manifest.sha256();
    let outcome = (|| -> Result<(SignedManifest, bool), String> {
        fleet_checks(req, custody)?;
        let approved = approvals.approved(APPROVAL_KIND, &sha);
        let build_mode = !approved && build_mode(journal).map_err(|e| e.to_string())?;
        if !approved && !build_mode {
            return Err("no approved release_sign approval is bound to this manifest".into());
        }
        store_artifacts(journal, &req.manifest, &req.artifacts).map_err(|e| e.to_string())?;
        let signature = custody.sign(&req.manifest.signing_bytes())?;
        Ok((
            SignedManifest {
                manifest: req.manifest.clone(),
                signature,
            },
            build_mode,
        ))
    })();
    match outcome {
        Ok((signed, build_mode)) => {
            publish_unchecked(journal, "fleet", &signed, build_mode, actor, now)?;
            Ok(signed)
        }
        Err(reason) => {
            journal_event(
                journal,
                ReleaseEvent::SigningRefused(SigningRefused {
                    channel: "fleet".into(),
                    version: req.manifest.version.clone(),
                    manifest_sha256: sha,
                    reason: reason.clone(),
                }),
                actor,
                now,
            )?;
            Err(ReleaseError::Refused(reason))
        }
    }
}

/// The OS users agent enrollments run as on this host, as the owner declared them (`custody.host_agent_uids`). Unset,
/// the controller's own user counts as one: a worker may run beside it under the same user.
static HOST_AGENT_UIDS: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();

/// Sets [`HOST_AGENT_UIDS`] once, at start. The owner's declaration: on a host where every agent runs under its own
/// user (a dedicated worker user), the controller's user can own the custody store.
pub fn set_host_agent_uids(uids: Vec<u32>) {
    let _ = HOST_AGENT_UIDS.set(uids);
}

/// The custody check of this host: the custody store and the eval directory of the data directory against the uids
/// agent enrollments here run as ([`HOST_AGENT_UIDS`], or else the controller's own user).
pub fn local_custody(data_dir: &Path) -> CustodyCheck {
    #[cfg(unix)]
    let agents = HOST_AGENT_UIDS
        .get()
        .cloned()
        .unwrap_or_else(|| vec![kordlet_proc::posix::euid()]);
    #[cfg(not(unix))]
    let agents: Vec<u32> = Vec::new();
    local_custody_with(data_dir, &agents)
}

/// [`local_custody`] against the given agent uids.
pub fn local_custody_with(data_dir: &Path, agent_uids: &[u32]) -> CustodyCheck {
    kordlet_secrets::custody::local_check(&data_dir.join("custody"), &data_dir.join("eval"), agent_uids)
}

/// Journals the custody fact when it changed; answers the current one.
pub fn record_custody(journal: &Journal, check: CustodyCheck, now: TsUs) -> Result<CustodyIsolation, ReleaseError> {
    let value = serde_json::to_value(check).map_err(|e| ReleaseError::Storage(e.to_string()))?;
    use kordlet_domain::sched::eligible::{CUSTODY_FACT, CUSTODY_ID, CUSTODY_KIND};
    let unchanged = journal.readers().setting(CUSTODY_KEY)?.as_ref() == Some(&value);
    // The deciders read the fact as a volatile value (`kordlet_domain::sched::eligible::custody_isolated`): kept with
    // the setting, and written again when only it is missing.
    let seen = journal.readers().volatile(CUSTODY_KIND, CUSTODY_ID, CUSTODY_FACT)?;
    if unchanged && seen.as_ref() == Some(&value) {
        return Ok(check.isolation);
    }
    let payload = CustodyChecked {
        isolation: serde_json::to_value(check.isolation)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
        reasons: check
            .reason
            .and_then(|r| serde_json::to_value(r).ok())
            .and_then(|v| v.as_str().map(str::to_string))
            .into_iter()
            .collect(),
    };
    journal
        .writer()
        .submit(move |tx| {
            tx.volatile_put(CUSTODY_KIND, CUSTODY_ID, CUSTODY_FACT, Some(&value))?;
            if unchanged {
                return Ok(());
            }
            tx.put_setting(CUSTODY_KEY, &value)?;
            tx.append(
                vec![NewEvent {
                    stream: STREAM.to_string(),
                    event: Event::Release(ReleaseEvent::CustodyChecked(payload)),
                    actor: "controller".into(),
                    cause: None,
                    corr: None,
                }],
                now,
            )
            .map(|_| ())
        })
        .wait()
        .map_err(|e| ReleaseError::Storage(e.to_string()))?;
    Ok(check.isolation)
}

/// The admin-socket ops of this service: `publish-release` (`{channel: "staging", signed, artifacts}`) and
/// `sign-release` (`{request}`). Blocking.
pub fn admin_op(journal: &Journal, req: &Value, now: TsUs) -> Value {
    let fail = |e: &dyn std::fmt::Display| serde_json::json!({"ok": false, "error": e.to_string()});
    match req.get("op").and_then(Value::as_str) {
        Some("publish-release") => {
            let channel = req.get("channel").and_then(Value::as_str).unwrap_or("staging");
            if channel != "staging" {
                return fail(&"only staging releases are published as they are; fleet releases are signed here");
            }
            let signed: SignedManifest = match req.get("signed").cloned().map(serde_json::from_value) {
                Some(Ok(s)) => s,
                _ => return fail(&"the request has no signed manifest"),
            };
            let artifacts: BTreeMap<String, PathBuf> = req
                .get("artifacts")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            match publish_staging(journal, &signed, &artifacts, "admin", now) {
                Ok(()) => serde_json::json!({"ok": true, "manifest_sha256": signed.manifest.sha256()}),
                Err(e) => fail(&e),
            }
        }
        Some("sign-release") => {
            let request: SignRequest = match req.get("request").cloned().map(serde_json::from_value) {
                Some(Ok(r)) => r,
                _ => return fail(&"the request has no sign request"),
            };
            let custody = LocalCustody(local_custody(journal.dir()));
            match sign_fleet(journal, &request, &custody, &NoApprovals, "admin", now) {
                Ok(signed) => serde_json::json!({"ok": true, "signed": signed}),
                Err(e) => fail(&e),
            }
        }
        _ => fail(&"unknown release op"),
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

/// Registration point: records the custody isolation fact at start, once this controller holds the write authority
/// (a sidecar or a controller before the flip journals nothing of its own). Runs no task.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let journal = deps.handle.journal().clone();
    if journal.readers().epoch().unwrap_or(0) == 0 {
        return None;
    }
    let now = deps.clock.now();
    let check = local_custody(journal.dir());
    if let Err(e) = record_custody(&journal, check, now) {
        tracing::warn!(target: "kordlet::release", error = %e, "the custody isolation fact could not be recorded");
    }
    None
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Arc;

    use kordlet_journal::OpenOpts;
    use kordlet_secrets::sign::{self, Signer};
    use kordlet_types::events::release::ReleaseTarget;

    use super::*;

    struct Fixed(TsUs);
    impl kordlet_types::Clock for Fixed {
        fn now(&self) -> TsUs {
            self.0
        }
        fn monotonic_us(&self) -> u64 {
            0
        }
        fn continuous_us(&self) -> u64 {
            0
        }
    }

    const NOW: TsUs = TsUs(1_767_225_600_000_000);

    fn journal(dir: &Path) -> Journal {
        let mut o = OpenOpts::new(Arc::new(Fixed(NOW)));
        o.pragmas.fs_check = |_| Ok(kordlet_proc::FsKind::Local);
        o.reserve_bytes = 64 * 1024;
        Journal::open(dir, o).unwrap()
    }

    struct Key {
        signer: Signer,
        isolation: CustodyIsolation,
        signed: Cell<usize>,
    }

    impl Custody for Key {
        fn isolation(&self) -> CustodyIsolation {
            self.isolation
        }
        fn sign(&self, bytes: &[u8]) -> Result<String, String> {
            self.signed.set(self.signed.get() + 1);
            Ok(self.signer.sign(sign::RELEASE, bytes).to_hex())
        }
    }

    struct Approved(String);
    impl Approvals for Approved {
        fn approved(&self, kind: &str, subject: &str) -> bool {
            kind == APPROVAL_KIND && subject == self.0
        }
    }

    fn fixture(dir: &Path) -> (SignRequest, Key) {
        let binary = dir.join("kordlet");
        std::fs::write(&binary, b"release binary").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"release binary");
        let manifest = ReleaseManifest {
            version: "2.1.0".into(),
            sequence: 7,
            targets: BTreeMap::from([(
                "x86_64-unknown-linux-musl".to_string(),
                ReleaseTarget {
                    sha256: sha.clone(),
                    size: 14,
                },
            )]),
            min_launcher: "2.0.0".into(),
            protocols: vec![1],
        };
        let attest = |builder: &str| Attestation {
            commit: "abc123".into(),
            branch: "main".into(),
            ci_passed: true,
            builder: builder.into(),
            hashes: BTreeMap::from([("x86_64-unknown-linux-musl".to_string(), sha.clone())]),
        };
        let req = SignRequest {
            manifest,
            build: attest("builder-a"),
            rebuild: attest("rebuilder-b"),
            artifacts: BTreeMap::from([("x86_64-unknown-linux-musl".to_string(), binary)]),
        };
        let key = Key {
            signer: Signer::from_seed(&[5; 32]),
            isolation: CustodyIsolation::Isolated,
            signed: Cell::new(0),
        };
        (req, key)
    }

    fn kinds(j: &Journal) -> Vec<String> {
        j.readers()
            .events_after(0, 100)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    #[test]
    fn an_approved_fleet_release_is_signed_published_and_served() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(&dir.path().join("data"));
        let (req, key) = fixture(dir.path());
        let approvals = Approved(req.manifest.sha256());
        let signed = sign_fleet(&j, &req, &key, &approvals, "owner", NOW).unwrap();
        assert!(sign::verify(
            &key.signer.public_key(),
            sign::RELEASE,
            &signed.manifest.signing_bytes(),
            &sign::Signature::from_hex(&signed.signature).unwrap()
        ));
        assert_eq!(manifest(&j, "fleet").unwrap(), Some(signed));
        assert_eq!(
            artifact(&j, "fleet", "x86_64-unknown-linux-musl").unwrap().unwrap(),
            b"release binary"
        );
        assert_eq!(kinds(&j), ["release.published"]);
    }

    #[test]
    fn fleet_signing_is_refused_on_a_shared_host_without_approval_or_with_differing_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(&dir.path().join("data"));
        let (req, mut key) = fixture(dir.path());
        let approvals = Approved(req.manifest.sha256());

        key.isolation = CustodyIsolation::SharedUser;
        assert!(sign_fleet(&j, &req, &key, &approvals, "owner", NOW).is_err());
        key.isolation = CustodyIsolation::Isolated;

        // Without an approval and with build mode off.
        assert!(sign_fleet(&j, &req, &key, &NoApprovals, "owner", NOW).is_err());

        // Build mode on but a rebuild whose hash differs: still refused.
        j.writer()
            .submit(|tx| {
                tx.put_setting(BUILD_MODE_KEY, &Value::Bool(true))?;
                tx.put_setting(COMPAT_WINDOW_OPEN, &Value::Bool(true))
            })
            .wait()
            .unwrap();
        let mut differs = req.clone();
        differs.rebuild.hashes.values_mut().for_each(|h| *h = "00".repeat(32));
        assert!(sign_fleet(&j, &differs, &key, &NoApprovals, "owner", NOW).is_err());

        let mut same_builder = req.clone();
        same_builder.rebuild.builder = req.build.builder.clone();
        assert!(sign_fleet(&j, &same_builder, &key, &approvals, "owner", NOW).is_err());

        let mut not_main = req.clone();
        not_main.build.branch = "feature".into();
        assert!(sign_fleet(&j, &not_main, &key, &approvals, "owner", NOW).is_err());

        assert_eq!(key.signed.get(), 0, "nothing was signed");
        assert_eq!(manifest(&j, "fleet").unwrap(), None);
        assert!(kinds(&j).iter().all(|k| k == "release.signing_refused"));

        // Build mode with matching hashes signs without the tap, and says so.
        sign_fleet(&j, &req, &key, &NoApprovals, "owner", NOW).unwrap();
        let last = j.readers().events_after(0, 100).unwrap().pop().unwrap();
        assert_eq!(last.payload["build_mode"], Value::Bool(true));
    }

    #[test]
    fn a_staging_release_is_published_only_with_binaries_that_match() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(&dir.path().join("data"));
        let (req, key) = fixture(dir.path());
        let signed = SignedManifest {
            signature: key.signer.sign(sign::RELEASE, &req.manifest.signing_bytes()).to_hex(),
            manifest: req.manifest.clone(),
        };
        let wrong = dir.path().join("other");
        std::fs::write(&wrong, b"another binary").unwrap();
        let bad = BTreeMap::from([("x86_64-unknown-linux-musl".to_string(), wrong)]);
        assert!(publish_staging(&j, &signed, &bad, "owner", NOW).is_err());
        assert_eq!(manifest(&j, "staging").unwrap(), None);
        publish_staging(&j, &signed, &req.artifacts, "owner", NOW).unwrap();
        assert_eq!(manifest(&j, "staging").unwrap(), Some(signed));
        assert!(manifest(&j, "nightly").is_err());
    }

    // With the owner's declaration that agents run only as another user, private custody and eval directories the
    // controller's own user owns are isolated; listing the controller's user, or no declaration, keeps them shared.
    #[cfg(unix)]
    #[test]
    fn a_host_whose_agents_run_as_another_user_is_isolated() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for d in ["custody", "eval"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
            std::fs::set_permissions(dir.path().join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let me = kordlet_proc::posix::euid();
        let other = me.wrapping_add(4242);
        assert_eq!(
            local_custody_with(dir.path(), &[other]).isolation,
            kordlet_secrets::custody::CustodyIsolation::Isolated
        );
        assert_ne!(
            local_custody_with(dir.path(), &[me, other]).isolation,
            kordlet_secrets::custody::CustodyIsolation::Isolated
        );
    }

    #[test]
    fn the_custody_fact_is_journaled_once_per_change_and_this_test_host_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(&dir.path().join("data"));
        let check = local_custody(j.dir());
        assert_eq!(check.isolation, CustodyIsolation::SharedUser);
        record_custody(&j, check, NOW).unwrap();
        record_custody(&j, check, NOW).unwrap();
        assert_eq!(kinds(&j), ["release.custody_checked"]);
        let refused = admin_op(
            &j,
            &serde_json::json!({"op": "publish-release", "channel": "fleet"}),
            NOW,
        );
        assert_eq!(refused["ok"], Value::Bool(false));
    }
}
