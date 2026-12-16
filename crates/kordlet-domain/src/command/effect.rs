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
//! commands records no effect and stays v1's.
//!
//! **Deploys.** With `WaitsStops` too, a claim of a run's own deploy step records the attempt's effect (key
//! `deploy:<step>:<attempt>`, expecting the project's health address to report the deployed head) when the node its
//! health is checked from runs the deploy stage's health-only check (`HEALTH_CHECK_CAPABILITY`: a Rust worker; a
//! Python worker's deploy stage would run the deploy commands again, so a deploy on one records nothing and stays
//! v1's). The answer settles it as a merge's does; an uncertain deploy parks the run on the read-back wait, and each
//! read of the schedule ([`Cmd::CheckHealth`]) queues the deploy step once more as a health-only check pinned to that
//! node ([`check_health`]). The check's answer is the observation ([`health_check_ended`]) and, when healthy, the
//! receipt the run's deploy completes with through the usual deploy completion; anything the schedule cannot prove
//! goes to the owner. Nothing is deployed again by a read-back, and an environment deploy of a finished run, which
//! blocks nothing, records no effect.
//!
//! **Refusals.** A merge or deploy attempt the worker refused before running anything ([`refused_before_running`]:
//! an enrollment or authority refusal, a preflight refusal, no command and no receipt in its answer) proves nothing
//! happened: its effect ends `failed`, as a merge that merged nothing, and the run is never read back. The failure
//! takes v1's routing, which with the flag names the worker's refusal as the cause (`failure_routing`).

use kordlet_types::events::effect::{
    EffectEvent, EffectIntended, EffectObserved, EffectStateChanged, Expect, HEALTH_CHECK_CAPABILITY, HEALTH_CHECK_KEY,
    Observation,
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
    /// A read of an uncertain deploy is due (`read`, from 0, of the read-back schedule; `last` for its last read):
    /// queue the deploy step as a health-only check on the node its health is checked from (see [`check_health`]).
    /// Submitted by the probe service, which keeps the schedule.
    CheckHealth {
        effect_id: String,
        read: usize,
        last: bool,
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
                    worker_checks_health: None,
                })),
            )]);
            d.reply = crate::Reply::Effect(Reply::Intended { effect_id });
            Ok(d)
        }
        Cmd::Settle { effect_id } => settle(ctx, &effect_id),
        Cmd::CheckHealth { effect_id, read, last } => check_health(ctx, &effect_id, read, last),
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
            if let Some(checks) = i.worker_checks_health {
                map.insert("worker_checks_health".into(), json!(checks));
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
                // A deploy's health-only check answered: its observation, when the read is taken.
                if let Some(observe) = health_check_ended(view, &step) {
                    push(observe);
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
            // PR-BRANCH-NAME-01: the run's stored branch, else `codex/kordlet/<run id>`.
            source_branch: Some(crate::publication::state::source_branch(&run.to_v1())),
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
    let stage = step.get("stage").and_then(Value::as_str).unwrap_or_default();
    if !ctx.flags.on(Flag::EffectReconcile) || !matches!(stage, "merge" | "deploy") {
        return Vec::new();
    }
    let Some(step_id) = step.get("id").and_then(Value::as_str).map(str::to_string) else {
        return Vec::new();
    };
    let Ok(project) = crate::config::effective_project(ctx.view, ctx.config, run.project()) else {
        return Vec::new();
    };
    let project = project.to_v1();
    let (kind, permitted, found, idem_key) = if stage == "deploy" {
        // A deploy is read back with a health-only check on the node its health is checked from, so it records an
        // effect only when that node can run one, and only with waits and stops (the read-back holds the run parked).
        let readable = ctx.flags.on(Flag::WaitsStops)
            && !step.get(HEALTH_CHECK_KEY).is_some_and(Value::is_object)
            && health_check_node(ctx.view, &project, worker_id).is_some();
        (
            "deploy",
            "the claim checked the enrollment and the card's deploy permission",
            deploy_expectation(&project, step, head).filter(|_| readable),
            deploy_key(&step_id, attempt),
        )
    } else {
        (
            "merge",
            "the claim checked the enrollment and the publication authority",
            merge_expectation(&project, run, step, head),
            merge_key(&step_id, attempt),
        )
    };
    let Some((target, expect)) = found else {
        return Vec::new();
    };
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
                kind: kind.into(),
                target,
                payload_sha256: kordlet_types::hash::sha256_hex(&payload),
                idem_key,
                expect,
                run_id: Some(run.id().to_string()),
                step_id: Some(step_id),
                attempt: Some(attempt),
                worker_checks_health: Some(runs_health_checks(ctx.view, worker_id)),
            })),
        ),
        changed(EffectState::Permitted, permitted.into()),
        changed(EffectState::Executing, format!("leased to {worker_id}")),
    ]
}

/// The effect of a merge or deploy step's attempt, if one was recorded.
pub fn effect_of_attempt(view: &dyn View, step_id: &str, attempt: i64) -> Option<EntityDoc> {
    [merge_key(step_id, attempt), deploy_key(step_id, attempt)]
        .iter()
        .find_map(|key| {
            view.query(KEY_INDEX, &[IndexArg::from(key.as_str())])
                .into_iter()
                .next()
        })
}

// ------------------------------------------------------------------------- deploy read-back (DIGEST-DEPLOY-01)

/// The idempotency key of one attempt of a deploy step. A health-only check of it is not an effect and has no key.
pub fn deploy_key(step_id: &str, attempt: i64) -> String {
    format!("deploy:{step_id}:{attempt}")
}

/// Whether worker `worker_id` registered the deploy stage's health-only check ([`HEALTH_CHECK_CAPABILITY`]): a Rust
/// worker does, a Python worker does not (its deploy stage always runs the deploy commands).
pub fn runs_health_checks(view: &dyn View, worker_id: &str) -> bool {
    view.worker(worker_id).is_some_and(|w| {
        w.to_v1()
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(|x| x.as_str() == Some(HEALTH_CHECK_CAPABILITY)))
    })
}

/// The node a deploy of `project` by `deploy_worker` is read back on, with a health-only check: where the project's
/// `health_from` says its health is checked from (the deploying worker for `worker`, v1's default, or `node:<id>`),
/// and only when that node runs health-only checks ([`runs_health_checks`]). `None` for a health checked from the
/// controller, an invalid origin, or a node that would run the deploy commands again: such a deploy records no
/// effect and stays v1's.
pub fn health_check_node(view: &dyn View, project: &Value, deploy_worker: &str) -> Option<String> {
    let from = project.get("health_from").and_then(Value::as_str).unwrap_or("worker");
    let node = match from {
        "worker" => deploy_worker,
        _ => from.strip_prefix("node:")?,
    };
    (!node.is_empty() && runs_health_checks(view, node)).then(|| node.to_string())
}

/// What a deploy attempt will look like when read back: the project's enrolled health address reporting the head it
/// deploys. Only the run's own deploy (its completion action, which holds the run until it is proven) is recorded; an
/// environment deploy of a finished run blocks nothing and stays v1's, and so does a deploy with no health address.
/// The revision that served before is not known, so a read-back never proves the deploy absent and never deploys again.
pub fn deploy_expectation(project: &Value, step: &Map<String, Value>, head: &str) -> Option<(String, Expect)> {
    if step.get("environment").is_some_and(|e| !e.is_null() && e != "") || !sha40(head) {
        return None;
    }
    let url = project
        .get("health_url")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))?;
    Some((
        url.to_string(),
        Expect::Health {
            url: url.to_string(),
            revision: head.to_string(),
            previous: None,
        },
    ))
}

/// The deploy step's newest attempt whose effect is still uncertain (executing, unknown or reconciling): the deploy a
/// health-only check reads back. A health-only check's own attempt has no effect, so this looks past it.
pub fn uncertain_deploy(view: &dyn View, step: &Step) -> Option<EntityDoc> {
    (1..=step.attempt()).rev().find_map(|attempt| {
        view.query(KEY_INDEX, &[IndexArg::from(deploy_key(step.id(), attempt).as_str())])
            .into_iter()
            .find(|d| {
                matches!(
                    state_in(d),
                    Some(EffectState::Executing | EffectState::Unknown | EffectState::Reconciling)
                )
            })
    })
}

