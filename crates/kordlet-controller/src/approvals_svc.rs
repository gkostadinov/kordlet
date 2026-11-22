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
//!
//! **The service.** With the custody process's control socket configured (`[custody] fx_socket`), [`service`] runs
//! the [`ApprovalsService`] (its state, under [`SERVICE`]): [`issue`] with the production signer [`FxPermitSigner`],
//! which asks `fx` to sign each permit (`sign-permit`, `kordlet_worker::fx::SigningKeys`) and reads the custody
//! isolation fact for every request (`crate::release::custody_now`), and the domain's commands submitted to the one
//! writer as the actor [`ACTOR`]. Without the socket nothing is run and no permit is issued. Its caller today is the
//! fleet release signing (`crate::release::sign_fleet`, `kordlet admin sign-release`): a fleet manifest is signed in
//! `fx` only on a permit for exactly its payload. On a `shared_user` host a tier 2 or higher request ends in the
//! refusal of step 2, which names the owner action.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kordlet_domain::command::approval::{
    AuthorizeArgs, Cmd, Reply as ApprovalReply, RequestArgs, payload_parts, tier_floor,
};
#[cfg(test)]
use kordlet_domain::permit::signing_bytes;
use kordlet_domain::permit::{Permit, may_issue};
use kordlet_domain::tier::{Effect, EffectClasses, TargetProfile, Tier, classify};
use kordlet_net::ipc::Endpoint;
use kordlet_secrets::custody::CustodyIsolation;
use kordlet_types::TsUs;
use serde_json::{Value, json};

/// How long a permit is valid.
pub const PERMIT_TTL_US: i64 = 10 * 60 * 1_000_000;

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = "approvals_svc";

/// The actor the service's domain commands are journaled under.
pub const ACTOR: &str = "approvals";

/// The source of a permit issued under build mode (`crate::release`): no approval was consumed.
pub const BUILD_MODE_SOURCE: &str = "build_mode";

/// How long the controller waits for the custody process to answer.
pub const FX_WAIT: Duration = Duration::from_secs(30);

/// How long a domain command of the service waits for the writer.
pub const SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Signs permits under `kordlet/permit/v1` with the custody process's key, and reports its custody isolation.
pub trait PermitSigner {
    /// `isolated` or `shared_user`.
    fn custody(&self) -> &'static str;
    /// The signature over the permit's bytes (`kordlet_domain::permit::signing_bytes`), hex.
    fn sign(&self, permit: &Permit) -> Result<String, String>;
}

/// One request to the custody process's control socket; its refusal as the error.
pub fn fx_call(endpoint: &Endpoint, req: &Value) -> Result<Value, String> {
    let answer =
        kordlet_net::ipc::call_within(endpoint, req, FX_WAIT).map_err(|e| format!("the custody process: {e}"))?;
    if answer.get("ok") == Some(&Value::Bool(true)) {
        Ok(answer)
    } else {
        Err(answer
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the custody process refused")
            .to_string())
    }
}

/// The production [`PermitSigner`]: the custody process on this host signs with the permit key only it holds, over
/// its control socket; the custody isolation fact is read for every permit.
pub struct FxPermitSigner {
    pub endpoint: Endpoint,
    pub isolation: Box<dyn Fn() -> CustodyIsolation + Send + Sync>,
}

impl PermitSigner for FxPermitSigner {
    fn custody(&self) -> &'static str {
        match (self.isolation)() {
            CustodyIsolation::Isolated => "isolated",
            CustodyIsolation::SharedUser => "shared_user",
        }
    }

    fn sign(&self, permit: &Permit) -> Result<String, String> {
        let answer = fx_call(&self.endpoint, &json!({"op": "sign-permit", "permit": permit}))?;
        answer
            .get("signature")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "the custody process answered no signature".to_string())
    }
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
    let signature = signer.sign(&permit).map_err(IssueError::Signer)?;
    Ok(SignedPermit { permit, signature })
}

