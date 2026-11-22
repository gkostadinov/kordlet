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
//! **Signing in custody.** In production the custody port is the controller's custody process (`kordlet fx`, its
//! child on this host, [`FxCustody`]), which holds the fleet key in its custody store and never lets it out
//! (`kordlet_worker::fx::SigningKeys`). The approval becomes a permit first ([`Approvals`], the approvals service
//! `crate::approvals_svc`): the domain's `Authorize` consumes the accepted `release_sign` approval bound to the
//! manifest's payload (`ReleaseManifest::sign_payload`, tier 3), and `fx` signs that permit with its permit key. `fx`
//! then signs the manifest only on that permit, for exactly that payload, once. Under build mode the permit names
//! build mode as its source and consumes no approval. Without an accepted approval the request asks the owner for one
//! (a pending `release_sign` approval on the subject `release:fleet`, superseding an earlier manifest's) and is
//! refused; the owner accepts it with a passkey and runs `kordlet admin sign-release` again within 15 minutes.
//!
//! **The keys.** The owner makes the fleet key and the permit key inside `fx` with `kordlet admin custody fleet-key
//! init` and `kordlet admin custody permit-key init` ([`custody_op`]), refused unless custody isolation is `isolated`.
//! Only their public halves and fingerprints are answered and kept, in the settings [`FLEET_KEY_KEY`] and
//! [`PERMIT_KEY_KEY`]; workers pin the fleet key's public half (`[release] public_key`), served to them and the owner
//! at `GET /api/v2/release/key`.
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

use kordlet_domain::command::approval::RequestArgs;
use kordlet_domain::tier::{TargetProfile, Tier};
use kordlet_journal::Journal;
use kordlet_journal::cas::Sha256;
use kordlet_journal::settings::COMPAT_WINDOW_OPEN;
use kordlet_net::ipc::Endpoint;
use kordlet_secrets::custody::{CustodyCheck, CustodyIsolation};
use kordlet_types::events::release::{
    CustodyChecked, Published, ReleaseEvent, ReleaseManifest, SignedManifest, SignedRollback, SigningRefused,
};
use kordlet_types::{Event, NewEvent, TsUs};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::approvals_svc::{ApprovalsService, IssueError, PermitRequest, SignedPermit, fx_call, issue_build_mode};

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
/// The setting that holds the fleet key's public half and fingerprint (`{public_key, fingerprint}`).
pub const FLEET_KEY_KEY: &str = "release.fleet_key";
/// The setting that holds the permit key's public half and fingerprint.
pub const PERMIT_KEY_KEY: &str = "approvals.permit_key";
/// The subject of every `release_sign` approval: a new manifest's request supersedes a pending earlier one.
pub const APPROVAL_SUBJECT: &str = "release:fleet";
/// How long a `release_sign` approval stays pending.
pub const APPROVAL_TTL_S: i64 = 24 * 3_600;
/// What the owner does to reach custody isolation `isolated`.
pub const OWNER_ACTION: &str = "Owner action: run the controller, its custody process and the eval role as an OS user \
     that no agent runs as, with private custody and eval directories (docs/v2/security.md, Custody isolation)";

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
    /// Whether the custody process can sign now (it holds the fleet and permit keys, for this epoch): checked before
    /// an approval is spent.
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    /// Signs `manifest` under `kordlet/release/v1` with the fleet key, on `permit` (for its sign payload); answers the
    /// signature in hex.
    fn sign(&self, manifest: &ReleaseManifest, permit: &SignedPermit) -> Result<String, String>;
}

/// The permits a fleet signing needs (the approvals service, [`ApprovalsService`], in production).
pub trait Approvals {
    /// The permit of the accepted `release_sign` approval bound to `payload`, which it consumes.
    /// [`IssueError::Authority`] when none is accepted.
    fn permit(&self, payload: &Value) -> Result<SignedPermit, IssueError>;
    /// A permit for `payload` under build mode, consuming no approval.
    fn build_mode_permit(&self, payload: &Value) -> Result<SignedPermit, IssueError>;
    /// Asks the owner for the `release_sign` approval of `payload`; answers its id.
    fn ask_owner(&self, payload: &Value, preview: &str) -> Result<String, String>;
}

