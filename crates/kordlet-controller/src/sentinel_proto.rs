//! The sentinel's heartbeat: a dead controller pages (`ARCHITECTURE.md` 9.3).
//!
//! While it holds authority and `KORDLET_SENTINEL_URL` names a sentinel, the controller posts a signed heartbeat there
//! every [`INTERVAL`]: its id, a sequence that only rises, the time, the push subscriptions, so the sentinel keeps its
//! own copy to page with, and the degraded modes it is in (`disk_full`, ...: `LiveState::degraded`), so a controller
//! that still beats but serves reads only pages the owner too. Heartbeats are signed with Ed25519 under
//! `kordlet/sentinel/v1` with the key in `<data dir>/sentinel/heartbeat.key` (made on first use, 0600); the sentinel
//! pins its public half ([`public_key_hex`]). A heartbeat carries no card or run text, and the modes by name only.
//!
//! A heartbeat without degraded modes signs the same bytes as before the field existed, so an older sentinel keeps
//! verifying it; one with modes does not verify there, and that sentinel pages "not responding" instead.

use std::path::Path;
use std::time::Duration;

use kordlet_secrets::sign::{self, PublicKey, Signature, Signer};
use serde::{Deserialize, Serialize};

use crate::push::Subscription;

/// How often a heartbeat is sent.
pub const INTERVAL: Duration = Duration::from_secs(15);
/// The key file inside the data directory.
pub const KEY_FILE: &str = "sentinel/heartbeat.key";
/// The environment variable that names the sentinel's heartbeat URL.
pub const URL_ENV: &str = "KORDLET_SENTINEL_URL";
/// The sentinel's route.
pub const PATH: &str = "/sentinel/heartbeat";

/// One heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub controller: String,
    pub seq: u64,
    /// Wall time, milliseconds since the epoch.
    pub ts_ms: u64,
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
    /// The degraded modes the controller is in, by name; absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
}

/// The heartbeat of a controller now: its subscriptions and its degraded modes.
pub fn heartbeat_of(handle: &crate::Handle, controller: &str, seq: u64, ts_ms: u64) -> Heartbeat {
    let mut degraded: Vec<String> = handle.live().degraded().into_iter().map(|d| d.mode).collect();
    degraded.sort();
    degraded.dedup();
    Heartbeat {
        controller: controller.to_string(),
        seq,
        ts_ms,
        subscriptions: crate::push::subscriptions(handle.journal()),
        degraded,
    }
}

/// A heartbeat with its signature (128 hex characters).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedHeartbeat {
    pub heartbeat: Heartbeat,
    pub signature: String,
}

fn bytes(h: &Heartbeat) -> Vec<u8> {
    kordlet_types::canonical::canonical_json(&serde_json::to_value(h).unwrap_or_default())
}

/// Signs a heartbeat.
pub fn sign(signer: &Signer, heartbeat: Heartbeat) -> SignedHeartbeat {
    SignedHeartbeat {
        signature: signer.sign(sign::SENTINEL, &bytes(&heartbeat)).to_hex(),
        heartbeat,
    }
}

/// Whether a heartbeat's signature verifies under the pinned key.
pub fn verify(key: &PublicKey, signed: &SignedHeartbeat) -> bool {
    Signature::from_hex(&signed.signature)
        .is_some_and(|s| sign::verify(key, sign::SENTINEL, &bytes(&signed.heartbeat), &s))
}

/// The heartbeat key of a data directory, made on first use.
pub fn heartbeat_key(data_dir: &Path) -> Result<Signer, String> {
    let path = data_dir.join(KEY_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let mut seed = [0u8; 32];
        hex::decode_to_slice(text.trim(), &mut seed).map_err(|_| "the heartbeat key file is not hex".to_string())?;
        let signer = Signer::from_seed(&seed);
        seed.fill(0);
        return Ok(signer);
    }
    let signer = Signer::generate(&mut kordlet_secrets::sign::OsEntropy);
    let seed = signer.to_secret();
    if let Some(dir) = path.parent() {
        kordlet_proc::private_dir(dir).map_err(|e| e.to_string())?;
    }
    kordlet_proc::atomic_write(&path, seed.expose(), true).map_err(|e| e.to_string())?;
    Ok(signer)
}

