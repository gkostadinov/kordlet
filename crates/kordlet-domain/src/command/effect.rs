//! Command family `effect`: the ledger of effects outside a workspace (`crate::effect`). Flag `EffectReconcile`.
//!
//! `Intend` writes an effect down before anything is sent and is refused when its idempotency key already executed
//! or has an uncertain outcome. `Mark` moves it along the transition table (never from `unknown` back to
//! `executing`). `Observe` applies a read-back's verdict to an unknown or reconciling effect. `Reconcile` (the owner's
//! "check again", or the probe service's next read) puts an unknown or unverifiable effect into `reconciling`.
//!
//! **Production wiring.** With the flag on, a claim of a merge step under a pull-request policy writes the attempt's
//! effect with its lease ([`record_claim`]: intended, permitted, executing, keyed per attempt). The step's answer
//! settles it ([`react`]): a verified merge receipt confirms it, a pull request that waits for its checks ends it
//! (`failed`: nothing merged in that attempt), and anything else leaves it `unknown` for the probe service to read
//! back. A blocked finish that would ask the owner about that step parks the run on a read-back wait instead
//! ([`reads_back`], with `WaitsStops`), and the verdict moves the run ([`settle`]). A merge with owner-configured
//! commands, and every deploy, records no effect and stays v1's.

use kordlet_types::events::effect::{
    EffectEvent, EffectIntended, EffectObserved, EffectStateChanged, Expect, Observation,
};
use kordlet_types::{EntityDoc, Envelope, Event, Flag, Flags, IndexArg, NewEvent, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::effect::{EffectState, Verdict, may_execute, reconcile, state_of};
use crate::engine::{Actor, Command, Ctx, Decision, Rejection, Submission};
use crate::entities::effect::{KEY_INDEX, KIND};
use crate::entities::run::{BlockCause, Run, RunStatus};
use crate::entities::step::Step;
use crate::view::View;

/// Commands of the `effect` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// Boxed: far larger than the other commands.
    Intend(Box<Intent>),
    Mark {
        effect_id: String,
        to: EffectState,
        reason: String,
    },
    Observe {
        effect_id: String,
        observation: Observation,
    },
    Reconcile {
        effect_id: String,
    },
    /// A merge effect's read-back reached a verdict: move the run it holds (see [`settle`]). Submitted by this
    /// family's reaction to `effect.observed`; a verdict that no longer matches the run changes nothing.
    Settle {
        effect_id: String,
    },
}

/// What `Cmd::Intend` writes down.
#[derive(Debug, Clone, PartialEq)]
pub struct Intent {
    pub kind: String,
    pub target: String,
    pub payload_sha256: String,
    pub idem_key: String,
    pub expect: Expect,
    pub run_id: Option<String>,
}

/// Replies of the `effect` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Intended { effect_id: String },
    State { effect_id: String, state: EffectState },
}

fn parse_state(text: &str) -> Option<EffectState> {
    EffectState::ALL.into_iter().find(|s| {
        serde_json::to_value(s)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .as_deref()
            == Some(text)
    })
}

