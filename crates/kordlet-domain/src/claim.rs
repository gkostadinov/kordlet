//! The two-phase claim (`controller.py:685-886`).
//!
//! v1 scans the queue under its lock, asks the external router outside the lock, and grants in a second
//! transaction after re-validating. Here the first phase is one decision: when the route is a policy route (a
//! question, a plan or brainstorm round, a trusted command stage) or a cached one, the grant follows in the same
//! decision, on top of the scan's writes, exactly as v1's second transaction reads the first one's. When the
//! external router must choose, the decision stores the routing ticket on the step (`routing_pending`, as v1
//! does), asks through `Outbound::RouteChoice` and answers `Reply::ClaimPending`. `Cmd::RouteAnswered` records the
//! answer on the ticket, and the claim submitted again with the ticket takes v1's re-validation path. A ticket
//! older than 60 s is ignored; the 30 s route cache applies as in v1.
//!
//! The token is generated here, written to the journal only as its hash (`lease_token_sha256` and the
//! `LeaseOp::Put` row), and handed to the facade once, in `Reply::Claim`.
//!
//! `QuotaDispatch` (`crate::sched::quota`): a worker whose quota ledger does not admit the step is not one of its
//! candidates, so neither the claim nor the router hands the step to a binding without headroom, and the grant
//! reserves the new attempt's share of its account's windows in the same decision. Off, the ledger admits every worker
//! and reserves nothing: the claim is v1's.
//!
//! RETRY-DISPLAY-01: a candidate whose route for the step's harness is cautioned (it just failed a step at the agent's
//! sign-in or at the context-only safety check, `sched::route::route_outcome`) is passed over while another candidate
//! can take the step, and `route.selected` names it with the reason; alone, it still takes the step.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, LeaseOp, Outbound, Rejection};
use crate::entities::run::{BlockCause, Run, RunStatus, truthy};
use crate::entities::step::{PRIVATE_FIELDS, Step};
use crate::entities::worker::Worker;
use crate::lease::{
    Seams, Wired, Work, clip, dict, float, is_set, new_token, number, obj, object, py_round, redact_v1, seconds_since,
    seen, seen_op, status_of, text, token_hex16, token_sha256, v1_now, v1_time,
};
use crate::reply::Reply;
use crate::sched::eligible::Eligibility;
use crate::sched::quota::{Admission, Ledger, reserved_event};
use crate::sched::workspace::WorkspaceDecision;

/// How long a routing ticket stays valid (`controller.py:787`).
pub const TICKET_SECONDS: f64 = 60.0;
/// How long a chosen route is reused for the same candidates (`controller.py:780`).
pub const ROUTE_CACHE_SECONDS: f64 = 30.0;
/// The key of the claim reply that names the account a `QuotaDispatch` grant reserved the attempt on.
pub const ACCOUNT_KEY: &str = "account_id";
/// The key of the claim reply that tells the worker to stream the session's token deltas (`TokenDeltas`;
/// `kordlet_worker::execute::agent::TOKEN_DELTAS_KEY` holds the same literal).
pub const TOKEN_DELTAS_KEY: &str = "token_deltas";
/// The key of the claim reply that asks a test step for the repository structure at its tested head (`MemoryBriefs`,
/// the repo atlas; `kordlet_worker::execute::command_stage::ATLAS_KEY` holds the same literal, and the result carries
/// it as `data.atlas`).
pub const ATLAS_KEY: &str = "atlas";
/// The key of the claim reply that asks a worker over link v2 to attest its routes in its beats (`QuotaDispatch`,
/// P5-01; `kordlet_worker::run_loop::ATTEST_ROUTES_KEY` holds the same literal). A worker whose claim replies stop
/// carrying it stops attesting, and is then dispatched as v1 dispatches.
pub const ATTEST_ROUTES_KEY: &str = "attest_routes";
/// The key of the claim reply that turns the stall watchdog on for the job's sessions (`StallWatchdog`;
/// `kordlet_worker::execute::agent::STALL_WATCHDOG_KEY` holds the same literal).
pub const STALL_WATCHDOG_KEY: &str = "stall_watchdog";
/// The key of the claim reply that gives the attempt a warm worktree of the project's mirror (`WarmWorktrees`;
/// `kordlet_targets::worktree::checkout::JobSpec::warm_worktrees` reads it).
pub const WARM_WORKTREES_KEY: &str = "warm_worktrees";
/// The key of the claim reply that tells the worker to build its agent sessions' environments from an allowlist
/// (`EnvAllowlist`; `kordlet_worker::execute::agent::ENV_ALLOWLIST_KEY` holds the same literal).
pub const ENV_ALLOWLIST_KEY: &str = "env_allowlist";
/// The key of the claim reply that carries the steering cap of the job's sessions (`SteerLimit`, the configured cap of
/// [`crate::config::steer_limit`]; `kordlet_worker::execute::agent::STEER_LIMIT_KEY` holds the same literal).
pub const STEER_LIMIT_KEY: &str = "steer_limit";
/// The key of the claim reply that tells the worker an implementation that leaves its base unchanged is a failure, not
/// a completed change (`ChangeRequired`; `kordlet_worker::execute::agent::CHANGE_REQUIRED_KEY` holds the same literal).
pub const CHANGE_REQUIRED_KEY: &str = "change_required";
/// The key of the claim reply that carries the owner's run mode for the claiming worker's machine, `bypass` or
/// `system` (RUN-MODE-01, [`crate::command::system::MACHINE_RUN_MODES`]; `kordlet_worker::execute::modes::RUN_MODE_KEY`
/// holds the same literal). Only while the owner has set one: without it the worker keeps its configured default, and
/// the claim is v1's.
pub const RUN_MODE_KEY: &str = "machine_run_mode";
/// The key of the claim reply that carries the revision of the owner's run-mode override for the claiming worker
/// (RUN-MODE-REVIEW-01, [`crate::command::system::MACHINE_RUN_MODE_REVS`]; `kordlet_worker::execute::modes::RUN_MODE_REV_KEY`
/// holds the same literal): present once the owner has ever changed it, with or without [`RUN_MODE_KEY`], so a worker
/// keeps the newest override it has seen however its claims' replies are ordered.
pub const RUN_MODE_REV_KEY: &str = "machine_run_mode_rev";

/// The project configuration a claimed step carries to its worker (`controller.py:871`). IDEAS-01: also
/// `idea_branches`, the project's live idea branches, which a worker accepts as sources.
pub const PROJECT_CONFIG_KEYS: [&str; 17] = [
    "test_commands",
    "deploy_commands",
    "health_url",
    "auto_deploy",
    "authorization",
    "base_ref",
    "repo_url",
    "health_commit_field",
    "merge_commands",
    "auto_merge",
    "merge_enabled",
    "github_repo",
    "merge_policy",
    "auto_install_dependencies",
    "direct_push",
    "default_branch",
    "idea_branches",
];

/// v1 `interactive_job`: a context-only follow-up answer.
pub fn interactive_job(job: &Map<String, Value>) -> bool {
    text(job, "stage") == "answer" && job.get("evidence_only") == Some(&Value::Bool(true))
}

/// v1 `after_completion`: questions and environment deploys may run on a finished task.
pub fn after_completion(job: &Map<String, Value>) -> bool {
    text(job, "stage") == "answer" || is_set(job, "environment")
}

/// The step as the publication authority must judge it at a grant: held by the claiming worker. PUBLISHER-ANY-01:
/// a project that publishes from any available machine pins no publisher, so the authority checks the exact worker
/// about to publish; a pinned step is unchanged, as its pin must name that worker to get here.
fn claimant_view(job: &Map<String, Value>, worker_id: &str) -> Step {
    let mut held = job.clone();
    held.insert("worker_id".into(), Value::from(worker_id));
    crate::lease::typed(&held)
}

/// v1 `claim` (`controller.py:685-886`). Answers `Reply::Claim`, or `Reply::ClaimPending` with an
/// `Outbound::RouteChoice` while the external router chooses; the claim then comes back with the ticket.
pub fn claim(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    interactive: bool,
    ticket: Option<&str>,
) -> Result<Decision, Rejection> {
    claim_with(ctx, worker_id, interactive, ticket, &Wired)
}

/// Records the external router's answer for a routing ticket. An answer for an unknown or expired ticket changes
/// nothing; an answer that names no worker is v1's `router_unavailable` fallback (the first candidate by id).
pub fn route_answered(ctx: &mut Ctx<'_>, ticket: &str, answer: &Value) -> Result<Decision, Rejection> {
    let Some(step) = ticketed(ctx.view, ticket) else {
        return Ok(Decision::empty());
    };
    let mut job = dict(&step);
    let mut pending = object(&job, "routing_pending");
    if number(&pending, "until", 0.0) <= v1_time(ctx.now) {
        return Ok(Decision::empty());
    }
    let fixed = pending.get("fixed").and_then(Value::as_object).cloned();
    let route = match answer.as_object() {
        Some(route) if route.get("worker_id").is_some_and(Value::is_string) => route.clone(),
        _ if fixed.is_some() => fixed.unwrap_or_default(),
        _ => {
            let first = pending
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|c| c.first())
                .cloned();
            let Some(first) = first else {
                return Ok(Decision::empty());
            };
            fallback_route(first, harness_of(&job), "router_unavailable", "deterministic")
        }
    };
    pending.insert("answer".into(), Value::Object(route));
    job.insert("routing_pending".into(), Value::Object(pending));
    let mut work = Work::new(ctx);
    work.put::<Step>(step.id(), &job);
    Ok(Decision::events(work.events))
}

/// The queued step that holds this routing ticket.
fn ticketed(view: &dyn crate::view::View, ticket: &str) -> Option<Step> {
    view.queued_steps().into_iter().find(|s| {
        s.routing_pending
            .get()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            == Some(ticket)
    })
}

fn harness_of(job: &Map<String, Value>) -> Value {
    job.get("harness").cloned().unwrap_or(Value::Null)
}

fn fallback_route(worker: Value, harness: Value, reason: &str, source: &str) -> Map<String, Value> {
    obj([
        ("worker_id", worker),
        ("harness", harness),
        ("source", Value::from(source)),
        ("reason", Value::from(reason)),
        ("usage", Value::Object(Map::new())),
    ])
}

fn no_job(events: Vec<NewEvent>) -> Decision {
    let mut decision = Decision::events(events);
    decision.reply = Reply::Claim { job: None };
    decision
}

fn paused(work: &mut Work<'_, '_>) -> bool {
    work.setting("paused").is_some_and(|p| truthy(&p))
}

/// Whether every dependency of the step succeeded (a missing dependency has not).
fn dependencies_done(work: &mut Work<'_, '_>, job: &Map<String, Value>) -> bool {
    let deps: Vec<String> = job
        .get("depends_on")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| d.as_str().map(str::to_string))
        .collect();
    deps.iter()
        .all(|d| work.step(d).is_some_and(|s| status_of(&s) == "succeeded"))
}

/// v1 `_eligible` over every worker: the eligible workers that did not fail this step before, else all of them.
/// With `QuotaDispatch` on, only the workers whose quota ledger admits the step.
fn candidates(work: &mut Work<'_, '_>, step: &Step, seams: &dyn Seams) -> Vec<Worker> {
    work.with(|c| {
        let ledger = Ledger::new(c.view, c.config, c.flags);
        let mut preferred = Vec::new();
        let mut all = Vec::new();
        for worker in c.view.workers() {
            if let Eligibility::Eligible { preferred: p } = seams.eligible(c.view, step, &worker, c.config, c.now) {
                if ledger.admit(step, &worker, c.now) != Admission::Admit {
                    continue;
                }
                if p {
                    preferred.push(worker.clone());
                }
                all.push(worker);
            }
        }
        let found = if preferred.is_empty() { all } else { preferred };
        // `LeadSession`: a repair or integration waits a bounded time for the worker its lead session lives on.
        if c.flags.on(kordlet_types::Flag::LeadSession) {
            crate::workflow::lead::place(c.view, c.config, c.flags, step, found, c.now)
        } else {
            found
        }
    })
}

fn sorted_ids(workers: &[Worker]) -> Vec<Value> {
    let mut ids: Vec<String> = workers.iter().map(|w| w.id().to_string()).collect();
    ids.sort();
    ids.into_iter().map(Value::String).collect()
}