/// The public half to pin in the sentinel.
pub fn public_key_hex(data_dir: &Path) -> Result<String, String> {
    heartbeat_key(data_dir).map(|s| s.public_key().to_hex())
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: posts a signed heartbeat to the sentinel every [`INTERVAL`], while this controller holds
/// authority and a sentinel is configured.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let url = std::env::var(URL_ENV).ok().filter(|u| !u.is_empty())?;
    let handle = deps.handle.clone();
    let journal = handle.journal().clone();
    if journal.readers().epoch().unwrap_or(0) == 0 {
        return None;
    }
    let signer = match heartbeat_key(journal.dir()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "kordlet::sentinel", error = %e, "no heartbeat key; the sentinel is not fed");
            return None;
        }
    };
    let client =
        kordlet_net::Client::try_new(kordlet_net::NetPolicy::new().with_timeout(Duration::from_secs(5))).ok()?;
    let grant = deps.grant.clone();
    let controller = format!("controller:{}", journal.dir().display());
    let clock = deps.clock.clone();
    let task = tokio::spawn(async move {
        let mut seq: u64 = clock.now().0.max(0) as u64;
        loop {
            seq += 1;
            let heartbeat = heartbeat_of(&handle, &controller, seq, (clock.now().0 / 1000).max(0) as u64);
            let body = serde_json::to_value(sign(&signer, heartbeat)).unwrap_or_default();
            if let Ok(req) =
                kordlet_net::Request::post(&format!("{}{PATH}", url.trim_end_matches('/'))).map(|r| r.json(&body))
                && let Err(e) = client.send(&grant, req).await
            {
                tracing::debug!(target: "kordlet::sentinel", error = %e, "a heartbeat was not delivered");
            }
            tokio::time::sleep(INTERVAL).await;
        }
    });
    Some(crate::ServiceHandle {
        name: "sentinel",
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heartbeat_verifies_only_unchanged_and_under_its_key() {
        let signer = Signer::from_seed(&[3; 32]);
        let signed = sign(
            &signer,
            Heartbeat {
                controller: "controller:a".into(),
                seq: 7,
                ts_ms: 1_767_225_600_000,
                subscriptions: Vec::new(),
                degraded: Vec::new(),
            },
        );
        assert!(verify(&signer.public_key(), &signed));
        // Without degraded modes the signed bytes are those of a heartbeat that never had the field.
        assert!(
            !String::from_utf8(bytes(&signed.heartbeat))
                .unwrap()
                .contains("degraded")
        );
        let mut full = signed.heartbeat.clone();
        full.degraded = vec!["disk_full".into()];
        let full = sign(&signer, full);
        assert!(verify(&signer.public_key(), &full));
        let mut hidden = full.clone();
        hidden.heartbeat.degraded.clear();
        assert!(!verify(&signer.public_key(), &hidden), "the modes are signed");
        let mut later = signed.clone();
        later.heartbeat.seq = 8;
        assert!(!verify(&signer.public_key(), &later));
        assert!(!verify(&Signer::from_seed(&[4; 32]).public_key(), &signed));
        // A release signature over the same bytes is not a heartbeat signature.
        let wrong_domain = SignedHeartbeat {
            signature: signer.sign(sign::RELEASE, &bytes(&signed.heartbeat)).to_hex(),
            heartbeat: signed.heartbeat.clone(),
        };
        assert!(!verify(&signer.public_key(), &wrong_domain));
    }

    #[test]
    fn the_heartbeat_key_is_made_once_and_kept_private() {
        let dir = tempfile::tempdir().unwrap();
        let a = public_key_hex(dir.path()).unwrap();
        assert_eq!(public_key_hex(dir.path()).unwrap(), a);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.path().join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
    }
}
