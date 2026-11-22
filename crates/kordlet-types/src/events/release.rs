//! Events of the `release` family, and the release manifest every role reads (`ARCHITECTURE.md` 10.3).
//!
//! Kinds: `release.custody_checked`, `release.published`, `release.signing_refused`. Every payload is version 1.
//!
//! The manifest types live here because the launcher, the controller's release service and the worker's updater all
//! read them, and this crate is the one they share. Signatures are made and checked with `kordlet_secrets::sign`
//! under the `kordlet/release/v1` domain over [`ReleaseManifest::signing_bytes`] or
//! [`RollbackManifest::signing_bytes`]; this crate stays free of I/O and cryptography beyond hashing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `release` payload.
pub const RELEASE_VER: u32 = 1;

/// The worker protocol versions this build speaks (1: the v1 wire protocol). A release that shares none is refused.
pub const SPOKEN_PROTOCOLS: &[u32] = &[1];

/// The effect type a fleet release's approval and permit name.
pub const SIGN_EFFECT: &str = "release.sign";

/// The target a fleet release's approval and permit name.
pub const FLEET_TARGET: &str = "release:fleet";

/// One built binary of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseTarget {
    /// Lower-case hex SHA-256 of the binary.
    pub sha256: String,
    pub size: u64,
}

/// A release: what every role installs. `sequence` only rises; a lower one is accepted only when a signed
/// [`RollbackManifest`] names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    pub sequence: u64,
    /// Per target triple.
    pub targets: BTreeMap<String, ReleaseTarget>,
    /// The oldest launcher that may run this release; a newer launcher installs itself first.
    pub min_launcher: String,
    /// The worker protocol versions this release speaks.
    pub protocols: Vec<u32>,
}

/// Permission to install an older release again: signed like a manifest, under its own tag, so a manifest's signature
/// never counts as a rollback's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackManifest {
    /// The sequence of the release rolled back to.
    pub to_sequence: u64,
    pub to_version: String,
    /// Why, for the record.
    #[serde(default)]
    pub reason: String,
}

/// A manifest with its detached signature (128 hex characters).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedManifest {
    pub manifest: ReleaseManifest,
    pub signature: String,
}

/// A rollback with its detached signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRollback {
    pub rollback: RollbackManifest,
    pub signature: String,
}

fn tagged(tag: &str, body: &impl Serialize) -> Vec<u8> {
    let body = serde_json::to_value(body).unwrap_or(Value::Null);
    crate::canonical::canonical_json(&serde_json::json!({"kind": tag, "body": body}))
}

impl ReleaseManifest {
    /// The bytes that are signed: canonical JSON of the manifest under the tag `release`.
    pub fn signing_bytes(&self) -> Vec<u8> {
        tagged("release", self)
    }

    /// The manifest's identity: the SHA-256 of its signing bytes. An approval binds to it.
    pub fn sha256(&self) -> String {
        crate::hash::sha256_hex(&self.signing_bytes())
    }

    /// The payload a fleet signing is approved and permitted for: the effect [`SIGN_EFFECT`] on [`FLEET_TARGET`],
    /// bound to the manifest's hash, version and sequence. The controller's approval, the permit and the custody
    /// process's check all hash this one value, so a permit for one manifest never signs another.
    pub fn sign_payload(&self) -> Value {
        serde_json::json!({
            "effect_type": SIGN_EFFECT,
            "targets": [FLEET_TARGET],
            "params": {"manifest_sha256": self.sha256(), "version": self.version, "sequence": self.sequence},
        })
    }

    /// A target's entry.
    pub fn target(&self, triple: &str) -> Option<&ReleaseTarget> {
        self.targets.get(triple)
    }

    /// Whether this release shares a protocol version with `supported`.
    pub fn speaks_any(&self, supported: &[u32]) -> bool {
        self.protocols.iter().any(|p| supported.contains(p))
    }
}

impl RollbackManifest {
    /// The bytes that are signed: canonical JSON of the rollback under the tag `rollback`.
    pub fn signing_bytes(&self) -> Vec<u8> {
        tagged("rollback", self)
    }
}