fn name(state: EffectState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn event(effect_id: &str, e: EffectEvent) -> NewEvent {
    NewEvent {
        stream: format!("effect:{effect_id}"),
        event: Event::Effect(e),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

fn current(view: &dyn View, id: &str) -> Result<(Value, EffectState), Rejection> {
    let doc = view.entity(KIND, id).ok_or(Rejection::NotFound)?;
    let state = doc
        .get("state")
        .and_then(Value::as_str)
        .and_then(parse_state)
        .ok_or_else(|| Rejection::Conflict("The effect has no state".into()))?;
    Ok((doc, state))
}

fn moved(effect_id: &str, to: EffectState, reason: &str) -> Decision {
    let mut d = Decision::events(vec![event(
        effect_id,
        EffectEvent::StateChanged(EffectStateChanged {
            effect_id: effect_id.to_string(),
            to: name(to),
            reason: reason.to_string(),
        }),
    )]);
    d.reply = crate::Reply::Effect(Reply::State {
        effect_id: effect_id.to_string(),
        state: to,
    });
    d
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Intend(intent) => {
            let Intent {
                kind,
                target,
                payload_sha256,
                idem_key,
                expect,
                run_id,
            } = *intent;
            let earlier: Vec<EffectState> = ctx
                .view
                .query(KEY_INDEX, &[IndexArg::from(idem_key.as_str())])
                .iter()
                .filter_map(|d| d.doc.get("state").and_then(Value::as_str).and_then(parse_state))
                .collect();
            if !may_execute(&earlier) {
                return Err(Rejection::Conflict(
                    "An effect with this idempotency key already ran or has an uncertain outcome".into(),
                ));
            }
            let effect_id = new_id("effect", ctx.now, ctx.entropy);
            let mut d = Decision::events(vec![event(
                &effect_id,
                EffectEvent::Intended(Box::new(EffectIntended {
                    effect_id: effect_id.clone(),
                    kind,
                    target,
                    payload_sha256,
                    idem_key,
                    expect,
                    run_id,
                    step_id: None,
                    attempt: None,
                })),
            )]);
            d.reply = crate::Reply::Effect(Reply::Intended { effect_id });
            Ok(d)
        }
        Cmd::Settle { effect_id } => settle(ctx, &effect_id),
        Cmd::Mark { effect_id, to, reason } => {
            let (_, from) = current(ctx.view, &effect_id)?;
            if !from.may_become(to) {
                return Err(Rejection::Conflict(format!(
                    "An effect cannot go from {} to {}",
                    name(from),
                    name(to)
                )));
            }
            Ok(moved(&effect_id, to, &reason))
        }
        Cmd::Reconcile { effect_id } => {
            let (_, from) = current(ctx.view, &effect_id)?;
            if !from.may_become(EffectState::Reconciling) {
                return Err(Rejection::Conflict(format!(
                    "A {} effect is not reconciled",
                    name(from)
                )));
            }
            Ok(moved(&effect_id, EffectState::Reconciling, "read back"))
        }
        Cmd::Observe { effect_id, observation } => {
            let (doc, from) = current(ctx.view, &effect_id)?;
            if !matches!(from, EffectState::Unknown | EffectState::Reconciling) {
                return Err(Rejection::Conflict("Only an uncertain effect is observed".into()));
            }
            let expect: Expect = doc
                .get("expect")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .ok_or_else(|| Rejection::Conflict("The effect expects nothing readable".into()))?;
            let verdict = reconcile(&expect, &observation);
            let to = state_of(&verdict);
            let (verdict_name, cause) = match &verdict {
                Verdict::Confirmed => ("confirmed", None),
                Verdict::Absent => ("absent", None),
                Verdict::Unverifiable { cause } => ("unverifiable", Some(cause.clone())),
            };
            let mut events = Vec::new();
            if from == EffectState::Unknown {
                events.push(event(
                    &effect_id,
                    EffectEvent::StateChanged(EffectStateChanged {
                        effect_id: effect_id.clone(),
                        to: name(EffectState::Reconciling),
                        reason: "read back".into(),
                    }),
                ));
            }
            events.push(event(
                &effect_id,
                EffectEvent::Observed(Box::new(EffectObserved {
                    effect_id: effect_id.clone(),
                    observation,
                    verdict: verdict_name.into(),
                    cause,
                })),
            ));
            let mut d = Decision::events(events);
            d.reply = crate::Reply::Effect(Reply::State { effect_id, state: to });
            Ok(d)
        }
    }
}

/// Registration point: folds one event of the `EffectEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &EffectEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    match event {
        EffectEvent::Intended(i) => {
            map.insert("id".into(), json!(i.effect_id));
            map.insert("kind".into(), json!(i.kind));
            map.insert("target".into(), json!(i.target));
            map.insert("payload_sha256".into(), json!(i.payload_sha256));
            map.insert("idem_key".into(), json!(i.idem_key));
            map.insert("expect".into(), serde_json::to_value(&i.expect).unwrap_or(Value::Null));
            map.insert("run_id".into(), json!(i.run_id));
            if let Some(step_id) = &i.step_id {
                map.insert("step_id".into(), json!(step_id));
            }
            if let Some(attempt) = i.attempt {
                map.insert("attempt".into(), json!(attempt));
            }
            map.insert("state".into(), json!("intended"));
            map.insert("reads".into(), json!(0));
        }
        EffectEvent::StateChanged(c) => {
            map.insert("state".into(), json!(c.to));
            map.insert("reason".into(), json!(c.reason));
            // Why the outcome became uncertain, kept through the read-back: a lost lease is not a worker's answer.
            if c.to == "unknown" {
                map.insert("unknown_reason".into(), json!(c.reason));
            }
        }
        EffectEvent::Observed(o) => {
            map.insert("state".into(), json!(o.verdict));
            map.insert("cause".into(), json!(o.cause));
            map.insert(
                "last_observation".into(),
                serde_json::to_value(&o.observation).unwrap_or(Value::Null),
            );
            let reads = map.get("reads").and_then(Value::as_u64).unwrap_or(0) + 1;
            map.insert("reads".into(), json!(reads));
        }
    }
    doc.status = map.get("state").and_then(Value::as_str).map(str::to_string);
    doc.doc = Value::Object(map);
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (now, config);
    if !flags.on(Flag::EffectReconcile) {
        return Vec::new();
    }
    let mut out: Vec<Submission> = Vec::new();
    let mut push = |cmd: Cmd| {
        let submission = Submission::new(Command::Effect(cmd), Actor::new("system"));
        if !out.contains(&submission) {
            out.push(submission);
        }
    };
    for env in applied {
        match env.kind.as_str() {
            // A merge attempt's answer settles its effect.
            "step.fields_set" => {
                let Some(step) = env
                    .payload
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| view.step(id))
                else {
                    continue;
                };
                if let Some((effect_id, to, reason)) = attempt_ended(view, config, &step) {
                    push(Cmd::Mark { effect_id, to, reason });
                }
            }
            // A read-back verdict moves the run the effect holds.
            "effect.observed" => {
                if let Some(id) = env.payload.get("effect_id").and_then(Value::as_str) {
                    push(Cmd::Settle {
                        effect_id: id.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

// ------------------------------------------------------------------------------------ production wiring (P4-03)

/// The idempotency key of one attempt of a merge step: every attempt is its own effect, so a retry after a proven
/// absence runs under a new key and an uncertain attempt's key never runs again.
pub fn merge_key(step_id: &str, attempt: i64) -> String {
    format!("merge:{step_id}:{attempt}")
}

/// The most times a merge step is merged again on its own after a read-back proved the earlier attempt left nothing
/// behind. Past it the owner decides.
pub const ABSENT_RETRIES: usize = 1;

/// Why an effect became uncertain: the worker answered that the merge failed (it is no longer acting), or its lease
/// was lost (it may still be acting, partitioned).
pub const WORKER_REPORTED: &str = "worker_reported";
/// See [`WORKER_REPORTED`].
pub const LEASE_LOST: &str = "lease_lost";

fn sha40(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What a merge attempt will look like when read back, written down before its lease leaves the controller. Only a
/// merge under a pull-request policy (`pull_request`, `protected_pr`) of a project with a forge repository is
/// recorded: its outcome can be read back without repeating it (the pull request from the run's own source branch,
/// or the enrolled direct-push branch). A merge that runs owner-configured commands, and every deploy, records
/// nothing and stays v1's (no read-back could prove their outcome without running them again).
pub fn merge_expectation(
    project: &Value,
    run: &Run,
    step: &Map<String, Value>,
    head: &str,
) -> Option<(String, Expect)> {
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let policy = text(project, "merge_policy")?;
    if !crate::publication::authority::PR_POLICIES.contains(&policy.as_str()) {
        return None;
    }
    let repo = text(project, "github_repo").filter(|r| {
        let mut parts = r.split('/');
        matches!((parts.next(), parts.next(), parts.next()), (Some(o), Some(n), None) if !o.is_empty() && !n.is_empty())
    })?;
    let target = step
        .get("target_branch")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())?
        .to_string();
    let base = run.base_commit.get().cloned().filter(|b| sha40(b))?;
    if !sha40(head) {
        return None;
    }
    let expect = if crate::pipeline::direct_push_allowed(project, &json!(target)) {
        Expect::Ref {
            remote: format!("github:{repo}"),
            name: format!("refs/heads/{target}"),
            head: head.to_string(),
            tree: String::new(),
            before: Some(base),
        }
    } else {
        let number = step
            .get("publication_pending")
            .and_then(|p| p.get("pr_number"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Expect::Pr {
            repo: repo.clone(),
            number,
            merge_commit: String::new(),
            head: Some(head.to_string()),
            source_branch: Some(format!(
                "{}{}",
                crate::publication::state::SOURCE_BRANCH_PREFIX,
                run.id()
            )),
            target_branch: Some(target.clone()),
        }
    };
    Some((format!("{repo}#{target}"), expect))
}

/// The events a claim of a merge step writes with its lease (flag `EffectReconcile`): the attempt's effect,
/// intended, permitted (the claim checked the enrollment and the publication authority) and executing (leased to
/// `worker_id`). Nothing when the merge has no read-back ([`merge_expectation`]) or its key was used before.
pub fn record_claim(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Map<String, Value>,
    attempt: i64,
    head: &str,
    worker_id: &str,
) -> Vec<NewEvent> {
    if !ctx.flags.on(Flag::EffectReconcile) || step.get("stage").and_then(Value::as_str) != Some("merge") {
        return Vec::new();
    }
    let Some(step_id) = step.get("id").and_then(Value::as_str).map(str::to_string) else {
        return Vec::new();
    };
    let Ok(project) = crate::config::effective_project(ctx.view, ctx.config, run.project()) else {
        return Vec::new();
    };
    let Some((target, expect)) = merge_expectation(&project.to_v1(), run, step, head) else {
        return Vec::new();
    };
    let idem_key = merge_key(&step_id, attempt);
    let earlier: Vec<EffectState> = ctx
        .view
        .query(KEY_INDEX, &[IndexArg::from(idem_key.as_str())])
        .iter()
        .filter_map(|d| d.doc.get("state").and_then(Value::as_str).and_then(parse_state))
        .collect();
    if !earlier.is_empty() {
        return Vec::new();
    }
    let payload = serde_json::to_vec(&expect).unwrap_or_default();
    let effect_id = new_id("effect", ctx.now, ctx.entropy);
    let changed = |to: EffectState, reason: String| {
        event(
            &effect_id,
            EffectEvent::StateChanged(EffectStateChanged {
                effect_id: effect_id.clone(),
                to: name(to),
                reason,
            }),
        )
    };
    vec![
        event(
            &effect_id,
            EffectEvent::Intended(Box::new(EffectIntended {
                effect_id: effect_id.clone(),
                kind: "merge".into(),
                target,
                payload_sha256: kordlet_types::hash::sha256_hex(&payload),
                idem_key,
                expect,
                run_id: Some(run.id().to_string()),
                step_id: Some(step_id),
                attempt: Some(attempt),
            })),
        ),
        changed(
            EffectState::Permitted,
            "the claim checked the enrollment and the publication authority".into(),
        ),
        changed(EffectState::Executing, format!("leased to {worker_id}")),
    ]
}

/// The effect of a merge step's attempt, if one was recorded.
pub fn effect_of_attempt(view: &dyn View, step_id: &str, attempt: i64) -> Option<EntityDoc> {
    view.query(KEY_INDEX, &[IndexArg::from(merge_key(step_id, attempt).as_str())])
        .into_iter()
        .next()
}

fn state_in(doc: &EntityDoc) -> Option<EffectState> {
    doc.doc.get("state").and_then(Value::as_str).and_then(parse_state)
}

/// Whether this attempt of a step lost its lease: the expiry fenced it and wrote the lease failure as its result.
/// `lease_fenced` alone does not say it: v1 never clears the fence, so a step queued again after a lost lease (to
/// verify a merged pull request, or by the owner) carries it on every later attempt, whose own answer replaces the
/// result.
fn lease_lost(job: &Value) -> bool {
    job.get("lease_fenced") == Some(&Value::Bool(true))
        && job.pointer("/result/data/failure/category").and_then(Value::as_str) == Some("lease")
}

/// The effect a merge step's attempt that is no longer running settles, and to what: confirmed by a receipt whose
/// merge proof the controller verified, `failed` when the step waits for the checks of a known pull request (that
/// attempt merged nothing; the next poll is an effect of its own), and `unknown` otherwise.
fn attempt_ended(view: &dyn View, config: &Config, step: &Step) -> Option<(String, EffectState, String)> {
    if step.stage() != "merge" {
        return None;
    }
    let doc = effect_of_attempt(view, step.id(), step.attempt())?;
    if state_in(&doc) != Some(EffectState::Executing) {
        return None;
    }
    let job = step.to_v1();
    let status = job.get("status").and_then(Value::as_str).unwrap_or_default();
    let result = job.get("result").cloned().unwrap_or(Value::Null);
    let (to, reason) = match status {
        "running" => return None,
        "succeeded" => {
            let proof = result.pointer("/data/merge").cloned().unwrap_or(Value::Null);
            let project = crate::config::effective_project(view, config, step.project.as_deref().unwrap_or_default())
                .map(|p| p.to_v1())
                .unwrap_or(Value::Null);
            if crate::pipeline::merge_proof_verified(&project, &proof) {
                (
                    EffectState::Confirmed,
                    "the worker's merge receipt carries a merge proof the controller verified".to_string(),
                )
            } else {
                (
                    EffectState::Unknown,
                    "the merge receipt does not prove the merge".to_string(),
                )
            }
        }
        "queued" if result.get("error").and_then(Value::as_str) == Some("publication_pending") => (
            EffectState::Failed,
            "the pull request waits for its checks; the next poll is an effect of its own".to_string(),
        ),
        _ if lease_lost(&job) => (EffectState::Unknown, LEASE_LOST.to_string()),
        // The worker found the destination moved, or the pull request's required checks failed, and merged nothing:
        // the controller validated that answer before it routed it (to the destination update or the CI repair).
        "failed"
            if matches!(
                result.get("error").and_then(Value::as_str),
                Some("destination_changed" | "ci_failed")
            ) =>
        {
            (
                EffectState::Failed,
                "the worker found the destination moved or the checks failed, and merged nothing".to_string(),
            )
        }
        _ => (EffectState::Unknown, WORKER_REPORTED.to_string()),
    };
    Some((doc.id, to, reason))
}

/// The step a blocked finish of run `run_id` for `cause` leaves to the read-back instead of the owner (flags
/// `EffectReconcile` and `WaitsStops`): the run's blocking merge step whose attempt has an effect that is executing
/// or uncertain. `None` for every other finish, which stays as it was.
pub fn reads_back(ctx: &Ctx<'_>, run_id: &str, cause: BlockCause) -> Option<String> {
    if !ctx.flags.on(Flag::EffectReconcile)
        || !matches!(
            cause,
            BlockCause::OutcomeUnconfirmed | BlockCause::RecoveryStopped | BlockCause::LeaseExpired
        )
    {
        return None;
    }
    let step_id = crate::wait::blocking_step(ctx.view, run_id)?;
    let step = ctx.view.step(&step_id)?;
    if step.stage() != "merge" {
        return None;
    }
    let doc = effect_of_attempt(ctx.view, &step_id, step.attempt())?;
    matches!(
        state_in(&doc),
        Some(EffectState::Executing | EffectState::Unknown | EffectState::Reconciling)
    )
    .then_some(step_id)
}

/// The causes of the waits a run holds while a publication's outcome is uncertain.
const PUBLICATION_WAITS: [&str; 4] = [
    crate::wait::READ_BACK,
    "outcome_unconfirmed",
    "lease_expired",
    "recovery_stopped",
];

/// What the read-back's verdict does to the run of a merge effect (`Cmd::Settle`):
///
/// - **confirmed**, by a merged pull request of exactly the verified head: what the owner's reconciliation of that
///   pull request does (`publication::reconcile`), automatically: the merge step is queued once more to verify the
///   merged pull request and write its proof, with the read-back as the controller's own forge read.
/// - **absent**, proven after the worker itself answered (not after a lost lease, whose worker may still be acting):
///   the merge step is retried, at most [`ABSENT_RETRIES`] times per step; its next attempt is a new effect.
/// - anything else (unverifiable, a confirmed direct push, an absence after a lost lease, a spent retry): the owner
///   decides. With `WaitsStops` the read-back wait becomes the owner stop `outcome_unconfirmed`; without it the run
///   is already v1's `blocked`.
///
/// Nothing happens unless the run still waits on exactly this attempt: blocked or parked, the step failed, blocked
/// or lost in the run's cycle with the effect's attempt, nothing else queued or running, and no open wait but the
/// publication's own (the owner may have acted first).
pub fn settle(ctx: &mut Ctx<'_>, effect_id: &str) -> Result<Decision, Rejection> {
    settle_with(&crate::publication::state::DomainSeams, ctx, effect_id)
}

/// [`settle`] with the publication module's collaborators (the owner reconciliation's checks run through them).
pub fn settle_with(
    seams: &dyn crate::publication::state::Seams,
    ctx: &mut Ctx<'_>,
    effect_id: &str,
) -> Result<Decision, Rejection> {
    let quiet = || Ok(Decision::empty());
    if !ctx.flags.on(Flag::EffectReconcile) {
        return quiet();
    }
    let doc = ctx.view.entity(KIND, effect_id).ok_or(Rejection::NotFound)?;
    let text = |k: &str| doc.get(k).and_then(Value::as_str).map(str::to_string);
    let state = doc.get("state").and_then(Value::as_str).and_then(parse_state);
    if text("kind").as_deref() != Some("merge")
        || !matches!(
            state,
            Some(EffectState::Confirmed | EffectState::Absent | EffectState::Unverifiable)
        )
    {
        return quiet();
    }
    let (Some(run_id), Some(step_id), Some(attempt)) = (
        text("run_id"),
        text("step_id"),
        doc.get("attempt").and_then(Value::as_i64),
    ) else {
        return quiet();
    };
    let (Some(run), Some(step)) = (ctx.view.run(&run_id), ctx.view.step(&step_id)) else {
        return quiet();
    };
    let job = step.to_v1();
    let run_doc = run.to_v1();
    let cycle = |v: &Value| v.get("cycle").and_then(Value::as_i64).unwrap_or(0);
    let others_active = ctx.view.steps_of_run(&run_id).iter().any(|s| {
        s.id() != step_id
            && matches!(
                s.to_v1().get("status").and_then(Value::as_str),
                Some("queued" | "running")
            )
    });
    let waits: Vec<EntityDoc> = ctx
        .view
        .query(crate::entities::wait::RUN_INDEX, &[IndexArg::from(run_id.as_str())])
        .into_iter()
        .filter(|w| w.doc.get("status").and_then(Value::as_str) == Some("open"))
        .collect();
    let ours = |w: &EntityDoc| {
        w.doc
            .get("cause")
            .and_then(Value::as_str)
            .is_some_and(|c| PUBLICATION_WAITS.contains(&c))
            && w.doc
                .get("step_id")
                .and_then(Value::as_str)
                .is_none_or(|s| s == step_id)
    };
    let holding = matches!(run.status(), Some(RunStatus::Blocked | RunStatus::Parked))
        && step.stage() == "merge"
        && step.attempt() == attempt
        && matches!(
            job.get("status").and_then(Value::as_str),
            Some("failed" | "blocked" | "lost")
        )
        && cycle(&job) == cycle(&run_doc)
        && !others_active
        && waits.iter().all(ours);
    if !holding {
        return quiet();
    }
    let reading_back: Vec<&EntityDoc> = waits
        .iter()
        .filter(|w| w.doc.get("cause").and_then(Value::as_str) == Some(crate::wait::READ_BACK))
        .collect();
    let expect: Option<Expect> = doc.get("expect").cloned().and_then(|v| serde_json::from_value(v).ok());
    let seen: Option<Observation> = doc
        .get("last_observation")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok());
    let cleared = |ctx: &Ctx<'_>| crate::wait::clear_run(ctx.view, &run_id, "read_back");
    let mut d = Decision::empty();
    match (state, &expect, &seen) {
        (
            Some(EffectState::Confirmed),
            Some(Expect::Pr {
                repo,
                head: Some(head),
                target_branch: Some(target),
                ..
            }),
            Some(Observation::Pr {
                number: Some(number), ..
            }),
        ) if *number > 0 => {
            let result = json!({
                "ok": false, "error": "publication_pending",
                "summary": "The read-back found the exact pull request merged; verifying it",
                "data": {"git": {"base_commit": run.base_commit.get().cloned(), "head": head},
                         "publication_pending": {"pending": true, "pr_number": number,
                             "pr_url": format!("https://github.com/{repo}/pull/{number}"), "head": head,
                             "target_branch": target, "phase": "reconciling", "reconciled_via": "github_api",
                             "confirmed_merged": true}},
            });
            let result = result.as_object().cloned().unwrap_or_default();
            let mut events = cleared(ctx);
            let outcome = crate::engine::on_top(ctx, &events, |c| {
                crate::publication::pending::wait_with(seams, c, &run, &step, Some(&result), true)
            });
            match outcome {
                Ok(crate::publication::pending::WaitOutcome::Waiting(wait)) => {
                    events.extend(wait.events);
                    d.events = events;
                    d.volatile = wait.volatile;
                    d.events.extend(crate::view::v1_event(
                        "publication.reconciled",
                        json!({"job_id": step_id, "pr_number": number, "actor": "read_back"})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                        Some(&run_id),
                    ));
                    Ok(d)
                }
                _ => {
                    d.events = to_owner(
                        ctx,
                        &run_id,
                        &reading_back,
                        "the merged pull request could not be verified",
                    );
                    Ok(d)
                }
            }
        }
        (Some(EffectState::Absent), _, _) => {
            let after_answer = doc.get("unknown_reason").and_then(Value::as_str) == Some(WORKER_REPORTED);
            let absent_before = (1..=attempt)
                .filter_map(|n| effect_of_attempt(ctx.view, &step_id, n))
                .filter(|e| state_in(e) == Some(EffectState::Absent))
                .count();
            if after_answer && absent_before <= ABSENT_RETRIES {
                let mut out = cleared(ctx);
                let mut run_row = crate::pipeline::Row::of_run(&run);
                if matches!(run.status(), Some(RunStatus::Blocked | RunStatus::Parked)) {
                    run_row.set("status", json!(RunStatus::Merging.as_str()));
                }
                let mut job_row = crate::pipeline::Row::of_step(&step);
                let snapshot = out.clone();
                let retried = crate::engine::on_top(ctx, &snapshot, |c| {
                    let mut more = Vec::new();
                    crate::operator::retry_rows(c, &mut more, &mut run_row, &mut job_row, "effect_absent", true)
                        .map(|()| more)
                });
                if let Ok(more) = retried {
                    out.extend(more);
                    d.events = out;
                    return Ok(d);
                }
            }
            let why = if after_answer {
                "the read-back proved the merge did not happen, and it was already merged again once"
            } else {
                "the read-back found no merge, but the worker's lease was lost, so it may still be acting"
            };
            d.events = to_owner(ctx, &run_id, &reading_back, why);
            Ok(d)
        }
        _ => {
            let why = match (state, doc.get("cause").and_then(Value::as_str)) {
                (Some(EffectState::Confirmed), _) => {
                    "the read-back found the merge, which needs the owner to finish".to_string()
                }
                (_, Some(cause)) => format!("the read-back could not prove the outcome ({cause})"),
                _ => "the read-back could not prove the outcome".to_string(),
            };
            d.events = to_owner(ctx, &run_id, &reading_back, &why);
            Ok(d)
        }
    }
}

/// The owner decides: a read-back wait becomes the owner stop `outcome_unconfirmed`, with why. A run already held
/// by an owner stop, or v1's `blocked` run (no `WaitsStops`), stays as it is.
fn to_owner(ctx: &mut Ctx<'_>, run_id: &str, reading_back: &[&EntityDoc], why: &str) -> Vec<NewEvent> {
    let Some(wait) = reading_back.first() else {
        return Vec::new();
    };
    let resume = wait
        .doc
        .get("resume_status")
        .and_then(Value::as_str)
        .unwrap_or("merging")
        .to_string();
    let mut out = crate::wait::clear_run(ctx.view, run_id, "read_back");
    let summary = format!("The merge did not confirm: {why}. It was not repeated.");
    let stop = crate::engine::on_top(ctx, &out, |c| {
        crate::wait::open(c, run_id, BlockCause::OutcomeUnconfirmed, &summary, &resume)
    });
    out.push(stop);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Command;
    use crate::pipeline::testing::World;

    fn health() -> Expect {
        Expect::Health {
            url: "https://staging.example.com/health".into(),
            revision: "r2".into(),
            previous: Some("r1".into()),
        }
    }

    fn intend(world: &mut World, key: &str) -> Result<String, Rejection> {
        let d = world.decide(Command::Effect(Cmd::Intend(Box::new(Intent {
            kind: "deploy".into(),
            target: "staging".into(),
            payload_sha256: "00".repeat(32),
            idem_key: key.into(),
            expect: health(),
            run_id: Some("run-1".into()),
        }))))?;
        match d.reply {
            crate::Reply::Effect(Reply::Intended { effect_id }) => Ok(effect_id),
            other => panic!("{other:?}"),
        }
    }

    fn mark(world: &mut World, id: &str, to: EffectState) -> Result<Decision, Rejection> {
        world.decide(Command::Effect(Cmd::Mark {
            effect_id: id.into(),
            to,
            reason: String::new(),
        }))
    }

    #[test]
    fn a_lost_deploy_is_read_back_and_a_key_never_runs_twice() {
        let mut world = World::new();
        let id = intend(&mut world, "deploy:run-1:r2").unwrap();
        for to in [EffectState::Permitted, EffectState::Executing, EffectState::Unknown] {
            mark(&mut world, &id, to).unwrap();
        }
        // Never back to executing, and the same key cannot start again while the outcome is uncertain.
        assert!(mark(&mut world, &id, EffectState::Executing).is_err());
        assert!(intend(&mut world, "deploy:run-1:r2").is_err());
        // A 403: unverifiable, never absent.
        let d = world
            .decide(Command::Effect(Cmd::Observe {
                effect_id: id.clone(),
                observation: Observation::Health {
                    status: 403,
                    revision: None,
                },
            }))
            .unwrap();
        assert_eq!(
            d.reply,
            crate::Reply::Effect(Reply::State {
                effect_id: id.clone(),
                state: EffectState::Unverifiable
            })
        );
        let doc = world.view.entity(KIND, &id).unwrap();
        assert_eq!(doc["state"], "unverifiable");
        assert_eq!(doc["cause"], "address_not_allowlisted");
        // The owner checks again from an allowlisted node: confirmed.
        world
            .decide(Command::Effect(Cmd::Reconcile { effect_id: id.clone() }))
            .unwrap();
        world
            .decide(Command::Effect(Cmd::Observe {
                effect_id: id.clone(),
                observation: Observation::Health {
                    status: 200,
                    revision: Some("r2".into()),
                },
            }))
            .unwrap();
        assert_eq!(world.view.entity(KIND, &id).unwrap()["state"], "confirmed");
        assert!(
            world.decide(Command::Effect(Cmd::Reconcile { effect_id: id })).is_err(),
            "confirmed is final"
        );
    }

    #[test]
    fn an_absent_effect_frees_its_key_for_a_new_effect_only_with_a_new_key() {
        let mut world = World::new();
        let id = intend(&mut world, "deploy:run-1:r2").unwrap();
        for to in [EffectState::Permitted, EffectState::Executing, EffectState::Unknown] {
            mark(&mut world, &id, to).unwrap();
        }
        world
            .decide(Command::Effect(Cmd::Observe {
                effect_id: id,
                observation: Observation::Health {
                    status: 200,
                    revision: Some("r1".into()),
                },
            }))
            .unwrap();
        // Absent: the old key stays spent (no replay under it); a new effect needs a new key.
        assert!(intend(&mut world, "deploy:run-1:r2").is_err());
        assert!(intend(&mut world, "deploy:run-1:r2:again").is_ok());
    }

    // ------------------------------------------------------------------------------------ production wiring

    use crate::pipeline::testing::{A40, B40, demo_project};

    fn pr_project() -> Value {
        let mut p = demo_project();
        for (k, v) in [
            ("github_repo", json!("acme/demo")),
            ("merge_enabled", json!(true)),
            ("merge_policy", json!("pull_request")),
            ("merge_commands", json!([["@adapter:github-merge"]])),
            ("merge_branches", json!(["main", "release"])),
            ("default_branch", json!("main")),
            ("completion_action", json!("merge")),
        ] {
            p[k] = v;
        }
        p
    }

    fn merge_world(waits: bool) -> World {
        let mut world = World::with_project(pr_project());
        world.flags.set(Flag::EffectReconcile, true);
        world.flags.set(Flag::WaitsStops, waits);
        world.view.put(
            &Run::from_v1(
                &json!({"id": "run-1", "project": "demo", "status": "merging", "cycle": 0,
                "base_commit": A40, "target_branch": "main", "completion_action": "merge"}),
            )
            .unwrap(),
        );
        world.view.put(
            &Step::from_v1(
                &json!({"id": "job-m", "run_id": "run-1", "project": "demo", "stage": "merge",
                "status": "running", "cycle": 0, "attempt": 1, "target_branch": "main", "worker_id": "worker-1"}),
            )
            .unwrap(),
        );
        world
    }

    use crate::pipeline::testing::kinds;

    /// The claim of attempt `attempt`: its effect, recorded and applied. Answers the effect's id.
    fn claim(world: &mut World, attempt: i64) -> String {
        let mut step = world.view.step("job-m").unwrap().to_v1();
        step["status"] = json!("running");
        step["attempt"] = json!(attempt);
        world.view.put(&Step::from_v1(&step).unwrap());
        let run = world.view.run("run-1").unwrap();
        let events = record_claim(
            &mut world.ctx(),
            &run,
            step.as_object().unwrap(),
            attempt,
            B40,
            "worker-1",
        );
        assert_eq!(
            kinds(&events),
            ["effect.intended", "effect.state_changed", "effect.state_changed"]
        );
        world.apply(&events);
        effect_of_attempt(&world.view, "job-m", attempt).unwrap().id
    }

    /// The merge step's attempt fails (or its lease is lost), its effect becomes unknown as the reaction marks it,
    /// and the run is finished blocked as v1's failure routing finishes it.
    fn fail(world: &mut World, effect_id: &str, lease_lost: bool) {
        let mut step = world.view.step("job-m").unwrap().to_v1();
        step["status"] = json!(if lease_lost { "blocked" } else { "failed" });
        step["result"] = json!({"ok": false, "summary": "merge helper failed"});
        if lease_lost {
            // What the lease expiry writes (`expiry::expire`).
            step["lease_fenced"] = json!(true);
            step["result"] = lease_expired();
        }
        world.view.put(&Step::from_v1(&step).unwrap());
        let (id, to, reason) = attempt_ended(&world.view, &world.config, &world.view.step("job-m").unwrap()).unwrap();
        assert_eq!((id.as_str(), to), (effect_id, EffectState::Unknown));
        assert_eq!(reason, if lease_lost { LEASE_LOST } else { WORKER_REPORTED });
        world
            .decide(Command::Effect(Cmd::Mark {
                effect_id: id,
                to,
                reason,
            }))
            .unwrap();
        let run = world.view.run("run-1").unwrap();
        let events = crate::pipeline::finish_run(
            &mut world.ctx(),
            &run,
            RunStatus::Blocked,
            "Merge did not confirm completion",
            Some(BlockCause::OutcomeUnconfirmed),
        );
        world.apply(&events);
    }

    fn lease_expired() -> Value {
        json!({"ok": false, "summary": "Worker lease expired. Outcome is uncertain; inspect worker before resuming.",
            "data": {"failure": {"category": "lease", "reason": "lease_expired"}}})
    }

    fn observe(world: &mut World, effect_id: &str, observation: Observation) {
        world
            .decide(Command::Effect(Cmd::Observe {
                effect_id: effect_id.into(),
                observation,
            }))
            .unwrap();
    }

    fn absent() -> Observation {
        Observation::Pr {
            found: false,
            merged: false,
            merge_commit: None,
            number: None,
            head: None,
        }
    }

    fn open_waits(world: &World) -> Vec<Value> {
        world
            .view
            .query(crate::entities::wait::RUN_INDEX, &[IndexArg::from("run-1")])
            .into_iter()
            .filter(|w| w.doc["status"] == "open")
            .map(|w| w.doc)
            .collect()
    }

    // A claim of a merge under a pull-request policy writes the attempt's effect, keyed per attempt, expecting the
    // pull request from the run's own source branch (its number and merge commit are not known yet), or the enrolled
    // direct-push branch; a merge with owner-configured commands records nothing. The attempt's answer settles it.
    #[test]
    fn a_merge_claim_writes_its_effect_and_the_answer_settles_it() {
        let mut world = merge_world(false);
        let id = claim(&mut world, 1);
        let doc = world.view.entity(KIND, &id).unwrap();
        assert_eq!(doc["state"], "executing");
        assert_eq!(doc["idem_key"], "merge:job-m:1");
        assert_eq!(
            (doc["step_id"].as_str(), doc["attempt"].as_i64()),
            (Some("job-m"), Some(1))
        );
        assert_eq!(
            doc["expect"],
            json!({"kind": "pr", "repo": "acme/demo", "number": 0, "merge_commit": "", "head": B40,
                "source_branch": "codex/kordlet/run-1", "target_branch": "main"})
        );
        let run = world.view.run("run-1").unwrap();
        let step = world.view.step("job-m").unwrap().to_v1();
        assert!(
            record_claim(&mut world.ctx(), &run, step.as_object().unwrap(), 1, B40, "worker-1").is_empty(),
            "one key, one effect"
        );
        // The enrolled direct-push branch is read back as a branch.
        let mut direct = pr_project();
        direct["direct_push"] = json!(true);
        let (_, expect) = merge_expectation(&direct, &run, &obj(json!({"target_branch": "release"})), B40).unwrap();
        assert!(matches!(expect, Expect::Ref { ref remote, ref before, .. }
            if remote == "github:acme/demo" && before.as_deref() == Some(A40)));
        // Owner-configured merge commands have no read-back: nothing is recorded, and the merge stays v1's.
        let mut custom = pr_project();
        custom["merge_policy"] = json!("never");
        assert!(merge_expectation(&custom, &run, &obj(json!({"target_branch": "main"})), B40).is_none());
        let mut off = merge_world(false);
        off.flags.set(Flag::EffectReconcile, false);
        let step = off.view.step("job-m").unwrap().to_v1();
        let run = off.view.run("run-1").unwrap();
        assert!(record_claim(&mut off.ctx(), &run, step.as_object().unwrap(), 1, B40, "worker-1").is_empty());

        // The answers: a verified receipt confirms; an unproven receipt, a failure and a lost lease leave the outcome
        // unknown; a pull request that waits for its checks merged nothing in this attempt; a running step is not done.
        let ended = |world: &mut World, patch: Value| {
            let mut step = world.view.step("job-m").unwrap().to_v1();
            for (k, v) in patch.as_object().unwrap() {
                step[k] = v.clone();
            }
            world.view.put(&Step::from_v1(&step).unwrap());
            attempt_ended(&world.view, &world.config, &world.view.step("job-m").unwrap()).map(|(_, to, r)| (to, r))
        };
        assert_eq!(ended(&mut world, json!({"status": "running"})), None);
        assert_eq!(
            ended(&mut world, json!({"status": "failed"})),
            Some((EffectState::Unknown, WORKER_REPORTED.into()))
        );
        assert_eq!(
            ended(
                &mut world,
                json!({"status": "blocked", "lease_fenced": true, "result": lease_expired()})
            ),
            Some((EffectState::Unknown, LEASE_LOST.into()))
        );
        // A fence left by an earlier attempt: this attempt's worker answered.
        assert_eq!(
            ended(
                &mut world,
                json!({"status": "failed", "lease_fenced": true, "result": {"ok": false, "summary": "merge failed"}})
            ),
            Some((EffectState::Unknown, WORKER_REPORTED.into()))
        );
        assert!(matches!(
            ended(
                &mut world,
                json!({"status": "queued", "lease_fenced": false,
                "result": {"ok": false, "error": "publication_pending"}})
            ),
            Some((EffectState::Failed, _))
        ));
        for error in ["destination_changed", "ci_failed"] {
            assert!(
                matches!(
                    ended(
                        &mut world,
                        json!({"status": "failed", "result": {"ok": false, "error": error}})
                    ),
                    Some((EffectState::Failed, _))
                ),
                "{error}: a validated answer that merged nothing"
            );
        }
        assert!(matches!(
            ended(
                &mut world,
                json!({"status": "succeeded", "result": {"ok": true, "data": {"merge": {}}}})
            ),
            Some((EffectState::Unknown, _))
        ));
        let proof = json!({"merged": true, "verified_via": "github_api", "pr_number": 7, "head": B40,
            "pr_url": "https://github.com/acme/demo/pull/7"});
        assert!(matches!(
            ended(
                &mut world,
                json!({"status": "succeeded", "result": {"ok": true, "data": {"merge": proof}}})
            ),
            Some((EffectState::Confirmed, _))
        ));
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    // With waits and stops, an uncertain merge parks on a read-back wait instead of an owner stop. A proven absence
    // after the worker's own answer merges again once, as a new effect; a second proven absence asks the owner.
    #[test]
    fn a_proven_absence_merges_again_once_and_then_asks_the_owner() {
        let mut world = merge_world(true);
        let first = claim(&mut world, 1);
        fail(&mut world, &first, false);
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Parked));
        let waits = open_waits(&world);
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0]["cause"], crate::wait::READ_BACK);
        assert_eq!(waits[0]["stop"], Value::Null, "not an owner stop");
        assert_eq!(waits[0]["clears_by"], "poll");
        observe(&mut world, &first, absent());
        world
            .decide(Command::Effect(Cmd::Settle {
                effect_id: first.clone(),
            }))
            .unwrap();
        assert!(open_waits(&world).is_empty(), "the read-back wait is cleared");
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Merging));
        let step = world.view.step("job-m").unwrap().to_v1();
        assert_eq!(step["status"], "queued");
        assert_eq!(
            step["attempt_history"].as_array().unwrap().last().unwrap()["reason"],
            "effect_absent"
        );

        // The second attempt is its own effect; its proven absence is not merged again.
        let second = claim(&mut world, 2);
        assert_ne!(first, second);
        fail(&mut world, &second, false);
        observe(&mut world, &second, absent());
        world
            .decide(Command::Effect(Cmd::Settle { effect_id: second }))
            .unwrap();
        let waits = open_waits(&world);
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0]["stop"]["code"], "outcome_unconfirmed");
        assert_eq!(waits[0]["stop"]["primary"]["id"], "check_again");
        assert!(
            waits[0]["stop"]["because"]
                .as_str()
                .unwrap()
                .contains("already merged again once")
        );
        assert_eq!(world.view.step("job-m").unwrap().to_v1()["status"], "failed");
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Parked));
    }

    // An absence after a lost lease is no proof (the worker may still be acting), and an unverifiable read-back asks
    // the owner; both turn the read-back wait into the owner stop and repeat nothing.
    #[test]
    fn a_lost_lease_or_an_unverifiable_read_back_asks_the_owner_and_repeats_nothing() {
        for (lease_lost, seen) in [
            (true, absent()),
            (
                false,
                Observation::Pr {
                    found: true,
                    merged: false,
                    merge_commit: None,
                    number: Some(7),
                    head: Some(B40.into()),
                },
            ),
        ] {
            let mut world = merge_world(true);
            let id = claim(&mut world, 1);
            fail(&mut world, &id, lease_lost);
            observe(&mut world, &id, seen);
            let d = world.decide(Command::Effect(Cmd::Settle { effect_id: id })).unwrap();
            assert_eq!(kinds(&d.events), ["wait.cleared", "wait.opened"]);
            let waits = open_waits(&world);
            assert_eq!(waits[0]["stop"]["code"], "outcome_unconfirmed");
            assert_ne!(world.view.step("job-m").unwrap().to_v1()["status"], "queued");
        }
    }

    // A step keeps v1's `lease_fenced` after it is queued again, so the attempt after a lost lease must not inherit
    // the loss. The read-back finds the lost attempt's pull request merged and queues the step once more to verify it
    // (`p1_07_publication` settles that with the forge seams; here the step is left as that verification leaves it);
    // the verifying attempt fails by the worker's own answer, so its effect is `worker_reported` and a proven absence
    // merges again once instead of asking the owner.
    #[test]
    fn the_attempt_after_a_lost_lease_is_settled_by_its_own_answer() {
        let mut world = merge_world(true);
        let first = claim(&mut world, 1);
        fail(&mut world, &first, true);
        let cleared = crate::wait::clear_run(&world.view, "run-1", "read_back");
        world.apply(&cleared);
        let mut step = world.view.step("job-m").unwrap().to_v1();
        step["status"] = json!("queued");
        step["result"] = json!({"ok": false, "error": "publication_pending",
            "data": {"publication_pending": {"pending": true, "pr_number": 7, "phase": "reconciling"}}});
        world.view.put(&Step::from_v1(&step).unwrap());
        let mut run = world.view.run("run-1").unwrap().to_v1();
        run["status"] = json!("merging");
        world.view.put(&Run::from_v1(&run).unwrap());
        assert_eq!(
            world.view.step("job-m").unwrap().to_v1()["lease_fenced"],
            true,
            "v1 never clears the fence"
        );

        let second = claim(&mut world, 2);
        fail(&mut world, &second, false);
        let doc = world.view.entity(KIND, &second).unwrap();
        assert_eq!(doc["unknown_reason"], WORKER_REPORTED);
        observe(&mut world, &second, absent());
        world
            .decide(Command::Effect(Cmd::Settle { effect_id: second }))
            .unwrap();
        assert!(open_waits(&world).is_empty(), "no owner stop");
        assert_eq!(world.view.step("job-m").unwrap().to_v1()["status"], "queued");
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Merging));
    }

    // Without waits and stops the run is v1's `blocked` while it is read back; a proven absence still merges again,
    // and an unverifiable read-back leaves the blocked run to the owner unchanged. A verdict that no longer matches the
    // run (the owner acted first) changes nothing.
    #[test]
    fn a_v1_blocked_run_moves_only_on_its_own_verdict() {
        let mut world = merge_world(false);
        let id = claim(&mut world, 1);
        fail(&mut world, &id, false);
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Blocked));
        assert!(open_waits(&world).is_empty());
        observe(&mut world, &id, absent());
        world
            .decide(Command::Effect(Cmd::Settle { effect_id: id.clone() }))
            .unwrap();
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Merging));
        assert_eq!(world.view.step("job-m").unwrap().to_v1()["status"], "queued");
        // Settled again (a duplicate reaction): the run no longer waits on that attempt.
        let again = world.decide(Command::Effect(Cmd::Settle { effect_id: id })).unwrap();
        assert!(again.events.is_empty());

        let mut world = merge_world(false);
        let id = claim(&mut world, 1);
        fail(&mut world, &id, false);
        observe(&mut world, &id, Observation::Unreachable { detail: "down".into() });
        let d = world.decide(Command::Effect(Cmd::Settle { effect_id: id })).unwrap();
        assert!(d.events.is_empty());
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Blocked));
    }
}