/// The effect a deploy attempt that is no longer running settles, and to what: confirmed by a receipt that reports
/// exactly the expected revision at the expected address, `failed` when the worker proved it refused the attempt
/// before any deploy command ran ([`refused_before_running`]), and `unknown` otherwise (the commands failed, the
/// health check did not confirm, the lease was lost, the worker was cancelled or failed during the stage). A health-only check settles nothing here ([`health_check_ended`]).
fn deploy_attempt_ended(view: &dyn View, step: &Step) -> Option<(String, EffectState, String)> {
    let job = step.to_v1();
    if job.get(HEALTH_CHECK_KEY).is_some_and(Value::is_object) {
        return None;
    }
    let doc = view
        .query(
            KEY_INDEX,
            &[IndexArg::from(deploy_key(step.id(), step.attempt()).as_str())],
        )
        .into_iter()
        .next()?;
    if state_in(&doc) != Some(EffectState::Executing) {
        return None;
    }
    let status = job.get("status").and_then(Value::as_str).unwrap_or_default();
    let result = job.get("result").cloned().unwrap_or(Value::Null);
    let (to, reason) = match status {
        "running" | "queued" => return None,
        // Before the fence: v1 never clears it, so a refusal on a later attempt still carries an earlier lost lease.
        _ if refused_before_running(view, step) => (EffectState::Failed, NOTHING_RAN.to_string()),
        _ if job.get("lease_fenced") == Some(&Value::Bool(true)) => (EffectState::Unknown, LEASE_LOST.to_string()),
        "succeeded" if healthy_receipt(&doc.doc, &result) => (
            EffectState::Confirmed,
            "the worker's deploy receipt reports the deployed revision at the enrolled health address".to_string(),
        ),
        _ => (EffectState::Unknown, WORKER_REPORTED.to_string()),
    };
    Some((doc.id, to, reason))
}

/// Why an attempt's effect ended as `failed` when the worker refused it before running anything.
pub const NOTHING_RAN: &str = "the worker refused the attempt before running anything, so nothing happened";

/// Refusals both workers raise only before a merge or deploy stage runs anything: v1's `_command_stage` checks
/// (`swarmhub/worker.py`) and the Rust worker's `execute::merge::enforce` and `execute::deploy::enforce`. A Python
/// worker also reports some enrollment refusals after its deploy commands ran (it checks the health address and field
/// again), with no command in the result, so only these are taken from it.
const REFUSED_BEFORE_ACTING: [&str; 5] = [
    "Controller commands do not exactly match the local project enrollment",
    "Automatic deployment is not authorized in both local and controller enrollment",
    "This project's isolation policy forbids merging",
    "Protected PR policy and repository must match both enrollments",
    "Merge destination is not authorized in local enrollment",
];

/// The Rust worker's other merge refusals raised before it publishes or runs a merge command
/// (`execute::merge::run_checked`, and its registration point when the stage is not installed). Its merge stage also
/// refuses with the category `configuration` after the enrolled merge commands ran (a missing or mismatched merge
/// receipt), so a merge refusal is taken only when it is one of these or one of [`REFUSED_BEFORE_ACTING`].
const RUST_MERGE_REFUSED_BEFORE_ACTING: [&str; 2] = [
    "The verified source is not available on this worker",
    "The merge stage needs the worker's enrollment and checkout, which are not installed",
];

/// The Rust deploy stage's registration point when the stage is not installed: nothing ran.
const RUST_DEPLOY_NOT_INSTALLED: &str = "The deploy stage needs the worker's enrollment, which is not installed";

/// The one cancel both workers answer before a job starts. Every other cancel (`error: cancelled`), and a worker that
/// failed while running the job (`error: runtime`), can end an attempt after its commands ran, with answers that do
/// not carry the stage's commands: they prove nothing.
const CANCELLED_BEFORE_EXECUTION: &str = "Job cancelled before execution.";

/// Whether an ended merge or deploy attempt that has an effect proves nothing ran: the worker answered (no lost
/// lease) that it refused the attempt before acting, with no command and no receipt in its result. Then its effect
/// ends as `failed` (this attempt changed nothing, as a merge that merged nothing), the run is never read back, and
/// the failure takes v1's own routing with the worker's summary as the cause.
///
/// Only positive evidence counts, never the absence of a command: a cancel or a crash of the worker during the stage
/// drops the stage's data, so a result that names no command is not by itself one in which none ran. The refusal is
/// decided from the result and the worker the attempt was leased to, as its effect recorded it at claim
/// (`worker_checks_health`; an effect recorded before that field is judged by the rules for any worker):
///
/// - **Rust worker** (it registers [`HEALTH_CHECK_CAPABILITY`]): its deploy stage reports every command it ran, so a
///   deploy whose result lists none (`data.commands` empty), that it refused with the category `configuration` (its
///   one such refusal after the commands, the health check's, repeats the address check `enforce` already passed), or
///   that it cancelled before execution ran none. Its merge stage refuses with the category `configuration` also
///   after its merge commands ran, so only the refusals it raises before acting are taken
///   ([`RUST_MERGE_REFUSED_BEFORE_ACTING`]); what it refuses after publishing (re-reading GitHub) is an `integrity`
///   failure, which stays uncertain.
/// - **Any worker**: a `configuration` refusal whose summary is one of [`REFUSED_BEFORE_ACTING`] or names a deploy
///   environment that is not enrolled.
///
/// A health-only check is no attempt of its own and is never a refusal here; an attempt with no effect is not either.
pub fn refused_before_running(view: &dyn View, step: &Step) -> bool {
    let job = step.to_v1();
    let stage = step.stage();
    if !matches!(stage, "merge" | "deploy")
        || job.get(HEALTH_CHECK_KEY).is_some_and(Value::is_object)
        || !matches!(job.get("status").and_then(Value::as_str), Some("failed" | "blocked"))
        || lease_lost(&job)
    {
        return false;
    }
    let Some(effect) = effect_of_attempt(view, step.id(), step.attempt()) else {
        return false;
    };
    // The worker's own answer: a step that ended with none (a lease the expiry fenced) proves nothing.
    let result = job.get("result").cloned().unwrap_or(Value::Null);
    if result.get("ok") != Some(&Value::Bool(false)) {
        return false;
    }
    let data = result.get("data").cloned().unwrap_or(Value::Null);
    let commands = data.get("commands").and_then(Value::as_array);
    let ran = commands.is_some_and(|c| !c.is_empty());
    let receipt = [
        "merge",
        "health",
        "deploy",
        "publication_pending",
        "ci_failure",
        "destination",
    ]
    .iter()
    .any(|k| data.get(*k).is_some_and(|v| !v.is_null()));
    if ran || receipt {
        return false;
    }
    let summary = result.get("summary").and_then(Value::as_str).unwrap_or_default();
    let error = result.get("error").and_then(Value::as_str);
    let cancelled_early = error == Some("cancelled") && summary == CANCELLED_BEFORE_EXECUTION;
    if matches!(error, Some("cancelled" | "runtime")) && !cancelled_early {
        return false;
    }
    let category = data.pointer("/failure/category").and_then(Value::as_str);
    let authority = error == Some("authority_required");
    let configuration = category == Some("configuration") || (category.is_none() && authority);
    let rust = effect.doc.get("worker_checks_health") == Some(&Value::Bool(true));
    let rust_refused = match stage {
        "deploy" => {
            commands.is_some()
                || (category == Some("configuration") && authority)
                || cancelled_early
                || (category.is_none() && authority && summary == RUST_DEPLOY_NOT_INSTALLED)
        }
        _ => configuration && RUST_MERGE_REFUSED_BEFORE_ACTING.contains(&summary),
    };
    if rust && rust_refused {
        return true;
    }
    let environment = summary.starts_with("Deployment environment ")
        && summary.ends_with(" is not enrolled on this worker")
        && stage == "deploy";
    configuration && (REFUSED_BEFORE_ACTING.contains(&summary) || environment)
}

/// Whether a step result's `data.health` reports exactly what the effect `doc` expects: ok, the address, the revision.
fn healthy_receipt(doc: &Value, result: &Value) -> bool {
    let Some(Expect::Health { url, revision, .. }) =
        doc.get("expect").cloned().and_then(|v| serde_json::from_value(v).ok())
    else {
        return false;
    };
    let health = result.pointer("/data/health").cloned().unwrap_or(Value::Null);
    health.get("ok") == Some(&Value::Bool(true))
        && health.get("url").and_then(Value::as_str) == Some(url.as_str())
        && health.get("revision").and_then(Value::as_str) == Some(revision.as_str())
}