/// Why a manifest is not installed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the signature does not verify under the pinned release key")]
    BadSignature,
    #[error("sequence {got} is below the installed {installed} and no signed rollback names it")]
    LowerSequence { got: u64, installed: u64 },
    #[error("the release has no binary for {0}")]
    NoTarget(String),
    #[error("the binary is {got} bytes, the manifest says {want}")]
    WrongSize { got: u64, want: u64 },
    #[error("the binary's hash is not the manifest's")]
    WrongHash,
    #[error("the release speaks none of the protocols {0:?}")]
    NoProtocol(Vec<u32>),
    #[error("version {0} failed before and is not retried")]
    FailedBefore(String),
}

/// Whether a manifest whose signature verified may replace the installed sequence. `rollbacks` holds only rollbacks
/// whose signatures verified. The same sequence is accepted (a reinstall changes nothing).
pub fn accept_sequence(
    manifest: &ReleaseManifest,
    installed: u64,
    rollbacks: &[RollbackManifest],
) -> Result<(), Refusal> {
    if manifest.sequence >= installed
        || rollbacks
            .iter()
            .any(|r| r.to_sequence == manifest.sequence && r.to_version == manifest.version)
    {
        Ok(())
    } else {
        Err(Refusal::LowerSequence {
            got: manifest.sequence,
            installed,
        })
    }
}

/// Checks a downloaded binary against the manifest's entry for `triple`.
pub fn check_binary(manifest: &ReleaseManifest, triple: &str, bytes: &[u8]) -> Result<(), Refusal> {
    let want = manifest
        .target(triple)
        .ok_or_else(|| Refusal::NoTarget(triple.to_string()))?;
    if bytes.len() as u64 != want.size {
        return Err(Refusal::WrongSize {
            got: bytes.len() as u64,
            want: want.size,
        });
    }
    if crate::hash::sha256_hex(bytes) != want.sha256 {
        return Err(Refusal::WrongHash);
    }
    Ok(())
}

/// The controller decided whether its custody store is isolated from the agents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustodyChecked {
    /// `isolated` or `shared_user`.
    pub isolation: String,
    /// Why it is `shared_user`; safe to show, never a path.
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// A signed manifest was published on a channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Published {
    /// `staging` or `fleet`.
    pub channel: String,
    pub version: String,
    pub sequence: u64,
    pub manifest_sha256: String,
    /// Whether the owner's approval was skipped under build mode.
    #[serde(default)]
    pub build_mode: bool,
}

/// A request to sign was refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SigningRefused {
    pub channel: String,
    pub version: String,
    pub manifest_sha256: String,
    pub reason: String,
}

/// Events of the `release` family.
#[derive(Debug, Clone, PartialEq)]
pub enum ReleaseEvent {
    CustodyChecked(CustodyChecked),
    Published(Published),
    SigningRefused(SigningRefused),
}

const KINDS: &[(&str, u32)] = &[
    ("release.custody_checked", RELEASE_VER),
    ("release.published", RELEASE_VER),
    ("release.signing_refused", RELEASE_VER),
];

fn to_value<T: Serialize>(v: &T) -> Value {
    // These payloads hold only strings, integers, booleans and lists of strings, which always serialise.
    serde_json::to_value(v).unwrap_or(Value::Null)
}

