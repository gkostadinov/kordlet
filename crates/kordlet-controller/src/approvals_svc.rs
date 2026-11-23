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

use kordlet_domain::View as _;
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
    issue_at_least(signer, req, Tier::T0, now, submit)
}

/// [`issue`] for an effect whose tier is never below `floor` (a workflow phase's tier): the classification is raised
/// to it, so the authority the domain looks for, and the custody rule, are those of the higher tier.
pub fn issue_at_least(
    signer: &dyn PermitSigner,
    req: &PermitRequest,
    floor: Tier,
    now: TsUs,
    submit: &mut dyn FnMut(Cmd) -> Result<kordlet_domain::Reply, String>,
) -> Result<SignedPermit, IssueError> {
    let tier = classify_request(req)?.max(floor);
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
        self.submit_as(kordlet_domain::Command::Approval(cmd), ACTOR)
    }

    /// Submits `command` to the writer as `actor` and waits for its reply.
    fn submit_as(&self, command: kordlet_domain::Command, actor: &str) -> Result<kordlet_domain::Reply, String> {
        let sub = kordlet_domain::Submission::new(command, kordlet_domain::Actor::new(actor));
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

// ------------------------------------------------------------------------------------------------------------------
// Custody effects (P8-02).

/// How long the controller waits for the custody process to perform one effect (an image write is the longest). An
/// answer that does not come in time leaves the effect `unknown`, to be read back.
pub const EFFECT_WAIT: Duration = Duration::from_secs(45 * 60);
/// How often the custody service looks for work.
pub const CUSTODY_EVERY: Duration = Duration::from_secs(5);
/// How long an effect's lease on its target is taken for.
pub const EFFECT_LEASE_S: i64 = 3_600;
/// The actor the custody service submits as (`kordlet_domain::command::system::CUSTODY_ACTOR`).
pub const CUSTODY_ACTOR: &str = kordlet_domain::command::system::CUSTODY_ACTOR;

/// The custody process's effect ops, as the controller uses them (`kordlet_worker::fx::EffectHost`): the IPC client in
/// production ([`FxEffects`]).
pub trait CustodyFx: Send + Sync {
    /// The targets it performs effects on (`{uri, kind, effects, tiers?}`) and its receipt key.
    fn targets(&self) -> Result<(Vec<Value>, kordlet_secrets::PublicKey), String>;
    /// Its answer to an `effect` request, `ok` or not; `Err` only when no answer came.
    fn effect(&self, req: &Value) -> Result<Value, String>;
    /// Its `effect-status` of a nonce: `{intent, receipt}`.
    fn status(&self, nonce: &str) -> Result<Value, String>;
}

/// [`CustodyFx`] over the custody process's control socket.
pub struct FxEffects {
    pub endpoint: Endpoint,
}

impl CustodyFx for FxEffects {
    fn targets(&self) -> Result<(Vec<Value>, kordlet_secrets::PublicKey), String> {
        let answer = fx_call(&self.endpoint, &json!({"op": "targets"}))?;
        let key = answer
            .get("receipt_key")
            .and_then(Value::as_str)
            .and_then(kordlet_secrets::PublicKey::from_hex)
            .ok_or("the custody process answered no receipt key")?;
        let targets = answer
            .get("targets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok((targets, key))
    }

    fn effect(&self, req: &Value) -> Result<Value, String> {
        kordlet_net::ipc::call_within(&self.endpoint, req, EFFECT_WAIT).map_err(|e| format!("the custody process: {e}"))
    }

    fn status(&self, nonce: &str) -> Result<Value, String> {
        fx_call(&self.endpoint, &json!({"op": "effect-status", "nonce": nonce}))
    }
}

/// The target profile the controller classifies an effect on `target` by: the SSH host's own tier profile the custody
/// process reports, else none (a declared effect class decides; an exec effect then takes tier 3).
fn profile_of(described: &Value) -> TargetProfile {
    let tier = |k: &str, default: Tier| {
        described
            .pointer(&format!("/tiers/{k}"))
            .and_then(Value::as_u64)
            .and_then(|t| Tier::parse(&format!("T{t}")))
            .unwrap_or(default)
    };
    let prefixes = |k: &str| -> Vec<Vec<String>> {
        described
            .pointer(&format!("/tiers/{k}"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    };
    TargetProfile {
        read_only: prefixes("read_only"),
        mutating: prefixes("mutating"),
        mutating_tier: tier("mutating_tier", Tier::T2),
        highest: tier("highest_tier", Tier::T3),
    }
}

/// Whether a receipt the custody process answered is intact under its receipt key.
fn intact(key: &kordlet_secrets::PublicKey, receipt: &Value) -> bool {
    serde_json::from_value::<kordlet_types::receipt::EvidenceReceipt>(receipt.clone())
        .is_ok_and(|r| kordlet_targets::effects::receipt::intact(key, &r))
}

/// `<effect_type> on <target>`.
fn label(payload: &Value) -> String {
    format!(
        "{} on {}",
        payload.get("effect_type").and_then(Value::as_str).unwrap_or("?"),
        payload.pointer("/targets/0").and_then(Value::as_str).unwrap_or("?")
    )
}

/// The custody service: moves every workflow custody phase's next effect on (`kordlet_domain::workflow::engine::
/// custody_work`), one pass at a time ([`CustodyDriver::pass`]), each step recorded on the run as the actor `custody`
/// and in the effect ledger:
///
/// 1. the target must be one the custody process performs that effect on, or the run blocks naming the owner action
///    (enroll it in `[[custody.targets]]`);
/// 2. the tier is classified (the target's own SSH profile, else the declared class) and raised to the phase's;
///    from tier 2 on the effect takes an exclusive lease on its target, whose fence the permit carries;
/// 3. a permit is issued through [`issue_at_least`]: the domain's automatic authority for tiers 0 and 1, a standing
///    grant or the owner's accepted approval of exactly this payload from tier 2 (tier 3: with the owner's passkey);
///    with none, the owner is asked for one ([`RequestArgs`], kind `effect`) and the effect waits; on a `shared_user`
///    host a tier 2 or higher permit is refused and the run blocks naming the owner action;
/// 4. the effect is written in the effect ledger (`custody:<nonce>`, expecting its passed receipt or an observation
///    in which its expect rules hold), recorded on the run as sent, and performed by the custody process;
/// 5. its receipt, verified under the custody process's receipt key (pinned at the first answer), is recorded: the
///    domain counts it only for exactly that permit and payload. A refusal performed nothing and fails the phase; an
///    answer that did not come, or an `unknown` receipt, leaves the effect `unknown` for the probe service's read-back
///    ([`custody_read_back`]), and the phase waits; an effect the ledger confirmed, failed, found absent or cannot
///    prove moves the phase accordingly. Nothing is ever sent twice.
pub struct CustodyDriver {
    service: Arc<ApprovalsService>,
    fx: Box<dyn CustodyFx>,
    inflight: std::sync::Mutex<std::collections::BTreeSet<String>>,
    said: std::sync::Mutex<BTreeMap<String, String>>,
    key: std::sync::Mutex<Option<String>>,
}

impl CustodyDriver {
    pub fn new(service: Arc<ApprovalsService>, fx: Box<dyn CustodyFx>) -> CustodyDriver {
        CustodyDriver {
            service,
            fx,
            inflight: Default::default(),
            said: Default::default(),
            key: Default::default(),
        }
    }

    fn submit(&self, command: kordlet_domain::Command, actor: &str) -> Result<kordlet_domain::Reply, String> {
        self.service.submit_as(command, actor)
    }

    fn update(&self, w: &kordlet_domain::workflow::engine::CustodyWork, update: Value) -> Result<(), String> {
        let cmd = kordlet_domain::command::card::Cmd::WorkflowCustody {
            run_id: w.run_id.clone(),
            phase: w.phase.clone(),
            update,
        };
        self.submit(kordlet_domain::Command::Card(cmd), CUSTODY_ACTOR)
            .map(|_| ())
    }

    /// Says on the run what the phase waits for, once per reason.
    fn waiting(&self, w: &kordlet_domain::workflow::engine::CustodyWork, reason: String) {
        let key = format!("{}/{}", w.run_id, w.phase);
        let mut said = self.said.lock().unwrap_or_else(|p| p.into_inner());
        if said.get(&key) == Some(&reason) {
            return;
        }
        if self.update(w, json!({"kind": "waiting", "reason": reason})).is_ok() {
            said.insert(key, reason);
        }
    }

    fn ledger(&self, cmd: kordlet_domain::command::effect::Cmd) -> Result<kordlet_domain::Reply, String> {
        self.submit(kordlet_domain::Command::Effect(cmd), CUSTODY_ACTOR)
    }

    fn mark(&self, effect_id: &str, to: kordlet_domain::effect::EffectState, reason: &str) {
        let _ = self.ledger(kordlet_domain::command::effect::Cmd::Mark {
            effect_id: effect_id.to_string(),
            to,
            reason: reason.to_string(),
        });
    }

    /// The custody process's receipt key, pinned at its first answer: a later answer naming another key is refused.
    fn pin(&self, key: kordlet_secrets::PublicKey) -> Result<kordlet_secrets::PublicKey, String> {
        let mut pinned = self.key.lock().unwrap_or_else(|p| p.into_inner());
        match pinned.as_deref() {
            Some(k) if k != key.to_hex() => Err(
                "the custody process answers with another receipt key than it did; the owner checks the custody \
                 store before effects go on"
                    .into(),
            ),
            Some(_) => Ok(key),
            None => {
                *pinned = Some(key.to_hex());
                Ok(key)
            }
        }
    }

    /// One pass over the custody work: answers how many effects it moved.
    pub fn pass(&self) -> usize {
        let work = {
            let live = self.service.handle.live();
            kordlet_domain::workflow::engine::custody_work(&*live)
        };
        if work.is_empty() {
            return 0;
        }
        let (targets, key) = match self.fx.targets().and_then(|(t, k)| Ok((t, self.pin(k)?))) {
            Ok(found) => found,
            Err(e) => {
                for w in &work {
                    self.waiting(w, format!("The {} phase waits for the custody process: {e}", w.phase));
                }
                return 0;
            }
        };
        let mut moved = 0;
        for w in &work {
            let inflight = self
                .inflight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&w.effect_id);
            if inflight {
                continue;
            }
            if self.step(w, &targets, &key) {
                moved += 1;
            }
        }
        moved
    }

    fn step(
        &self,
        w: &kordlet_domain::workflow::engine::CustodyWork,
        targets: &[Value],
        key: &kordlet_secrets::PublicKey,
    ) -> bool {
        match w.state.as_str() {
            "sent" => self.settle_sent(w, key),
            "approval" => {
                let status = {
                    let live = self.service.handle.live();
                    live.entity(kordlet_domain::entities::approval::KIND, &w.approval_id)
                        .and_then(|d| d.get("status").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_default()
                };
                match status.as_str() {
                    "pending" => false,
                    "accepted" => self.send(w, targets, key),
                    "consumed" => {
                        let reason = format!(
                            "{}'s approval was used by a permit whose effect was not written down, so nothing was \
                             performed; retry the card to ask for a new one",
                            label(&w.payload)
                        );
                        self.update(w, json!({"kind": "failed", "reason": reason})).is_ok()
                    }
                    other => {
                        let reason = format!("{} was not approved ({other})", label(&w.payload));
                        self.update(w, json!({"kind": "failed", "reason": reason})).is_ok()
                    }
                }
            }
            _ => self.send(w, targets, key),
        }
    }

    /// Takes an exclusive lease on `target` for this effect: answers its id and fence.
    fn lease(&self, w: &kordlet_domain::workflow::engine::CustodyWork, target: &str) -> Result<(String, u64), String> {
        use kordlet_domain::command::resource::{AcquireArgs, Cmd as ResourceCmd, Reply as ResourceReply};
        let _ = self.submit(
            kordlet_domain::Command::Resource(ResourceCmd::Define {
                id: target.to_string(),
                kind: "exclusive".into(),
                capacity: 1.0,
            }),
            "system",
        );
        let holder = format!("kordlet:custody-{}-{}-{}:{}", w.run_id, w.phase, w.index, w.attempt);
        match self.submit(
            kordlet_domain::Command::Resource(ResourceCmd::Acquire(Box::new(AcquireArgs {
                resource: target.to_string(),
                holder,
                mode: "exclusive".into(),
                amount: 1.0,
                ttl_s: EFFECT_LEASE_S,
                proof_sha256: None,
                epoch: self.service.epoch(),
                by: "system".into(),
            }))),
            "system",
        )? {
            kordlet_domain::Reply::Resource(ResourceReply::Lease { lease_id, fence }) => Ok((lease_id, fence)),
            _ => Err("the lease was not granted".into()),
        }
    }

    fn release(&self, target: &str, lease: &Option<(String, u64)>, receipt: Option<String>) {
        if let Some((lease_id, fence)) = lease {
            let _ = self.submit(
                kordlet_domain::Command::Resource(kordlet_domain::command::resource::Cmd::Release {
                    resource: target.to_string(),
                    lease_id: lease_id.clone(),
                    fence: *fence,
                    receipt,
                    by: "system".into(),
                }),
                "system",
            );
        }
    }

    /// Issues the effect's permit (or asks the owner for the approval it needs) and performs it.
    fn send(
        &self,
        w: &kordlet_domain::workflow::engine::CustodyWork,
        targets: &[Value],
        key: &kordlet_secrets::PublicKey,
    ) -> bool {
        let what = label(&w.payload);
        let target = w
            .payload
            .pointer("/targets/0")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let effect_type = w.payload.get("effect_type").and_then(Value::as_str).unwrap_or_default();
        let blocked = |reason: String| self.update(w, json!({"kind": "blocked", "reason": reason})).is_ok();
        let Some(described) = targets
            .iter()
            .find(|t| t.get("uri").and_then(Value::as_str) == Some(target.as_str()))
        else {
            return blocked(format!(
                "The {} phase waits for an owner action: the custody process has no target {target}. Enroll it in \
                 the custody process's [[custody.targets]] and retry the card. Nothing was performed.",
                w.phase
            ));
        };
        let performs = effect_type == kordlet_domain::workflow::engine::OBSERVE_EFFECT
            || described
                .get("effects")
                .and_then(Value::as_array)
                .is_some_and(|e| e.iter().any(|x| x.as_str() == Some(effect_type)));
        if !performs {
            return blocked(format!(
                "The {} phase waits for an owner action: the custody process's target {target} does not perform \
                 {effect_type}. Correct the project's workflow_effects or the target and retry the card. Nothing \
                 was performed.",
                w.phase
            ));
        }
        let floor = Tier::parse(&w.tier_floor).unwrap_or(Tier::T0);
        let mut req = PermitRequest {
            payload: w.payload.clone(),
            profile: profile_of(described),
            attempt: w.attempt,
            fences: BTreeMap::new(),
            epoch: self.service.epoch(),
        };
        let tier = match classify_request(&req) {
            Ok(t) => t.max(floor),
            Err(e) => {
                return self
                    .update(w, json!({"kind": "failed", "reason": e.to_string()}))
                    .is_ok();
            }
        };
        let mut lease = None;
        if tier >= Tier::T2 && may_issue(tier, self.service.signer().custody()).is_ok() {
            match self.lease(w, &target) {
                Ok((id, fence)) => {
                    req.fences.insert(target.clone(), fence);
                    lease = Some((id, fence));
                }
                Err(e) => {
                    self.waiting(w, format!("{what} waits for its target's lease: {e}"));
                    return false;
                }
            }
        }
        let signed = match issue_at_least(&*self.service.signer, &req, floor, self.service.now(), &mut |cmd| {
            self.service.submit(cmd)
        }) {
            Ok(signed) => signed,
            Err(e) => {
                self.release(&target, &lease, None);
                return match e {
                    IssueError::Authority(_) if tier >= Tier::T2 && w.state == "pending" => {
                        let args = RequestArgs {
                            kind: "effect".into(),
                            tier,
                            subject: format!("workflow:{}:{}:{}", w.run_id, w.phase, w.index),
                            payload: w.payload.clone(),
                            preview: format!(
                                "{what}, for the {} phase of the {} workflow on {}",
                                w.phase, w.template, w.project
                            ),
                            targets: vec![target.clone()],
                            blast_radius: described
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("target")
                                .to_string(),
                            requested_by: "system".into(),
                            ttl_s: 7 * 86_400,
                        };
                        match self.service.request(args) {
                            Ok(id) => self
                                .update(w, json!({"kind": "approval", "index": w.index, "approval_id": id}))
                                .is_ok(),
                            Err(e) => blocked(format!("{what} needs your approval, which could not be asked: {e}")),
                        }
                    }
                    IssueError::Permit(refusal) => {
                        blocked(format!("The {} phase waits for an owner action: {refusal}", w.phase))
                    }
                    IssueError::Signer(e) => blocked(format!(
                        "The {} phase waits for an owner action: the custody process could not sign {what}'s \
                         permit: {e}",
                        w.phase
                    )),
                    other => self
                        .update(w, json!({"kind": "failed", "reason": other.to_string()}))
                        .is_ok(),
                };
            }
        };
        let moved = self.perform(w, &signed, &req.fences, key);
        self.release(&target, &lease, None);
        moved
    }

    /// Writes the effect down, performs it in the custody process and settles what it answered.
    fn perform(
        &self,
        w: &kordlet_domain::workflow::engine::CustodyWork,
        signed: &SignedPermit,
        fences: &BTreeMap<String, u64>,
        key: &kordlet_secrets::PublicKey,
    ) -> bool {
        use kordlet_domain::command::effect::{Cmd as EffectCmd, Intent, Reply as EffectReply};
        use kordlet_domain::effect::EffectState;
        let target = w
            .payload
            .pointer("/targets/0")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let rules: Vec<kordlet_types::events::effect::CustodyRule> =
            serde_json::from_value(w.payload.get("expect").cloned().unwrap_or(json!([]))).unwrap_or_default();
        let nonce = signed.permit.nonce.clone();
        let intended = self.ledger(EffectCmd::Intend(Box::new(Intent {
            kind: "custody".into(),
            target: target.clone(),
            payload_sha256: signed.permit.payload_sha256.clone(),
            idem_key: format!("custody:{nonce}"),
            expect: kordlet_types::events::effect::Expect::Custody {
                nonce: nonce.clone(),
                effect_type: signed.permit.effect.clone(),
                target,
                rules,
                expires_at_us: signed.permit.expires_at_us,
            },
            run_id: Some(w.run_id.clone()),
        })));
        let effect_id = match intended {
            Ok(kordlet_domain::Reply::Effect(EffectReply::Intended { effect_id })) => effect_id,
            other => {
                // Never performed without its ledger entry: the permit expires unused.
                let why = match other {
                    Err(e) => e,
                    Ok(_) => "unexpected reply".into(),
                };
                self.waiting(
                    w,
                    format!("{} could not be written down before it ran: {why}", label(&w.payload)),
                );
                return false;
            }
        };
        let sent = json!({"kind": "sent", "index": w.index, "effect_id": effect_id, "nonce": nonce});
        if let Err(e) = self.update(w, sent) {
            self.mark(
                &effect_id,
                EffectState::Failed,
                &format!("not recorded on its run: {e}"),
            );
            return false;
        }
        self.mark(
            &effect_id,
            EffectState::Permitted,
            &format!("permit from {}", signed.permit.source),
        );
        self.mark(&effect_id, EffectState::Executing, "sent to the custody process");
        self.inflight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(effect_id.clone());
        let answer = self.fx.effect(
            &json!({"op": "effect", "permit": signed.permit, "signature": signed.signature,
            "payload": w.payload, "fences": fences}),
        );
        let mut sent_work = w.clone();
        sent_work.state = "sent".into();
        sent_work.effect_id = effect_id.clone();
        sent_work.nonce = nonce;
        self.settle_answer(&sent_work, answer, key);
        self.inflight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&effect_id);
        true
    }

    /// Settles what the custody process answered to a sent effect.
    fn settle_answer(
        &self,
        w: &kordlet_domain::workflow::engine::CustodyWork,
        answer: Result<Value, String>,
        key: &kordlet_secrets::PublicKey,
    ) {
        use kordlet_domain::effect::EffectState;
        let what = label(&w.payload);
        let unknown = |why: String| {
            self.mark(&w.effect_id, EffectState::Unknown, &why);
            self.waiting(
                w,
                format!("{what}'s outcome is not known ({why}); it is read back, never sent again"),
            );
        };
        let answer = match answer {
            Ok(a) => a,
            Err(e) => return unknown(format!("the custody process's answer was lost: {e}")),
        };
        if answer.get("ok") != Some(&Value::Bool(true)) {
            let error = answer
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("refused")
                .to_string();
            if answer.get("inspect") == Some(&Value::Bool(true)) {
                return unknown(error);
            }
            self.mark(&w.effect_id, EffectState::Failed, &error);
            let reason = format!("the custody process refused {what}: {error}. Nothing was performed.");
            let _ = self.update(w, json!({"kind": "failed", "reason": reason}));
            return;
        }
        let receipt = answer.get("receipt").cloned().unwrap_or(Value::Null);
        if !intact(key, &receipt) {
            return unknown("its receipt does not verify under the custody process's receipt key".into());
        }
        let status = receipt.get("status").and_then(Value::as_str).unwrap_or_default();
        match status {
            "passed" | "observed" => self.mark(&w.effect_id, EffectState::Confirmed, "its receipt"),
            "unknown" => return unknown("a step's answer was lost".into()),
            _ => self.mark(&w.effect_id, EffectState::Failed, &format!("its receipt is {status}")),
        }
        let _ = self.update(w, json!({"kind": "receipt", "index": w.index, "receipt": receipt}));
    }

    /// A sent effect not in flight here: settled from the effect ledger and the custody process's read-back.
    fn settle_sent(&self, w: &kordlet_domain::workflow::engine::CustodyWork, key: &kordlet_secrets::PublicKey) -> bool {
        use kordlet_domain::effect::EffectState;
        let doc = {
            let live = self.service.handle.live();
            live.entity(kordlet_domain::entities::effect::KIND, &w.effect_id)
        };
        let Some(doc) = doc else {
            return false;
        };
        let what = label(&w.payload);
        let state = doc.get("state").and_then(Value::as_str).unwrap_or_default().to_string();
        let status = self.fx.status(&w.nonce);
        let receipt = status
            .as_ref()
            .ok()
            .and_then(|s| s.get("receipt").cloned())
            .filter(|r| intact(key, r));
        match state.as_str() {
            // The controller restarted while the effect was out: what the custody process holds decides.
            "intended" | "permitted" | "executing" => {
                let Ok(status) = status else {
                    return false;
                };
                if let Some(receipt) = receipt {
                    self.settle_answer(w, Ok(json!({"ok": true, "receipt": receipt})), key);
                    return true;
                }
                let expired = doc
                    .pointer("/expect/expires_at_us")
                    .and_then(Value::as_i64)
                    .is_some_and(|t| self.service.now().0 >= t);
                if status.get("intent") == Some(&Value::Bool(true)) {
                    self.mark(
                        &w.effect_id,
                        EffectState::Unknown,
                        "the controller lost the custody process's answer",
                    );
                    return true;
                }
                if expired {
                    self.mark(
                        &w.effect_id,
                        EffectState::Failed,
                        "its permit expired before it started",
                    );
                    let reason = format!("{what} never started: its permit expired first. Nothing was performed.");
                    return self.update(w, json!({"kind": "failed", "reason": reason})).is_ok();
                }
                false
            }
            "confirmed" => match receipt
                .filter(|r| matches!(r.get("status").and_then(Value::as_str), Some("passed" | "observed")))
            {
                Some(r) => self.update(w, json!({"kind": "receipt", "index": w.index, "receipt": r})),
                None => {
                    let seen = doc.pointer("/last_observation/receipt").cloned().unwrap_or(Value::Null);
                    self.update(
                        w,
                        json!({"kind": "receipt", "index": w.index, "receipt": seen, "read_back": true}),
                    )
                }
            }
            .is_ok(),
            "failed" => {
                let reason = doc.get("reason").and_then(Value::as_str).unwrap_or("it failed");
                match receipt {
                    Some(r) => self.update(w, json!({"kind": "receipt", "index": w.index, "receipt": r})),
                    None => self.update(
                        w,
                        json!({"kind": "failed", "reason": format!("{what} failed: {reason}")}),
                    ),
                }
                .is_ok()
            }
            "absent" => {
                let reason = format!("{what} never ran: its permit expired before the custody process started it");
                self.update(w, json!({"kind": "failed", "reason": reason})).is_ok()
            }
            "unverifiable" => {
                let cause = doc.get("cause").and_then(Value::as_str).unwrap_or("not provable");
                self.waiting(
                    w,
                    format!(
                        "{what}'s outcome could not be proven ({cause}); check again (POST /api/v2/effects/{}/\
                         reconcile) or decide the card",
                        w.effect_id
                    ),
                );
                false
            }
            _ => false,
        }
    }
}

/// The read-back of an uncertain custody effect (`probe_svc`, `EffectReconcile`): what the custody process holds of
/// its permit (the intent record and the outcome receipt); when the outcome is unknown or missing and the effect names
/// expect rules, a custody observation of its target under its own tier 0 permit, against those rules. A receipt that
/// does not verify under the receipt key counts as none. Nothing is ever sent again.
pub fn custody_read_back(
    service: &ApprovalsService,
    fx: &dyn CustodyFx,
    expect: &kordlet_types::events::effect::Expect,
) -> kordlet_types::events::effect::Observation {
    use kordlet_types::events::effect::{Expect, Observation};
    let Expect::Custody {
        nonce,
        target,
        rules,
        expires_at_us,
        ..
    } = expect
    else {
        return Observation::Unreachable {
            detail: "not a custody effect".into(),
        };
    };
    let unreachable = |detail: String| Observation::Unreachable { detail };
    let key = match fx.targets() {
        Ok((_, key)) => key,
        Err(e) => return unreachable(e),
    };
    let status = match fx.status(nonce) {
        Ok(s) => s,
        Err(e) => return unreachable(e),
    };
    let now = service.now();
    let intent = status.get("intent") == Some(&Value::Bool(true));
    let permit_expired = now.0 >= *expires_at_us;
    let receipt = status.get("receipt").cloned().filter(|r| intact(&key, r));
    let receipt_status = receipt
        .as_ref()
        .and_then(|r| r.get("status").and_then(Value::as_str))
        .map(str::to_string);
    let settled = matches!(
        receipt_status.as_deref(),
        Some("passed" | "failed" | "observed" | "not_matched")
    );
    if !intent || settled || rules.is_empty() {
        return Observation::Custody {
            intent,
            permit_expired,
            receipt_status,
            rules_hold: None,
            receipt,
        };
    }
    let payload = json!({"effect_type": kordlet_domain::workflow::engine::OBSERVE_EFFECT, "targets": [target],
        "params": {"reads_back": nonce, "read_at_us": now.0}, "expect": rules});
    let req = PermitRequest {
        payload: payload.clone(),
        profile: TargetProfile {
            read_only: vec![],
            mutating: vec![],
            mutating_tier: Tier::T2,
            highest: Tier::T3,
        },
        attempt: 0,
        fences: BTreeMap::new(),
        epoch: service.epoch(),
    };
    let seen = service
        .issue(&req)
        .map_err(|e| e.to_string())
        .and_then(|signed| {
            fx.effect(
                &json!({"op": "effect", "permit": signed.permit, "signature": signed.signature,
                "payload": payload}),
            )
        })
        .ok()
        .filter(|a| a.get("ok") == Some(&Value::Bool(true)))
        .and_then(|a| a.get("receipt").cloned())
        .filter(|r| intact(&key, r));
    let rules_hold = seen
        .as_ref()
        .and_then(|r| r.get("status").and_then(Value::as_str))
        .and_then(|s| match s {
            "observed" => Some(true),
            "not_matched" => Some(false),
            _ => None,
        });
    Observation::Custody {
        intent,
        permit_expired,
        receipt_status,
        rules_hold,
        receipt: seen.or(receipt),
    }
}

/// Without a custody process, every custody phase that waits blocks naming the owner action: nothing can perform it.
async fn block_without_custody(handle: &crate::Handle) {
    let work = {
        let live = handle.live();
        kordlet_domain::workflow::engine::custody_work(&*live)
    };
    for w in work {
        let reason = format!(
            "The {} phase waits for an owner action: this controller runs no custody process ([custody] fx_socket \
             in its configuration), which alone performs {}. Nothing was performed.",
            w.phase,
            label(&w.payload)
        );
        let cmd = kordlet_domain::command::card::Cmd::WorkflowCustody {
            run_id: w.run_id.clone(),
            phase: w.phase.clone(),
            update: json!({"kind": "blocked", "reason": reason}),
        };
        let _ = handle
            .submit(kordlet_domain::Submission::new(
                kordlet_domain::Command::Card(cmd),
                kordlet_domain::Actor::new(CUSTODY_ACTOR),
            ))
            .await;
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

/// Registration point: with the custody process's socket configured, the [`ApprovalsService`] as this module's state,
/// and with `WorkflowTemplates` the custody service's passes ([`CustodyDriver`], every [`CUSTODY_EVERY`], each on a
/// blocking thread). Without the socket no permit is issued: with `WorkflowTemplates` a task blocks each waiting
/// custody phase naming the owner action, and otherwise nothing runs (`None`).
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let workflows = deps.config.flags.on(kordlet_types::Flag::WorkflowTemplates);
    let Some(socket) = deps.config.fx_socket.clone() else {
        if !workflows {
            return None;
        }
        let handle = deps.handle.clone();
        return Some(crate::ServiceHandle {
            name: SERVICE,
            state: None,
            task: tokio::spawn(async move {
                loop {
                    tokio::time::sleep(CUSTODY_EVERY).await;
                    block_without_custody(&handle).await;
                }
            }),
        });
    };
    let journal = deps.handle.journal().clone();
    let endpoint = Endpoint::Unix(socket);
    let signer = FxPermitSigner {
        endpoint: endpoint.clone(),
        isolation: Box::new(move || crate::release::custody_now(&journal)),
    };
    let state: Arc<ApprovalsService> = Arc::new(ApprovalsService::new(
        Box::new(signer),
        deps.handle.clone(),
        tokio::runtime::Handle::current(),
    ));
    let task = if workflows {
        let driver = Arc::new(CustodyDriver::new(state.clone(), Box::new(FxEffects { endpoint })));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CUSTODY_EVERY).await;
                let driver = driver.clone();
                let _ = tokio::task::spawn_blocking(move || driver.pass()).await;
            }
        })
    } else {
        tokio::spawn(std::future::pending::<()>())
    };
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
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
