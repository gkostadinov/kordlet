//! The approvals service (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety surface (F1).
//!
//! [`issue`] turns a payload into a signed permit for the custody process, in this order:
//!
//! 1. the tier is classified from the payload and the target profile (`kordlet_domain::tier::classify`), never taken
//!    from the caller, and never below the effect type's declared class;
//! 2. a tier 2 or higher permit needs custody isolation `isolated`; otherwise the request ends in a refusal that names
//!    the owner action;
//! 3. the domain's `Authorize` command finds the accepted approval for exactly this payload, or the grant that covers
//!    every target, and records its use in the same step (the approval consumed, the grant use journaled), answering
//!    the source and a nonce derived from it;
//! 4. only then does the custody process sign the permit under `kordlet/permit/v1` through a [`PermitSigner`] (local
//!    IPC to `fx`, where the key lives).
//!
//! So one approval yields one permit: a second `Authorize` for it finds it consumed, and two concurrent ones are
//! serialised by the domain's single writer.

use std::collections::BTreeMap;

use kordlet_domain::command::approval::{AuthorizeArgs, Cmd, Reply as ApprovalReply, payload_parts, tier_floor};
use kordlet_domain::permit::{Permit, may_issue, signing_bytes};
use kordlet_domain::tier::{Effect, EffectClasses, TargetProfile, Tier, classify};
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
    #[error("the payload: {0}")]
    Payload(String),
    #[error("no authority: {0}")]
    Authority(String),
    #[error("the custody process could not sign: {0}")]
    Signer(String),
}

/// What a permit is asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct PermitRequest {
    /// `{effect_type, targets, params}`; for exec effects `params.argv` is the argv.
    pub payload: Value,
    /// The target's profile, which decides exec tiers.
    pub profile: TargetProfile,
    pub attempt: i64,
    pub fences: BTreeMap<String, u64>,
    pub epoch: u64,
}

/// The tier of a request: classified from the payload, never below the declared class.
pub fn classify_request(req: &PermitRequest) -> Result<Tier, IssueError> {
    let (effect_type, _, params) = payload_parts(&req.payload).map_err(|e| IssueError::Payload(format!("{e:?}")))?;
    let argv: Vec<String> = params
        .get("argv")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let tier = classify(
        &Effect {
            effect_type: effect_type.clone(),
            argv,
        },
        &req.profile,
        &EffectClasses::builtin(),
    );
    Ok(tier.max(tier_floor(&effect_type)))
}