/// What no approvals service grants.
const NO_SERVICE: &str =
    "no approvals service runs: the controller has no custody process socket ([custody] fx_socket)";

/// No approvals service: no permit is issued.
pub struct NoApprovals;

impl Approvals for NoApprovals {
    fn permit(&self, _payload: &Value) -> Result<SignedPermit, IssueError> {
        Err(IssueError::Signer(NO_SERVICE.into()))
    }

    fn build_mode_permit(&self, _payload: &Value) -> Result<SignedPermit, IssueError> {
        Err(IssueError::Signer(NO_SERVICE.into()))
    }

    fn ask_owner(&self, _payload: &Value, _preview: &str) -> Result<String, String> {
        Err(NO_SERVICE.into())
    }
}

/// The profile of the release target: anything undeclared is tier 3.
fn release_profile() -> TargetProfile {
    TargetProfile {
        read_only: Vec::new(),
        mutating: Vec::new(),
        mutating_tier: Tier::T3,
        highest: Tier::T3,
    }
}

impl Approvals for ApprovalsService {
    fn permit(&self, payload: &Value) -> Result<SignedPermit, IssueError> {
        self.issue(&PermitRequest {
            payload: payload.clone(),
            profile: release_profile(),
            attempt: 0,
            fences: BTreeMap::new(),
            epoch: self.epoch(),
        })
    }

    fn build_mode_permit(&self, payload: &Value) -> Result<SignedPermit, IssueError> {
        issue_build_mode(self.signer(), payload, &release_profile(), self.epoch(), self.now())
    }

    fn ask_owner(&self, payload: &Value, preview: &str) -> Result<String, String> {
        self.request(RequestArgs {
            kind: APPROVAL_KIND.into(),
            tier: Tier::T3,
            subject: APPROVAL_SUBJECT.into(),
            payload: payload.clone(),
            preview: preview.into(),
            targets: Vec::new(),
            blast_radius: "fleet".into(),
            requested_by: "admin".into(),
            ttl_s: APPROVAL_TTL_S,
        })
    }
}

/// The custody port without a custody process socket: the isolation the local check found, and no key, so every
/// fleet signing is refused.
pub struct LocalCustody(pub CustodyCheck);

impl Custody for LocalCustody {
    fn isolation(&self) -> CustodyIsolation {
        self.0.isolation
    }

    fn sign(&self, _manifest: &ReleaseManifest, _permit: &SignedPermit) -> Result<String, String> {
        Err("the controller has no custody process socket ([custody] fx_socket), so no fleet key signs".to_string())
    }
}

/// The production custody port: the custody process on this host over its control socket, holding the fleet key.
pub struct FxCustody {
    pub endpoint: Endpoint,
    pub isolation: CustodyIsolation,
    /// The controller's write epoch, which `fx` must serve.
    pub epoch: u64,
}

impl FxCustody {
    /// The public half of the fleet key `fx` holds, checking that it holds the permit key too and serves this epoch.
    fn fleet_key(&self) -> Result<kordlet_secrets::PublicKey, String> {
        let keys = fx_call(&self.endpoint, &json!({"op": "keys"}))?;
        let public = |name: &str| {
            keys.get(name)
                .and_then(|k| k.get("public_key"))
                .and_then(Value::as_str)
                .and_then(kordlet_secrets::PublicKey::from_hex)
        };
        let fleet = public("fleet").ok_or(
            "the custody process holds no fleet key; the owner makes it with `kordlet admin custody fleet-key init`",
        )?;
        public("permit").ok_or(
            "the custody process holds no permit key; the owner makes it with `kordlet admin custody permit-key init`",
        )?;
        let epoch = keys.get("epoch").and_then(Value::as_u64);
        if epoch != Some(self.epoch) {
            return Err(format!(
                "the custody process serves epoch {}, the controller writes epoch {}; the owner sets `epoch = {}` in \
                 the custody process's configuration",
                epoch.map_or("unknown".to_string(), |e| e.to_string()),
                self.epoch,
                self.epoch
            ));
        }
        Ok(fleet)
    }
}

impl Custody for FxCustody {
    fn isolation(&self) -> CustodyIsolation {
        self.isolation
    }

    fn ready(&self) -> Result<(), String> {
        self.fleet_key().map(|_| ())
    }