/// A permit for `payload` that consumes no approval, for the one caller whose policy skips the owner's tap: a fleet
/// release under build mode (`crate::release::build_mode`, a recorded setting that ends with the compat window). The
/// tier is classified and the custody rule applied exactly as in [`issue`]; the source says build mode, and the nonce
/// is derived from the payload and `now`.
pub fn issue_build_mode(
    signer: &dyn PermitSigner,
    payload: &Value,
    profile: &TargetProfile,
    epoch: u64,
    now: TsUs,
) -> Result<SignedPermit, IssueError> {
    let req = PermitRequest {
        payload: payload.clone(),
        profile: profile.clone(),
        attempt: 0,
        fences: BTreeMap::new(),
        epoch,
    };
    let tier = classify_request(&req)?;
    may_issue(tier, signer.custody())?;
    let (effect_type, _, _) = payload_parts(payload).map_err(|e| IssueError::Payload(format!("{e:?}")))?;
    let payload_sha256 = kordlet_domain::approval::payload_sha256(payload);
    let nonce = kordlet_types::hash::sha256_hex(format!("{BUILD_MODE_SOURCE}\0{}\0{payload_sha256}", now.0).as_bytes())
        [..32]
        .to_string();
    let permit = Permit {
        effect: effect_type,
        payload_sha256,
        attempt: 0,
        fences: BTreeMap::new(),
        source: BUILD_MODE_SOURCE.into(),
        not_before_us: now.0,
        expires_at_us: now.0 + PERMIT_TTL_US,
        nonce,
        epoch,
    };
    let signature = signer.sign(&permit).map_err(IssueError::Signer)?;
    Ok(SignedPermit { permit, signature })
}

/// The approvals service the controller runs when the custody process's socket is configured: permits through
/// [`issue`] with its signer, approval requests, both submitted to the one writer as [`ACTOR`]. Blocking: call it
/// from a blocking thread (an admin connection, `spawn_blocking`), never from the runtime's own workers.
pub struct ApprovalsService {
    signer: Box<dyn PermitSigner + Send + Sync>,
    handle: crate::Handle,
    rt: tokio::runtime::Handle,
}

impl ApprovalsService {
    pub fn new(signer: Box<dyn PermitSigner + Send + Sync>, handle: crate::Handle, rt: tokio::runtime::Handle) -> Self {
        ApprovalsService { signer, handle, rt }
    }

    /// The signer permits are signed with.
    pub fn signer(&self) -> &dyn PermitSigner {
        &*self.signer
    }

    /// The controller's write epoch, which every permit names.
    pub fn epoch(&self) -> u64 {
        self.handle
            .journal()
            .readers()
            .epoch()
            .ok()
            .and_then(|e| u64::try_from(e).ok())
            .unwrap_or(0)
    }

    /// The controller's clock now.
    pub fn now(&self) -> TsUs {
        self.handle.now()
    }

    fn submit(&self, cmd: Cmd) -> Result<kordlet_domain::Reply, String> {
        let sub = kordlet_domain::Submission::new(
            kordlet_domain::Command::Approval(cmd),
            kordlet_domain::Actor::new(ACTOR),
        );
        let handle = self.handle.clone();
        match self
            .rt
            .block_on(async move { tokio::time::timeout(SUBMIT_TIMEOUT, handle.submit_detailed(sub)).await })
        {
            Ok(Ok(kordlet_domain::Reply::RejectedAfterCommit(r))) => Err(format!("rejected: {}", r.status())),
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the writer did not answer in time".into()),
        }
    }

    /// Issues a permit for `req` ([`issue`]).
    pub fn issue(&self, req: &PermitRequest) -> Result<SignedPermit, IssueError> {
        let now = self.now();
        issue(&*self.signer, req, now, &mut |cmd| self.submit(cmd))
    }