/// What a health-only check that is no longer running observed, for the deploy effect it read back: the address's
/// status and revision as its receipt reports them, an address that could not be asked (`unreachable`, a refused
/// connection or a timeout, which the domain reads as not allowlisted, never as the old revision), or nothing learned
/// (the check was refused or its lease lost: the node). `None` for a step that is not an ended health check, or whose
/// effect is no longer uncertain; also `None` for a read that is not taken yet ([`deploy_read_taken`]): the schedule
/// goes on.
pub fn health_check_ended(view: &dyn View, step: &Step) -> Option<Cmd> {
    let job = step.to_v1();
    let check = job.get(HEALTH_CHECK_KEY).filter(|c| c.is_object())?;
    if step.stage() != "deploy"
        || matches!(
            job.get("status").and_then(Value::as_str),
            Some("queued" | "running") | None
        )
    {
        return None;
    }
    let effect_id = check.get("effect_id").and_then(Value::as_str)?.to_string();
    let doc = view.entity(KIND, &effect_id)?;
    let expect: Expect = doc
        .get("expect")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())?;
    if !matches!(
        doc.get("state").and_then(Value::as_str).and_then(parse_state),
        Some(EffectState::Unknown | EffectState::Reconciling)
    ) {
        return None;
    }
    let read = check.get("read").and_then(Value::as_u64).unwrap_or(0) as usize;
    let last = check.get("last") == Some(&Value::Bool(true));
    let node = job
        .get("worker_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let health = job.pointer("/result/data/health").filter(|h| h.is_object());
    let observation = match health {
        _ if job.get("lease_fenced") == Some(&Value::Bool(true)) => Observation::NodeUnreachable {
            detail: format!("node:{node} lost the lease of its health check"),
            node,
        },
        Some(h) => match h.get("status").and_then(Value::as_u64) {
            Some(status) => Observation::Health {
                status: u16::try_from(status).unwrap_or(0),
                revision: h.get("revision").and_then(Value::as_str).map(str::to_string),
            },
            None => Observation::Unreachable {
                detail: h
                    .get("probable_cause")
                    .or_else(|| h.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("health_request_failed")
                    .to_string(),
            },
        },
        None => Observation::NodeRefused {
            detail: format!("node:{node} refused the health check"),
            node,
        },
    };
    deploy_read_taken(&expect, &observation, read, last).then_some(Cmd::Observe { effect_id, observation })
}

/// Whether a deploy's read is taken now or the schedule goes on (the last read is always taken): a confirmation is
/// taken at once, and so is an address that refuses the node (it will not change by itself); the old or another
/// revision, an error status, a node that could not be asked, and an absence before
/// [`crate::effect::ABSENT_FROM_READ`] are read again, since a deploy can take minutes to serve.
pub fn deploy_read_taken(expect: &Expect, observation: &Observation, read: usize, last: bool) -> bool {
    if last {
        return true;
    }
    if matches!(
        observation,
        Observation::NodeUnreachable { .. } | Observation::NodeRefused { .. }
    ) {
        return false;
    }
    match reconcile(expect, observation) {
        Verdict::Confirmed => true,
        Verdict::Absent => read >= crate::effect::ABSENT_FROM_READ,
        Verdict::Unverifiable { cause } => !matches!(cause.as_str(), "unexpected_revision" | "health_error"),
    }
}

/// Whether run `run` still waits on the deploy read-back of `step`: parked, the deploy step failed, blocked or lost
/// in the run's cycle, nothing else queued or running, and a read-back wait open with no other wait than the
/// publication's own (the owner may have acted first). Answers the open read-back waits.
fn deploy_held(view: &dyn View, run: &Run, step: &Step) -> Option<Vec<EntityDoc>> {
    let job = step.to_v1();
    let cycle = |v: &Value| v.get("cycle").and_then(Value::as_i64).unwrap_or(0);
    let others_active = view.steps_of_run(run.id()).iter().any(|s| {
        s.id() != step.id()
            && matches!(
                s.to_v1().get("status").and_then(Value::as_str),
                Some("queued" | "running")
            )
    });
    let waits: Vec<EntityDoc> = view
        .query(crate::entities::wait::RUN_INDEX, &[IndexArg::from(run.id())])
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
                .is_none_or(|s| s == step.id())
    };
    let reading_back: Vec<EntityDoc> = waits
        .iter()
        .filter(|w| w.doc.get("cause").and_then(Value::as_str) == Some(crate::wait::READ_BACK))
        .cloned()
        .collect();
    let held = matches!(run.status(), Some(RunStatus::Parked))
        && step.stage() == "deploy"
        && matches!(
            job.get("status").and_then(Value::as_str),
            Some("failed" | "blocked" | "lost")
        )
        && cycle(&job) == cycle(&run.to_v1())
        && !others_active
        && waits.iter().all(ours)
        && !reading_back.is_empty();
    held.then_some(reading_back)
}

/// One read of an uncertain deploy (`Cmd::CheckHealth`, the probe service's schedule): the run's read-back wait is
/// cleared, the run goes back to the status it parked from, and the deploy step is queued once more as a health-only
/// check ([`HEALTH_CHECK_KEY`]) pinned to the node its health is checked from, which must run health-only checks
/// ([`HEALTH_CHECK_CAPABILITY`]): the deploy commands never run again. Its answer is the observation
/// ([`health_check_ended`]) and, when healthy, the receipt the run's deploy completes with, as a deploy's own does.
///
/// A read whose node cannot be asked now (no such node, or it is not fresh) is skipped; on the schedule's last read
/// it is observed as such, which makes the effect `unverifiable` and the read-back wait the owner stop. Nothing
/// happens unless the run still waits on this read-back ([`deploy_held`]).
fn check_health(ctx: &mut Ctx<'_>, effect_id: &str, read: usize, last: bool) -> Result<Decision, Rejection> {
    let quiet = || Ok(Decision::empty());
    if !ctx.flags.on(Flag::EffectReconcile) || !ctx.flags.on(Flag::WaitsStops) {
        return quiet();
    }
    let (doc, state) = current(ctx.view, effect_id)?;
    let text = |k: &str| doc.get(k).and_then(Value::as_str).map(str::to_string);
    if text("kind").as_deref() != Some("deploy") || !matches!(state, EffectState::Unknown | EffectState::Reconciling) {
        return quiet();
    }
    let (Some(run), Some(step)) = (
        text("run_id").and_then(|r| ctx.view.run(&r)),
        text("step_id").and_then(|s| ctx.view.step(&s)),
    ) else {
        return quiet();
    };
    let Some(reading_back) = deploy_held(ctx.view, &run, &step) else {
        return quiet();
    };
    let job = step.to_v1();
    let deployed_by = job.get("worker_id").and_then(Value::as_str).unwrap_or_default();
    let project = crate::config::effective_project(ctx.view, ctx.config, run.project())
        .map(|p| p.to_v1())
        .unwrap_or(Value::Null);
    let node = health_check_node(ctx.view, &project, deployed_by);
    let skipped = match &node {
        None => Some(Observation::OriginUnresolved {
            detail: "no node that runs health-only checks may check this environment's health".into(),
        }),
        Some(node) if !crate::projects::is_fresh(ctx.view, ctx.config, ctx.now, node) => {
            Some(Observation::NodeUnreachable {
                node: node.clone(),
                detail: format!("node:{node} was not online for any read; only it may check this address"),
            })
        }
        Some(_) => None,
    };
    if let Some(observation) = skipped {
        return if last {
            handle(
                ctx,
                Cmd::Observe {
                    effect_id: effect_id.to_string(),
                    observation,
                },
            )
        } else {
            quiet()
        };
    }
    let node = node.unwrap_or_default();
    let resume = reading_back[0]
        .doc
        .get("resume_status")
        .and_then(Value::as_str)
        .unwrap_or(RunStatus::Deploying.as_str())
        .to_string();
    let mut out = crate::wait::clear_run(ctx.view, run.id(), "read_back");
    let mut run_row = crate::pipeline::Row::of_run(&run);
    run_row.set("status", json!(resume));
    run_row.set(
        "summary",
        json!(format!("Reading the deploy back: checking its health from node:{node}")),
    );
    run_row.put(&mut out);
    let mut job_row = crate::pipeline::Row::of_step(&step);
    // The check is pinned to its node and to a worker that never runs the deploy commands for it; the step's own
    // requirements come back when it is next retried (`operator::retry_rows`).
    // A later read keeps what the first saved: the requirements then are already the check's pin.
    let before = match job_row.get(HEALTH_CHECK_KEY) {
        Value::Object(check) => check.get("requirements_before").cloned().unwrap_or(Value::Null),
        _ => job_row.get("requirements").clone(),
    };
    job_row.set(
        HEALTH_CHECK_KEY,
        json!({"effect_id": effect_id, "read": read, "last": last, "requirements_before": before}),
    );
    job_row.set(
        "requirements",
        json!({"worker_id": node, "capabilities": [HEALTH_CHECK_CAPABILITY]}),
    );
    let failed: Vec<Value> = job_row
        .get("failed_workers")
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.as_str() != Some(node.as_str()))
        .collect();
    job_row.set("failed_workers", Value::Array(failed));
    crate::operator::requeue(&mut job_row);
    for key in [
        "started_at",
        "completed_at",
        "dispatch_blocked",
        "dispatch_reason",
        "routing_pending",
    ] {
        job_row.pop(key);
    }
    job_row.put(&mut out);
    Ok(Decision::events(out))
}