    fn sign(&self, manifest: &ReleaseManifest, permit: &SignedPermit) -> Result<String, String> {
        let fleet = self.fleet_key()?;
        let answer = fx_call(
            &self.endpoint,
            &json!({"op": "sign-release", "manifest": manifest, "permit": permit.permit,
                "signature": permit.signature}),
        )?;
        let signature = answer
            .get("signature")
            .and_then(Value::as_str)
            .ok_or("the custody process answered no signature")?;
        // What comes back must verify under the key workers pin, or nothing is published.
        let verifies = kordlet_secrets::Signature::from_hex(signature).is_some_and(|sig| {
            kordlet_secrets::verify(&fleet, kordlet_secrets::sign::RELEASE, &manifest.signing_bytes(), &sig)
        });
        if !verifies {
            return Err("the custody process's signature does not verify under its fleet key".into());
        }
        Ok(signature.to_string())
    }
}

/// The custody isolation fact now: `isolated` only when a fresh local check says so and so does the journaled fact,
/// when one is recorded.
pub fn custody_now(journal: &Journal) -> CustodyIsolation {
    let fresh = local_custody(journal.dir()).isolation;
    let recorded = journal
        .readers()
        .setting(CUSTODY_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value::<CustodyCheck>(v).ok())
        .map(|c| c.isolation);
    match (fresh, recorded) {
        (CustodyIsolation::Isolated, None | Some(CustodyIsolation::Isolated)) => CustodyIsolation::Isolated,
        _ => CustodyIsolation::SharedUser,
    }
}

