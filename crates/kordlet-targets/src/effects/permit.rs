//! The custody process's permit check (`ARCHITECTURE.md` 8.5, P8-02). A frozen safety surface (F1).
//!
//! Before acting, the custody process checks a permit's signature under `kordlet/permit/v1` against the controller's
//! permit key, recomputes the payload hash over what it is about to run, and checks the time window, the fences and
//! the epoch. The nonce is spent by the intent record's exclusive create (`super::intent`), in the same step that
//! starts the effect, so a replayed permit finds its intent and is refused.

use std::collections::BTreeMap;

use kordlet_secrets::sign::{PERMIT, PublicKey, Signature, verify};
use kordlet_types::receipt::{Permit, permit_signing_bytes};
use serde_json::Value;

/// Why a permit is not honoured.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermitError {
    #[error("the permit's signature does not verify")]
    Signature,
    #[error("what is about to run does not hash to the permit's payload")]
    Hash,
    #[error("the permit names another effect")]
    Effect,
    #[error("the permit is not valid yet")]
    NotYet,
    #[error("the permit has expired")]
    Expired,
    #[error("lease fence {0} has moved on")]
    Fence(String),
    #[error("the permit is from another epoch")]
    Epoch,
}

/// The payload hash: sha256 of the canonical JSON.
pub fn payload_sha256(payload: &Value) -> String {
    kordlet_types::hash::sha256_hex(&kordlet_types::canonical_json(payload))
}

/// Checks a permit for running `payload` at `now_us`.
pub fn check(
    permit: &Permit,
    signature_hex: &str,
    key: &PublicKey,
    payload: &Value,
    now_us: i64,
    fences: &BTreeMap<String, u64>,
    epoch: u64,
) -> Result<(), PermitError> {
    let sig = Signature::from_hex(signature_hex).ok_or(PermitError::Signature)?;
    if !verify(key, PERMIT, &permit_signing_bytes(permit), &sig) {
        return Err(PermitError::Signature);
    }
    if payload_sha256(payload) != permit.payload_sha256 {
        return Err(PermitError::Hash);
    }
    if payload.get("effect_type").and_then(Value::as_str) != Some(permit.effect.as_str()) {
        return Err(PermitError::Effect);
    }
    if now_us < permit.not_before_us {
        return Err(PermitError::NotYet);
    }
    if now_us >= permit.expires_at_us {
        return Err(PermitError::Expired);
    }
    if permit.epoch != epoch {
        return Err(PermitError::Epoch);
    }
    for (resource, fence) in &permit.fences {
        if fences.get(resource) != Some(fence) {
            return Err(PermitError::Fence(resource.clone()));
        }
    }
    Ok(())
}