/// Issues a permit for `req` at `now`. `submit` runs a domain command and answers its reply (the controller's
/// handle); the permit is signed only after `Authorize` committed.
pub fn issue(
    signer: &dyn PermitSigner,
    req: &PermitRequest,
    now: TsUs,
    submit: &mut dyn FnMut(Cmd) -> Result<kordlet_domain::Reply, String>,
) -> Result<SignedPermit, IssueError> {
    let tier = classify_request(req)?;
    may_issue(tier, signer.custody())?;
    let reply = submit(Cmd::Authorize(Box::new(AuthorizeArgs {
        payload: req.payload.clone(),
        tier,
        attempt: req.attempt,
    })))
    .map_err(IssueError::Authority)?;
    let kordlet_domain::Reply::Approval(ApprovalReply::Authorized {
        source,
        payload_sha256,
        tier: _,
        nonce,
    }) = reply
    else {
        return Err(IssueError::Authority("unexpected reply".into()));
    };
    let (effect_type, _, _) = payload_parts(&req.payload).map_err(|e| IssueError::Payload(format!("{e:?}")))?;
    let permit = Permit {
        effect: effect_type,
        payload_sha256,
        attempt: req.attempt,
        fences: req.fences.clone(),
        source,
        not_before_us: now.0,
        expires_at_us: now.0 + PERMIT_TTL_US,
        nonce,
        epoch: req.epoch,
    };
    let signature = signer.sign(&signing_bytes(&permit)).map_err(IssueError::Signer)?;
    Ok(SignedPermit { permit, signature })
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
    use kordlet_domain::approval::{Channel, Principal};
    use kordlet_domain::command::approval::RequestArgs;
    use kordlet_domain::engine::{Actor, Command, Ctx, Submission};
    use kordlet_domain::view::MemView;
    use kordlet_secrets::sign::{PERMIT, Signature, Signer, verify};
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

    struct NoKit;

    impl kordlet_domain::Prompts for NoKit {
        fn render(&self, key: kordlet_domain::PromptKey, _: &kordlet_domain::PromptVars) -> kordlet_domain::Rendered {
            kordlet_domain::Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Seq(u8);

    impl kordlet_types::Entropy for Seq {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    fn submit_to(view: &mut MemView, entropy: &mut Seq, cmd: Cmd) -> Result<kordlet_domain::Reply, String> {
        let config = kordlet_domain::config::Config::default();
        let flags = kordlet_types::Flags::none();
        let mut ctx = Ctx {
            view,
            now: TsUs(1_000_000),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy,
        };
        let d = kordlet_domain::decide(&mut ctx, Submission::new(Command::Approval(cmd), Actor::new("test")))
            .map_err(|e| format!("{e:?}"))?;
        view.apply_events(&d.events);
        Ok(d.reply)
    }

    fn profile() -> TargetProfile {
        TargetProfile {
            read_only: vec![],
            mutating: vec![],
            mutating_tier: Tier::T2,
            highest: Tier::T3,
        }
    }

    fn req(payload: Value) -> PermitRequest {
        PermitRequest {
            payload,
            profile: profile(),
            attempt: 1,
            fences: BTreeMap::new(),
            epoch: 1,
        }
    }

    #[test]
    fn one_accepted_approval_yields_one_signed_permit_for_its_payload() {
        let mut view = MemView::new();
        let mut entropy = Seq(0);
        let fx = Fx {
            signer: Signer::from_seed(&[7; 32]),
            custody: "isolated",
        };
        let payload = json!({"effect_type": "deploy.run", "targets": ["env:staging"], "params": {"head": "a"}});
        let id = match submit_to(
            &mut view,
            &mut entropy,
            Cmd::Request(Box::new(RequestArgs {
                kind: "effect".into(),
                tier: Tier::T2,
                subject: "run:r1".into(),
                payload: payload.clone(),
                preview: String::new(),
                targets: vec![],
                blast_radius: "env".into(),
                requested_by: "agent".into(),
                ttl_s: 3600,
            })),
        )
        .unwrap()
        {
            kordlet_domain::Reply::Approval(ApprovalReply::Requested { id, .. }) => id,
            other => panic!("{other:?}"),
        };
        submit_to(
            &mut view,
            &mut entropy,
            Cmd::Decide {
                id: id.clone(),
                accepted: true,
                principal: Principal::Owner(Channel::Web),
                assertion: None,
            },
        )
        .unwrap();
        let mut submit = |cmd| submit_to(&mut view, &mut entropy, cmd);
        let permit = issue(&fx, &req(payload.clone()), TsUs(2), &mut submit).unwrap();
        assert_eq!(permit.permit.source, format!("approval:{id}"));
        let sig = Signature::from_hex(&permit.signature).unwrap();
        assert!(verify(
            &fx.signer.public_key(),
            PERMIT,
            &signing_bytes(&permit.permit),
            &sig
        ));
        assert!(
            matches!(
                issue(&fx, &req(payload), TsUs(3), &mut submit),
                Err(IssueError::Authority(_))
            ),
            "the approval is consumed: no second permit"
        );
    }

    #[test]
    fn the_tier_comes_from_the_payload_and_a_shared_user_host_issues_no_tier_2_permit() {
        let fx = Fx {
            signer: Signer::from_seed(&[7; 32]),
            custody: "shared_user",
        };
        let mut never = |_: Cmd| -> Result<kordlet_domain::Reply, String> { panic!("must not reach the domain") };
        let reboot = json!({"effect_type": "host.reboot", "targets": ["host:lab"]});
        let refused = issue(&fx, &req(reboot.clone()), TsUs(1), &mut never).unwrap_err();
        assert!(refused.to_string().contains("Owner action"), "{refused}");
        assert_eq!(
            classify_request(&req(reboot)).unwrap(),
            Tier::T3,
            "a reboot is T3 whatever the caller says"
        );
        let unknown_exec =
            json!({"effect_type": "ssh.exec", "targets": ["host:lab"], "params": {"argv": ["rm", "-rf", "/"]}});
        assert_eq!(
            classify_request(&req(unknown_exec)).unwrap(),
            Tier::T3,
            "an unknown command is the highest tier"
        );
        let probe = json!({"effect_type": "probe.read", "targets": ["host:lab"]});
        let mut automatic = |_: Cmd| {
            Ok(kordlet_domain::Reply::Approval(ApprovalReply::Authorized {
                source: "enrollment".into(),
                payload_sha256: "a".repeat(64),
                tier: Tier::T0,
                nonce: "n".repeat(32),
            }))
        };
        assert!(
            issue(&fx, &req(probe), TsUs(1), &mut automatic).is_ok(),
            "tier 0 is unaffected"
        );
    }
}