/// What the read-back's verdict does to the run of a deploy effect (`Cmd::Settle`). A confirmed deploy finishes
/// through its health-only check's receipt as a deploy does, so a run still held here only goes to the owner:
/// unverifiable, absent (which a deploy's read-back cannot prove, since the revision before is not known), or
/// confirmed without a receipt that finished it. Nothing is deployed again.
fn settle_deploy(ctx: &mut Ctx<'_>, doc: &Value) -> Result<Decision, Rejection> {
    let text = |k: &str| doc.get(k).and_then(Value::as_str).map(str::to_string);
    let (Some(run), Some(step)) = (
        text("run_id").and_then(|r| ctx.view.run(&r)),
        text("step_id").and_then(|s| ctx.view.step(&s)),
    ) else {
        return Ok(Decision::empty());
    };
    let Some(reading_back) = deploy_held(ctx.view, &run, &step) else {
        return Ok(Decision::empty());
    };
    let state = doc.get("state").and_then(Value::as_str).and_then(parse_state);
    let why = match (state, doc.get("cause").and_then(Value::as_str)) {
        (Some(EffectState::Confirmed), _) => {
            "the read-back found the deploy healthy, which needs the owner to finish".into()
        }
        (_, Some(cause)) => format!("the read-back could not prove the outcome ({cause})"),
        _ => "the read-back could not prove the outcome".to_string(),
    };
    let refs: Vec<&EntityDoc> = reading_back.iter().collect();
    let mut d = Decision::empty();
    d.events = to_owner(ctx, run.id(), &refs, "deploy", &why);
    Ok(d)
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
    if step.stage() == "deploy" {
        return deploy_attempt_ended(view, step);
    }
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
        _ if refused_before_running(view, step) => (EffectState::Failed, NOTHING_RAN.to_string()),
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
    // A worker that refused the attempt before running anything proved nothing happened: its effect is settled as
    // such once the answer is applied, and nothing is left to read back. The finish asks the owner with the worker's
    // own cause.
    if refused_before_running(ctx.view, &step) {
        return None;
    }
    // A deploy (with waits and stops) is read back while its newest recorded attempt is uncertain, also across the
    // health-only checks that read it, which record no effect of their own.
    if step.stage() == "deploy" {
        return (ctx.flags.on(Flag::WaitsStops) && uncertain_deploy(ctx.view, &step).is_some()).then_some(step_id);
    }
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
    if text("kind").as_deref() == Some("deploy")
        && matches!(
            state,
            Some(EffectState::Confirmed | EffectState::Absent | EffectState::Unverifiable)
        )
    {
        return settle_deploy(ctx, &doc);
    }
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
                        "merge",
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
            d.events = to_owner(ctx, &run_id, &reading_back, "merge", why);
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
            d.events = to_owner(ctx, &run_id, &reading_back, "merge", &why);
            Ok(d)
        }
    }
}