/// v1 `claim` with its seams passed in.
pub(crate) fn claim_with(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    interactive: bool,
    ticket: Option<&str>,
    seams: &dyn Seams,
) -> Result<Decision, Rejection> {
    if let Some(ticket) = ticket {
        return resume(ctx, worker_id, ticket, seams);
    }
    let recovered = crate::expiry::recover_with(ctx, seams);
    let mut work = Work::new(ctx);
    work.events = recovered;
    if paused(&mut work) {
        return Ok(no_job(work.events));
    }
    let caller = work
        .step_view_worker(worker_id)
        .ok_or_else(|| Rejection::BadRequest("Register worker first".to_string()))?;
    let events = work.events;
    let now = ctx.now;
    let mut decision = seen(ctx, worker_id, |ctx| {
        let mut work = Work::new(ctx);
        work.events = events;
        scan(&mut work, worker_id, &caller, interactive, seams)
    })?;
    decision.leases.insert(0, seen_op(worker_id, now));
    Ok(decision)
}

impl Work<'_, '_> {
    fn step_view_worker(&mut self, id: &str) -> Option<Worker> {
        self.with(|c| c.view.worker(id))
    }
}

/// The first phase: the queue scan in insertion order, up to the routing decision.
fn scan(
    work: &mut Work<'_, '_>,
    worker_id: &str,
    caller: &Worker,
    interactive: bool,
    seams: &dyn Seams,
) -> Result<Decision, Rejection> {
    let now = v1_time(work.ctx.now);
    let caller_lane = caller.interactive_lane.get() == Some(&true);
    let mut ids: Vec<String> = work.with(|c| c.view.queued_steps().iter().map(|s| s.id().to_string()).collect());
    // `Slots`: the lane scheduler's pass decides the order and the candidates; the scan goes in its lane order and a
    // step's candidates are the workers the pass admits for it ([`crate::sched::lanes::admits`]). Off, the scan is v1's.
    let slots = work.ctx.flags.on(kordlet_types::Flag::Slots);
    let (assignments, queue_order) = if slots {
        let (assigned, order, queue) = work.with(|c| {
            use crate::sched::lanes::{Policy, lane_of, ready_at, schedule};
            let (assigned, _) = schedule(c.view, c.now, c.config, c.flags, &Policy::default());
            // Ties keep the queue's own order (v1's scan order), never the random step id: a test and a review
            // queued at the same moment are offered in the order v1 offers them.
            let mut order: Vec<(crate::sched::lanes::Lane, i64, usize, String)> = c
                .view
                .queued_steps()
                .iter()
                .enumerate()
                .map(|(position, s)| {
                    let doc = s.to_v1();
                    (lane_of(&doc), ready_at(&doc), position, s.id().to_string())
                })
                .collect();
            order.sort();
            // The queue's order, once for every candidate question of this claim ([`crate::sched::lanes::admits_in`]).
            let queue = crate::sched::lanes::QueueOrder::of(c.view);
            (
                assigned,
                order.into_iter().map(|(_, _, _, id)| id).collect::<Vec<_>>(),
                queue,
            )
        });
        ids = order;
        (assigned, queue)
    } else {
        (Vec::new(), crate::sched::lanes::QueueOrder::default())
    };
    let mut prepared = None;
    for id in ids {
        let Some(step) = work.step(&id) else {
            continue;
        };
        let job = dict(&step);
        if status_of(&step) != "queued" {
            continue;
        }
        // Workers with an interactive lane take questions only through that lane.
        if interactive != (interactive_job(&job) && caller_lane) {
            continue;
        }
        let Some(run) = work.run(step.run_id()) else {
            continue;
        };
        if run.is_terminal() && !after_completion(&job) {
            continue;
        }
        // `LandingTrain`: a merge step waits until its card's entry may enter the target's critical section.
        if work.with(|c| crate::command::landing::holds(c.view, c.flags, &step)) {
            continue;
        }
        // IDEAS-01: a landing in an idea branch waits while another landing of the idea is with a worker.
        if work.with(|c| crate::idea_finish::landing_held(c.view, &step)) {
            continue;
        }
        if number(&job, "recovery_not_before", 0.0).max(number(&job, "publication_not_before", 0.0)) > now {
            continue;
        }
        if is_set(&job, "publication_pending") {
            let authority = work.with(|c| seams.publication_authority(c.view, c.config, &run, &step, false, c.now));
            match authority {
                Ok(_) => {}
                Err(Rejection::Forbidden(text)) => return Err(Rejection::Forbidden(text)),
                Err(_) => {
                    let summary = "Publication enrollment or exact verification changed; reconcile the existing PR before continuing";
                    work.part(|c| seams.publication_stop(c, &run, &step, summary));
                    continue;
                }
            }
        }
        if !dependencies_done(work, &job) {
            continue;
        }
        // A context-only answer and a model call open no checkout.
        if !is_set(&job, "evidence_only") && step.stage() != kordlet_types::model_call::STAGE {
            let decision = work.with(|c| seams.workspace(c.view, c.config, &step));
            if let WorkspaceDecision::Refused(message) = decision {
                block_dispatch(work, &run, &step, &message, seams);
                continue;
            }
        }
        work.part(|c| seams.fallback_harness(c, &run, &step));
        let Some(step) = work.step(&id) else {
            continue;
        };
        work.part(|c| seams.take_free_harness(c, &run, &step, caller));
        let Some(step) = work.step(&id) else {
            continue;
        };
        let mut found = candidates(work, &step, seams);
        // `Slots`: the candidates are the workers the pass admits for the step (a free slot of its class after the
        // steps placed ahead of it, an open governor, a free worktree), so the route never names a worker whose slots
        // or governor keep the step out; the router still chooses among them.
        if slots {
            found = work.with(|c| {
                found
                    .into_iter()
                    .filter(|w| {
                        crate::sched::lanes::admits_in(c.view, &assignments, &queue_order, &step, w)
                            == crate::sched::lanes::Verdict::Take
                    })
                    .collect()
            });
        }
        // RETRY-DISPLAY-01: a route that just failed its sign-in or the context-only safety check is passed over while
        // another candidate can take the step; when it is the only one left, it still takes it.
        let found = work.with(|c| crate::sched::route::prefer_uncautioned(c.view, &step, found, c.now));
        if !found.iter().any(|w| w.id() == worker_id) {
            continue;
        }
        let key = sorted_ids(&found);
        let mut job = dict(&step);
        let cached = object(&job, "routing");
        let fresh_cache = cached.get("candidates") == Some(&Value::Array(key.clone()))
            && now - number(&cached, "at", 0.0) < ROUTE_CACHE_SECONDS;
        let route = cached
            .get("route")
            .and_then(Value::as_object)
            .filter(|_| fresh_cache)
            .cloned();
        let mut ticket = None;
        if route.is_none() {
            let pending = object(&job, "routing_pending");
            if number(&pending, "until", 0.0) > now {
                continue;
            }
            let id_hex = work.with(|c| token_hex16(&mut *c.entropy));
            job.insert(
                "routing_pending".into(),
                Value::Object(obj([
                    ("id", Value::from(id_hex.as_str())),
                    ("until", float(now + TICKET_SECONDS)),
                ])),
            );
            work.put::<Step>(&id, &job);
            ticket = Some(id_hex);
        }
        prepared = Some((id, found, route, ticket));
        break;
    }
    let Some((id, found, route, ticket)) = prepared else {
        return Ok(no_job(std::mem::take(&mut work.events)));
    };
    let Some(proposed) = work.step(&id) else {
        return Ok(no_job(std::mem::take(&mut work.events)));
    };
    let job = dict(&proposed);
    let ids = sorted_ids(&found);
    let first = ids.first().cloned().unwrap_or(Value::Null);
    let route = match route {
        Some(route) => route,
        None if interactive_job(&job) => {
            // Instant policy routing: prefer a free question lane, then the least busy machine.
            let running = work.with(|c| c.view.running_steps());
            let load = |w: &Worker| {
                running
                    .iter()
                    .filter(|s| s.worker_id.as_deref() == Some(w.id()))
                    .count()
            };
            let pick = found
                .iter()
                .min_by_key(|w| (w.interactive_lane.get() != Some(&true), load(w), w.id().to_string()))
                .map_or(Value::Null, |w| Value::from(w.id()));
            fallback_route(pick, harness_of(&job), "instant_answer_dispatch", "policy")
        }
        None if ["plan", "brainstorm"].contains(&proposed.stage()) => {
            let preferred = job.get("brainstorm_preferred_worker").cloned().unwrap_or(Value::Null);
            let pick = if found.iter().any(|w| Some(w.id()) == preferred.as_str()) {
                preferred
            } else {
                first
            };
            let mine = pick.as_str() == Some(worker_id);
            let route = fallback_route(pick, harness_of(&job), "instant_brain_dispatch", "policy");
            // The machine is the policy's; the router still chooses the plan's model and effort, asked by the
            // policy's machine itself, so another machine's claim never holds the ticket while it waits.
            let auto = auto_questions(work, &job, &found, seams);
            match (auto, &ticket) {
                (Some(_), Some(_)) if !mine => {
                    let mut job = job;
                    job.remove("routing_pending");
                    work.put::<Step>(&id, &job);
                    return Ok(no_job(std::mem::take(&mut work.events)));
                }
                (Some(auto), Some(ticket)) => {
                    let fixed = Value::Object(route);
                    return Ok(ask_router(
                        work,
                        id,
                        job,
                        &found,
                        ids,
                        ticket.clone(),
                        Some(auto),
                        Some(fixed),
                    ));
                }
                _ => route,
            }
        }
        None if job.get("harness").is_some_and(truthy) => {
            let Some(ticket) = ticket else {
                return Ok(no_job(std::mem::take(&mut work.events)));
            };
            let auto = auto_questions(work, &job, &found, seams);
            return Ok(ask_router(work, id, job, &found, ids, ticket, auto, None));
        }
        None => fallback_route(first, Value::Null, "trusted_command_stage", "policy"),
    };
    grant(work, worker_id, &id, &route, ticket.as_deref(), seams)
}

/// Asks the external router outside the writer: the route among `found` unless `fixed` decided it, and the model and
/// effort questions in `auto`. The answer comes back on `ticket`; the claim waits for it.
#[allow(clippy::too_many_arguments)]
fn ask_router(
    work: &mut Work<'_, '_>,
    id: String,
    mut job: Map<String, Value>,
    found: &[Worker],
    ids: Vec<Value>,
    ticket: String,
    auto: Option<Value>,
    fixed: Option<Value>,
) -> Decision {
    let mut pending = object(&job, "routing_pending");
    pending.insert("candidates".into(), Value::Array(ids));
    if let Some(fixed) = &fixed {
        // An answer that names no worker falls back to the policy's route, not to the first candidate.
        pending.insert("fixed".into(), fixed.clone());
    }
    job.insert("routing_pending".into(), Value::Object(pending));
    work.put::<Step>(&id, &job);
    let mut public = job.clone();
    for key in PRIVATE_FIELDS {
        public.remove(key);
    }
    let mut request = obj([
        ("job", Value::Object(public)),
        (
            "candidates",
            Value::Array(found.iter().map(|w| Value::Object(dict(w))).collect()),
        ),
    ]);
    if let Some(auto) = auto {
        request.insert("auto".into(), auto);
    }
    if let Some(fixed) = fixed {
        request.insert("fixed".into(), fixed);
    }
    let mut decision = Decision::events(std::mem::take(&mut work.events));
    decision.outbox.push(Outbound::RouteChoice {
        ticket: ticket.clone(),
        step_id: id,
        request: Value::Object(request),
    });
    decision.reply = Reply::ClaimPending { ticket };
    decision
}

/// The model and effort questions for a step (`sched::route::auto_questions`): asked when the router chooses
/// profiles, for a plan, implementation or review step with an agent, over the owner's effective profile on each of
/// `found`. `None` otherwise.
fn auto_questions(
    work: &mut Work<'_, '_>,
    job: &Map<String, Value>,
    found: &[Worker],
    seams: &dyn Seams,
) -> Option<Value> {
    let harness = job.get("harness").filter(|h| truthy(h)).and_then(Value::as_str)?;
    let stage = text(job, "stage");
    if interactive_job(job) || !work.with(|c| crate::sched::route::chooses_profile(c.config)) {
        return None;
    }
    let ceilings: Vec<Value> = found
        .iter()
        .filter_map(|w| {
            work.with(|c| seams.effective_profile(c.view, c.config, w.id(), harness))
                .ok()
        })
        .collect();
    crate::sched::route::auto_questions(stage, harness, &ceilings)
}

/// A claim submitted again with its routing ticket.
fn resume(ctx: &mut Ctx<'_>, worker_id: &str, ticket: &str, seams: &dyn Seams) -> Result<Decision, Rejection> {
    let Some(step) = ticketed(ctx.view, ticket) else {
        return Ok(no_job(Vec::new()));
    };
    let pending = object(&dict(&step), "routing_pending");
    if number(&pending, "until", 0.0) <= v1_time(ctx.now) {
        return Ok(no_job(Vec::new()));
    }
    let Some(route) = pending.get("answer").and_then(Value::as_object).cloned() else {
        return Ok(Decision::reply(Reply::ClaimPending {
            ticket: ticket.to_string(),
        }));
    };
    let mut work = Work::new(ctx);
    grant(&mut work, worker_id, step.id(), &route, Some(ticket), seams)
}