    /// Asks the owner for an approval: answers its id (the pending one when the same payload is pending already).
    pub fn request(&self, args: RequestArgs) -> Result<String, String> {
        match self.submit(Cmd::Request(Box::new(args)))? {
            kordlet_domain::Reply::Approval(ApprovalReply::Requested { id, .. }) => Ok(id),
            _ => Err("unexpected reply".into()),
        }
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

/// Registration point: with the custody process's socket configured, the [`ApprovalsService`] as this module's state
/// (no task of its own runs: the task waits until shutdown). Without it `None`.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let socket = deps.config.fx_socket.clone()?;
    let journal = deps.handle.journal().clone();
    let signer = FxPermitSigner {
        endpoint: Endpoint::Unix(socket),
        isolation: Box::new(move || crate::release::custody_now(&journal)),
    };
    let state: Arc<ApprovalsService> = Arc::new(ApprovalsService::new(
        Box::new(signer),
        deps.handle.clone(),
        tokio::runtime::Handle::current(),
    ));
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task: tokio::spawn(std::future::pending::<()>()),
    })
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
        fn sign(&self, permit: &Permit) -> Result<String, String> {
            Ok(self.signer.sign(PERMIT, &signing_bytes(permit)).to_hex())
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

    // A build-mode permit consumes no approval but keeps every other rule: the tier is classified from the payload, a
    // shared_user host gets none (the refusal names the owner action), and the permit names build mode as its source.
    #[test]
    fn a_build_mode_permit_keeps_the_custody_rule_and_names_its_source() {
        let payload = json!({"effect_type": "release.sign", "targets": ["release:fleet"],
            "params": {"manifest_sha256": "ab".repeat(32)}});
        let shared = Fx {
            signer: Signer::from_seed(&[7; 32]),
            custody: "shared_user",
        };
        let refused = issue_build_mode(&shared, &payload, &profile(), 2, TsUs(10)).unwrap_err();
        assert!(refused.to_string().contains("Owner action"), "{refused}");
        let isolated = Fx {
            signer: Signer::from_seed(&[7; 32]),
            custody: "isolated",
        };
        let permit = issue_build_mode(&isolated, &payload, &profile(), 2, TsUs(10)).unwrap();
        assert_eq!(permit.permit.source, BUILD_MODE_SOURCE);
        assert_eq!(permit.permit.effect, "release.sign");
        assert_eq!(permit.permit.epoch, 2);
        assert_eq!(
            permit.permit.payload_sha256,
            kordlet_domain::approval::payload_sha256(&payload)
        );
        assert!(verify(
            &isolated.signer.public_key(),
            PERMIT,
            &signing_bytes(&permit.permit),
            &Signature::from_hex(&permit.signature).unwrap()
        ));
        assert_eq!(
            classify_request(&req(payload)).unwrap(),
            Tier::T3,
            "signing a fleet release is tier 3"
        );
    }

    // The production signer reports the custody fact it reads, and an fx that is not there signs nothing.
    #[test]
    fn the_fx_signer_reads_the_custody_fact_and_needs_fx() {
        let dir = tempfile::tempdir().unwrap();
        let signer = FxPermitSigner {
            endpoint: Endpoint::Unix(dir.path().join("absent.sock")),
            isolation: Box::new(|| CustodyIsolation::SharedUser),
        };
        assert_eq!(signer.custody(), "shared_user");
        let isolated = FxPermitSigner {
            isolation: Box::new(|| CustodyIsolation::Isolated),
            ..signer
        };
        assert_eq!(isolated.custody(), "isolated");
        let permit = Permit {
            effect: "release.sign".into(),
            payload_sha256: "a".repeat(64),
            attempt: 0,
            fences: BTreeMap::new(),
            source: "approval:ap-1".into(),
            not_before_us: 1,
            expires_at_us: 2,
            nonce: "n".repeat(32),
            epoch: 1,
        };
        assert!(isolated.sign(&permit).unwrap_err().contains("custody process"));
    }
}
