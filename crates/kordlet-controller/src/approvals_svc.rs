//! The approvals service (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety surface (F1).
//!
//! [`issue`] turns an accepted approval, or a grant that covers an effect, into a signed permit for the custody
//! process. The permit signing key lives only in the custody store of the controller's `fx` process: the controller
//! asks it to sign through a [`PermitSigner`] (local IPC to `fx`). A tier 2 or higher permit is issued only where
//! custody isolation is `isolated`; otherwise the request ends in a refusal that names the owner action. Issuing an
//! approval-backed permit also consumes the approval (single use): the caller submits the returned command in the
//! same step, and a second issue for the same approval is refused by the domain.

use std::collections::BTreeMap;

use kordlet_domain::approval::{Authority, EffectRef, authority};
use kordlet_domain::command::approval::{Cmd, GrantUse, grant_of};
use kordlet_domain::permit::{Permit, may_issue, signing_bytes};
use kordlet_domain::tier::Tier;
use kordlet_domain::view::View;
use kordlet_types::TsUs;
use serde_json::Value;

/// How long a permit is valid.
pub const PERMIT_TTL_US: i64 = 10 * 60 * 1_000_000;

/// Signs permits under `kordlet/permit/v1` with the custody process's key, and reports its custody isolation.
pub trait PermitSigner {
    /// `isolated` or `shared_user`.
    fn custody(&self) -> &'static str;
    /// The signature over the permit's bytes, hex.
    fn sign(&self, bytes: &[u8]) -> Result<String, String>;
}

/// A signed permit.
#[derive(Debug, Clone, PartialEq)]
pub struct SignedPermit {
    pub permit: Permit,
    pub signature: String,
}

/// Why no permit was issued.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IssueError {
    #[error(transparent)]
    Permit(#[from] kordlet_domain::permit::PermitRefusal),
    #[error(transparent)]
    Authority(#[from] kordlet_domain::approval::Refusal),
    #[error("the custody process could not sign: {0}")]
    Signer(String),
}

/// The effect a permit is asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct PermitRequest {
    pub tier: Tier,
    pub effect_type: String,
    pub target: String,
    pub params: Value,
    pub payload_sha256: String,
    pub attempt: i64,
    pub fences: BTreeMap<String, u64>,
    pub epoch: u64,
    pub nonce: String,
}

/// Issues a permit for `req` at `now`: the authority (approval or grant) from the view, the custody rule, the
/// signature. Answers the permit and the command that records its use (consume the approval, or journal the grant
/// use), which the caller submits.
pub fn issue(
    view: &dyn View,
    signer: &dyn PermitSigner,
    req: &PermitRequest,
    now: TsUs,
) -> Result<(SignedPermit, Option<Cmd>), IssueError> {
    may_issue(req.tier, signer.custody())?;
    let approvals: Vec<kordlet_domain::approval::ApprovalState> = ["accepted"]
        .iter()
        .flat_map(|st| {
            view.query(
                kordlet_domain::entities::approval::STATUS_INDEX,
                &[kordlet_types::IndexArg::from(*st)],
            )
        })
        .map(|d| kordlet_domain::approval::ApprovalState {
            id: d.id.clone(),
            tier: Tier::parse(d.doc.get("tier").and_then(Value::as_str).unwrap_or("")).unwrap_or(Tier::T0),
            payload_sha256: d
                .doc
                .get("payload_sha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            status: d.doc.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
            expires_at_us: d.doc.get("expires_at_us").and_then(Value::as_i64).unwrap_or(0),
        })
        .collect();
    let grants: Vec<kordlet_domain::approval::Grant> = view
        .query(
            kordlet_domain::entities::approval::GRANT_INDEX,
            &[kordlet_types::IndexArg::from("all")],
        )
        .iter()
        .map(|d| grant_of(&d.doc))
        .collect();
    let effect = EffectRef {
        tier: req.tier,
        payload_sha256: &req.payload_sha256,
        effect_type: &req.effect_type,
        target: &req.target,
        params: &req.params,
    };
    let auth = authority(effect, &approvals, &grants, now.0)?;
    let (source, record) = match &auth {
        Authority::Automatic => ("enrollment".to_string(), None),
        Authority::Approval(id) => (
            format!("approval:{id}"),
            Some(Cmd::Consume {
                id: id.clone(),
                nonce: req.nonce.clone(),
            }),
        ),
        Authority::Grant(id) => (
            format!("grant:{id}"),
            Some(Cmd::UseGrant(Box::new(GrantUse {
                id: id.clone(),
                effect_type: req.effect_type.clone(),
                target: req.target.clone(),
                params: req.params.clone(),
                tier: req.tier,
                payload_sha256: req.payload_sha256.clone(),
            }))),
        ),
    };
    let permit = Permit {
        effect: req.effect_type.clone(),
        payload_sha256: req.payload_sha256.clone(),
        attempt: req.attempt,
        fences: req.fences.clone(),
        source,
        not_before_us: now.0,
        expires_at_us: now.0 + PERMIT_TTL_US,
        nonce: req.nonce.clone(),
        epoch: req.epoch,
    };
    let signature = signer.sign(&signing_bytes(&permit)).map_err(IssueError::Signer)?;
    Ok((SignedPermit { permit, signature }, record))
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
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_domain::view::MemView;
    use kordlet_secrets::sign::{PERMIT, Signer, verify};
    use serde_json::json;

    struct Fx {
        signer: Signer,
        custody: &'static str,
    }

    impl PermitSigner for Fx {
        fn custody(&self) -> &'static str {
            self.custody
        }
        fn sign(&self, bytes: &[u8]) -> Result<String, String> {
            Ok(self.signer.sign(PERMIT, bytes).to_hex())
        }
    }

    fn req(tier: Tier) -> PermitRequest {
        PermitRequest {
            tier,
            effect_type: "vm.start".into(),
            target: "vm:lab/1".into(),
            params: json!({}),
            payload_sha256: "a".repeat(64),
            attempt: 1,
            fences: BTreeMap::new(),
            epoch: 1,
            nonce: "n1".into(),
        }
    }

    #[test]
    fn a_shared_user_host_issues_no_tier_2_permit_and_tier_1_is_unaffected() {
        let view = MemView::new();
        let fx = Fx {
            signer: Signer::from_seed(&[7; 32]),
            custody: "shared_user",
        };
        let refused = issue(&view, &fx, &req(Tier::T2), TsUs(1)).unwrap_err();
        assert!(refused.to_string().contains("Owner action"), "{refused}");
        let (permit, record) = issue(&view, &fx, &req(Tier::T1), TsUs(1)).unwrap();
        assert_eq!(permit.permit.source, "enrollment");
        assert!(record.is_none());
        let sig = kordlet_secrets::sign::Signature::from_hex(&permit.signature).unwrap();
        assert!(verify(
            &fx.signer.public_key(),
            PERMIT,
            &signing_bytes(&permit.permit),
            &sig
        ));
    }

    #[test]
    fn without_an_approval_or_grant_no_permit_is_issued_on_an_isolated_host() {
        let view = MemView::new();
        let fx = Fx {
            signer: Signer::from_seed(&[7; 32]),
            custody: "isolated",
        };
        assert!(matches!(
            issue(&view, &fx, &req(Tier::T2), TsUs(1)),
            Err(IssueError::Authority(_))
        ));
        assert!(matches!(
            issue(&view, &fx, &req(Tier::T4), TsUs(1)),
            Err(IssueError::Permit(_))
        ));
    }
}