/// The second phase: re-validate and grant (`controller.py:816-886`).
fn grant(
    work: &mut Work<'_, '_>,
    worker_id: &str,
    id: &str,
    route: &Map<String, Value>,
    ticket: Option<&str>,
    seams: &dyn Seams,
) -> Result<Decision, Rejection> {
    let now = work.ctx.now;
    let now_f = v1_time(now);
    let Some(step) = work.step(id) else {
        return Ok(no_job(std::mem::take(&mut work.events)));
    };
    let Some(run) = work.run(step.run_id()) else {
        return Ok(no_job(std::mem::take(&mut work.events)));
    };
    let mut job = dict(&step);
    if status_of(&step) != "queued" || paused(work) || (run.is_terminal() && !after_completion(&job)) {
        return Ok(no_job(std::mem::take(&mut work.events)));
    }
    if work.with(|c| crate::command::landing::holds(c.view, c.flags, &step)) {
        return Ok(no_job(std::mem::take(&mut work.events)));
    }
    if work.with(|c| crate::idea_finish::landing_held(c.view, &step)) {
        return Ok(no_job(std::mem::take(&mut work.events)));
    }
    let pending_id = object(&job, "routing_pending").get("id").cloned();
    if let Some(ticket) = ticket
        && pending_id.as_ref().and_then(Value::as_str) != Some(ticket)
    {
        return Ok(no_job(std::mem::take(&mut work.events)));
    }
    let snapshot = work.with(|c| c.view.steps_of_run(run.id()));
    if !dependencies_done(work, &job) {
        return Ok(no_job(std::mem::take(&mut work.events)));
    }
    let fresh = candidates(work, &step, seams);
    let chosen = route.get("worker_id").and_then(Value::as_str);
    let valid = fresh.iter().find(|w| Some(w.id()) == chosen).cloned();
    job.remove("routing_pending");
    let harness_differs = job.get("harness").is_some_and(truthy) && route.get("harness") != job.get("harness");
    let Some(valid) = valid.filter(|_| !harness_differs) else {
        job.remove("routing");
        work.put::<Step>(id, &job);
        return Ok(no_job(std::mem::take(&mut work.events)));
    };
    if ticket.is_some() {
        // RETRY-DISPLAY-01: the record names the cautioned routes the claim passed over, and why.
        let passed = work.with(|c| crate::sched::route::passed_over(c.view, &step, &fresh, valid.id(), c.now));
        let mut route = route.clone();
        if !passed.is_empty() {
            route.insert("passed_over".into(), Value::Array(passed));
        }
        // The cache key is the candidate list after the same caution filter the scan applies, so a held caution
        // does not make every claim route afresh.
        let considered = work.with(|c| crate::sched::route::prefer_uncautioned(c.view, &step, fresh.clone(), c.now));
        job.insert(
            "routing".into(),
            Value::Object(obj([
                ("candidates", Value::Array(sorted_ids(&considered))),
                ("at", float(now_f)),
                ("route", Value::Object(route.clone())),
            ])),
        );
        let mut selected = obj([("job_id", Value::from(id))]);
        selected.extend(route);
        if let Value::Object(selected) = redact_v1(&Value::Object(selected)) {
            work.event("route.selected", selected, Some(run.id()));
        }
    }
    if chosen != Some(worker_id) {
        work.put::<Step>(id, &job);
        return Ok(no_job(std::mem::take(&mut work.events)));
    }
    // `QuotaDispatch`: the account the attempt runs on (none when no account covers it, or with the flag off). The
    // candidates were admitted, so a refusal here is the ledger changing under the router.
    let Ok(account) = work.with(|c| Ledger::new(c.view, c.config, c.flags).account_for(&step, &valid, c.now)) else {
        job.remove("routing");
        work.put::<Step>(id, &job);
        return Ok(no_job(std::mem::take(&mut work.events)));
    };
    if is_set(&job, "publication_pending") {
        let deadline = if is_set(&job, "publication_verification_only") {
            number(&job, "operator_verification_until", 0.0)
        } else {
            let polling = work.with(|c| crate::publication::state::polling(c.view, &step));
            polling
                .as_ref()
                .and_then(Value::as_object)
                .map_or(0.0, |p| number(p, "deadline", 0.0))
        };
        if now_f >= deadline || step.attempt() >= 100 {
            let summary = "The bounded publication verification window expired; no further publication was dispatched";
            return Ok(stop(work, &run, id, &job, summary, seams));
        }
        let typed = claimant_view(&job, worker_id);
        let authority = work.with(|c| seams.publication_authority(c.view, c.config, &run, &typed, false, c.now));
        match authority {
            Ok(_) => {}
            Err(Rejection::Forbidden(text)) => return Err(Rejection::Forbidden(text)),
            Err(_) => {
                let summary =
                    "Publication enrollment or exact verification changed; reconcile the existing PR before continuing";
                return Ok(stop(work, &run, id, &job, summary, seams));
            }
        }
    }
    let evidence = is_set(&job, "evidence_only");
    // A model call (`crate::model_call`) is no project's work: like a context-only answer it gets no checkout, no
    // project settings and no recorded context.
    let bare = evidence || step.stage() == kordlet_types::model_call::STAGE;
    let workspace = if bare {
        Value::Object(Map::new())
    } else {
        let typed: Step = crate::lease::typed(&job);
        match work.with(|c| seams.workspace(c.view, c.config, &typed)) {
            WorkspaceDecision::Ready(workspace) => workspace,
            WorkspaceDecision::Refused(message) => {
                // Enrollment may change while the router runs outside the writer.
                work.put::<Step>(id, &job);
                let fresh_step = work.step(id).unwrap_or(typed);
                block_dispatch(work, &run, &fresh_step, &message, seams);
                return Ok(no_job(std::mem::take(&mut work.events)));
            }
        }
    };
    let project_settings = if bare {
        Map::new()
    } else {
        dict(&work.with(|c| crate::config::effective_project(c.view, c.config, run.project()))?)
    };
    let policy = text(&project_settings, "merge_policy").to_string();
    if step.stage() == "merge" && ["pull_request", "protected_pr"].contains(&policy.as_str()) {
        let typed = claimant_view(&job, worker_id);
        let authority = work.with(|c| seams.publication_authority(c.view, c.config, &run, &typed, true, c.now));
        let authority = match authority {
            Ok(authority) => authority,
            Err(Rejection::Forbidden(text)) => return Err(Rejection::Forbidden(text)),
            Err(_) => {
                let summary = "The publication lease could not verify current enrollment and exact Test/Review proof";
                return Ok(stop(work, &run, id, &job, summary, seams));
            }
        };
        let run_doc = dict(&run);
        let mut context = authority.as_object().cloned().unwrap_or_default();
        context.insert(
            "merge_commands".into(),
            project_settings.get("merge_commands").cloned().unwrap_or(Value::Null),
        );
        context.insert("merge_policy".into(), Value::from(policy.as_str()));
        context.insert(
            "tested_job_id".into(),
            run_doc.get("tested_job_id").cloned().unwrap_or(Value::Null),
        );
        context.insert(
            "review_job_id".into(),
            run_doc.get("review_job_id").cloned().unwrap_or(Value::Null),
        );
        job.insert("publication_lease_context".into(), Value::Object(context));
    }
    let token = work.with(|c| new_token(&mut *c.entropy));
    let lease_until = now.0 + work.ctx.config.lease_seconds * 1_000_000;
    let attempt = step.attempt() + 1;
    if let Some(account) = &account {
        // The new attempt's share of every window of its account, held until it ends and is trued up.
        let mut granted = job.clone();
        granted.insert("attempt".into(), Value::from(attempt));
        let granted: Step = crate::lease::typed(&granted);
        let reserved = work.with(|c| Ledger::new(c.view, c.config, c.flags).reserve(&granted, account));
        work.events.extend(reserved.into_iter().map(reserved_event));
    }
    // IDEAS-01: a landing names the idea branch head recorded now, not when it was queued: another card of the idea
    // may have landed since.
    if let Some(head) = work.with(|c| crate::idea_finish::claim_head(c.view, &run.to_v1(), &Value::Object(job.clone())))
    {
        job.insert(crate::idea_finish::IDEA_HEAD_KEY.into(), head);
    }
    // IDEAS-FIX-05: an earlier controller put the head an idea's finish push could replace on the job (`idea_lease`);
    // a step it queued is handed out without it, so no worker can replace the idea branch.
    job.remove("idea_lease");
    let machine = valid.machine.as_deref().unwrap_or_default().to_string();
    job.insert("status".into(), Value::from("running"));
    job.insert("worker_id".into(), Value::from(worker_id));
    job.insert("machine".into(), Value::from(machine.as_str()));
    job.insert("lease_token".into(), Value::Null);
    job.insert(
        "lease_token_sha256".into(),
        Value::from(hex::encode(token_sha256(&token))),
    );
    job.insert("lease_until".into(), float(lease_until as f64 / 1e6));
    job.insert("attempt".into(), Value::from(attempt));
    job.insert("started_at".into(), Value::from(v1_now(now)));
    // `QuotaDispatch`: a quota wait ends with the grant, so a later release never touches the attempt's own backoff.
    job.remove("quota_wait");
    // `PartitionGrace`: a workspace-confined phase carries its grace; a phase with an effect never does.
    if work.ctx.flags.on(kordlet_types::Flag::PartitionGrace)
        && crate::lease::confined(job.get("stage").and_then(Value::as_str).unwrap_or(""))
        && !is_set(&job, "publication_pending")
    {
        job.insert(
            "partition_grace_s".into(),
            Value::from(crate::expiry::PARTITION_GRACE_S),
        );
    } else {
        job.remove("partition_grace_s");
    }
    // `Slots`: on a worker that measures its sleep, a workspace-confined phase carries how long it may stay suspended
    // while the machine sleeps; a phase with an effect never does.
    let limit = crate::lease::suspend_limit_s(job.get("stage").and_then(Value::as_str).unwrap_or(""));
    let measures_sleep = work.with(|c| {
        c.view
            .volatile(crate::command::link::LINK, worker_id, crate::command::link::MACHINE)
            .is_some_and(|m| m.get("sleep_watch") == Some(&Value::Bool(true)))
    });
    if work.ctx.flags.on(kordlet_types::Flag::Slots)
        && limit > 0
        && measures_sleep
        && !is_set(&job, "publication_pending")
    {
        job.insert(crate::lease::SUSPEND_LIMIT_FIELD.into(), Value::from(limit));
    } else {
        job.remove(crate::lease::SUSPEND_LIMIT_FIELD);
    }
    let mut run_doc = dict(&run);
    if is_set(&job, "publication_pending") {
        if is_set(&job, "publication_verification_only") {
            let mut limits = object(&job, "limits");
            let configured = number(&limits, "timeout_s", 300.0) as i64;
            let left = (number(&job, "operator_verification_until", 0.0) - now_f) as i64;
            limits.insert("timeout_s".into(), Value::from(configured.min(300).min(left).max(1)));
            job.insert("limits".into(), Value::Object(limits));
        }
        let mut wait = object(&run_doc, "publication_wait");
        wait.insert("status".into(), Value::from("running"));
        wait.insert("summary".into(), Value::from("Checking the existing GitHub PR"));
        wait.insert("job_id".into(), Value::from(id));
        wait.insert("updated_at".into(), Value::from(v1_now(now)));
        run_doc.insert("publication_wait".into(), Value::Object(wait));
        run_doc.insert("summary".into(), Value::from("Checking the existing GitHub PR"));
        work.put::<Run>(run.id(), &run_doc);
    }
    if !bare {
        job.insert("dispatch_workspace".into(), workspace.clone());
    }
    let mut recovery = object(&run_doc, "recovery");
    if is_set(&job, "recovery_failure_id")
        && ["queued", "waiting"].contains(&text(&recovery, "status"))
        && recovery.get("job_id").and_then(Value::as_str) == Some(id)
    {
        recovery.insert("status".into(), Value::from("running"));
        recovery.insert(
            "summary".into(),
            Value::from(format!("Automatic recovery is running {}", step.stage())),
        );
        recovery.insert("job_id".into(), Value::from(id));
        recovery.insert("stage".into(), Value::from(step.stage()));
        recovery.insert("updated_at".into(), Value::from(v1_now(now)));
        run_doc.insert("recovery".into(), Value::Object(recovery));
        work.put::<Run>(run.id(), &run_doc);
    }
    if let Some(harness) = job.get("harness").filter(|h| truthy(h)).and_then(Value::as_str) {
        let harness = harness.to_string();
        let mut profile = work.with(|c| seams.effective_profile(c.view, c.config, worker_id, &harness))?;
        // The router's model and effort for this attempt, where they are at or below the owner's on this machine.
        match crate::sched::route::with_auto_choice(&mut profile, route.get("auto"), &harness) {
            Some(applied) => job.insert("auto_profile".into(), applied),
            None => job.remove("auto_profile"),
        };
        job.insert("harness_profile".into(), profile);
    }
    // The kit the attempt runs on (P7-01, P7-07): the card's kit as of its start (a workspace answer's: the project's
    // as of the step's creation), the one its prompt was rendered from, recorded on the step for the worker's session
    // record and the eval's attribution. The builtin kit alone records nothing, so the claim stays v1's.
    let kit = job
        .get("harness")
        .filter(|h| truthy(h))
        .and_then(Value::as_str)
        .and_then(|harness| work.with(|c| crate::prompts::step_kit(c.view, c.prompts, &run_doc, &job, harness)));
    match kit {
        Some(kit) => {
            job.insert("kit_hash".into(), Value::from(kit.hash));
            job.insert("kit_layers".into(), Value::from(kit.layers));
        }
        None => {
            job.remove("kit_hash");
            job.remove("kit_layers");
        }
    }
    work.put::<Step>(id, &job);
    let mut metrics = object(&run_doc, "metrics");
    if step.stage() != "answer" && !metrics.contains_key("dispatch_latency_ms") {
        let created = text(&run_doc, "created_at").to_string();
        let elapsed = seconds_since(now, &created)
            .ok_or_else(|| Rejection::BadRequest(format!("Invalid isoformat string: '{created}'")))?;
        metrics.insert("dispatch_latency_ms".into(), Value::from(py_round(elapsed * 1000.0)));
        run_doc.insert("metrics".into(), Value::Object(metrics));
        work.put::<Run>(run.id(), &run_doc);
    }
    work.event(
        "job.started",
        obj([
            ("job_id", Value::from(id)),
            ("worker_id", Value::from(worker_id)),
            ("machine", Value::from(machine.as_str())),
            ("stage", Value::from(step.stage())),
            ("attempt", Value::from(attempt)),
        ]),
        Some(run.id()),
    );
    // `EffectReconcile`: a merge or deploy attempt's effect is written down with its lease, before the worker acts.
    if work.ctx.flags.on(kordlet_types::Flag::EffectReconcile) && matches!(step.stage(), "merge" | "deploy") {
        let head = workspace
            .get("expected_commit")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let head = head.to_string();
        let leased = job.clone();
        work.part(|c| crate::command::effect::record_claim(c, &run, &leased, attempt, &head, worker_id));
    }
    let mut claimed = job;
    claimed.remove("lease_token_sha256");
    claimed.insert("lease_token".into(), Value::from(token.as_str()));
    claimed.insert("workspace".into(), workspace);
    // `QuotaDispatch`: the account the attempt was granted and reserved on, for the worker's session record. Only in
    // the reply (the reservation is journaled on the account); with the flag off there is none and the claim is v1's.
    if let Some(account) = account {
        claimed.insert(ACCOUNT_KEY.into(), Value::from(account));
    }
    // `TokenDeltas`: the worker streams the session's message text to the live view as it is written (ephemeral, over
    // link v2, never journaled). Only in the reply; with the flag off there is none and the claim is v1's.
    claimed.remove(TOKEN_DELTAS_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::TokenDeltas) {
        claimed.insert(TOKEN_DELTAS_KEY.into(), Value::Bool(true));
    }
    // `QuotaDispatch` (P5-01): the worker attests its routes in its beats. Only in the reply; off, the claim is v1's.
    claimed.remove(ATTEST_ROUTES_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::QuotaDispatch) {
        claimed.insert(ATTEST_ROUTES_KEY.into(), Value::Bool(true));
    }
    // `MemoryBriefs` (P6-04): a test step reports the repository structure at its tested head for the repo atlas. Only
    // in the reply; with the flag off there is none and the claim is v1's.
    claimed.remove(ATLAS_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::MemoryBriefs) && step.stage() == "test" {
        claimed.insert(ATLAS_KEY.into(), Value::Bool(true));
    }
    // `StallWatchdog`: the worker probes, interrupts and at last kills a session that gives no sign of life, with the
    // default thresholds (`kordlet_worker::stall::Thresholds`). Only in the reply; off, the claim is v1's.
    claimed.remove(STALL_WATCHDOG_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::StallWatchdog) {
        claimed.insert(STALL_WATCHDOG_KEY.into(), Value::Bool(true));
    }
    // `WarmWorktrees`: the worker takes the attempt's worktree from the project's warm pool. Only in the reply; off,
    // the claim and the checkout are v1's.
    claimed.remove(WARM_WORKTREES_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::WarmWorktrees) {
        claimed.insert(WARM_WORKTREES_KEY.into(), Value::Bool(true));
    }
    // `EnvAllowlist`: the worker builds a new enrollment's agent environment from the base set and the names the
    // enrollment declares, instead of the stripped inherited one. Only in the reply; off, the claim is v1's.
    claimed.remove(ENV_ALLOWLIST_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::EnvAllowlist) {
        claimed.insert(ENV_ALLOWLIST_KEY.into(), Value::Bool(true));
    }
    // `SteerLimit`: the steering cap the worker's sessions take, the same cap the steer command checks. Only in the
    // reply; off, there is none and the worker keeps v1's 10.
    claimed.remove(STEER_LIMIT_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::SteerLimit) {
        let limit = work.with(|c| crate::config::steer_limit(c.flags, c.config));
        claimed.insert(STEER_LIMIT_KEY.into(), Value::from(limit));
    }
    // `ChangeRequired`: an implement step whose head is still its base is a failure the worker reports, so an unchanged
    // base is never tested and reviewed as a completed change. Only in the reply; off, the claim is v1's.
    claimed.remove(CHANGE_REQUIRED_KEY);
    // IDEAS-01: an idea's finish run brings its branch up to date and may rightly change nothing.
    if work.ctx.flags.on(kordlet_types::Flag::ChangeRequired)
        && step.stage() == "implement"
        && !work.with(|c| crate::idea_finish::is_finish_run(c.view, &run.to_v1()))
    {
        claimed.insert(CHANGE_REQUIRED_KEY.into(), Value::Bool(true));
    }
    // `LeadSession`: a repair or integration is a turn of the run's lead session: where to resume it (for the worker
    // it lives on), the handoff brief and the merged findings. Only in the reply; off, the claim is v1's.
    claimed.remove(crate::workflow::lead::LEAD_SESSION_KEY);
    if work.ctx.flags.on(kordlet_types::Flag::LeadSession)
        && let Some(turn) = work.with(|c| crate::workflow::lead::claim_turn(c.view, &run, &step, worker_id))
    {
        claimed.insert(crate::workflow::lead::LEAD_SESSION_KEY.into(), turn);
    }
    // RUN-MODE-01: the owner's run mode for this machine, which the worker applies from this job's sessions on. Only in
    // the reply, and only while the owner has set one; otherwise the claim is v1's.
    claimed.remove(RUN_MODE_KEY);
    claimed.remove(RUN_MODE_REV_KEY);
    if let Some(mode) = work.with(|c| crate::command::system::owner_run_mode(c.view, worker_id)) {
        claimed.insert(RUN_MODE_KEY.into(), Value::from(mode));
    }
    if let Some(rev) = work.with(|c| crate::command::system::owner_run_mode_rev(c.view, worker_id)) {
        claimed.insert(RUN_MODE_REV_KEY.into(), Value::from(rev));
    }
    let projects = work.with(|c| crate::config::effective_projects(c.view, c.config));
    let live = projects
        .get(run.project())
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut project_config: Map<String, Value> = live
        .iter()
        .filter(|(k, _)| PROJECT_CONFIG_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if is_set(&live, "managed") {
        project_config
            .entry("auto_install_dependencies")
            .or_insert(Value::Bool(true));
    }
    if let Some(environment) = claimed.get("environment").filter(|e| truthy(e)).cloned() {
        let project = work.with(|c| crate::config::effective_project(c.view, c.config, run.project()))?;
        let name = environment.as_str().unwrap_or_default();
        let values = seams.environment_settings(&crate::entities::run::V1Entity::to_v1(&project), name)?;
        for key in ["deploy_commands", "health_url", "health_commit_field", "auto_deploy"] {
            project_config.insert(key.into(), values.get(key).cloned().unwrap_or(Value::Null));
        }
        project_config.insert("environment".into(), environment);
    }
    // `RoutedPermissionPrompts`: an implement session gets the project's permission policy; without the flag, or for
    // any other phase, the job carries none (whatever the stored step held) and every permission prompt is declined,
    // as v1 does.
    claimed.remove("permission_envelope");
    if work.ctx.flags.on(kordlet_types::Flag::RoutedPermissionPrompts) && !evidence && step.stage() == "implement" {
        let mut envelope = permission_envelope(&live);
        let decisions: Vec<Vec<String>> = envelope["decisions"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|d| {
                        d.as_array()
                            .map(|w| w.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    })
                    .collect()
            })
            .unwrap_or_default();
        // The commands the owner approved for this run, exactly as approved, while their approval is usable.
        let granted = work
            .with(|c| crate::command::approval::granted_commands(c.view, run.project(), run.id(), &decisions, c.now));
        envelope["granted"] = Value::from(granted);
        claimed.insert("permission_envelope".into(), envelope);
    }
    if bare {
        claimed.insert("project_config".into(), Value::Object(Map::new()));
        claimed.insert("context".into(), Value::Array(Vec::new()));
    } else {
        claimed.insert("project_config".into(), Value::Object(project_config));
        let context = work.with(|c| seams.recorded_context(c.view, &snapshot));
        claimed.insert("context".into(), context);
    }
    let mut decision = Decision::events(std::mem::take(&mut work.events));
    decision.leases.push(LeaseOp::Put(kordlet_types::LeaseState {
        step: id.to_string(),
        attempt,
        token_hash: token_sha256(&token).to_vec(),
        lease_until_us: u64::try_from(lease_until).unwrap_or(0),
        last_beat_us: u64::try_from(now.0).unwrap_or(0),
    }));
    decision.reply = Reply::Claim {
        job: Some(Value::Object(claimed)),
    };
    Ok(decision)
}