/// The owner decides: a read-back wait becomes the owner stop `outcome_unconfirmed`, with why (`what`: the merge or
/// the deploy). A run already held
/// by an owner stop, or v1's `blocked` run (no `WaitsStops`), stays as it is.
fn to_owner(ctx: &mut Ctx<'_>, run_id: &str, reading_back: &[&EntityDoc], what: &str, why: &str) -> Vec<NewEvent> {
    let Some(wait) = reading_back.first() else {
        return Vec::new();
    };
    let resume = wait
        .doc
        .get("resume_status")
        .and_then(Value::as_str)
        .unwrap_or(if what == "deploy" { "deploying" } else { "merging" })
        .to_string();
    let mut out = crate::wait::clear_run(ctx.view, run_id, "read_back");
    let summary = format!("The {what} did not confirm: {why}. It was not repeated.");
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

    // ------------------------------------------------------------------ DIGEST-DEPLOY-01: deploy read-back

    const NODE: &str = "worker-1";
    const URL: &str = "http://127.0.0.1:9999/health";

    fn put_node(world: &mut World, id: &str, capable: bool) {
        let mut capabilities = vec![json!("git-bundle-v1")];
        if capable {
            capabilities.push(json!(HEALTH_CHECK_CAPABILITY));
        }
        let doc = json!({"id": id, "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"], "capacity": 1,
            "capabilities": capabilities, "registered_at": "2023-11-14T22:00:00+00:00"});
        world.view.put(&crate::entities::worker::Worker::from_v1(&doc).unwrap());
        world.view.seen.insert(id.to_string(), world.now);
    }

    /// A run deploying its verified head with step `job-d`, running on `worker-1`, which runs health-only checks when
    /// `capable` (a Rust worker) and not otherwise (a Python worker).
    fn deploy_world(capable: bool) -> World {
        let mut world = World::new();
        world.flags.set(Flag::EffectReconcile, true);
        world.flags.set(Flag::WaitsStops, true);
        world.view.put(
            &Run::from_v1(
                &json!({"id": "run-1", "project": "demo", "status": "deploying", "cycle": 0,
                "base_commit": A40, "verified_commit": B40, "completion_action": "deploy"}),
            )
            .unwrap(),
        );
        world.view.put(
            &Step::from_v1(
                &json!({"id": "job-d", "run_id": "run-1", "project": "demo", "stage": "deploy",
                "status": "running", "cycle": 0, "attempt": 1, "worker_id": NODE,
                "requirements": {"machines": ["host-a"]}}),
            )
            .unwrap(),
        );
        put_node(&mut world, NODE, capable);
        world
    }

    fn claim_deploy(world: &mut World) -> Vec<NewEvent> {
        let run = world.view.run("run-1").unwrap();
        let step = world.view.step("job-d").unwrap().to_v1();
        let attempt = step["attempt"].as_i64().unwrap();
        record_claim(&mut world.ctx(), &run, step.as_object().unwrap(), attempt, B40, NODE)
    }

    fn patch_step(world: &mut World, patch: Value) {
        let mut step = world.view.step("job-d").unwrap().to_v1();
        for (k, v) in patch.as_object().unwrap() {
            step[k] = v.clone();
        }
        world.view.put(&Step::from_v1(&step).unwrap());
    }

    fn served(revision: &str, status: u16) -> Value {
        json!({"url": URL, "ok": revision == B40 && status == 200, "status": status, "revision": revision})
    }

    /// The deploy attempt failed after its commands ran (or lost its lease): its effect becomes unknown, and the run
    /// finishes blocked as the failure routing finishes an unconfirmed deploy.
    fn deploy_failed(world: &mut World, effect_id: &str) {
        patch_step(
            world,
            json!({"status": "failed", "result": {"ok": false, "summary": "deploy.sh exited 1",
                "data": {"commands": [{"argv": ["deploy.sh"], "returncode": 1}]}}}),
        );
        let (id, to, reason) = attempt_ended(&world.view, &world.config, &world.view.step("job-d").unwrap()).unwrap();
        assert_eq!(
            (id.as_str(), to, reason.as_str()),
            (effect_id, EffectState::Unknown, WORKER_REPORTED)
        );
        world
            .decide(Command::Effect(Cmd::Mark {
                effect_id: id,
                to,
                reason,
            }))
            .unwrap();
        block(world);
    }

    fn block(world: &mut World) {
        let run = world.view.run("run-1").unwrap();
        let events = crate::pipeline::finish_run(
            &mut world.ctx(),
            &run,
            RunStatus::Blocked,
            "Deploy did not confirm completion",
            Some(BlockCause::OutcomeUnconfirmed),
        );
        world.apply(&events);
    }

    /// The health-only check the read-back queued answered with `health` (`None`: no health in its result).
    fn check_answered(world: &mut World, health: Option<Value>) -> Option<Cmd> {
        let ok = health.as_ref().is_some_and(|h| h["ok"] == true);
        let mut result = json!({"ok": ok, "summary": "checked", "data": {"commands": [], "health_check_only": true}});
        if let Some(h) = health {
            result["data"]["health"] = h;
        }
        let attempt = world.view.step("job-d").unwrap().attempt() + 1;
        patch_step(
            world,
            json!({"status": if ok { "succeeded" } else { "failed" }, "attempt": attempt, "worker_id": NODE,
                "result": result}),
        );
        health_check_ended(&world.view, &world.view.step("job-d").unwrap())
    }

    // DIGEST-DEPLOY-01: a claim of a run's deploy records the attempt's effect only when the node its health is checked
    // from runs health-only checks (a Rust worker); a Python worker, a controller origin, an environment deploy of a
    // finished run, a health-only check itself, or the flags off record nothing and stay v1's.
    #[test]
    fn a_deploy_claim_records_its_effect_only_where_a_health_only_check_can_read_it_back() {
        let mut world = deploy_world(true);
        let events = claim_deploy(&mut world);
        assert_eq!(
            kinds(&events),
            ["effect.intended", "effect.state_changed", "effect.state_changed"]
        );
        world.apply(&events);
        let doc = effect_of_attempt(&world.view, "job-d", 1).unwrap().doc;
        assert_eq!(doc["kind"], "deploy");
        assert_eq!(doc["idem_key"], "deploy:job-d:1");
        assert_eq!(doc["state"], "executing");
        assert_eq!(
            doc["expect"],
            json!({"kind": "health", "url": URL, "revision": B40, "previous": null})
        );
        assert!(claim_deploy(&mut world).is_empty(), "one key, one effect");

        assert!(claim_deploy(&mut deploy_world(false)).is_empty(), "a Python worker");
        let mut off = deploy_world(true);
        off.flags.set(Flag::WaitsStops, false);
        assert!(claim_deploy(&mut off).is_empty());
        let mut off = deploy_world(true);
        off.flags.set(Flag::EffectReconcile, false);
        assert!(claim_deploy(&mut off).is_empty());
        let mut controller = deploy_world(true);
        controller
            .project_mut()
            .insert("health_from".into(), json!("controller"));
        assert!(claim_deploy(&mut controller).is_empty());
        // A named node checks the health: it must run health-only checks, whoever deployed.
        let mut named = deploy_world(false);
        named.project_mut().insert("health_from".into(), json!("node:worker-2"));
        assert!(claim_deploy(&mut named).is_empty());
        put_node(&mut named, "worker-2", true);
        assert_eq!(claim_deploy(&mut named).len(), 3);
        let mut environment = deploy_world(true);
        patch_step(&mut environment, json!({"environment": "staging"}));
        assert!(claim_deploy(&mut environment).is_empty());
        let mut check = deploy_world(true);
        patch_step(
            &mut check,
            json!({"health_check": {"effect_id": "effect-x", "read": 0, "last": false}}),
        );
        assert!(claim_deploy(&mut check).is_empty(), "a health-only check is no effect");
    }

    // DIGEST-DEPLOY-01: a deploy attempt's answer settles its effect: a receipt reporting exactly the head at the
    // enrolled address confirms it; a refusal before any command failed it; anything else is unknown.
    #[test]
    fn a_deploy_attempt_settles_its_effect_from_its_receipt() {
        let ended = |patch: Value| {
            let mut world = deploy_world(true);
            let events = claim_deploy(&mut world);
            world.apply(&events);
            patch_step(&mut world, patch);
            attempt_ended(&world.view, &world.config, &world.view.step("job-d").unwrap()).map(|(_, to, r)| (to, r))
        };
        assert_eq!(ended(json!({"status": "running"})), None);
        let receipt = |h: Value| json!({"ok": true, "data": {"commands": [], "health": h}});
        assert!(matches!(
            ended(json!({"status": "succeeded", "result": receipt(served(B40, 200))})),
            Some((EffectState::Confirmed, _))
        ));
        assert_eq!(
            ended(json!({"status": "succeeded", "result": receipt(served(A40, 200))})),
            Some((EffectState::Unknown, WORKER_REPORTED.into()))
        );
        // A result that only lacks a command proves nothing: a cancel or a crash during the stage drops it too
        // (EFFECT-REFUSAL-01 review). The worker's refusal is the evidence.
        assert_eq!(
            ended(json!({"status": "failed", "result": {"ok": false, "summary": "not enrolled"}})),
            Some((EffectState::Unknown, WORKER_REPORTED.into()))
        );
        assert!(matches!(
            ended(json!({"status": "failed", "result": refusal("Deployment is not enrolled on this worker")})),
            Some((EffectState::Failed, _))
        ));
        // The Rust worker reports every deploy command it ran: an empty list ran none (EFFECT-REFUSAL-01).
        assert_eq!(
            ended(json!({"status": "failed", "result": {"ok": false, "data": {"commands": []}}})),
            Some((EffectState::Failed, NOTHING_RAN.into()))
        );
        assert_eq!(
            ended(json!({"status": "failed", "result": {"ok": false,
                "data": {"commands": [{"argv": ["python3", "deploy.py"], "returncode": 1}]}}})),
            Some((EffectState::Unknown, WORKER_REPORTED.into()))
        );
        assert_eq!(
            ended(json!({"status": "blocked", "lease_fenced": true})),
            Some((EffectState::Unknown, LEASE_LOST.into()))
        );
    }

    // DIGEST-DEPLOY-01: an uncertain deploy parks on the read-back wait; a read queues the deploy step once more as a
    // health-only check pinned to its node (no new effect, the deploy commands never run); a healthy answer confirms
    // the effect, and its receipt is the deploy's own result.
    #[test]
    fn an_uncertain_deploy_is_read_back_with_a_health_only_check_on_its_node() {
        let mut world = deploy_world(true);
        let events = claim_deploy(&mut world);
        world.apply(&events);
        let effect_id = effect_of_attempt(&world.view, "job-d", 1).unwrap().id;
        deploy_failed(&mut world, &effect_id);
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Parked));
        let waits = open_waits(&world);
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0]["cause"], crate::wait::READ_BACK, "not an owner stop");

        let d = world
            .decide(Command::Effect(Cmd::CheckHealth {
                effect_id: effect_id.clone(),
                read: 0,
                last: false,
            }))
            .unwrap();
        assert!(
            kinds(&d.events).iter().any(|k| k == "wait.cleared"),
            "{:?}",
            kinds(&d.events)
        );
        assert!(open_waits(&world).is_empty());
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Deploying));
        let step = world.view.step("job-d").unwrap().to_v1();
        assert_eq!(step["status"], "queued");
        assert_eq!(step["worker_id"], Value::Null);
        assert_eq!(
            step["health_check"],
            json!({"effect_id": effect_id, "read": 0, "last": false,
                "requirements_before": {"machines": ["host-a"]}})
        );
        assert_eq!(
            step["requirements"],
            json!({"worker_id": NODE, "capabilities": [HEALTH_CHECK_CAPABILITY]})
        );
        // Claimed by its node: no effect of its own.
        patch_step(
            &mut world,
            json!({"status": "running", "attempt": 2, "worker_id": NODE}),
        );
        assert!(claim_deploy(&mut world).is_empty());
        assert!(
            health_check_ended(&world.view, &world.view.step("job-d").unwrap()).is_none(),
            "still running"
        );
        // Healthy: the observation confirms the deploy.
        let observe = check_answered(&mut world, Some(served(B40, 200))).expect("a healthy answer is taken");
        assert!(matches!(
            &observe,
            Cmd::Observe {
                observation: Observation::Health { status: 200, .. },
                ..
            }
        ));
        world.decide(Command::Effect(observe)).unwrap();
        assert_eq!(world.view.entity(KIND, &effect_id).unwrap()["state"], "confirmed");
        // A health-only check settles no effect of its own as a deploy attempt.
        assert!(attempt_ended(&world.view, &world.config, &world.view.step("job-d").unwrap()).is_none());
        // Its verdict, settled, moves nothing more: the run is no longer held by the read-back.
        let settled = world.decide(Command::Effect(Cmd::Settle { effect_id })).unwrap();
        assert!(settled.events.is_empty());
    }

    // DIGEST-DEPLOY-01: an old revision still serving is read again on the schedule (a deploy can take minutes to
    // serve); on the last read the owner decides, and nothing is deployed again. The owner's retry of the step is a
    // deploy again: the check's pin goes, the step's own requirements come back, and its node failed nothing.
    #[test]
    fn an_unproven_deploy_is_read_again_then_asks_the_owner_and_is_never_deployed_again() {
        let mut world = deploy_world(true);
        let events = claim_deploy(&mut world);
        world.apply(&events);
        let effect_id = effect_of_attempt(&world.view, "job-d", 1).unwrap().id;
        deploy_failed(&mut world, &effect_id);
        let read = |world: &mut World, read: usize, last: bool| {
            world
                .decide(Command::Effect(Cmd::CheckHealth {
                    effect_id: effect_id.clone(),
                    read,
                    last,
                }))
                .unwrap()
        };
        read(&mut world, 0, false);
        assert!(
            check_answered(&mut world, Some(served(A40, 200))).is_none(),
            "read again later"
        );
        block(&mut world);
        assert_eq!(
            open_waits(&world)[0]["cause"],
            crate::wait::READ_BACK,
            "still read back"
        );
        // A node that refused the check (no health in its answer) teaches nothing: read again too.
        read(&mut world, 1, false);
        assert!(check_answered(&mut world, None).is_none());
        block(&mut world);
        read(&mut world, 3, true);
        assert_eq!(world.view.step("job-d").unwrap().to_v1()["health_check"]["last"], true);
        let observe = check_answered(&mut world, Some(served(A40, 200))).expect("the last read is taken");
        block(&mut world);
        world.decide(Command::Effect(observe)).unwrap();
        assert_eq!(
            world.view.entity(KIND, &effect_id).unwrap()["cause"],
            "unexpected_revision"
        );
        let d = world.decide(Command::Effect(Cmd::Settle { effect_id })).unwrap();
        assert_eq!(kinds(&d.events), ["wait.cleared", "wait.opened"]);
        let waits = open_waits(&world);
        assert_eq!(waits[0]["stop"]["code"], "outcome_unconfirmed");
        assert!(
            waits[0]["stop"]["because"]
                .as_str()
                .unwrap()
                .starts_with("The deploy did not confirm"),
            "{}",
            waits[0]["stop"]["because"]
        );
        let step = world.view.step("job-d").unwrap().to_v1();
        assert_eq!(step["status"], "failed", "not queued: nothing is deployed again");

        // The owner's retry: a deploy again.
        let run = world.view.run("run-1").unwrap();
        let mut run_row = crate::pipeline::Row::of_run(&run);
        let mut job_row = crate::pipeline::Row::of_step(&world.view.step("job-d").unwrap());
        let mut out = Vec::new();
        crate::operator::retry_rows(
            &mut world.ctx(),
            &mut out,
            &mut run_row,
            &mut job_row,
            "operator_retry",
            true,
        )
        .unwrap();
        world.apply(&out);
        let step = world.view.step("job-d").unwrap().to_v1();
        assert_eq!(step["status"], "queued");
        assert!(step.get("health_check").is_none_or(Value::is_null), "{step}");
        assert_eq!(step["requirements"], json!({"machines": ["host-a"]}));
        assert!(!step["failed_workers"].as_array().unwrap().contains(&json!(NODE)));
    }

    /// Claims `job-d` for `worker-1` through the real claim and completes it with `result` through the real
    /// completion (its evidence and source checks included). Answers the step as completed.
    fn claim_and_complete(world: &mut World, mut result: Value) -> Step {
        let mut run = world.view.run("run-1").unwrap().to_v1();
        run["created_at"] = json!("2023-11-14T22:00:00+00:00");
        world.view.put(&Run::from_v1(&run).unwrap());
        let claimed = crate::claim::claim(&mut world.ctx(), NODE, false, None).unwrap();
        world.commit(&claimed);
        let crate::Reply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        assert_eq!(job["id"], "job-d");
        let token = job["lease_token"].as_str().unwrap().to_string();
        result["data"]["git"] = json!({"base_commit": A40, "head": B40});
        let body = json!({"job_id": "job-d", "lease_token": token, "result": result});
        let done = crate::complete::complete(&mut world.ctx(), NODE, body.as_object().unwrap()).unwrap();
        world.commit(&done);
        world.view.step("job-d").unwrap()
    }

    /// A health-only check's answer as the Rust worker sends it, with `commands` as its command evidence.
    fn health_only_answer(commands: Value) -> Value {
        json!({"ok": true, "summary": "Health check passed: the environment reports the deployed revision.",
            "data": {"commands": commands, "health_check_only": true, "health": served(B40, 200)}})
    }

    /// An uncertain deploy read back once: its step is queued again as a health-only check on its node.
    fn read_back_queued() -> (World, String) {
        let mut world = deploy_world(true);
        let events = claim_deploy(&mut world);
        world.apply(&events);
        let effect_id = effect_of_attempt(&world.view, "job-d", 1).unwrap().id;
        deploy_failed(&mut world, &effect_id);
        world
            .decide(Command::Effect(Cmd::CheckHealth {
                effect_id: effect_id.clone(),
                read: 0,
                last: false,
            }))
            .unwrap();
        assert_eq!(world.view.step("job-d").unwrap().to_v1()["status"], "queued");
        (world, effect_id)
    }

    // DIGEST-DEPLOY-01: a healthy health-only check passes the completion's evidence checks (no command, its own
    // marker, the enrolled address): the step succeeds with its health receipt, the read confirms the effect, and the
    // run's deploy finishes. A health-only answer that lists a command is invalid evidence, and so is a normal deploy
    // that shows no command: neither is taken as a deploy.
    #[test]
    fn a_healthy_health_only_check_completes_through_the_evidence_checks_and_finishes_the_deploy() {
        let (mut world, effect_id) = read_back_queued();
        let step = claim_and_complete(&mut world, health_only_answer(json!([])));
        let job = step.to_v1();
        assert_eq!(job["status"], "succeeded", "{}", job["result"]);
        assert_eq!(job["result"]["data"]["health"], served(B40, 200));
        let observe = health_check_ended(&world.view, &step).expect("a healthy answer is taken");
        assert!(matches!(
            &observe,
            Cmd::Observe {
                observation: Observation::Health { status: 200, .. },
                ..
            }
        ));
        world.decide(Command::Effect(observe)).unwrap();
        assert_eq!(world.view.entity(KIND, &effect_id).unwrap()["state"], "confirmed");
        assert_eq!(world.view.run("run-1").unwrap().status(), Some(RunStatus::Completed));
        assert!(open_waits(&world).is_empty(), "no owner stop");

        // A health-only answer that lists a command is not a health-only check.
        let (mut world, _) = read_back_queued();
        let commands = json!([{"argv": ["python3", "deploy.py"], "returncode": 0}]);
        let job = claim_and_complete(&mut world, health_only_answer(commands)).to_v1();
        assert_eq!(job["status"], "failed");
        assert_eq!(
            job["result"]["summary"],
            "Invalid worker evidence: A health-only check must report no deploy command"
        );
        // Nor is one without the worker's marker.
        let (mut world, _) = read_back_queued();
        let mut unmarked = health_only_answer(json!([]));
        unmarked["data"].as_object_mut().unwrap().remove("health_check_only");
        let job = claim_and_complete(&mut world, unmarked).to_v1();
        assert_eq!(job["status"], "failed");

        // A normal deploy that shows no command is refused as before, whatever it says about itself.
        let mut world = deploy_world(true);
        patch_step(&mut world, json!({"status": "queued", "worker_id": null}));
        let job = claim_and_complete(&mut world, health_only_answer(json!([]))).to_v1();
        assert_eq!(job["status"], "failed");
        assert_eq!(
            job["result"]["summary"],
            "Invalid worker evidence: Successful commands require matching exit-code evidence"
        );
    }

    // DIGEST-DEPLOY-01: a read whose node is offline is skipped; on the last read the effect is unverifiable with the
    // node's cause and the read-back wait becomes the owner stop. A run the owner acted on first is left alone.
    #[test]
    fn an_offline_node_skips_the_read_and_the_last_one_asks_the_owner() {
        let mut world = deploy_world(true);
        let events = claim_deploy(&mut world);
        world.apply(&events);
        let effect_id = effect_of_attempt(&world.view, "job-d", 1).unwrap().id;
        deploy_failed(&mut world, &effect_id);
        world
            .view
            .seen
            .insert(NODE.into(), TsUs(world.now.0 - 3600 * TsUs::SECOND));
        let check = |last: bool| Cmd::CheckHealth {
            effect_id: effect_id.clone(),
            read: 0,
            last,
        };
        assert!(world.decide(Command::Effect(check(false))).unwrap().events.is_empty());
        assert_eq!(open_waits(&world)[0]["cause"], crate::wait::READ_BACK);
        world.decide(Command::Effect(check(true))).unwrap();
        let doc = world.view.entity(KIND, &effect_id).unwrap();
        assert_eq!(
            (doc["state"].as_str(), doc["cause"].as_str()),
            (Some("unverifiable"), Some("node_unreachable"))
        );
        world
            .decide(Command::Effect(Cmd::Settle {
                effect_id: effect_id.clone(),
            }))
            .unwrap();
        assert_eq!(open_waits(&world)[0]["stop"]["code"], "outcome_unconfirmed");
        // Held by the owner stop now: a further read changes nothing.
        let again = world
            .decide(Command::Effect(Cmd::CheckHealth {
                effect_id,
                read: 3,
                last: true,
            }))
            .unwrap();
        assert!(again.events.is_empty());
    }

    // DIGEST-DEPLOY-01: what a deploy read takes now: a confirmation and a refusing address at once; the old revision,
    // an error status and a node that could not ask are read again until the last read.
    #[test]
    fn a_deploy_read_is_taken_when_it_can_no_longer_change() {
        let expect = Expect::Health {
            url: URL.into(),
            revision: B40.into(),
            previous: None,
        };
        let seen = |status: u16, revision: &str| Observation::Health {
            status,
            revision: Some(revision.into()),
        };
        let node = Observation::NodeRefused {
            node: NODE.into(),
            detail: String::new(),
        };
        assert!(deploy_read_taken(&expect, &seen(200, B40), 0, false));
        assert!(deploy_read_taken(&expect, &seen(403, ""), 0, false));
        assert!(deploy_read_taken(
            &expect,
            &Observation::Unreachable {
                detail: "refused".into()
            },
            0,
            false
        ));
        for o in [seen(200, A40), seen(502, ""), node.clone()] {
            assert!(!deploy_read_taken(&expect, &o, 1, false), "{o:?}");
            assert!(deploy_read_taken(&expect, &o, 3, true), "{o:?}: the last read is taken");
        }
    }

    // ------------------------------------------------------------------ EFFECT-REFUSAL-01: refusals before running

    /// The live refusal: the worker would not run the deploy because the controller's commands differ from its own
    /// enrollment. Nothing ran, so the result names no command.
    const MISMATCH: &str = "Controller commands do not exactly match the local project enrollment";

    fn refusal(summary: &str) -> Value {
        json!({"ok": false, "summary": summary, "error": "authority_required",
            "data": {"failure": {"category": "configuration", "reason": "authority_required", "repair_code": false}}})
    }

    /// A deploy world whose step `job-d` is queued behind a passed test of the verified head, so the real claim
    /// records the attempt's effect.
    fn queued_deploy(capable: bool) -> World {
        let mut world = deploy_world(capable);
        world.view.put(
            &Step::from_v1(&json!({"id": "job-t", "run_id": "run-1", "project": "demo", "stage": "test",
                "status": "succeeded", "cycle": 0, "attempt": 1, "result": {"ok": true, "data": {"git": {"head": B40}}}}))
            .unwrap(),
        );
        patch_step(&mut world, json!({"status": "queued", "worker_id": null}));
        world
    }

    /// Settles the ended attempt's effect as the reaction does. Answers its id, state and reason.
    fn settle_attempt(world: &mut World, step_id: &str) -> (String, EffectState, String) {
        let ended = attempt_ended(&world.view, &world.config, &world.view.step(step_id).unwrap()).unwrap();
        world
            .decide(Command::Effect(Cmd::Mark {
                effect_id: ended.0.clone(),
                to: ended.1,
                reason: ended.2.clone(),
            }))
            .unwrap();
        ended
    }

    // EFFECT-REFUSAL-01: the live result (a deploy the worker refused before running anything, its answer through the
    // real claim and completion) parks no read-back: the run stops for the owner at once with the worker's refusal as
    // the cause, the effect ends as nothing happened, and no health read follows. An earlier lost lease's fence on the
    // step changes nothing.
    #[test]
    fn a_deploy_refused_before_running_stops_with_the_workers_cause_and_is_never_read_back() {
        for fenced in [false, true] {
            let mut world = queued_deploy(true);
            if fenced {
                patch_step(&mut world, json!({"lease_fenced": true}));
            }
            let step = claim_and_complete(&mut world, refusal(MISMATCH));
            let job = step.to_v1();
            assert_eq!(job["status"], "failed", "{}", job["result"]);
            assert_eq!(job["result"]["summary"], MISMATCH);
            assert!(job["result"]["data"].get("commands").is_none());
            assert!(effect_of_attempt(&world.view, "job-d", step.attempt()).is_some());

            let waits = open_waits(&world);
            assert_eq!(waits.len(), 1, "{waits:?}");
            assert_ne!(waits[0]["cause"], crate::wait::READ_BACK, "no read-back");
            assert_eq!(waits[0]["stop"]["code"], "deploy_cannot_proceed");
            assert_eq!(waits[0]["stop"]["headline"], "The deploy cannot go ahead");
            assert_eq!(waits[0]["stop"]["primary"]["id"], "retry");
            let because = waits[0]["stop"]["because"].as_str().unwrap();
            assert!(because.starts_with(MISMATCH), "{because}");
            assert!(because.contains("This attempt changed nothing"), "{because}");
            assert!(
                !because.contains("Nothing was deployed"),
                "only this attempt is proven: {because}"
            );
            assert!(!because.contains("did not confirm"), "{because}");
            let run = world.view.run("run-1").unwrap();
            assert_eq!(run.status(), Some(RunStatus::Parked));
            assert!(run.to_v1()["summary"].as_str().unwrap().starts_with(MISMATCH));

            let (effect_id, to, reason) = settle_attempt(&mut world, "job-d");
            assert_eq!((to, reason.as_str()), (EffectState::Failed, NOTHING_RAN));
            assert_eq!(world.view.entity(KIND, &effect_id).unwrap()["state"], "failed");
            let read = world
                .decide(Command::Effect(Cmd::CheckHealth {
                    effect_id,
                    read: 3,
                    last: true,
                }))
                .unwrap();
            assert!(read.events.is_empty(), "no health read");
            assert_eq!(world.view.step("job-d").unwrap().to_v1()["status"], "failed");
        }
    }

    // EFFECT-REFUSAL-01: a deploy whose commands ran and then failed proves nothing either way: it is still read back.
    #[test]
    fn a_deploy_whose_commands_ran_and_failed_is_still_read_back() {
        let mut world = queued_deploy(true);
        let result = json!({"ok": false, "summary": "Deploy command 1 failed.", "error": "command_failed",
            "data": {"commands": [{"argv": ["python3", "deploy.py"], "returncode": 1}]}});
        let step = claim_and_complete(&mut world, result);
        assert_eq!(step.to_v1()["status"], "failed", "{}", step.to_v1()["result"]);
        assert!(!refused_before_running(&world.view, &step));
        let waits = open_waits(&world);
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0]["cause"], crate::wait::READ_BACK);
        let (_, to, reason) = settle_attempt(&mut world, "job-d");
        assert_eq!((to, reason.as_str()), (EffectState::Unknown, WORKER_REPORTED));
    }

    // EFFECT-REFUSAL-01: what a refusal is decided from. A Rust worker's deploy that ran no command ran nothing; a
    // Python worker (a named node checks the health) is believed only for the refusals it raises before any command,
    // since it checks the health address again after its commands ran; a lost lease or a receipt is never a refusal.
    #[test]
    fn a_refusal_is_taken_only_where_the_worker_cannot_have_acted() {
        let refused = |capable: bool, patch: Value| {
            let mut world = deploy_world(capable);
            if !capable {
                world.project_mut().insert("health_from".into(), json!("node:worker-2"));
                put_node(&mut world, "worker-2", true);
            }
            let events = claim_deploy(&mut world);
            assert_eq!(events.len(), 3);
            world.apply(&events);
            patch_step(&mut world, patch);
            refused_before_running(&world.view, &world.view.step("job-d").unwrap())
        };
        let failed = |result: Value| json!({"status": "failed", "result": result});
        assert!(refused(true, failed(refusal(MISMATCH))));
        assert!(refused(
            true,
            failed(refusal("Health URL does not match local deployment enrollment"))
        ));
        assert!(refused(
            true,
            failed(json!({"ok": false, "summary": "Job cancelled before execution.", "error": "cancelled"}))
        ));
        assert!(refused(false, failed(refusal(MISMATCH))));
        assert!(refused(
            false,
            failed(refusal("Deployment environment staging is not enrolled on this worker"))
        ));
        assert!(
            !refused(
                false,
                failed(refusal("Health URL does not match local deployment enrollment"))
            ),
            "a Python worker also says it after its commands ran"
        );
        assert!(
            !refused(false, failed(json!({"ok": false, "summary": MISMATCH}))),
            "not a refusal"
        );
        assert!(!refused(
            true,
            json!({"status": "blocked", "lease_fenced": true, "result": lease_expired()})
        ));
        let mut with_health = refusal(MISMATCH);
        with_health["data"]["health"] = served(A40, 200);
        assert!(!refused(true, failed(with_health)), "a receipt");
        assert!(!refused(true, json!({"status": "running"})));
        // A health-only check is no attempt of its own.
        assert!(!refused(
            true,
            json!({"status": "failed", "result": refusal(MISMATCH),
                "health_check": {"effect_id": "effect-x", "read": 0, "last": false}})
        ));
        // No effect, no refusal: with the flags off none is recorded, and the run stays v1's.
        let mut off = deploy_world(true);
        off.flags.set(Flag::WaitsStops, false);
        assert!(claim_deploy(&mut off).is_empty());
        patch_step(&mut off, failed(refusal(MISMATCH)));
        assert!(!refused_before_running(&off.view, &off.view.step("job-d").unwrap()));
    }

    // EFFECT-REFUSAL-01: the same for a merge under a pull-request policy. A refusal before publishing settles the
    // effect as merged nothing, and the failure routing stops for the owner with the worker's cause, never the
    // read-back; a Rust worker's integrity refusal after it published (re-reading GitHub) stays uncertain and is read
    // back.
    /// A merge under a pull-request policy claimed by `worker-1` (a Rust worker when `capable`), failed with `result`
    /// and routed by the failure routing.
    fn route_merge(capable: bool, result: Value) -> World {
        let mut world = merge_world(true);
        put_node(&mut world, "worker-1", capable);
        claim(&mut world, 1);
        let mut step = world.view.step("job-m").unwrap().to_v1();
        step["status"] = json!("failed");
        step["result"] = result;
        world.view.put(&Step::from_v1(&step).unwrap());
        let run = world.view.run("run-1").unwrap();
        let step = world.view.step("job-m").unwrap();
        let events = crate::failure_routing::on_failure(&mut world.ctx(), &run, &step);
        world.apply(&events);
        world
    }

    #[test]
    fn a_merge_refused_before_running_stops_with_the_workers_cause_and_is_never_read_back() {
        let route = route_merge;
        for capable in [true, false] {
            let mut world = route(
                capable,
                refusal("Merge destination is not authorized in local enrollment"),
            );
            let waits = open_waits(&world);
            assert_eq!(waits.len(), 1, "{waits:?}");
            assert_ne!(waits[0]["cause"], crate::wait::READ_BACK);
            let because = waits[0]["stop"]["because"].as_str().unwrap();
            assert!(
                because.starts_with(
                    "Merge destination is not authorized in local enrollment. This attempt changed nothing"
                ),
                "{because}"
            );
            // The owner decides: a refusal is no unverifiable outcome to check again (EFFECT-REFUSAL-01 review).
            assert_eq!(waits[0]["stop"]["code"], "workspace_policy");
            assert_eq!(waits[0]["stop"]["class"], "owner.decision");
            assert_eq!(waits[0]["stop"]["primary"]["id"], "retry");
            let (_, to, reason) = settle_attempt(&mut world, "job-m");
            assert_eq!((to, reason.as_str()), (EffectState::Failed, NOTHING_RAN));
        }
        let after_publishing = json!({"ok": false,
            "summary": "GitHub did not confirm the exact open pending pull request", "error": "reference_mismatch",
            "data": {"failure": {"category": "integrity", "reason": "reference_mismatch", "repair_code": false}}});
        let mut world = route(true, after_publishing);
        assert_eq!(open_waits(&world)[0]["cause"], crate::wait::READ_BACK);
        let (_, to, _) = settle_attempt(&mut world, "job-m");
        assert_eq!(to, EffectState::Unknown);
    }

    // EFFECT-REFUSAL-01 (review): a Rust worker cancelled while or after its deploy commands ran answers the bare
    // cancel ("Job cancelled; any local changes are retained for inspection.", no command), and one whose job
    // panicked answers "The worker failed while running the job." (`runtime`). Neither proves nothing ran, so the
    // deploy is read back and its effect is unknown, never "this attempt changed nothing", and the owner is never told
    // to retry on top of a deploy that may be complete. A result that only lacks a command proves nothing either.
    #[test]
    fn a_deploy_cancelled_or_crashed_during_its_stage_is_read_back_never_settled_as_nothing_ran() {
        let cancelled = json!({"ok": false, "error": "cancelled",
            "summary": "Job cancelled; any local changes are retained for inspection."});
        let mut cancelled_with_commands = cancelled.clone();
        cancelled_with_commands["data"] = json!({"commands": [{"argv": ["deploy.sh"], "returncode": 0}]});
        let crashed = json!({"ok": false, "summary": "The worker failed while running the job.", "error": "runtime"});
        let no_command = json!({"ok": false, "summary": "The job's checkout is not prepared",
            "error": "workspace_missing"});
        for result in [cancelled, cancelled_with_commands, crashed, no_command] {
            let mut world = queued_deploy(true);
            let step = claim_and_complete(&mut world, result.clone());
            let job = step.to_v1();
            assert_eq!(job["status"], "failed", "{result}: {}", job["result"]);
            assert!(!refused_before_running(&world.view, &step), "{result}");
            let waits = open_waits(&world);
            assert_eq!(waits.len(), 1, "{result}: {waits:?}");
            assert_eq!(waits[0]["cause"], crate::wait::READ_BACK, "{result}");
            let (_, to, reason) = settle_attempt(&mut world, "job-d");
            assert_eq!(
                (to, reason.as_str()),
                (EffectState::Unknown, WORKER_REPORTED),
                "{result}"
            );
        }
        // A cancel the worker answered before the job started is still taken as nothing ran.
        let mut world = queued_deploy(true);
        let early = json!({"ok": false, "summary": "Job cancelled before execution.", "error": "cancelled"});
        let step = claim_and_complete(&mut world, early);
        assert!(refused_before_running(&world.view, &step));
        assert_ne!(open_waits(&world)[0]["cause"], crate::wait::READ_BACK);
    }

    // EFFECT-REFUSAL-01 (review): which worker answered is the one recorded on the attempt's effect at claim, not the
    // worker's registration when the answer is judged: a worker that re-registered in between (a Rust worker rolled
    // back to Python, or the other way) is judged as the worker that took the attempt.
    #[test]
    fn the_worker_that_took_the_attempt_is_recorded_at_claim_and_decides_the_refusal() {
        let no_command = json!({"status": "failed",
            "result": {"ok": false, "summary": "Deploy command 1 could not start.", "error": "command_failed",
                "data": {"commands": []}}});
        // Claimed by a Rust worker that then registers without the health-only check.
        let mut world = deploy_world(true);
        let events = claim_deploy(&mut world);
        world.apply(&events);
        let effect = effect_of_attempt(&world.view, "job-d", 1).unwrap();
        assert_eq!(effect.doc["worker_checks_health"], true);
        put_node(&mut world, NODE, false);
        patch_step(&mut world, no_command.clone());
        assert!(refused_before_running(&world.view, &world.view.step("job-d").unwrap()));

        // Claimed by a Python worker (its health read on a Rust node) that then registers the health-only check.
        let mut world = deploy_world(false);
        world.project_mut().insert("health_from".into(), json!("node:worker-2"));
        put_node(&mut world, "worker-2", true);
        let events = claim_deploy(&mut world);
        world.apply(&events);
        let effect = effect_of_attempt(&world.view, "job-d", 1).unwrap();
        assert_eq!(effect.doc["worker_checks_health"], false);
        put_node(&mut world, NODE, true);
        patch_step(&mut world, no_command);
        assert!(
            !refused_before_running(&world.view, &world.view.step("job-d").unwrap()),
            "a Python worker reports no command after its deploy commands ran too"
        );
    }

    // EFFECT-REFUSAL-01 (review): a Rust worker's merge stage also refuses with the category `configuration` after its
    // enrolled merge commands ran (a project without a GitHub repository whose merge receipt is missing or does not
    // match). Only the refusals it raises before acting settle the attempt; these are read back.
    #[test]
    fn a_rust_merge_refusal_after_its_commands_ran_is_read_back() {
        for summary in [
            "Trusted merge adapter did not provide a bounded merge receipt",
            "Merge receipt does not match exact verified source and destination",
        ] {
            let mut world = route_merge(true, refusal(summary));
            assert_eq!(open_waits(&world)[0]["cause"], crate::wait::READ_BACK, "{summary}");
            let (_, to, _) = settle_attempt(&mut world, "job-m");
            assert_eq!(to, EffectState::Unknown, "{summary}");
        }
        let before = "The verified source is not available on this worker";
        let mut world = route_merge(true, refusal(before));
        assert_ne!(open_waits(&world)[0]["cause"], crate::wait::READ_BACK);
        let (_, to, _) = settle_attempt(&mut world, "job-m");
        assert_eq!(to, EffectState::Failed);
        // A Python worker is believed only for the refusals both workers raise before acting.
        let world = route_merge(false, refusal(before));
        assert_eq!(open_waits(&world)[0]["cause"], crate::wait::READ_BACK);
    }
}