impl EventFamily for ReleaseEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            ReleaseEvent::CustodyChecked(_) => KINDS[0].0,
            ReleaseEvent::Published(_) => KINDS[1].0,
            ReleaseEvent::SigningRefused(_) => KINDS[2].0,
        }
    }

    fn ver(&self) -> u32 {
        RELEASE_VER
    }

    fn payload(&self) -> Value {
        match self {
            ReleaseEvent::CustodyChecked(p) => to_value(p),
            ReleaseEvent::Published(p) => to_value(p),
            ReleaseEvent::SigningRefused(p) => to_value(p),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        fn parse<T: serde::de::DeserializeOwned>(kind: &str, payload: &Value) -> Result<T, DecodeError> {
            T::deserialize(payload).map_err(|e| DecodeError::BadPayload {
                kind: kind.to_string(),
                reason: e.to_string(),
            })
        }
        Ok(match kind {
            "release.custody_checked" => ReleaseEvent::CustodyChecked(parse(kind, payload)?),
            "release.published" => ReleaseEvent::Published(parse(kind, payload)?),
            "release.signing_refused" => ReleaseEvent::SigningRefused(parse(kind, payload)?),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(sequence: u64) -> ReleaseManifest {
        ReleaseManifest {
            version: format!("2.0.{sequence}"),
            sequence,
            targets: BTreeMap::from([(
                "x86_64-unknown-linux-musl".to_string(),
                ReleaseTarget {
                    sha256: crate::hash::sha256_hex(b"binary"),
                    size: 6,
                },
            )]),
            min_launcher: "2.0.0".into(),
            protocols: vec![1, 2],
        }
    }

    // The payload a fleet signing is approved for names the manifest by its hash: another manifest is another payload.
    #[test]
    fn the_sign_payload_binds_the_manifest() {
        let one = manifest(1);
        let payload = one.sign_payload();
        assert_eq!(payload["effect_type"], SIGN_EFFECT);
        assert_eq!(payload["targets"], serde_json::json!([FLEET_TARGET]));
        assert_eq!(payload["params"]["manifest_sha256"], one.sha256());
        let mut other = one.clone();
        other.targets.get_mut("x86_64-unknown-linux-musl").unwrap().size = 7;
        assert_ne!(other.sign_payload(), payload);
    }

    #[test]
    fn every_event_round_trips() {
        let samples = vec![
            ReleaseEvent::CustodyChecked(CustodyChecked {
                isolation: "shared_user".into(),
                reasons: vec!["same_user".into()],
            }),
            ReleaseEvent::Published(Published {
                channel: "staging".into(),
                version: "2.0.1".into(),
                sequence: 1,
                manifest_sha256: "ab".repeat(32),
                build_mode: false,
            }),
            ReleaseEvent::SigningRefused(SigningRefused {
                channel: "fleet".into(),
                version: "2.0.1".into(),
                manifest_sha256: "ab".repeat(32),
                reason: "custody is shared_user".into(),
            }),
        ];
        for e in samples {
            let back = ReleaseEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap();
            assert_eq!(back, e);
        }
    }

    #[test]
    fn a_lower_sequence_needs_a_rollback_that_names_it_and_a_manifest_never_signs_as_a_rollback() {
        assert!(accept_sequence(&manifest(5), 4, &[]).is_ok());
        assert!(accept_sequence(&manifest(5), 5, &[]).is_ok());
        assert_eq!(
            accept_sequence(&manifest(3), 5, &[]),
            Err(Refusal::LowerSequence { got: 3, installed: 5 })
        );
        let other = RollbackManifest {
            to_sequence: 3,
            to_version: "2.0.9".into(),
            reason: String::new(),
        };
        assert!(accept_sequence(&manifest(3), 5, std::slice::from_ref(&other)).is_err());
        let named = RollbackManifest {
            to_version: "2.0.3".into(),
            ..other
        };
        assert!(accept_sequence(&manifest(3), 5, std::slice::from_ref(&named)).is_ok());
        assert_ne!(manifest(3).signing_bytes(), named.signing_bytes());
        assert_eq!(manifest(3).sha256().len(), 64);
    }

    #[test]
    fn a_binary_must_match_the_size_and_hash_of_its_target() {
        let m = manifest(1);
        assert!(check_binary(&m, "x86_64-unknown-linux-musl", b"binary").is_ok());
        assert_eq!(
            check_binary(&m, "x86_64-unknown-linux-musl", b"binarY"),
            Err(Refusal::WrongHash)
        );
        assert!(matches!(
            check_binary(&m, "x86_64-unknown-linux-musl", b"bin"),
            Err(Refusal::WrongSize { .. })
        ));
        assert!(matches!(
            check_binary(&m, "aarch64-apple-darwin", b"binary"),
            Err(Refusal::NoTarget(_))
        ));
        assert!(m.speaks_any(&[2, 3]) && !m.speaks_any(&[3]));
    }
}
