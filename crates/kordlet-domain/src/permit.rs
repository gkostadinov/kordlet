//! Permits (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety surface (F1).
//!
//! A permit is what the custody process acts on: `{effect, payload_sha256, attempt, fences, source, not_before,
//! expires_at, nonce, epoch}`, signed under `kordlet/permit/v1` by the key only the controller's `fx` process holds.
//! This module is the pure part: the bytes that are signed ([`signing_bytes`]), whether a permit may be issued at all
//! ([`may_issue`]: tier 2 and up only where custody isolation is `isolated`), and the checks the custody process runs
//! before acting ([`check`]): the hash recomputed over what is about to run, the time window, the nonce never seen,
//! the fences current and the epoch current. Verifying the signature is the custody process's (P8-02).

use std::collections::BTreeMap;

use serde_json::json;

use crate::tier::Tier;

/// The signing domain.
pub const PERMIT_DOMAIN: &str = "kordlet/permit/v1";

/// A permit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Permit {
    pub effect: String,
    pub payload_sha256: String,
    pub attempt: i64,
    /// Lease fences the effect holds: resource to fence number.
    pub fences: BTreeMap<String, u64>,
    /// `approval:<id>`, `grant:<id>` or `enrollment`.
    pub source: String,
    pub not_before_us: i64,
    pub expires_at_us: i64,
    pub nonce: String,
    pub epoch: u64,
}

/// The bytes the signature covers: the canonical JSON of every field.
pub fn signing_bytes(p: &Permit) -> Vec<u8> {
    kordlet_types::canonical_json(&json!({
        "effect": p.effect, "payload_sha256": p.payload_sha256, "attempt": p.attempt, "fences": p.fences,
        "source": p.source, "not_before_us": p.not_before_us, "expires_at_us": p.expires_at_us,
        "nonce": p.nonce, "epoch": p.epoch,
    }))
}

/// Why a permit is not issued or not honoured.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermitRefusal {
    #[error(
        "a tier 2 or higher permit needs custody isolation; this host is shared_user. Owner action: give the custody \
         process its own OS user (ARCHITECTURE.md 10.2)"
    )]
    SharedUser,
    #[error("T4 is never executed by Kordlet")]
    HumanOnly,
    #[error("what is about to run does not hash to the permit's payload")]
    Hash,
    #[error("the permit is not valid yet")]
    NotYet,
    #[error("the permit has expired")]
    Expired,
    #[error("the permit's nonce was already used")]
    Replayed,
    #[error("lease fence {0} has moved on")]
    Fence(String),
    #[error("the permit is from another epoch")]
    Epoch,
}

/// Whether a permit for `tier` may be issued on a host whose custody isolation is `custody`.
pub fn may_issue(tier: Tier, custody: &str) -> Result<(), PermitRefusal> {
    match tier {
        Tier::T4 => Err(PermitRefusal::HumanOnly),
        Tier::T2 | Tier::T3 if custody != "isolated" => Err(PermitRefusal::SharedUser),
        _ => Ok(()),
    }
}

/// The custody process's checks before acting, with the signature already verified.
pub fn check(
    p: &Permit,
    recomputed_sha256: &str,
    now_us: i64,
    nonce_used: &dyn Fn(&str) -> bool,
    current_fences: &BTreeMap<String, u64>,
    epoch: u64,
) -> Result<(), PermitRefusal> {
    if p.payload_sha256 != recomputed_sha256 {
        return Err(PermitRefusal::Hash);
    }
    if now_us < p.not_before_us {
        return Err(PermitRefusal::NotYet);
    }
    if now_us >= p.expires_at_us {
        return Err(PermitRefusal::Expired);
    }
    if p.epoch != epoch {
        return Err(PermitRefusal::Epoch);
    }
    for (resource, fence) in &p.fences {
        if current_fences.get(resource) != Some(fence) {
            return Err(PermitRefusal::Fence(resource.clone()));
        }
    }
    if nonce_used(&p.nonce) {
        return Err(PermitRefusal::Replayed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permit() -> Permit {
        Permit {
            effect: "vm.start".into(),
            payload_sha256: "a".repeat(64),
            attempt: 1,
            fences: [("vm:lab/1".to_string(), 7)].into(),
            source: "grant:g".into(),
            not_before_us: 10,
            expires_at_us: 100,
            nonce: "n1".into(),
            epoch: 3,
        }
    }

    #[test]
    fn a_shared_user_host_issues_no_tier_2_permit_and_tier_0_and_1_are_unaffected() {
        assert_eq!(may_issue(Tier::T2, "shared_user"), Err(PermitRefusal::SharedUser));
        assert_eq!(may_issue(Tier::T3, "unknown"), Err(PermitRefusal::SharedUser));
        assert!(PermitRefusal::SharedUser.to_string().contains("Owner action"));
        assert_eq!(may_issue(Tier::T0, "shared_user"), Ok(()));
        assert_eq!(may_issue(Tier::T1, "shared_user"), Ok(()));
        assert_eq!(may_issue(Tier::T3, "isolated"), Ok(()));
        assert_eq!(may_issue(Tier::T4, "isolated"), Err(PermitRefusal::HumanOnly));
    }

    #[test]
    fn wrong_hash_time_nonce_fence_and_epoch_are_refused() {
        let p = permit();
        let fences: BTreeMap<String, u64> = [("vm:lab/1".to_string(), 7)].into();
        let fresh = |_: &str| false;
        let h = "a".repeat(64);
        assert_eq!(check(&p, &h, 50, &fresh, &fences, 3), Ok(()));
        assert_eq!(
            check(&p, &"b".repeat(64), 50, &fresh, &fences, 3),
            Err(PermitRefusal::Hash)
        );
        assert_eq!(check(&p, &h, 5, &fresh, &fences, 3), Err(PermitRefusal::NotYet));
        assert_eq!(check(&p, &h, 100, &fresh, &fences, 3), Err(PermitRefusal::Expired));
        assert_eq!(
            check(&p, &h, 50, &|n| n == "n1", &fences, 3),
            Err(PermitRefusal::Replayed)
        );
        let moved: BTreeMap<String, u64> = [("vm:lab/1".to_string(), 8)].into();
        assert_eq!(
            check(&p, &h, 50, &fresh, &moved, 3),
            Err(PermitRefusal::Fence("vm:lab/1".into()))
        );
        assert_eq!(check(&p, &h, 50, &fresh, &fences, 4), Err(PermitRefusal::Epoch));
        let mut other = p.clone();
        other.nonce = "n2".into();
        assert_ne!(signing_bytes(&p), signing_bytes(&other), "every field is signed");
    }
}