/// The controller's write epoch.
pub fn epoch_of(journal: &Journal) -> u64 {
    journal
        .readers()
        .epoch()
        .ok()
        .and_then(|e| u64::try_from(e).ok())
        .unwrap_or(0)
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
        return Err(format!(
            "custody isolation is shared_user: fleet releases are not signed on this host. {OWNER_ACTION}"
        ));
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
    let payload = req.manifest.sign_payload();
    let outcome = (|| -> Result<(SignedManifest, bool), String> {
        fleet_checks(req, custody)?;
        custody.ready()?;
        // The binaries are checked before an approval is spent on them.
        store_artifacts(journal, &req.manifest, &req.artifacts).map_err(|e| e.to_string())?;
        let (permit, build_mode) = match approvals.permit(&payload) {
            Ok(permit) => (permit, false),
            Err(IssueError::Authority(why)) => {
                if build_mode(journal).map_err(|e| e.to_string())? {
                    let permit = approvals.build_mode_permit(&payload).map_err(|e| e.to_string())?;
                    (permit, true)
                } else {
                    let preview = format!(
                        "Sign fleet release {} (sequence {}, manifest {})",
                        req.manifest.version,
                        req.manifest.sequence,
                        &sha[..16]
                    );
                    return Err(match approvals.ask_owner(&payload, &preview) {
                        Ok(id) => format!(
                            "no accepted release_sign approval is bound to this manifest ({why}). Approval {id} asks \
                             the owner: accept it with a passkey, then run sign-release again within 15 minutes"
                        ),
                        Err(e) => format!(
                            "no accepted release_sign approval is bound to this manifest ({why}), and none could be \
                             requested: {e}"
                        ),
                    });
                }
            }
            Err(e) => return Err(e.to_string()),
        };
        let signature = custody.sign(&req.manifest, &permit)?;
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

/// The ports a fleet signing goes through: the custody process and the approvals service when the controller has the
/// custody process's socket, else [`LocalCustody`] and [`NoApprovals`], which sign nothing.
pub struct FleetPorts {
    pub custody: Box<dyn Custody + Send>,
    pub approvals: Box<dyn Approvals + Send>,
}

impl FleetPorts {
    /// The ports of a controller: `fx_socket` is `[custody] fx_socket`, `approvals` the running approvals service.
    pub fn of(
        journal: &Journal,
        fx_socket: Option<&Path>,
        approvals: Option<std::sync::Arc<ApprovalsService>>,
    ) -> FleetPorts {
        struct Shared(std::sync::Arc<ApprovalsService>);
        impl Approvals for Shared {
            fn permit(&self, payload: &Value) -> Result<SignedPermit, IssueError> {
                self.0.permit(payload)
            }
            fn build_mode_permit(&self, payload: &Value) -> Result<SignedPermit, IssueError> {
                self.0.build_mode_permit(payload)
            }
            fn ask_owner(&self, payload: &Value, preview: &str) -> Result<String, String> {
                self.0.ask_owner(payload, preview)
            }
        }
        let custody: Box<dyn Custody + Send> = match fx_socket {
            Some(socket) => Box::new(FxCustody {
                endpoint: Endpoint::Unix(socket.to_path_buf()),
                isolation: custody_now(journal),
                epoch: epoch_of(journal),
            }),
            None => Box::new(LocalCustody(local_custody(journal.dir()))),
        };
        let approvals: Box<dyn Approvals + Send> = match approvals {
            Some(service) => Box::new(Shared(service)),
            None => Box::new(NoApprovals),
        };
        FleetPorts { custody, approvals }
    }
}

/// The custody-key ops of the admin socket, relayed to the custody process at `fx_socket`:
///
/// - `{"op": "custody-keys"}` answers custody isolation and the public half and fingerprint of each key the custody
///   process holds (`null` for one it does not), and keeps them in [`FLEET_KEY_KEY`] and [`PERMIT_KEY_KEY`];
/// - `{"op": "custody-key-init", "key": "fleet"|"permit"}` makes that key inside the custody process, refused unless
///   custody isolation is `isolated` (the refusal names the owner action) and when the key exists already; it answers
///   only the public half and fingerprint. Blocking.
pub fn custody_op(journal: &Journal, fx_socket: Option<&Path>, req: &Value) -> Value {
    let fail = |e: &dyn std::fmt::Display| json!({"ok": false, "error": e.to_string()});
    let Some(socket) = fx_socket else {
        return fail(&"the controller has no custody process socket ([custody] fx_socket)");
    };
    let endpoint = Endpoint::Unix(socket.to_path_buf());
    let isolation = custody_now(journal);
    let keep = |name: &str, key: &Value| -> Result<(), ReleaseError> {
        let setting = match name {
            "fleet" => FLEET_KEY_KEY,
            "permit" => PERMIT_KEY_KEY,
            _ => return Ok(()),
        };
        if key.is_null() || journal.readers().setting(setting)?.as_ref() == Some(key) {
            return Ok(());
        }
        let key = key.clone();
        journal
            .writer()
            .submit(move |tx| tx.put_setting(setting, &key))
            .wait()
            .map(|_| ())
            .map_err(|e| ReleaseError::Storage(e.to_string()))
    };
    match req.get("op").and_then(Value::as_str) {
        Some("custody-keys") => {
            let keys = match fx_call(&endpoint, &json!({"op": "keys"})) {
                Ok(k) => k,
                Err(e) => return fail(&e),
            };
            for name in ["fleet", "permit"] {
                if let Err(e) = keep(name, &keys[name]) {
                    return fail(&e);
                }
            }
            json!({"ok": true, "custody_isolation": isolation, "epoch": keys["epoch"],
                "controller_epoch": epoch_of(journal), "fleet": keys["fleet"], "permit": keys["permit"]})
        }
        Some("custody-key-init") => {
            let Some(name) = req
                .get("key")
                .and_then(Value::as_str)
                .filter(|k| ["fleet", "permit"].contains(k))
            else {
                return fail(&"custody-key-init names the key: fleet or permit");
            };
            if isolation != CustodyIsolation::Isolated {
                return fail(&format!(
                    "custody isolation is shared_user: no {name} key is made on this host. {OWNER_ACTION}"
                ));
            }
            let made = match fx_call(&endpoint, &json!({"op": "key-init", "key": name})) {
                Ok(m) => m,
                Err(e) => return fail(&e),
            };
            let key = json!({"public_key": made["public_key"], "fingerprint": made["fingerprint"]});
            if let Err(e) = keep(name, &key) {
                return fail(&e);
            }
            json!({"ok": true, "key": name, "public_key": key["public_key"], "fingerprint": key["fingerprint"]})
        }
        _ => fail(&"unknown custody op"),
    }
}

/// The fleet key's public half and fingerprint as the custody process answered them (`{public_key, fingerprint}`),
/// for workers to pin; `None` before the owner made it.
pub fn fleet_key(journal: &Journal) -> Result<Option<Value>, ReleaseError> {
    Ok(journal.readers().setting(FLEET_KEY_KEY)?)
}

/// The admin-socket ops of this service: `publish-release` (`{channel: "staging", signed, artifacts}`) and
/// `sign-release` (`{request}`), signed through `fleet`. Blocking.
pub fn admin_op(journal: &Journal, req: &Value, now: TsUs, fleet: &FleetPorts) -> Value {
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
            match sign_fleet(journal, &request, &*fleet.custody, &*fleet.approvals, "admin", now) {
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
        fn sign(&self, manifest: &ReleaseManifest, permit: &SignedPermit) -> Result<String, String> {
            // A permit for exactly this manifest's payload, as fx checks it.
            if permit.permit.payload_sha256 != kordlet_domain::approval::payload_sha256(&manifest.sign_payload()) {
                return Err("the permit is for another manifest".into());
            }
            self.signed.set(self.signed.get() + 1);
            Ok(self.signer.sign(sign::RELEASE, &manifest.signing_bytes()).to_hex())
        }
    }

    fn permit_for(payload: &Value, source: &str) -> SignedPermit {
        SignedPermit {
            permit: kordlet_domain::permit::Permit {
                effect: kordlet_types::events::release::SIGN_EFFECT.into(),
                payload_sha256: kordlet_domain::approval::payload_sha256(payload),
                attempt: 0,
                fences: BTreeMap::new(),
                source: source.into(),
                not_before_us: NOW.0,
                expires_at_us: NOW.0 + 1,
                nonce: "n".repeat(32),
                epoch: 1,
            },
            signature: "00".repeat(64),
        }
    }

    /// An approvals stand-in: the payload of the manifest whose hash it holds is approved; every other one is asked
    /// of the owner.
    struct Approved {
        manifest_sha256: String,
        asked: Cell<usize>,
    }

    fn approved(sha: String) -> Approved {
        Approved {
            manifest_sha256: sha,
            asked: Cell::new(0),
        }
    }

    impl Approvals for Approved {
        fn permit(&self, payload: &Value) -> Result<SignedPermit, IssueError> {
            if payload["params"]["manifest_sha256"] == self.manifest_sha256.as_str() {
                Ok(permit_for(payload, "approval:ap-1"))
            } else {
                Err(IssueError::Authority("nothing covers this effect".into()))
            }
        }
        fn build_mode_permit(&self, payload: &Value) -> Result<SignedPermit, IssueError> {
            Ok(permit_for(payload, crate::approvals_svc::BUILD_MODE_SOURCE))
        }
        fn ask_owner(&self, _payload: &Value, _preview: &str) -> Result<String, String> {
            self.asked.set(self.asked.get() + 1);
            Ok("ap-2".into())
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
        let approvals = approved(req.manifest.sha256());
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
        let approvals = approved(req.manifest.sha256());

        key.isolation = CustodyIsolation::SharedUser;
        let shared = sign_fleet(&j, &req, &key, &approvals, "owner", NOW).unwrap_err();
        assert!(shared.to_string().contains("Owner action"), "{shared}");
        key.isolation = CustodyIsolation::Isolated;

        // Without an approval and with build mode off: refused, and the owner is asked for one.
        let unapproved = approved("another manifest".into());
        let refused = sign_fleet(&j, &req, &key, &unapproved, "owner", NOW).unwrap_err();
        assert!(
            refused.to_string().contains("Approval ap-2 asks the owner"),
            "{refused}"
        );
        assert_eq!(unapproved.asked.get(), 1);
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
        sign_fleet(&j, &req, &key, &unapproved, "owner", NOW).unwrap();
        assert_eq!(unapproved.asked.get(), 1, "build mode asks nobody");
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
        let ports = FleetPorts::of(&j, None, None);
        let refused = admin_op(
            &j,
            &serde_json::json!({"op": "publish-release", "channel": "fleet"}),
            NOW,
            &ports,
        );
        assert_eq!(refused["ok"], Value::Bool(false));
        assert_eq!(custody_now(&j), CustodyIsolation::SharedUser);
        // Without the custody process's socket nothing signs and no key is made.
        let none = custody_op(&j, None, &serde_json::json!({"op": "custody-key-init", "key": "fleet"}));
        assert_eq!(none["ok"], Value::Bool(false));
    }
}