/// The permission policy of a project for its implement sessions (`ARCHITECTURE.md` 4.11): the project's
/// `permissions` setting (`commands` allowed, `decisions` needing the owner, egress `hosts`, extra absolute `roots`)
/// when it has one; otherwise its literal test commands are allowed, `git push` needs a decision, and no host is
/// reachable. The worker adds the session's own directory as the first root.
pub fn permission_envelope(project: &Map<String, Value>) -> Value {
    let words = |v: &Value| -> Option<Vec<Value>> {
        let w = v.as_array()?;
        (!w.is_empty()
            && w.iter().all(|x| {
                x.as_str()
                    .is_some_and(|x| !x.is_empty() && !x.contains("${") && !x.starts_with('@'))
            }))
        .then(|| w.clone())
    };
    let lists = |v: Option<&Value>| -> Vec<Value> {
        v.and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|c| words(c).map(Value::Array)).collect())
            .unwrap_or_default()
    };
    let flat = |v: Option<&Value>| -> Vec<Value> {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|x| x.as_str().is_some_and(|x| !x.is_empty()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    match project.get("permissions").and_then(Value::as_object) {
        Some(p) => {
            // `git push` always needs a decision, whatever the project lists.
            let mut decisions = lists(p.get("decisions"));
            let push = serde_json::json!(["git", "push"]);
            if !decisions.contains(&push) {
                decisions.push(push);
            }
            let root_ok = |r: &str| r.starts_with('/') && r != "/" && !r.split('/').any(|seg| seg == "..");
            serde_json::json!({
                "commands": lists(p.get("commands")),
                "decisions": decisions,
                "hosts": flat(p.get("hosts")),
                "roots": flat(p.get("roots")).into_iter().filter(|r| r.as_str().is_some_and(root_ok)).collect::<Vec<_>>(),
            })
        }
        None => serde_json::json!({
            "commands": lists(project.get("test_commands")),
            "decisions": [["git", "push"]],
            "hosts": [],
            "roots": [],
        }),
    }
}

/// v1 `_publication_stop` on the step as the second phase changed it, answering `{job: null}`.
fn stop(
    work: &mut Work<'_, '_>,
    run: &Run,
    id: &str,
    job: &Map<String, Value>,
    summary: &str,
    seams: &dyn Seams,
) -> Decision {
    work.put::<Step>(id, job);
    if let Some(step) = work.step(id) {
        work.part(|c| seams.publication_stop(c, run, &step, summary));
    }
    no_job(std::mem::take(&mut work.events))
}

/// v1 `block_dispatch` (`controller.py:686-712`): the workspace policy refused the step before execution.
fn block_dispatch(work: &mut Work<'_, '_>, run: &Run, step: &Step, error: &str, seams: &dyn Seams) {
    let now = work.ctx.now;
    let message = clip(&seams.redact_message(error), 500);
    let mut job = dict(step);
    let prior = object(&job, "result");
    let data = object(&prior, "data");
    let summary = format!("Dispatch blocked before execution: {message}");
    let mut failure_data = data;
    failure_data.insert(
        "failure".into(),
        Value::Object(obj([
            ("category", Value::from("configuration")),
            ("source", Value::from("dispatch")),
            ("message", Value::from(message.as_str())),
        ])),
    );
    let mut result = prior;
    result.insert("ok".into(), Value::Bool(false));
    result.insert("error".into(), Value::from("dispatch_blocked"));
    result.insert("summary".into(), Value::from(summary.as_str()));
    result.insert("data".into(), Value::Object(failure_data));
    for (key, value) in [
        ("status", Value::from("blocked")),
        ("dispatch_blocked", Value::Bool(true)),
        ("dispatch_reason", Value::from("workspace_policy")),
        ("dispatch_message", Value::from(message.as_str())),
        ("completed_at", Value::from(v1_now(now))),
        ("worker_id", Value::Null),
        ("lease_token", Value::Null),
        ("lease_until", Value::Null),
        ("routing", Value::Object(Map::new())),
        ("result", Value::Object(result)),
    ] {
        job.insert(key.into(), value);
    }
    job.remove("routing_pending");
    work.put::<Step>(step.id(), &job);
    work.event(
        "job.dispatch_blocked",
        obj([
            ("job_id", Value::from(step.id())),
            ("stage", Value::from(step.stage())),
            ("reason", Value::from("workspace_policy")),
            ("message", Value::from(message.as_str())),
            ("attempt", Value::from(step.attempt())),
        ]),
        Some(run.id()),
    );
    let (Some(blocked), Some(run)) = (work.step(step.id()), work.run(run.id())) else {
        return;
    };
    if step.stage() == "answer" {
        // A new question cannot rewrite a historical workflow's result.
        work.part(|c| seams.answer_message(c, &run, &blocked, &summary, "blocked", "controller_evidence"));
        return;
    }
    if let Some(events) = work.with(|c| seams.recover_failure(c, &run, &blocked)) {
        work.events.extend(events);
        return;
    }
    work.part(|c| seams.finish_run(c, &run, RunStatus::Blocked, &summary, Some(BlockCause::WorkspacePolicy)));
    for pending in work.with(|c| c.view.steps_of_run(run.id())) {
        if pending.id() != step.id() && status_of(&pending) == "queued" && pending.stage() != "answer" {
            let mut cancelled = dict(&pending);
            cancelled.insert("status".into(), Value::from("cancelled"));
            cancelled.remove("routing_pending");
            work.put::<Step>(pending.id(), &cancelled);
        }
    }
}

/// Runs a claim on top of earlier events (used by tests that compose).
#[cfg(test)]
fn claim_on(
    ctx: &mut Ctx<'_>,
    events: &[NewEvent],
    worker: &str,
    ticket: Option<&str>,
    seams: &dyn Seams,
) -> Result<Decision, Rejection> {
    crate::engine::on_top(ctx, events, |c| claim_with(c, worker, false, ticket, seams))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::lease::testing::*;
    use crate::view::View;

    fn world() -> World {
        let mut w = World::new();
        w.run_1();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        w
    }

    fn queued(w: &mut World, id: &str, stage: &str, harness: Value) {
        w.put_step(
            json!({"id": id, "run_id": "run-1", "project": "demo", "stage": stage, "status": "queued",
            "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": harness,
            "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}}),
        );
    }

    fn take(w: &mut World, worker: &str, fake: &Fake) -> Decision {
        let decision = claim_with(&mut w.ctx(), worker, false, None, fake).expect("claim");
        w.commit(&decision);
        decision
    }

    fn job_of(decision: &Decision) -> Option<Value> {
        match &decision.reply {
            Reply::Claim { job } => job.clone(),
            _ => None,
        }
    }

    #[test]
    fn a_policy_route_grants_in_one_decision_and_journals_only_the_hash() {
        let mut w = world();
        queued(&mut w, "job-1", "plan", json!("codex"));
        let fake = Fake::default();
        let decision = take(&mut w, "worker-1", &fake);
        let job = job_of(&decision).expect("granted");
        let token = job["lease_token"].as_str().unwrap().to_string();
        assert_eq!(token.len(), 43);
        assert_eq!(job["attempt"], 1);
        assert_eq!(job["status"], "running");
        assert_eq!(job["machine"], "host-a");
        assert_eq!(job["lease_until"], json!(1_700_000_090.0));
        assert_eq!(job["workspace"]["bundles"], json!([]));
        assert_eq!(job["harness_profile"]["harness"], "codex");
        assert!(job.get("lease_token_sha256").is_none());
        assert_eq!(job["context"], json!([{"id": "job-1"}]));
        assert!(kinds(&decision).contains(&"route.selected".to_string()));
        assert!(kinds(&decision).contains(&"job.started".to_string()));
        for event in &decision.events {
            assert!(!event.event.payload().to_string().contains(&token), "token journaled");
        }
        let put = decision.leases.iter().find_map(|op| match op {
            LeaseOp::Put(lease) => Some(lease.clone()),
            _ => None,
        });
        let put = put.expect("a lease row");
        assert_eq!(put.token_hash, token_sha256(&token).to_vec());
        assert_eq!(put.lease_until_us, 1_700_000_090_000_000);
        assert!(matches!(decision.leases[0], LeaseOp::Seen { .. }));
        // The holder of the new token passes the check; nobody else does.
        assert!(crate::lease::check(&w.view, "worker-1", "job-1", &token, w.now, false).is_ok());
        assert!(crate::lease::check(&w.view, "worker-2", "job-1", &token, w.now, false).is_err());
        let run = w.view.run("run-1").unwrap();
        assert_eq!(run.metrics.get().unwrap()["dispatch_latency_ms"], json!(800_000));
        let routed = w.view.step("job-1").unwrap();
        assert!(routed.routing_pending.is_absent());
        assert_eq!(
            routed.routing.get().unwrap()["route"]["reason"],
            "instant_brain_dispatch"
        );
        // The queue is empty now.
        assert_eq!(job_of(&take(&mut w, "worker-2", &fake)), None);
    }

    #[test]
    fn the_external_router_is_asked_through_a_ticket() {
        let mut w = world();
        queued(&mut w, "job-1", "implement", json!("codex"));
        let fake = Fake::default();
        let first = take(&mut w, "worker-1", &fake);
        let Reply::ClaimPending { ticket } = first.reply.clone() else {
            panic!("{first:?}")
        };
        assert!(matches!(&first.outbox[..], [Outbound::RouteChoice { step_id, .. }] if step_id == "job-1"));
        // While the router chooses, other claims skip the step.
        assert_eq!(job_of(&take(&mut w, "worker-2", &fake)), None);
        // A claim with the ticket before the answer keeps waiting.
        let early = claim_with(&mut w.ctx(), "worker-1", false, Some(&ticket), &fake).unwrap();
        assert_eq!(early.reply, Reply::ClaimPending { ticket: ticket.clone() });
        let answer = json!({"worker_id": "worker-1", "harness": "codex", "source": "router", "usage": {}});
        let answered = route_answered(&mut w.ctx(), &ticket, &answer).unwrap();
        w.commit(&answered);
        // A mismatched ticket never grants.
        let wrong = claim_with(&mut w.ctx(), "worker-1", false, Some("feedbeef"), &fake).unwrap();
        assert_eq!(job_of(&wrong), None);
        let granted = take_ticket(&mut w, "worker-1", &ticket, &fake);
        assert_eq!(job_of(&granted).unwrap()["attempt"], 1);
        assert!(kinds(&granted).contains(&"route.selected".to_string()));
    }

    fn take_ticket(w: &mut World, worker: &str, ticket: &str, fake: &Fake) -> Decision {
        let decision = claim_with(&mut w.ctx(), worker, false, Some(ticket), fake).expect("claim");
        w.commit(&decision);
        decision
    }

    #[test]
    fn a_late_ticket_never_grants_and_the_route_cache_serves_the_chosen_worker() {
        let mut w = world();
        queued(&mut w, "job-1", "implement", json!("codex"));
        let fake = Fake::default();
        let Reply::ClaimPending { ticket } = take(&mut w, "worker-1", &fake).reply else {
            panic!()
        };
        w.advance(61.0);
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        let late = route_answered(
            &mut w.ctx(),
            &ticket,
            &json!({"worker_id": "worker-1", "harness": "codex"}),
        )
        .unwrap();
        assert!(late.events.is_empty(), "a late answer is ignored");
        assert_eq!(job_of(&take_ticket(&mut w, "worker-1", &ticket, &fake)), None);
        // A new ticket; the router picks worker-2, which the claimant (worker-1) is not.
        let Reply::ClaimPending { ticket } = take(&mut w, "worker-1", &fake).reply else {
            panic!()
        };
        let answered = route_answered(
            &mut w.ctx(),
            &ticket,
            &json!({"worker_id": "worker-2", "harness": "codex"}),
        )
        .unwrap();
        w.commit(&answered);
        assert_eq!(job_of(&take_ticket(&mut w, "worker-1", &ticket, &fake)), None);
        assert!(w.view.step("job-1").unwrap().routing.is_value());
        // Within 30 s the cached route grants to worker-2 directly, without asking again.
        w.advance(5.0);
        let decision = take(&mut w, "worker-2", &fake);
        assert_eq!(job_of(&decision).unwrap()["worker_id"], "worker-2");
        assert!(decision.outbox.is_empty());
    }

    /// A world whose router chooses profiles, and seams whose owner's profile is Opus at `xhigh`.
    fn choosing() -> (World, Fake) {
        let mut w = world();
        w.config = crate::config::Config::from_v1(
            &json!({"projects": {"demo": {"max_attempts": 2}}, "router": {"enabled": true}}),
        );
        let fake = Fake {
            profile: Some(json!({"model": "claude-opus-5-5", "reasoning_effort": "xhigh"})),
            ..Fake::default()
        };
        (w, fake)
    }

    fn outbound_request(decision: &Decision) -> Value {
        match &decision.outbox[..] {
            [Outbound::RouteChoice { request, .. }] => request.clone(),
            other => panic!("{other:?}"),
        }
    }

    // With the router choosing profiles, a plan step keeps the machine its policy picks and asks only the model and
    // effort, from the least capable up to the owner's. The grant runs the attempt with the chosen ones and records
    // what changed; an answer that names no worker falls back to the policy's machine, never the first candidate.
    #[test]
    fn a_plan_step_asks_the_router_for_its_model_and_effort_and_runs_with_them() {
        let (mut w, fake) = choosing();
        queued(&mut w, "job-1", "plan", json!("claude"));
        let mut step = dict(&w.view.step("job-1").unwrap());
        step.insert("brainstorm_preferred_worker".into(), json!("worker-2"));
        w.put_step(Value::Object(step));
        // Another machine's claim leaves the step to the policy's machine, holding no ticket.
        let other = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&other), None);
        assert!(other.outbox.is_empty());
        assert!(w.view.step("job-1").unwrap().routing_pending.is_absent());
        let first = take(&mut w, "worker-2", &fake);
        let Reply::ClaimPending { ticket } = first.reply.clone() else {
            panic!("{first:?}")
        };
        let request = outbound_request(&first);
        assert_eq!(request["fixed"]["worker_id"], "worker-2");
        assert_eq!(request["fixed"]["reason"], "instant_brain_dispatch");
        let models: Vec<&str> = request["auto"]["model"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["value"].as_str().unwrap())
            .collect();
        assert_eq!(models, ["haiku", "sonnet", "claude-opus-5-5"]);
        assert_eq!(request["auto"]["reasoning_effort"].as_array().unwrap().len(), 4);
        // The router could not be reached: the policy's machine stands, with the owner's profile.
        let answered = route_answered(&mut w.ctx(), &ticket, &json!({"error": "timeout"})).unwrap();
        w.commit(&answered);
        let pending = w.view.step("job-1").unwrap().routing_pending.get().cloned().unwrap();
        assert_eq!(pending["answer"]["worker_id"], "worker-2");
        assert_eq!(pending["answer"]["reason"], "instant_brain_dispatch");
        // An answer with the model and effort chosen.
        let mut answer = request["fixed"].clone();
        answer["auto"] = json!({"harness": "claude", "model": "sonnet", "reasoning_effort": "medium"});
        let mut doc = dict(&w.view.step("job-1").unwrap());
        doc.remove("routing_pending");
        w.put_step(Value::Object(doc));
        let Reply::ClaimPending { ticket } = take(&mut w, "worker-2", &fake).reply else {
            panic!()
        };
        let answered = route_answered(&mut w.ctx(), &ticket, &answer).unwrap();
        w.commit(&answered);
        let granted = take_ticket(&mut w, "worker-2", &ticket, &fake);
        let job = job_of(&granted).unwrap();
        assert_eq!(job["harness_profile"]["model"], "sonnet");
        assert_eq!(job["harness_profile"]["reasoning_effort"], "medium");
        let step = dict(&w.view.step("job-1").unwrap());
        assert_eq!(
            step["auto_profile"],
            json!({"model": {"from": "claude-opus-5-5", "to": "sonnet"},
                "reasoning_effort": {"from": "xhigh", "to": "medium"}})
        );
        assert!(kinds(&granted).contains(&"route.selected".to_string()));
    }

    // A choice above the owner's profile on the machine that claims the step changes nothing: the attempt runs with
    // the owner's model and effort, and no change is recorded. With the router off, nothing is asked.
    #[test]
    fn a_choice_above_the_owners_profile_is_not_taken_and_an_off_router_asks_nothing() {
        let (mut w, fake) = choosing();
        queued(&mut w, "job-1", "implement", json!("claude"));
        let Reply::ClaimPending { ticket } = take(&mut w, "worker-1", &fake).reply else {
            panic!()
        };
        let answer = json!({"worker_id": "worker-1", "harness": "claude", "source": "router", "usage": {},
            "auto": {"harness": "claude", "model": "fable", "reasoning_effort": "max"}});
        let answered = route_answered(&mut w.ctx(), &ticket, &answer).unwrap();
        w.commit(&answered);
        let job = job_of(&take_ticket(&mut w, "worker-1", &ticket, &fake)).unwrap();
        assert_eq!(job["harness_profile"]["model"], "claude-opus-5-5");
        assert_eq!(job["harness_profile"]["reasoning_effort"], "xhigh");
        assert!(dict(&w.view.step("job-1").unwrap()).get("auto_profile").is_none());
        let mut off = world();
        queued(&mut off, "job-2", "plan", json!("claude"));
        let decision = take(&mut off, "worker-1", &fake);
        assert!(
            decision.outbox.is_empty(),
            "the router is off: the plan step is granted at once"
        );
        assert_eq!(
            job_of(&decision).unwrap()["harness_profile"]["model"],
            "claude-opus-5-5"
        );
    }

    #[test]
    fn an_unusable_router_answer_falls_back_to_the_first_candidate() {
        let mut w = world();
        queued(&mut w, "job-1", "implement", json!("codex"));
        let fake = Fake::default();
        let Reply::ClaimPending { ticket } = take(&mut w, "worker-2", &fake).reply else {
            panic!()
        };
        let answered = route_answered(&mut w.ctx(), &ticket, &json!({"error": "timeout"})).unwrap();
        w.commit(&answered);
        let pending = w.view.step("job-1").unwrap().routing_pending.get().cloned().unwrap();
        assert_eq!(pending["answer"]["worker_id"], "worker-1");
        assert_eq!(pending["answer"]["reason"], "router_unavailable");
        assert_eq!(
            job_of(&take_ticket(&mut w, "worker-1", &ticket, &fake)).unwrap()["worker_id"],
            "worker-1"
        );
    }

    #[test]
    fn a_claim_refuses_unknown_workers_and_answers_nothing_while_paused() {
        let mut w = world();
        queued(&mut w, "job-1", "plan", json!("codex"));
        let fake = Fake::default();
        assert_eq!(
            claim_with(&mut w.ctx(), "worker-9", false, None, &fake),
            Err(Rejection::BadRequest("Register worker first".into()))
        );
        w.view.put_setting("paused", json!(true));
        let decision = claim_with(&mut w.ctx(), "worker-1", false, None, &fake).unwrap();
        assert_eq!(decision.reply, Reply::Claim { job: None });
        assert!(decision.leases.is_empty(), "v1 returns before it records the contact");
    }

    #[test]
    fn the_claim_records_the_contact_before_eligibility_reads_it() {
        let mut w = world();
        queued(&mut w, "job-1", "plan", json!("codex"));
        w.view
            .seen
            .insert("worker-1".into(), kordlet_types::TsUs(w.now.0 - 300_000_000));
        let decision = take(&mut w, "worker-1", &Fake::default());
        assert!(job_of(&decision).is_some());
    }

    #[test]
    fn dependencies_lanes_and_finished_runs_are_respected() {
        let mut w = world();
        queued(&mut w, "job-0", "implement", json!(null));
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "test", "status": "queued",
            "attempt": 0, "depends_on": ["job-0"], "harness": null}),
        );
        let mut step = w.view.step("job-0").unwrap();
        step.status.set(crate::entities::step::StepStatus::Failed);
        w.view.put(&step);
        let fake = Fake::default();
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)), None, "dependency not done");
        // An evidence-only answer goes only to an interactive-lane claim of a lane worker.
        w.put_step(
            json!({"id": "job-q", "run_id": "run-1", "project": "demo", "stage": "answer", "status": "queued",
            "attempt": 0, "depends_on": [], "harness": null, "evidence_only": true}),
        );
        let mut worker = w.view.worker("worker-1").unwrap();
        worker.interactive_lane.set(true);
        w.view.put(&worker);
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)), None);
        let decision = claim_with(&mut w.ctx(), "worker-1", true, None, &fake).unwrap();
        let job = job_of(&decision).expect("the question lane takes it");
        assert_eq!(job["project_config"], json!({}));
        assert_eq!(job["context"], json!([]));
        assert_eq!(job["workspace"], json!({}));
        // A finished run keeps only questions and environment deploys.
        let mut w = world();
        w.put_run(
            json!({"id": "run-1", "project": "demo", "status": "completed", "created_at": "2023-11-14T22:00:00+00:00"}),
        );
        queued(&mut w, "job-1", "test", json!(null));
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)), None);
        w.put_step(
            json!({"id": "job-d", "run_id": "run-1", "project": "demo", "stage": "deploy", "status": "queued",
            "attempt": 0, "depends_on": [], "harness": null, "environment": "staging"}),
        );
        let job = job_of(&take(&mut w, "worker-1", &fake)).expect("an environment deploy runs on a finished task");
        assert_eq!(job["project_config"]["environment"], "staging");
        assert_eq!(job["project_config"]["health_url"], "https://example.com/health");
    }

    #[test]
    fn a_refused_workspace_blocks_the_run_and_cancels_its_queue() {
        let mut w = world();
        queued(&mut w, "job-1", "implement", json!(null));
        queued(&mut w, "job-2", "test", json!(null));
        queued(&mut w, "job-3", "answer", json!(null));
        let fake = Fake {
            refuse_workspace: true,
            ..Fake::default()
        };
        let decision = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&decision), None);
        assert!(
            fake.called("finish:blocked:Some(WorkspacePolicy)"),
            "{:?}",
            fake.calls.borrow()
        );
        assert!(kinds(&decision).contains(&"job.dispatch_blocked".to_string()));
        let blocked = w.view.step("job-1").unwrap();
        assert_eq!(status_of(&blocked), "blocked");
        assert_eq!(
            blocked.result.get().unwrap()["summary"],
            "Dispatch blocked before execution: Recovery source differs from its original dispatch"
        );
        assert_eq!(status_of(&w.view.step("job-2").unwrap()), "cancelled");
        // The block does not cancel answers; the scan then reaches the answer, whose own refusal is posted as its answer.
        assert!(fake.called("answer:job-3:blocked:controller_evidence:Dispatch blocked before execution"));
    }

    #[test]
    fn a_step_requeued_by_expiry_in_the_same_claim_keeps_its_place_and_a_new_attempt() {
        let mut w = world();
        w.running("job-1", "worker-1", "tok-1");
        let mut held = w.view.step("job-1").unwrap();
        held.stage.set("test".into());
        held.harness.set_null();
        w.view.put(&held);
        queued(&mut w, "job-2", "test", json!(null));
        w.advance(91.0);
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        let fake = Fake::default();
        let decision = take(&mut w, "worker-1", &fake);
        assert!(fake.called("retry:job-1:lease_expired"));
        let job = job_of(&decision).expect("granted");
        assert_eq!(job["id"], "job-1", "FIFO: the requeued step was inserted first");
        assert_eq!(job["attempt"], 2);
        // The old token is fenced.
        assert!(crate::lease::check(&w.view, "worker-1", "job-1", "tok-1", w.now, true).is_err());
        let events = [crate::view::fields_set(
            crate::entities::step::KIND,
            "job-2",
            body(json!({"status": "succeeded"})),
            vec![],
        )];
        let after = claim_on(&mut w.ctx(), &events, "worker-2", None, &fake).unwrap();
        assert_eq!(job_of(&after), None);
    }

    // PUBLISHER-ANY-01: the authority judges a grant as held by the claiming worker, so a merge step that names no
    // publisher is admitted for the exact worker about to run it, and a pinned or held step keeps nothing else.
    #[test]
    fn the_authority_sees_the_step_held_by_the_claimant() {
        let job = json!({"id": "job-m", "run_id": "run-1", "project": "demo", "stage": "merge", "status": "queued",
            "attempt": 1, "depends_on": [], "worker_id": null, "requirements": {"worker_id": "worker-2"}});
        let held = claimant_view(job.as_object().unwrap(), "worker-2");
        assert_eq!(held.worker_id.as_deref(), Some("worker-2"));
        let doc = held.to_v1();
        assert_eq!(doc["requirements"], json!({"worker_id": "worker-2"}));
        assert_eq!(
            (doc["id"].clone(), doc["stage"].clone()),
            (json!("job-m"), json!("merge"))
        );
        let unpinned = json!({"id": "job-m", "run_id": "run-1", "project": "demo", "stage": "merge",
            "status": "queued", "attempt": 1, "depends_on": []});
        assert_eq!(
            claimant_view(unpinned.as_object().unwrap(), "worker-1")
                .worker_id
                .as_deref(),
            Some("worker-1")
        );
    }

    #[test]
    fn a_pending_publication_past_its_window_is_stopped_not_dispatched() {
        let mut w = world();
        w.put_step(
            json!({"id": "job-m", "run_id": "run-1", "project": "demo", "stage": "merge", "status": "queued",
            "attempt": 1, "depends_on": [], "harness": null, "publication_pending": {"pending": true},
            "publication_polling": {"deadline": 1_700_000_000.0}}),
        );
        let fake = Fake::default();
        let decision = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&decision), None);
        assert!(fake.called("publication_stop:job-m:The bounded publication verification window expired"));
        let fake = Fake {
            authority_refuses: true,
            ..Fake::default()
        };
        let mut w = world();
        w.put_step(
            json!({"id": "job-m", "run_id": "run-1", "project": "demo", "stage": "merge", "status": "queued",
            "attempt": 1, "depends_on": [], "harness": null, "publication_pending": {"pending": true},
            "publication_polling": {"deadline": 1_800_000_000.0}}),
        );
        take(&mut w, "worker-1", &fake);
        assert!(fake.called("publication_stop:job-m:Publication enrollment or exact verification changed"));
    }

    #[test]
    fn an_implement_session_gets_the_projects_permission_policy_or_the_safe_default() {
        let project = |v: Value| v.as_object().cloned().unwrap();
        let default = permission_envelope(&project(serde_json::json!({
            "test_commands": [["cargo", "test"], ["@python", "check.py"], ["sh", "${workdir}/x"]]
        })));
        assert_eq!(
            default["commands"],
            serde_json::json!([["cargo", "test"]]),
            "only literal commands"
        );
        assert_eq!(default["decisions"], serde_json::json!([["git", "push"]]));
        assert_eq!(default["hosts"], serde_json::json!([]));
        let set = permission_envelope(&project(serde_json::json!({"permissions": {
            "commands": [["npm", "test"], []], "decisions": [["npm", "publish"]], "hosts": ["registry.npmjs.org"],
            "roots": ["/cache/npm", "relative", "/", "/cache/../etc"]}})));
        assert_eq!(set["commands"], serde_json::json!([["npm", "test"]]));
        assert_eq!(set["hosts"], serde_json::json!(["registry.npmjs.org"]));
        assert_eq!(set["roots"], serde_json::json!(["/cache/npm"]));
        assert_eq!(
            set["decisions"],
            serde_json::json!([["npm", "publish"], ["git", "push"]]),
            "git push always asks"
        );
    }

    /// An account of `harness` bound to `bindings`, its five-hour window `used` percent full until an hour from now.
    fn account(w: &mut World, id: &str, harness: &str, bindings: &[&str], used: f64) {
        w.view.put_doc(kordlet_types::EntityDoc {
            kind: crate::entities::account::KIND,
            id: id.into(),
            rev: 1,
            status: None,
            doc: json!({"id": id, "harness": harness, "cost_basis": "subscription", "owner_reserve_pct": 15.0,
                "bindings": bindings, "windows": {"five_hour": {"utilization_pct": used,
                "reset_at": T0 / 1_000_000 + 3600, "reservations": {}}}}),
        });
    }

    fn reservations(w: &World, account: &str) -> Value {
        w.view.entity(crate::entities::account::KIND, account).unwrap()["windows"]["five_hour"]["reservations"].clone()
    }

    #[test]
    fn with_quota_dispatch_only_a_binding_with_headroom_takes_the_step_and_its_grant_reserves() {
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::QuotaDispatch]);
        account(&mut w, "max", "codex", &["worker-1"], 100.0);
        account(&mut w, "pro", "codex", &["worker-2"], 10.0);
        queued(&mut w, "job-1", "plan", json!("codex"));
        let fake = Fake::default();
        let refused = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&refused), None, "worker-1's account has no headroom");
        assert!(!kinds(&refused).contains(&"account.reserved".to_string()));
        assert_eq!(reservations(&w, "max"), json!({}));
        let granted = take(&mut w, "worker-2", &fake);
        assert_eq!(job_of(&granted).expect("granted")["worker_id"], "worker-2");
        assert!(
            kinds(&granted).contains(&"account.reserved".to_string()),
            "{:?}",
            kinds(&granted)
        );
        // The granted attempt's key, so the accounts service finds it held and trues it up when it ends.
        assert_eq!(reservations(&w, "pro"), json!({"job-1:1": 2.0}));
        assert_eq!(reservations(&w, "max"), json!({}));
    }

    // P5-06: with `TokenDeltas` the claim reply tells the worker to stream the session's token deltas; the step
    // document does not carry it, and with the flag off the reply has no such key: it is v1's. The worker reads the
    // same literal.
    #[test]
    fn token_deltas_ride_on_the_claim_reply_only() {
        assert_eq!(TOKEN_DELTAS_KEY, "token_deltas");
        let fake = Fake::default();
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::TokenDeltas]);
        queued(&mut w, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        assert_eq!(granted[TOKEN_DELTAS_KEY], json!(true));
        assert!(w.view.step("job-1").unwrap().to_v1().get(TOKEN_DELTAS_KEY).is_none());
        let mut off = world();
        queued(&mut off, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut off, "worker-1", &fake)).expect("granted");
        assert!(granted.get(TOKEN_DELTAS_KEY).is_none(), "{granted}");
    }

    // P6-04: with `MemoryBriefs` the claim reply of a test step asks the worker for the repository structure at its
    // tested head; no other stage is asked, the step document never carries it, and with the flag off the reply is
    // v1's.
    #[test]
    fn a_test_step_is_asked_for_the_atlas_in_the_claim_reply_only() {
        assert_eq!(ATLAS_KEY, "atlas");
        let fake = Fake::default();
        let claim = |on: bool, stage: &str| {
            let mut w = world();
            if on {
                w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::MemoryBriefs]);
            }
            // A command stage runs no agent, so it names no harness.
            let harness = if stage == "test" { json!(null) } else { json!("codex") };
            queued(&mut w, "job-1", stage, harness);
            let granted = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
            assert!(w.view.step("job-1").unwrap().to_v1().get(ATLAS_KEY).is_none());
            granted
        };
        assert_eq!(claim(true, "test")[ATLAS_KEY], json!(true));
        assert!(claim(true, "plan").get(ATLAS_KEY).is_none());
        let off = claim(false, "test");
        assert!(off.get(ATLAS_KEY).is_none(), "{off}");
    }

    // P5-01: with `QuotaDispatch` every claim reply asks the worker to attest its routes; off, the reply is v1's.
    #[test]
    fn a_claim_asks_for_route_attestation_only_with_quota_dispatch() {
        assert_eq!(ATTEST_ROUTES_KEY, "attest_routes");
        let fake = Fake::default();
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::QuotaDispatch]);
        queued(&mut w, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        assert_eq!(granted[ATTEST_ROUTES_KEY], json!(true));
        assert!(w.view.step("job-1").unwrap().to_v1().get(ATTEST_ROUTES_KEY).is_none());
        let mut off = world();
        queued(&mut off, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut off, "worker-1", &fake)).expect("granted");
        assert!(granted.get(ATTEST_ROUTES_KEY).is_none(), "{granted}");
    }

    // P4-13, P4-14: with `StallWatchdog` and `WarmWorktrees` the claim reply turns the worker's stall watchdog and warm
    // worktrees on; the step document carries neither, and with the flags off the reply has no such key: it is v1's.
    // The worker reads the same literals.
    #[test]
    fn the_stall_watchdog_and_warm_worktrees_ride_on_the_claim_reply_only() {
        assert_eq!(STALL_WATCHDOG_KEY, "stall_watchdog");
        assert_eq!(WARM_WORKTREES_KEY, "warm_worktrees");
        let fake = Fake::default();
        let mut w = world();
        w.flags =
            kordlet_types::Flags::from_iter([kordlet_types::Flag::StallWatchdog, kordlet_types::Flag::WarmWorktrees]);
        queued(&mut w, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        assert_eq!(granted[STALL_WATCHDOG_KEY], json!(true));
        assert_eq!(granted[WARM_WORKTREES_KEY], json!(true));
        let step = w.view.step("job-1").unwrap().to_v1();
        assert!(step.get(STALL_WATCHDOG_KEY).is_none() && step.get(WARM_WORKTREES_KEY).is_none());
        let mut off = world();
        queued(&mut off, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut off, "worker-1", &fake)).expect("granted");
        assert!(granted.get(STALL_WATCHDOG_KEY).is_none(), "{granted}");
        assert!(granted.get(WARM_WORKTREES_KEY).is_none(), "{granted}");
    }

    // `ChangeRequired` rides on an implement step's claim reply only: no other stage gets it, the step document never
    // carries it, and with the flag off the reply has no such key. The worker reads the same literal.
    #[test]
    fn change_required_rides_on_an_implement_claim_reply_only() {
        assert_eq!(CHANGE_REQUIRED_KEY, "change_required");
        let fake = Fake::default();
        for (stage, flagged, expected) in [
            ("implement", true, Some(json!(true))),
            ("plan", true, None),
            ("implement", false, None),
        ] {
            let mut w = world();
            if flagged {
                w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::ChangeRequired]);
            }
            queued(&mut w, "job-1", stage, json!("codex"));
            let first = take(&mut w, "worker-1", &fake);
            // An implement step is routed first: the router's answer, then the claim with the ticket.
            let decision = match first.reply.clone() {
                Reply::ClaimPending { ticket } => {
                    let answer = json!({"worker_id": "worker-1", "harness": "codex", "source": "router", "usage": {}});
                    let answered = route_answered(&mut w.ctx(), &ticket, &answer).unwrap();
                    w.commit(&answered);
                    take_ticket(&mut w, "worker-1", &ticket, &fake)
                }
                _ => first,
            };
            let granted = job_of(&decision).expect("granted");
            assert_eq!(granted.get(CHANGE_REQUIRED_KEY).cloned(), expected, "{stage} {flagged}");
            let step = w.view.step("job-1").unwrap().to_v1();
            assert!(step.get(CHANGE_REQUIRED_KEY).is_none());
        }
    }

    // `EnvAllowlist` and `SteerLimit` ride on the claim reply only: the allowlist switch, and the cap the steer command
    // checks (the configured one, or v1's 10 when none is set). Off, the reply has neither key, whatever the stored step
    // or the configuration holds. The worker reads the same literals.
    #[test]
    fn the_env_allowlist_and_the_steer_limit_ride_on_the_claim_reply_only() {
        assert_eq!(ENV_ALLOWLIST_KEY, "env_allowlist");
        assert_eq!(STEER_LIMIT_KEY, "steer_limit");
        let fake = Fake::default();
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::EnvAllowlist, kordlet_types::Flag::SteerLimit]);
        w.config.v1.insert(crate::config::STEER_LIMIT_KEY.into(), json!(25));
        queued(&mut w, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        assert_eq!(granted[ENV_ALLOWLIST_KEY], json!(true));
        assert_eq!(granted[STEER_LIMIT_KEY], json!(25));
        let step = w.view.step("job-1").unwrap().to_v1();
        assert!(step.get(ENV_ALLOWLIST_KEY).is_none() && step.get(STEER_LIMIT_KEY).is_none());
        let mut unset = world();
        unset.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::SteerLimit]);
        queued(&mut unset, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut unset, "worker-1", &fake)).expect("granted");
        assert_eq!(granted[STEER_LIMIT_KEY], json!(10));
        assert!(granted.get(ENV_ALLOWLIST_KEY).is_none(), "{granted}");
        let mut off = world();
        off.config.v1.insert(crate::config::STEER_LIMIT_KEY.into(), json!(25));
        queued(&mut off, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut off, "worker-1", &fake)).expect("granted");
        assert!(granted.get(ENV_ALLOWLIST_KEY).is_none(), "{granted}");
        assert!(granted.get(STEER_LIMIT_KEY).is_none(), "{granted}");
    }

    // The reply of a `QuotaDispatch` grant names the account it reserved the attempt on, for the worker's session
    // record; the step document does not carry it. With the flag off the reply has no such key: it is v1's.
    #[test]
    fn a_quota_grant_names_its_account_in_the_reply_only() {
        let fake = Fake::default();
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::QuotaDispatch]);
        account(&mut w, "pro", "codex", &["worker-1"], 10.0);
        queued(&mut w, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        assert_eq!(granted[ACCOUNT_KEY], json!("pro"));
        assert!(w.view.step("job-1").unwrap().to_v1().get(ACCOUNT_KEY).is_none());
        let mut off = world();
        account(&mut off, "pro", "codex", &["worker-1"], 10.0);
        queued(&mut off, "job-1", "plan", json!("codex"));
        let granted = job_of(&take(&mut off, "worker-1", &fake)).expect("granted");
        assert!(granted.get(ACCOUNT_KEY).is_none(), "{granted}");
    }

    #[test]
    fn two_claims_never_both_take_the_last_headroom() {
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::QuotaDispatch]);
        // 77% used of the 80% Kordlet may spend: room for one plan step (2%), not two.
        account(&mut w, "max", "codex", &["worker-1", "worker-2"], 77.0);
        queued(&mut w, "job-1", "plan", json!("codex"));
        queued(&mut w, "job-2", "plan", json!("codex"));
        let fake = Fake::default();
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)).expect("first")["id"], "job-1");
        assert_eq!(job_of(&take(&mut w, "worker-2", &fake)), None, "the window is spent");
        assert_eq!(reservations(&w, "max"), json!({"job-1:1": 2.0}));
        assert_eq!(status_of(&w.view.step("job-2").unwrap()), "queued");
    }

    #[test]
    fn a_grant_ends_the_quota_wait_and_a_publication_passes_a_full_window() {
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::QuotaDispatch]);
        account(&mut w, "max", "codex", &["worker-1"], 10.0);
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan", "status": "queued",
            "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex",
            "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800},
            "recovery_not_before": 1_000.0,
            "quota_wait": {"until": 1_000, "reason": "full", "prior_not_before": null}}),
        );
        let fake = Fake::default();
        let granted = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&granted).expect("granted")["id"], "job-1");
        let doc = w.view.step("job-1").unwrap().to_v1();
        assert!(doc.get("quota_wait").is_none_or(Value::is_null), "{doc}");
        // A publication spends no model quota: a full window does not hold it back.
        let mut w = world();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::QuotaDispatch]);
        account(&mut w, "max", "codex", &["worker-1", "worker-2"], 100.0);
        queued(&mut w, "job-p", "plan", json!("codex"));
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)), None, "a plan step waits");
        w.put_step(
            json!({"id": "job-p", "run_id": "run-1", "project": "demo", "stage": "plan", "status": "queued",
            "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex",
            "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800},
            "publication_pending": {"pending": true}, "publication_polling": {"deadline": 1_800_000_000.0}}),
        );
        let granted = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&granted).expect("granted")["id"], "job-p");
        assert!(!kinds(&granted).contains(&"account.reserved".to_string()));
    }

    #[test]
    fn a_step_parked_while_quota_dispatch_was_on_is_claimable_once_released_with_it_off() {
        let mut w = world();
        let far = 1_900_000_000;
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan", "status": "queued",
            "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex",
            "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800},
            "recovery_not_before": far as f64,
            "quota_wait": {"until": far, "reason": "full", "prior_not_before": null}}),
        );
        let fake = Fake::default();
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)), None, "held by the park");
        let release = crate::engine::decide(
            &mut w.ctx(),
            crate::engine::Submission::new(
                crate::engine::Command::Account(crate::command::account::Cmd::Unpark {
                    step_id: "job-1".into(),
                }),
                crate::engine::Actor::new("system"),
            ),
        )
        .expect("a release is accepted with the flag off");
        w.commit(&release);
        assert_eq!(
            job_of(&take(&mut w, "worker-1", &fake)).expect("granted")["id"],
            "job-1"
        );
    }

    /// Plays the existing claim fixtures: a policy route, a router ticket answered and granted, a trusted command
    /// stage, and the claims that find nothing.
    fn play(w: &mut World) -> Vec<Decision> {
        queued(w, "job-plan", "plan", json!("codex"));
        queued(w, "job-impl", "implement", json!("claude"));
        queued(w, "job-test", "test", Value::Null);
        let fake = Fake::default();
        let mut out = Vec::new();
        for worker in ["worker-1", "worker-2", "worker-1", "worker-2"] {
            out.push(take(w, worker, &fake));
        }
        let ticket = out.iter().find_map(|d| match &d.reply {
            Reply::ClaimPending { ticket } => Some(ticket.clone()),
            _ => None,
        });
        let ticket = ticket.expect("the implement step asked the router");
        let answered = route_answered(
            &mut w.ctx(),
            &ticket,
            &json!({"worker_id": "worker-2", "harness": "claude", "source": "router", "usage": {}}),
        )
        .unwrap();
        w.commit(&answered);
        out.push(answered);
        out.push(take_ticket(w, "worker-2", &ticket, &fake));
        out
    }

    #[test]
    fn with_quota_dispatch_off_every_claim_is_v1s_whatever_accounts_exist() {
        let mut v1 = world();
        let baseline = play(&mut v1);
        // The plan step and the command stage are granted; the routed step then finds its chosen worker busy.
        assert_eq!(
            baseline.iter().filter(|d| job_of(d).is_some()).count(),
            2,
            "the fixtures grant"
        );
        // Accounts left in the journal from a time the flag was on, every one of them exhausted: ignored.
        let mut left = world();
        for (id, harness) in [("max", "codex"), ("pro", "claude")] {
            account(&mut left, id, harness, &["worker-1", "worker-2"], 100.0);
        }
        assert_eq!(play(&mut left), baseline);
        // The flag on with no account defined: every dispatch is admitted, as v1; the replies only add the ask for
        // route attestations (P5-01).
        let mut on = world();
        on.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::QuotaDispatch]);
        let mut played = play(&mut on);
        for d in &mut played {
            if let Reply::Claim { job: Some(job) } = &mut d.reply {
                assert_eq!(
                    job.as_object_mut().unwrap().remove(ATTEST_ROUTES_KEY),
                    Some(json!(true))
                );
            }
        }
        assert_eq!(played, baseline);
    }

    // P4-10 `Slots`: the claim follows the lane scheduler. The scan goes in lane order, so a recovery step (a card
    // already in flight) is taken before an older normal one; a worker whose governor closed the step's class takes
    // nothing while another worker with room does; a worker that measures its sleep gets the phase's suspension limit
    // on its grant. Off, the scan is v1's insertion order and nothing of this is written.
    #[test]
    fn with_slots_the_claim_follows_the_lane_scheduler() {
        let setup = || {
            let mut w = world();
            queued(&mut w, "job-a", "plan", json!("codex"));
            queued(&mut w, "job-b", "plan", json!("codex"));
            let mut b = w.view.step("job-b").unwrap();
            b.ext.insert("recovery_action".into(), json!("retry"));
            w.view.put(&b);
            w
        };
        let fake = Fake::default();
        // Off: insertion order.
        let mut w = setup();
        let job = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        assert_eq!(job["id"], "job-a");
        assert!(job.get(crate::lease::SUSPEND_LIMIT_FIELD).is_none());
        // On: the recovery lane first, and the suspension limit for a worker that measures its sleep. (worker-2 is
        // offline for now, so the pass has one worker to place on.)
        let mut w = setup();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::Slots]);
        let seen = w.now;
        w.view
            .seen
            .insert("worker-2".into(), kordlet_types::TsUs(seen.0 - 3_600_000_000));
        let link = crate::command::link::LINK;
        w.view.volatile.insert(
            (
                link.as_str().into(),
                "worker-1".into(),
                crate::command::link::MACHINE.into(),
            ),
            json!({"classes": {}, "slots": {}, "sleep_watch": true}),
        );
        let job = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        assert_eq!(job["id"], "job-b");
        assert_eq!(job[crate::lease::SUSPEND_LIMIT_FIELD], json!(900));
        // A closed governor keeps worker-1 from the next step; worker-2 takes it.
        w.view.leases.clear();
        let mut done = w.view.step("job-b").unwrap();
        done.status.set(crate::entities::step::StepStatus::Succeeded);
        w.view.put(&done);
        w.view.volatile.insert(
            (
                link.as_str().into(),
                "worker-1".into(),
                crate::command::link::MACHINE.into(),
            ),
            json!({"classes": {"agent": "capacity.memory_pressure"}, "slots": {}}),
        );
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)), None);
        w.view.seen.insert("worker-2".into(), w.now);
        let job = job_of(&take(&mut w, "worker-2", &fake)).expect("granted");
        assert_eq!(job["id"], "job-a");
        assert!(
            job.get(crate::lease::SUSPEND_LIMIT_FIELD).is_none(),
            "worker-2 does not measure its sleep"
        );
    }

    /// A queued context-only answer of `run-1` on `harness`.
    fn question(w: &mut World, id: &str, harness: &str) {
        queued(w, id, "answer", json!(harness));
        let mut step = dict(&w.view.step(id).unwrap());
        step.insert("evidence_only".into(), json!(true));
        w.put_step(Value::Object(step));
    }

    /// Completes `job`, held by `worker` with the token its claim handed out, with `result`.
    fn complete(w: &mut World, worker: &str, job: &Value, result: Value, fake: &Fake) {
        let body = body(json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result}));
        let decision = crate::complete::complete_with(&mut w.ctx(), worker, &body, fake).expect("completed");
        w.commit(&decision);
    }

    fn selected(decision: &Decision) -> Value {
        decision
            .events
            .iter()
            .find(|e| e.event.kind_name() == "route.selected")
            .map(|e| e.event.payload()["data"].clone())
            .expect("route.selected")
    }

    fn isolation_failure() -> Value {
        json!({"ok": false, "summary": "Agent failed (runtime): Context-only harness exposed or attempted a tool",
            "error": "agent_failed", "data": {"failure": {"category": "runtime", "source": "isolation",
            "message": "Context-only harness exposed or attempted a tool; answer rejected"}}})
    }

    // RETRY-DISPLAY-01: an answer whose Codex session failed the context-only safety check on worker-1 cautions that
    // route, so the next question goes to Codex on worker-2 instead, and its route record says what was passed over.
    #[test]
    fn the_next_answer_avoids_a_route_that_failed_its_safety_check() {
        let mut w = world();
        let fake = Fake::default();
        question(&mut w, "job-1", "codex");
        let first = take(&mut w, "worker-1", &fake);
        let job = job_of(&first).expect("worker-1 is the first by id");
        assert_eq!(selected(&first)["reason"], "instant_answer_dispatch");
        complete(&mut w, "worker-1", &job, isolation_failure(), &fake);
        let held = crate::sched::route::caution(&w.view, "worker-1", "codex", w.now).expect("cautioned");
        assert_eq!(held["cause"], "isolation");
        assert_eq!(held["step_id"], "job-1");
        question(&mut w, "job-2", "codex");
        assert_eq!(
            job_of(&take(&mut w, "worker-1", &fake)),
            None,
            "worker-1 is passed over"
        );
        let second = take(&mut w, "worker-2", &fake);
        assert_eq!(job_of(&second).expect("worker-2 answers")["id"], "job-2");
        let route = selected(&second);
        assert_eq!(route["worker_id"], "worker-2");
        let passed = &route["passed_over"][0];
        assert_eq!(passed["worker_id"], "worker-1");
        assert_eq!(passed["machine"], "host-a");
        assert_eq!(passed["harness"], "codex");
        assert_eq!(passed["cause"], "isolation");
        assert!(
            passed["reason"]
                .as_str()
                .unwrap()
                .starts_with("Codex on host-a failed the context-only safety check recently"),
            "{passed}"
        );
        // Another agent on worker-1 is another route: a Claude question may still go there.
        question(&mut w, "job-3", "claude");
        let third = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&third).expect("Claude on worker-1")["id"], "job-3");
        assert!(selected(&third).get("passed_over").is_none());
    }

    // RETRY-DISPLAY-01: a caution never leaves a step unplaceable. When the cautioned route is the only one that can
    // take the step, it still takes it, and nothing is said to be passed over.
    #[test]
    fn a_cautioned_route_that_is_the_only_one_still_takes_the_step() {
        let mut w = world();
        let fake = Fake::default();
        let mut claude_only = dict(&w.view.worker("worker-2").unwrap());
        claude_only.insert("harnesses".into(), json!(["claude"]));
        w.view.put(&crate::lease::typed::<Worker>(&claude_only));
        let auth = json!({"ok": false, "summary": "Agent failed (authentication): unauthorized (401)",
            "error": "agent_failed", "data": {"failure": {"category": "authentication", "source": "stream"}}});
        let failed = json!({"id": "job-0", "run_id": "run-1", "stage": "plan", "harness": "codex",
            "worker_id": "worker-1"});
        let events = crate::sched::route::route_outcome(
            &w.view,
            &crate::lease::typed::<Step>(failed.as_object().unwrap()),
            auth.as_object().unwrap(),
            w.now,
        );
        w.view.apply_events(&events);
        assert!(crate::sched::route::caution(&w.view, "worker-1", "codex", w.now).is_some());
        question(&mut w, "job-1", "codex");
        assert_eq!(job_of(&take(&mut w, "worker-2", &fake)), None, "worker-2 runs no Codex");
        let decision = take(&mut w, "worker-1", &fake);
        assert_eq!(job_of(&decision).expect("the only route")["worker_id"], "worker-1");
        assert!(selected(&decision).get("passed_over").is_none());
    }

    // RETRY-DISPLAY-01: a cautioned route gets work again once it succeeds again, or once the caution's 30 minutes
    // pass.
    #[test]
    fn a_cautioned_route_is_trusted_again_after_a_success_or_the_cooldown() {
        let mut w = world();
        let fake = Fake::default();
        question(&mut w, "job-1", "codex");
        let job = job_of(&take(&mut w, "worker-1", &fake)).expect("granted");
        complete(&mut w, "worker-1", &job, isolation_failure(), &fake);
        // worker-2 is away: worker-1 is the only route, takes the next question and answers it.
        w.view.seen.remove("worker-2");
        question(&mut w, "job-2", "codex");
        let job = job_of(&take(&mut w, "worker-1", &fake)).expect("the only route");
        complete(
            &mut w,
            "worker-1",
            &job,
            json!({"ok": true, "summary": "The answer"}),
            &fake,
        );
        assert!(
            crate::sched::route::caution(&w.view, "worker-1", "codex", w.now).is_none(),
            "cleared"
        );
        // With worker-2 back, worker-1 is no longer passed over.
        w.view.seen.insert("worker-2".into(), w.now);
        question(&mut w, "job-3", "codex");
        let job = job_of(&take(&mut w, "worker-1", &fake)).expect("trusted again");
        assert_eq!(job["id"], "job-3");
        // A new caution, then the cooldown: worker-1 gets work again once 30 minutes have passed.
        complete(&mut w, "worker-1", &job, isolation_failure(), &fake);
        question(&mut w, "job-4", "codex");
        assert_eq!(job_of(&take(&mut w, "worker-1", &fake)), None, "passed over again");
        w.advance(crate::sched::route::CAUTION_S as f64);
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        let job = job_of(&take(&mut w, "worker-1", &fake)).expect("the cooldown passed");
        assert_eq!(job["id"], "job-4");
    }
}
