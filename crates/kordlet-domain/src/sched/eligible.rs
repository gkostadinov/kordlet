//! Worker eligibility: v1 `_eligible` (`controller.py:483-549`) and the gates it reads.
//!
//! The port works on the v1 documents (`to_v1()`), because v1's rules are written against dicts: a missing key and a
//! `null` one read the same through `.get`, truthiness decides most tests, and `x in list` compares JSON values. The
//! typed entities are converted once per call.
//!
//! Inputs v1 reads beyond the step and the workers:
//!
//! - the run's work-block reason (`ci_recovery.run_block_reason`, which starts with
//!   `task_management.run_block_reason`), ported here as [`work_block_reason`] because eligibility is its first
//!   reader;
//! - node enrollment (`management._node_allows`), [`node_allows`];
//! - the publication scope of a merge worker (`management.publication_scope`), [`publication_scope`];
//! - the private-history scope of an evidence worker (`session_history.private_scope_allows`),
//!   [`private_scope_allows`].
//!
//! A worker's last contact is `View::worker_seen` (v2 keeps it out of the journal) or the document's `last_seen`,
//! whichever is later: the claim refreshes the caller's contact before it scans the queue (`controller.py:721-722`),
//! and a caller that has not committed that `LeaseOp::Seen` yet passes the worker with `last_seen` set.

use std::collections::BTreeMap;

use kordlet_types::TsUs;
use serde_json::{Map, Value};

use crate::config::{Config, effective_projects};
use crate::entities::run::{Run, V1Entity, truthy};
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::view::View;

use self::py::{NULL, as_f64, contains, field, is_false, is_true, map_of, py_int, py_str, strs};

/// v1's cap on the per-run parallel limit (`controller.py:497`): `min(8, max(1, max_parallel))`.
pub const MAX_PARALLEL_CAP: i64 = 8;
/// v1's default `max_parallel` (`controller.py:497`).
pub const DEFAULT_MAX_PARALLEL: i64 = 2;
/// v1 `ci_recovery.WINDOW` (`swarmhub/ci_recovery.py:21`): 72 hours, in seconds.
pub const CI_RECOVERY_WINDOW_S: f64 = 72.0 * 60.0 * 60.0;
/// The capability a worker needs to publish pull requests (`swarmhub/management.py:44`).
pub const PR_MERGE_CAPABILITY: &str = "github-pr-merge-v1";
/// PR-OPEN-CAPABILITY-01: the capability of a worker that can open a pull request and merge nothing (a step whose
/// `publish_mode` is `pull_request_only`). A worker built before that mode existed advertises only
/// [`PR_MERGE_CAPABILITY`] and would ignore the mode and merge, so it is never sent such a step.
pub const PR_OPEN_CAPABILITY: &str = "github-pr-open-v1";

/// Whether one worker may take one step now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    /// It may. `preferred` is false when the step failed on this worker before: v1 keeps such a worker only when no
    /// other worker is eligible (`controller.py:548-549`), so `Eligible { preferred: false }` is answered only then.
    Eligible { preferred: bool },
    /// It may not, and why.
    Ineligible { reason: String },
}

/// An exception v1 lets propagate out of `_eligible`: the claim request fails with it. `class` is the Python class
/// name (`ValueError`, `KeyError`, `TypeError`, `ConfigError`), which is the decision; `message` is context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raised {
    pub class: &'static str,
    pub message: String,
}

impl Raised {
    pub(crate) fn new(class: &'static str, message: impl Into<String>) -> Raised {
        Raised {
            class,
            message: message.into(),
        }
    }
}

/// v1 `interactive_job` (`controller.py:36-37`): a question answered from recorded evidence.
pub fn interactive_job(job: &Value) -> bool {
    field(job, "stage").as_str() == Some("answer") && is_true(field(job, "evidence_only"))
}

/// v1 `after_completion` (`controller.py:40-42`): questions and environment deploys may run on a finished task.
pub fn after_completion(job: &Value) -> bool {
    field(job, "stage").as_str() == Some("answer") || truthy(field(job, "environment"))
}

/// v1 `_eligible` for one worker, against every worker the view holds and the running steps.
///
/// `Eligible` exactly when v1's list contains the worker.
///
/// Where v1 raises (project not enrolled, invalid CI lineage, unknown card), this per-worker seam answers
/// `Ineligible` with v1's text, so a claim returns no job instead of v1's error response. That is a deliberate,
/// fail-closed difference; [`eligible_workers`] and [`eligible_among`] keep v1's error as [`Raised`] for a caller
/// that must surface it. Each call rebuilds the candidate pool from the view; a scan over many workers should call
/// [`eligible_workers`] once per step instead.
pub fn eligible(view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> Eligibility {
    let Some(run) = view.run(step.run_id()) else {
        return Eligibility::Ineligible {
            reason: "the step's run is unknown".to_string(),
        };
    };
    let mut workers = view.workers();
    if !workers.iter().any(|w| w.id() == worker.id()) {
        workers.push(worker.clone());
    }
    let running = view.running_steps();
    let pool = Pool::new(view, config, now, step, &run, &running);
    let pool = match pool {
        Ok(p) => p,
        Err(raised) => return Eligibility::Ineligible { reason: raised.message },
    };
    let gate = match pool.gate() {
        Ok(gate) => gate,
        Err(raised) => return Eligibility::Ineligible { reason: raised.message },
    };
    if let Some(reason) = gate {
        return Eligibility::Ineligible { reason };
    }
    let docs: Vec<Value> = workers.iter().map(V1Entity::to_v1).collect();
    let mine = worker.to_v1();
    if let Err(reason) = pool.worker_allows(&mine) {
        return Eligibility::Ineligible { reason };
    }
    let failed = pool.failed(worker.id());
    if failed {
        let other = docs
            .iter()
            .filter(|w| field(w, "id").as_str() != Some(worker.id()))
            .any(|w| !pool.failed(field(w, "id").as_str().unwrap_or_default()) && pool.worker_allows(w).is_ok());
        if other {
            return Eligibility::Ineligible {
                reason: "the step failed on this worker before and another worker is eligible".to_string(),
            };
        }
    }
    Eligibility::Eligible { preferred: !failed }
}

/// Where the controller keeps its custody isolation fact for the deciders: a volatile value (`custody`/`controller`/
/// `isolation`), `{"isolation": "isolated" | "shared_user", "reason"}`, written with the journaled fact by
/// `kordlet_controller::release::record_custody` at every check, so the deciders read it through their view.
pub const CUSTODY_KIND: kordlet_types::EntityKind = kordlet_types::EntityKind::new("custody");
/// The volatile id of the custody fact.
pub const CUSTODY_ID: &str = "controller";
/// The volatile key of the custody fact.
pub const CUSTODY_FACT: &str = "isolation";

/// Whether the controller's custody is isolated now, as its last check found.
pub fn custody_isolated(view: &dyn View) -> bool {
    view.volatile(CUSTODY_KIND, CUSTODY_ID, CUSTODY_FACT)
        .is_some_and(|f| f.get("isolation").and_then(Value::as_str) == Some("isolated"))
}
/// How long a worker's canary pass holds for a replay (`kordlet_worker::canary::FRESH_US`).
pub const REPLAY_CANARY_FRESH_US: i64 = 24 * 3_600 * 1_000_000;
/// How old the beat that attested it may be.
pub const REPLAY_ATTESTATION_MAX_AGE_US: i64 = 60 * 1_000_000;
/// The systems a replay runs on: the ones with an enforced egress proxy and an OS sandbox
/// (`kordlet_eval::replay::runner::REPLAY_OS`).
pub const REPLAY_OS: &[&str] = &["macos", "linux"];

/// The setting the owner's login uid on each enrolled worker's host is kept in: `{"<worker id>": uid}`, the controller's
/// own record, set by the owner (`command::system::Cmd::SetReplayOwnerUid`), never taken from a worker. It is keyed by
/// the enrolled worker id, which the worker's credential binds, not by the machine name a worker states about itself.
/// A replay worker must attest a uid other than the one recorded for it.
pub const REPLAY_OWNER_UIDS: &str = "replay_owner_uids";

/// Whether `worker_id` may take a candidate replay step at `now`: only while the controller's custody is isolated
/// (nothing runs where custody is `shared_user`, nor before the fact is known), and only on a worker whose last beat,
/// at most a minute old, attested a replay system that its registration names too (an `os:<name>` capability),
/// egress enforcement, a canary pass that is still fresh, and that it runs as a dedicated OS user with no credential
/// of its own, whose uid is not the owner's login user's on its host as the controller records it
/// ([`REPLAY_OWNER_UIDS`]). The model-turn route checks this again for every turn. The worker attests this itself: a
/// holder of a worker's token could attest falsely, so replays trust enrolled workers (`docs/v2/security.md`).
pub fn replay_allows(view: &dyn View, worker_id: &str, now: TsUs) -> Result<(), String> {
    if !custody_isolated(view) {
        return Err("replays run only while custody is isolated".to_string());
    }
    let attested = view
        .volatile(
            crate::command::link::LINK,
            worker_id,
            crate::command::link::REPLAY_ATTESTED,
        )
        .ok_or("the worker attests nothing for replays")?;
    let at = attested.get("at").and_then(Value::as_i64).unwrap_or(i64::MIN);
    if now.0.saturating_sub(at) > REPLAY_ATTESTATION_MAX_AGE_US {
        return Err("the worker's replay attestation is stale".to_string());
    }
    let os = attested.get("os").and_then(Value::as_str).unwrap_or_default();
    if !REPLAY_OS.contains(&os) {
        return Err("replays run only on macOS and Linux".to_string());
    }
    let registered = view.worker(worker_id).map(|w| w.to_v1()).unwrap_or_default();
    let names_os = registered
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|c| c.iter().any(|c| c.as_str() == Some(&format!("os:{os}"))));
    if !names_os {
        return Err("the worker's registration does not name the system it attests".to_string());
    }
    if attested.get("dedicated_user") != Some(&Value::Bool(true)) {
        return Err("the worker does not run as a dedicated user".to_string());
    }
    // The owner's own login user is never a replay's, whatever the worker's configuration says: the controller keeps
    // the owner's uid on each enrolled worker's host itself ([`REPLAY_OWNER_UIDS`], keyed by the enrolled worker id,
    // which its credential binds, never by the machine name the worker states), and a worker it has none for runs no
    // replay.
    let uid = attested
        .get("uid")
        .and_then(Value::as_u64)
        .ok_or("the worker attests no OS user")?;
    let owner = view
        .setting(REPLAY_OWNER_UIDS)
        .and_then(|s| s.get(worker_id).and_then(Value::as_u64))
        .ok_or("the controller has no record of the owner's user on the worker's host")?;
    if uid == owner {
        return Err("the worker runs as the owner's login user".to_string());
    }
    if attested.get("egress_enforced") != Some(&Value::Bool(true)) {
        return Err("the worker does not attest egress enforcement".to_string());
    }
    let canary = attested.get("canary_at_us").and_then(Value::as_i64);
    if !canary.is_some_and(|c| c <= now.0 && now.0 - c < REPLAY_CANARY_FRESH_US) {
        return Err("the worker has no fresh canary pass".to_string());
    }
    Ok(())
}

/// v1 `_eligible(job, run, workers, jobs)` over every worker of the view and the running steps: the eligible
/// workers in the view's order, the ones the step has not failed on first-and-only when there are any.
pub fn eligible_workers(view: &dyn View, step: &Step, config: &Config, now: TsUs) -> Result<Vec<Worker>, Raised> {
    let Some(run) = view.run(step.run_id()) else {
        return Ok(Vec::new());
    };
    eligible_among(view, config, now, step, &run, &view.workers(), &view.running_steps())
}

/// v1 `_eligible(job, run, workers, jobs)` with the lists the caller passes, as v1's callers do: the claim passes
/// every worker and every job; the unavailable-harness fallback passes no jobs, so capacity is not counted
/// (`controller.py:574`). Only running jobs are counted, so `jobs` may hold just those.
pub fn eligible_among(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    step: &Step,
    run: &Run,
    workers: &[Worker],
    jobs: &[Step],
) -> Result<Vec<Worker>, Raised> {
    let pool = Pool::new(view, config, now, step, run, jobs)?;
    if pool.gate()?.is_some() {
        return Ok(Vec::new());
    }
    let eligible: Vec<&Worker> = workers
        .iter()
        .filter(|w| pool.worker_allows(&w.to_v1()).is_ok())
        .collect();
    let preferred: Vec<&Worker> = eligible.iter().copied().filter(|w| !pool.failed(w.id())).collect();
    let chosen = if preferred.is_empty() { eligible } else { preferred };
    Ok(chosen.into_iter().cloned().collect())
}

/// The JSON form of [`eligible_among`]: the documents v1 reads, for callers that already hold them (the harness
/// fallback evaluates a modified copy of the step) and for the differential test.
pub fn eligible_docs(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    job: &Value,
    run: &Value,
    workers: &[Value],
    jobs: &[Value],
) -> Result<Vec<Value>, Raised> {
    let pool = Pool::from_docs(view, config, now, job.clone(), run.clone(), jobs)?;
    if pool.gate()?.is_some() {
        return Ok(Vec::new());
    }
    let eligible: Vec<&Value> = workers.iter().filter(|w| pool.worker_allows(w).is_ok()).collect();
    let preferred: Vec<&Value> = eligible
        .iter()
        .copied()
        .filter(|w| !pool.failed(field(w, "id").as_str().unwrap_or_default()))
        .collect();
    let chosen = if preferred.is_empty() { eligible } else { preferred };
    Ok(chosen.into_iter().cloned().collect())
}

/// One evaluation of `_eligible`: the step, its run, the project policy and the running jobs.
struct Pool<'a> {
    view: &'a dyn View,
    config: &'a Config,
    now: TsUs,
    job: Value,
    run: Value,
    running: Vec<Value>,
    projects: BTreeMap<String, Value>,
}

impl<'a> Pool<'a> {
    fn new(
        view: &'a dyn View,
        config: &'a Config,
        now: TsUs,
        step: &Step,
        run: &Run,
        jobs: &[Step],
    ) -> Result<Pool<'a>, Raised> {
        let docs: Vec<Value> = jobs.iter().map(V1Entity::to_v1).collect();
        Pool::from_docs(view, config, now, step.to_v1(), run.to_v1(), &docs)
    }

    fn from_docs(
        view: &'a dyn View,
        config: &'a Config,
        now: TsUs,
        job: Value,
        run: Value,
        jobs: &[Value],
    ) -> Result<Pool<'a>, Raised> {
        let running = jobs
            .iter()
            .filter(|j| field(j, "status").as_str() == Some("running"))
            .cloned()
            .collect();
        Ok(Pool {
            view,
            config,
            now,
            job,
            run,
            running,
            projects: effective_projects(view, config),
        })
    }

    fn now_s(&self) -> f64 {
        self.now.0 as f64 / 1e6
    }

    fn evidence(&self) -> bool {
        is_true(field(&self.job, "evidence_only"))
    }

    fn interactive(&self) -> bool {
        interactive_job(&self.job)
    }

    /// A model call (`crate::model_call`): no project, no checkout, its own rules for who takes it.
    fn model_call(&self) -> bool {
        field(&self.job, "stage").as_str() == Some(kordlet_types::model_call::STAGE)
    }

    /// The project policy v1 reads: `config["projects"].get(project, {})` for evidence steps, `self.project(id)`
    /// (which raises for a project that is not enrolled) otherwise.
    fn policy(&self) -> Result<Value, Raised> {
        let project = field(&self.run, "project").as_str().unwrap_or_default();
        if self.model_call() {
            return Ok(Value::Object(Map::new()));
        }
        match self.projects.get(project) {
            Some(policy) => Ok(policy.clone()),
            None if self.evidence() => Ok(Value::Object(Map::new())),
            None => Err(Raised::new("ValueError", "Project is not enrolled")),
        }
    }

    fn failed(&self, worker_id: &str) -> bool {
        strs(field(&self.job, "failed_workers")).contains(&worker_id)
    }

    /// The checks of `_eligible` that do not depend on the worker (`controller.py:484-498`): `Some(reason)` when
    /// no worker is eligible.
    fn gate(&self) -> Result<Option<String>, Raised> {
        if let Some(reason) = work_block_reason(self.view, self.config, &self.run, self.now)? {
            return Ok(Some(reason));
        }
        let job = &self.job;
        if field(job, "stage").as_str() == Some("brainstorm") {
            let deadline = match job.get("brainstorm_wait_deadline") {
                None => f64::INFINITY,
                Some(v) => {
                    as_f64(v).ok_or_else(|| Raised::new("TypeError", "brainstorm_wait_deadline is not a number"))?
                }
            };
            if deadline <= self.now_s() {
                return Ok(Some("the brainstorm wait deadline passed".to_string()));
            }
            let project = field(&self.run, "project").as_str().unwrap_or_default();
            let policy = self
                .projects
                .get(project)
                .map(|p| field(p, "recovery"))
                .unwrap_or(&NULL);
            if truthy(field(job, "attempt")) && policy.is_object() && is_false(field(policy, "enabled")) {
                return Ok(Some("automatic recovery is disabled for this project".to_string()));
            }
        }
        if self.model_call()
            && let Some(reason) = crate::model_call::gate(self.view, self.config, &self.job, &self.running, self.now)
        {
            return Ok(Some(reason));
        }
        // A replay on a worker's login waits as a model call does: the backoff, `max_concurrent`, its deadline.
        if field(job, "stage").as_str() == Some(crate::entities::step::REPLAY_STAGE)
            && kordlet_types::model_call::login_replay(job)
            && let Some(reason) =
                crate::model_call::replay_gate(self.view, self.config, &self.job, &self.running, self.now)
        {
            return Ok(Some(reason));
        }
        let evidence = self.evidence();
        if evidence
            && (field(job, "stage").as_str() != Some("answer") || !truthy(field(job, "evidence_context_sha256")))
        {
            return Ok(Some("an evidence-only step must be a sealed answer".to_string()));
        }
        let policy = self.policy()?;
        if !self.interactive() {
            let run_id = field(&self.run, "id");
            let active = self
                .running
                .iter()
                .filter(|j| field(j, "run_id") == run_id && !interactive_job(j))
                .count() as i64;
            let max_parallel = match policy.get("max_parallel") {
                None => DEFAULT_MAX_PARALLEL,
                Some(v) => py_int(v)?,
            };
            let limit = MAX_PARALLEL_CAP.min(max_parallel.max(1));
            if active >= limit {
                return Ok(Some(format!("the run already has {active} of {limit} steps running")));
            }
        }
        Ok(None)
    }

    /// The per-worker loop body of `_eligible` (`controller.py:499-547`), in v1's order.
    fn worker_allows(&self, w: &Value) -> Result<(), String> {
        let job = &self.job;
        let policy = self.policy().map_err(|r| r.message)?;
        let id = field(w, "id").as_str().unwrap_or_default();
        let stage = field(job, "stage").as_str().unwrap_or_default();
        // RUN-MODE-01: a machine in bypass mode runs no session that needs Kordlet's OS profile to read only what it
        // is given (a model call's workspace, a replay's session on the worker's own login, which runs as a model
        // call) and no API-loop session (which never runs unconfined): such a step waits for a machine in system mode
        // instead of being sent where it would be refused. A context-only answer may run there (owner, 2026-11-27):
        // its CLI gets no tools, no repository and no MCP servers, so it reads only the context it is given. A
        // private-history answer does not: its prompt carries an archive excerpt, which the CLI's own user
        // configuration (hooks, settings) would see without the private CLI home only Kordlet's profile brings.
        if crate::command::system::machine_run_mode(self.view, id, w).map(|m| m.0) == Some("bypass")
            && (self.model_call()
                || (self.evidence() && truthy(field(job, "private_context_ref")))
                || kordlet_types::model_call::login_replay(job)
                || field(job, "harness").as_str() == Some("api-loop"))
        {
            return Err("the machine runs in bypass mode, and this step needs Kordlet's OS sandbox".to_string());
        }
        if stage == crate::entities::step::REPLAY_STAGE {
            replay_allows(self.view, id, self.now)?;
            // On a worker's login: also allowlisted, opted in and attested as a model-call worker.
            if kordlet_types::model_call::login_replay(job) {
                crate::model_call::login_worker(
                    self.view,
                    self.config,
                    field(map_of(field(job, "replay_job")), "model")
                        .get("harness")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    w,
                    self.now,
                )?;
            }
        }
        if self.model_call() {
            // A model call is no project's work: the allowlist, the worker's opt-in and the controller's host decide.
            return crate::model_call::worker_allows(self.view, self.config, job, w, &self.running, self.now);
        }
        if stage == "merge" && truthy(field(&policy, "managed")) {
            let policy_name = field(&policy, "merge_policy");
            let scope = publication_scope(w, field(&policy, "github_repo"), policy_name.as_str());
            // EMPTY-TARGET-PR-01: a step that only opens a pull request merges into nothing, so the worker's scope
            // for the repository and policy is enough; the run's publication authority checks its destination.
            let pr_only = crate::publication::state::pull_request_only(job)
                && crate::publication::state::pull_request_only(&self.run);
            let allowed =
                scope.is_some_and(|s| pr_only || contains(field(&s, "branches"), field(job, "target_branch")));
            if !allowed {
                return Err("the worker has no publication scope for this repository and branch".to_string());
            }
            // PR-OPEN-CAPABILITY-01: a step or run that only opens a pull request goes only to a worker that
            // implements that mode; an older one would ignore the mode and merge.
            let opens_only = crate::publication::state::pull_request_only(job)
                || crate::publication::state::pull_request_only(&self.run);
            if opens_only && !strs(field(w, "capabilities")).contains(&PR_OPEN_CAPABILITY) {
                return Err("the worker cannot open a pull request without merging".to_string());
            }
            // PUBLISHER-PIN-QUEUED-01: a project that names its publisher sends its merges to that machine only, also
            // one queued without a pin, so another machine is never offered a merge the publication authority would
            // refuse at the claim (and end with an error).
            let publisher = field(&policy, "merge_worker");
            if truthy(publisher) && publisher.as_str() != Some(id) {
                return Err("the project names another publisher".to_string());
            }
        }
        let target = field(map_of(field(job, "recovery_target")), "worker_id");
        if !target.is_null() && target.as_str() != Some(id) {
            return Err("recovery targets another worker".to_string());
        }
        let stage_worker = field(map_of(field(&policy, "stage_workers")), stage);
        if truthy(stage_worker) && stage_worker.as_str() != Some(id) {
            return Err("the project pins this stage to another worker".to_string());
        }
        let requirements = map_of(field(job, "requirements"));
        let pinned = field(requirements, "worker_id");
        if truthy(pinned) && pinned.as_str() != Some(id) {
            return Err("the step requires another worker".to_string());
        }
        let machines = field(requirements, "machines");
        if truthy(machines) && !contains(machines, field(w, "machine")) {
            return Err("the step requires another machine".to_string());
        }
        let offered = items(field(w, "capabilities"));
        if !items(field(requirements, "capabilities"))
            .iter()
            .all(|c| offered.contains(c))
        {
            return Err("the worker lacks a required capability".to_string());
        }
        let harnesses = if self.evidence() {
            let node = self
                .view
                .node(id)
                .map(|n| n.to_v1())
                .unwrap_or(Value::Object(Map::new()));
            let answer_workers = if field(&self.run, "kind").as_str() == Some("session_history") {
                field(
                    map_of(self.config.get("session_history").unwrap_or(&NULL)),
                    "answer_workers",
                )
            } else {
                self.config.get("evidence_answer_workers").unwrap_or(&NULL)
            };
            let id_value = Value::String(id.to_string());
            if !contains(answer_workers, &id_value)
                || !contains(field(job, "evidence_workers"), &id_value)
                || !is_true(field(w, "evidence_answers"))
                || is_false(field(&node, "enabled"))
                || truthy(field(&node, "revoked"))
            {
                return Err("the worker does not answer from evidence for this step".to_string());
            }
            if (field(&self.run, "kind").as_str() == Some("session_history") || truthy(field(job, "history_project")))
                && !private_scope_allows(self.view, self.config, w, &self.run, job)
            {
                return Err("the worker's private history scope does not cover this step".to_string());
            }
            field(w, "evidence_harnesses")
        } else {
            let project = field(job, "project");
            if !node_allows(self.view, self.config, id, project.as_str()) || !contains(field(w, "projects"), project) {
                return Err("the worker is not enrolled for this project".to_string());
            }
            field(w, "harnesses")
        };
        match last_seen(self.view, w) {
            Some(seen) if self.now_s() - seen <= self.config.fresh_seconds as f64 => {}
            _ => return Err("the worker is offline".to_string()),
        }
        let harness = field(job, "harness");
        if truthy(harness) && !contains(harnesses, harness) {
            return Err(format!("the worker does not offer {}", py_str(harness)));
        }
        // COMPUTER-USE-REQUEST-01: a step that asks for computer use goes only to a machine whose checked level for its
        // agent covers it and that settles its apps and sites before the session starts.
        crate::sched::fallback::computer_use_covers(self.view, job, w, self.now)?;
        let deploy_worker = if truthy(field(job, "environment")) {
            let environments = map_of(field(&policy, "environments"));
            let env = field(job, "environment").as_str().unwrap_or_default();
            field(map_of(field(environments, env)), "deploy_worker")
        } else {
            field(&policy, "deploy_worker")
        };
        if stage == "deploy" && truthy(deploy_worker) && deploy_worker.as_str() != Some(id) {
            return Err("the project deploys from another worker".to_string());
        }
        let mut capacity = as_f64(field(w, "capacity")).unwrap_or(0.0);
        // The owner's limit for the machine (`max_jobs`, see `nodes::set`) lowers what the worker offers, never
        // raises it.
        if let Some(limit) = crate::nodes::machine_limit(self.view, id) {
            capacity = capacity.min(limit as f64);
        }
        let mine = self
            .running
            .iter()
            .filter(|j| field(j, "worker_id").as_str() == Some(id));
        if truthy(field(w, "interactive_lane")) {
            let interactive = self.interactive();
            let busy = mine.filter(|j| interactive_job(j) == interactive).count() as f64;
            let slots = if interactive { 1.0 } else { capacity };
            if busy >= slots {
                return Err("the worker's lane is full".to_string());
            }
        } else if mine.count() as f64 >= capacity {
            return Err("the worker is at capacity".to_string());
        }
        Ok(())
    }
}

/// The items of a JSON list; anything else has none.
fn items(value: &Value) -> Vec<&Value> {
    value.as_array().map(|a| a.iter().collect()).unwrap_or_default()
}

/// A worker's last contact in epoch seconds: the later of `View::worker_seen` and the document's `last_seen`.
pub(crate) fn last_seen(view: &dyn View, worker: &Value) -> Option<f64> {
    let id = field(worker, "id").as_str().unwrap_or_default();
    let doc = as_f64(field(worker, "last_seen"));
    let seen = view.worker_seen(id).map(|t| t.0 as f64 / 1e6);
    match (doc, seen) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// v1 `management._node_allows(worker_id, project)` (`swarmhub/management.py:146-150`): a revoked or disabled node
/// takes no work; an enrolled node takes only its projects (all configured projects when it lists none).
pub fn node_allows(view: &dyn View, config: &Config, worker_id: &str, project: Option<&str>) -> bool {
    let node = view.node(worker_id).map(|n| n.to_v1());
    if let Some(node) = &node
        && (truthy(field(node, "revoked")) || is_false(field(node, "enabled")))
    {
        return false;
    }
    let Some(project) = project.filter(|p| !p.is_empty()) else {
        return true;
    };
    let Some(node) = node.filter(truthy) else {
        return true;
    };
    match node.get("projects") {
        Some(listed) => contains(listed, &Value::String(project.to_string())),
        None => effective_projects(view, config).contains_key(project),
    }
}

/// The setting v1 keeps a card's Trash state in (`task_management.lifecycle`).
fn lifecycle(view: &dyn View, card_id: &Value) -> Result<Value, Raised> {
    let Some(card_id) = card_id.as_str() else {
        return Err(Raised::new(
            "TypeError",
            "can only concatenate str to the task lifecycle key",
        ));
    };
    Ok(view
        .setting(&format!("task_lifecycle:{card_id}"))
        .unwrap_or(Value::Object(Map::new())))
}

/// v1 `config.identifier` (`swarmhub/config.py:27-30`): `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
pub fn is_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && value.chars().count() <= 96
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// v1 `board._raw(card_id)` without the lifecycle overlay: the card document, `Ok(None)` for an unknown card (v1's
/// `KeyError`), or v1's `ConfigError` for an id that is not an identifier.
fn raw_card(view: &dyn View, card_id: &Value) -> Result<Option<Value>, Raised> {
    match card_id.as_str() {
        Some(id) if is_identifier(id) => Ok(view.card(id).map(|c| c.to_v1())),
        _ => Err(Raised::new("ConfigError", "Invalid card id")),
    }
}

/// v1 `ci_recovery.run_block_reason(c, run)` (`swarmhub/ci_recovery.py:162-182`), which starts with
/// `task_management.run_block_reason` (`swarmhub/task_management.py:38-70`): why a run may not get new work, or
/// `None`. `Err` is an exception v1 lets propagate.
pub fn work_block_reason(view: &dyn View, config: &Config, run: &Value, now: TsUs) -> Result<Option<String>, Raised> {
    if let Some(reason) = lifecycle_block_reason(view, run)? {
        return Ok(Some(reason));
    }
    if !truthy(field(run, "ci_recovery_root_run_id")) {
        return Ok(None);
    }
    let root_id = field(run, "ci_recovery_root_run_id").as_str().unwrap_or_default();
    let root = view
        .run(root_id)
        .map(|r| r.to_v1())
        .filter(|root| field(root, "project") == field(run, "project"))
        .ok_or_else(|| Raised::new("ValueError", "Invalid CI recovery lineage"))?;
    let root_key = field(&root, "id").as_str().unwrap_or_default();
    let state = view
        .setting(&format!("ci_recovery:{root_key}"))
        .unwrap_or(Value::Object(Map::new()));
    let now_s = now.0 as f64 / 1e6;
    if field(run, "status").as_str() != Some("completed") && truthy(field(&state, "attempts")) {
        let first = match state.get("first_failure_at") {
            None => now_s,
            Some(v) => as_f64(v).ok_or_else(|| Raised::new("TypeError", "first_failure_at is not a number"))?,
        };
        if now_s - first > CI_RECOVERY_WINDOW_S {
            return Ok(Some(
                "CI recovery reached its 72-hour bound; saved checkpoints require owner review".to_string(),
            ));
        }
    }
    let card = if truthy(field(&root, "card_id")) {
        raw_card(view, field(&root, "card_id"))?.ok_or_else(|| Raised::new("KeyError", "Unknown card"))?
    } else {
        Value::Object(Map::new())
    };
    let has_card = truthy(&card);
    if has_card && field(&card, "run_id") != field(&root, "id") {
        return Ok(Some(
            "The original card now has a different workflow; the historical CI repair is paused".to_string(),
        ));
    }
    if field(run, "recovery_kind").as_str() != Some("destination_update") {
        // Python evaluates the innermost default first: the project lookup raises even when the card decides.
        let project = field(&root, "project").as_str().unwrap_or_default();
        let policy = effective_projects(view, config)
            .remove(project)
            .ok_or_else(|| Raised::new("ValueError", "Project is not enrolled"))?;
        let autofix = card
            .get("ci_autofix")
            .or_else(|| root.get("ci_autofix"))
            .or_else(|| policy.get("ci_autofix"))
            .cloned()
            .unwrap_or(Value::Bool(true));
        if !is_true(&autofix) {
            return Ok(Some(
                "CI auto-fix is disabled for the original task; the saved repair checkpoint is paused".to_string(),
            ));
        }
    }
    if has_card
        && (field(&card, "target_branch") != field(run, "target_branch")
            || !matches!(field(&card, "completion_action").as_str(), Some("merge" | "deploy")))
    {
        return Ok(Some(
            "The original task publication policy or destination changed; reconcile the saved CI repair".to_string(),
        ));
    }
    if truthy(field(&card, "assignment_explicit")) && field(&card, "assignee") != field(run, "assignee") {
        return Ok(Some(
            "The original task assignment changed; reconcile the saved CI repair before dispatch".to_string(),
        ));
    }
    Ok(None)
}

/// v1 `task_management.run_block_reason` (`swarmhub/task_management.py:38-70`).
fn lifecycle_block_reason(view: &dyn View, run: &Value) -> Result<Option<String>, Raised> {
    if truthy(field(run, "task_deleted")) {
        return Ok(Some(
            "This task was deleted. Restore its card and explicitly restart to create new work.".to_string(),
        ));
    }
    if truthy(field(run, "task_dependency_blocked")) {
        return Ok(Some("A prerequisite was deleted during this run. Explicitly restart its card after the prerequisite is restored and complete.".to_string()));
    }
    let root_id = field(run, "ci_recovery_root_run_id");
    let root_card = field(run, "ci_recovery_root_card_id");
    if truthy(root_id) || truthy(root_card) {
        let key = if truthy(root_id) {
            root_id.as_str().unwrap_or_default()
        } else {
            ""
        };
        let root = view.run(key).map(|r| r.to_v1());
        let lineage_ok = root.as_ref().is_some_and(|root| {
            field(root, "id") != field(run, "id")
                && field(root, "project") == field(run, "project")
                && field(root, "card_id") == root_card
        });
        let Some(root) = root.filter(|_| lineage_ok) else {
            return Ok(Some(
                "CI recovery task lineage requires owner reconciliation.".to_string(),
            ));
        };
        let state = lifecycle(view, root_card)?;
        if truthy(field(&root, "task_deleted"))
            || truthy(field(&state, "deleted_at"))
            || truthy(field(&state, "restore_paused"))
        {
            return Ok(Some(
                "The original CI task was deleted or restored paused. Explicitly restart its card before further work."
                    .to_string(),
            ));
        }
    }
    let card_id = if truthy(field(run, "card_id")) {
        field(run, "card_id")
    } else {
        field(run, "source_card_id")
    };
    if !truthy(card_id) {
        return Ok(None);
    }
    let state = lifecycle(view, card_id)?;
    if truthy(field(&state, "deleted_at")) {
        return Ok(Some(
            "This task is in Trash. Restore it before requesting further work.".to_string(),
        ));
    }
    if truthy(field(&state, "restore_paused")) {
        return Ok(Some(
            "This task was restored paused. Explicitly restart its card before requesting work.".to_string(),
        ));
    }
    let Some(card) = raw_card(view, card_id)? else {
        return Ok(None);
    };
    if let Some(prerequisites) = field(&card, "depends_on_cards").as_array() {
        for prerequisite in prerequisites {
            if truthy(field(&lifecycle(view, prerequisite)?, "deleted_at")) {
                return Ok(Some(
                    "A prerequisite task is in Trash. Restore and complete it before continuing.".to_string(),
                ));
            }
        }
    }
    Ok(None)
}

/// v1 `github_api.branch_name` (`swarmhub/github_api.py:21-28`): a safe git branch name, or v1's error text.
pub fn branch_name(value: &Value) -> Result<String, String> {
    const INVALID: &str = "Invalid target branch";
    let Some(text) = value.as_str() else {
        return Err(INVALID.to_string());
    };
    let length = text.chars().count();
    if !(1..=240).contains(&length)
        || text.starts_with(['-', '/', '.'])
        || text.ends_with('/')
        || text.ends_with('.')
        || text.ends_with(".lock")
    {
        return Err(INVALID.to_string());
    }
    if text
        .chars()
        .any(|c| (c as u32) <= 32 || c as u32 == 127 || "~^:?*[\\".contains(c))
        || text.contains("..")
        || text.contains("@{")
        || text.contains("//")
        || text == "@"
    {
        return Err(INVALID.to_string());
    }
    if text
        .split('/')
        .any(|part| part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(INVALID.to_string());
    }
    Ok(text.to_string())
}

/// The repository form v1's `projects.normalize_repo` leaves unchanged (`swarmhub/projects.py:133-150`):
/// `owner/name`, each part `[A-Za-z0-9][A-Za-z0-9_.-]{0,99}`, neither `.` nor `..`, and no `.git` suffix.
pub fn is_normal_repo(value: &str) -> bool {
    fn part(p: &str) -> bool {
        let mut chars = p.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
            && p.len() <= 100
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    }
    let mut parts = value.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    part(owner) && part(name) && !value.ends_with(".git")
}

/// v1 `management.publication_scopes` (`swarmhub/management.py:18-39`): the validated scopes, or v1's error text.
pub fn publication_scopes(value: &Value) -> Result<Vec<Value>, String> {
    let Some(list) = value.as_array().filter(|l| l.len() <= 32) else {
        return Err("Invalid publication scopes".to_string());
    };
    let mut clean = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in list {
        let Some(map) = item.as_object() else {
            return Err("Publication scopes accept only repository, branches and policy".to_string());
        };
        if map.len() != 3 || !["repo", "branches", "policy"].iter().all(|k| map.contains_key(*k)) {
            return Err("Publication scopes accept only repository, branches and policy".to_string());
        }
        let repo = match map["repo"].as_str() {
            Some(r) if is_normal_repo(r) && r.chars().count() <= 201 => py::casefold(r),
            _ => return Err("Invalid publication repository".to_string()),
        };
        let policy = map["policy"].as_str();
        let branches = map["branches"].as_array();
        let valid_branches = branches.is_some_and(|b| (1..=100).contains(&b.len()));
        if seen.contains(&repo) || !matches!(policy, Some("pull_request" | "protected_pr")) || !valid_branches {
            return Err("Invalid publication scope".to_string());
        }
        let mut names: Vec<String> = Vec::new();
        for branch in branches.into_iter().flatten() {
            let name = branch_name(branch)?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        clean.push(serde_json::json!({"repo": repo, "branches": names, "policy": policy}));
        seen.push(repo);
    }
    Ok(clean)
}

/// v1 `management.publication_scope(worker, repo, policy)` (`swarmhub/management.py:42-51`): the worker's scope for
/// exactly this repository (and policy, when given), never a global capability.
pub fn publication_scope(worker: &Value, repo: &Value, policy: Option<&str>) -> Option<Value> {
    if !strs(field(worker, "capabilities")).contains(&PR_MERGE_CAPABILITY) {
        return None;
    }
    let empty = Value::Array(Vec::new());
    let scopes = publication_scopes(worker.get("publication_scopes").unwrap_or(&empty)).ok()?;
    let wanted = py::casefold(&py_str(repo));
    scopes.into_iter().find(|item| {
        field(item, "repo").as_str() == Some(wanted.as_str())
            && policy.is_none_or(|p| field(item, "policy").as_str() == Some(p))
    })
}

/// v1 `session_history.private_scope_allows(c, worker, run, job)` (`swarmhub/session_history.py:154-169`): an
/// evidence worker may read a private history session only through an owner grant binding the session's project
/// directory on its machine.
pub fn private_scope_allows(view: &dyn View, config: &Config, worker: &Value, run: &Value, job: &Value) -> bool {
    if !is_true(field(worker, "private_history"))
        || field(job, "history_project") != field(run, "project")
        || !field(job, "private_context_ref").is_object()
    {
        return false;
    }
    let reference = field(job, "private_context_ref");
    let Ok(digest) = history::context_ref_digest(reference) else {
        return false;
    };
    if field(job, "private_context_ref_sha256").as_str() != Some(digest.as_str()) {
        return false;
    }
    let Ok(current) = history::path_key(field(reference, "project_path")) else {
        return false;
    };
    let worker_id = field(worker, "id").as_str().unwrap_or_default();
    for binding in history::grants(view, config, worker_id) {
        if field(&binding, "project") != field(run, "project")
            || field(&binding, "machine") != field(reference, "machine")
        {
            continue;
        }
        let Ok(bound) = history::path_key(field(&binding, "path")) else {
            // v1 catches the error for the whole check, not per binding.
            return false;
        };
        if current == bound
            || (is_true(field(&binding, "subtree"))
                && current.starts_with(&format!("{}/", bound.trim_end_matches('/'))))
        {
            return true;
        }
    }
    false
}

/// The private-history helpers `private_scope_allows` needs.
mod history {
    use serde_json::{Map, Value};

    use super::py::{self, field, is_false, strs};
    use crate::config::{Config, effective_projects};
    use crate::entities::run::truthy;
    use crate::view::View;

    const REF_FIELDS: [&str; 6] = [
        "session_key",
        "machine",
        "provider",
        "source_session_id",
        "project_path",
        "updated_at",
    ];

    /// v1 `session_history.grants(c, worker_id)` (`swarmhub/session_history.py:90-99`): the owner's history
    /// bindings this worker may read.
    pub(super) fn grants(view: &dyn View, config: &Config, worker_id: &str) -> Vec<Value> {
        let node = view
            .node(worker_id)
            .map(|n| n.to_v1())
            .unwrap_or(Value::Object(Map::new()));
        let session = config.get("session_history").cloned().unwrap_or(Value::Null);
        let allowed = strs(field(py::map_of(&session), "answer_workers"));
        if !allowed.contains(&worker_id) || truthy(field(&node, "revoked")) || is_false(field(&node, "enabled")) {
            return Vec::new();
        }
        // v1 recomputes `config["history_worker_projects"]` from the stored setting at start
        // (`projects._grant_history`); the setting is the effective value, the file's the fallback.
        let scope_map = view
            .setting("history_worker_projects")
            .or_else(|| config.get("history_worker_projects").cloned())
            .unwrap_or(Value::Null);
        let scope = strs(field(py::map_of(&scope_map), worker_id))
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut out = Vec::new();
        for (project, settings) in effective_projects(view, config) {
            if !scope.contains(&project) {
                continue;
            }
            for binding in field(&settings, "history_directories").as_array().into_iter().flatten() {
                let mut entry = Map::new();
                entry.insert("project".to_string(), Value::String(project.clone()));
                if let Some(b) = binding.as_object() {
                    entry.extend(b.clone());
                }
                out.push(Value::Object(entry));
            }
        }
        out
    }

    /// v1 `session_history.path_key` (`swarmhub/session_history.py:26-33`).
    pub(super) fn path_key(value: &Value) -> Result<String, String> {
        let Some(text) = value.as_str() else {
            return Err("Invalid project directory".to_string());
        };
        if !(1..=4096).contains(&text.chars().count()) || text.chars().any(|c| (c as u32) < 32) {
            return Err("Invalid project directory".to_string());
        }
        if windows_absolute(text) {
            return Ok(py::casefold(&py::posix_normpath(&text.replace('\\', "/"))));
        }
        if !text.starts_with('/') {
            return Err("Project directory must be absolute".to_string());
        }
        Ok(py::posix_normpath(text))
    }

    /// `PureWindowsPath(value).is_absolute()`: a drive with a root (`C:\x`, `C:/x`) or a UNC share
    /// (`\\server\share\...`).
    fn windows_absolute(text: &str) -> bool {
        let bytes = text.as_bytes();
        let sep = |b: u8| b == b'\\' || b == b'/';
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && sep(bytes[2]) {
            return true;
        }
        if bytes.len() >= 2 && sep(bytes[0]) && sep(bytes[1]) {
            // A UNC path needs a server and a share: \\server\share
            let rest: Vec<&str> = text[2..].split(['\\', '/']).collect();
            return rest.len() >= 2 && !rest[0].is_empty() && !rest[1].is_empty();
        }
        false
    }

    fn is_node(value: &str) -> bool {
        let mut chars = value.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
            && value.len() <= 64
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    }

    /// v1 `private_history.project_path` (`swarmhub/private_history.py:63-73`), validation only.
    fn project_path_valid(machine: &str, value: &Value) -> bool {
        let Some(text) = value.as_str() else {
            return false;
        };
        if !is_node(machine) || !(1..=4096).contains(&text.chars().count()) || text.chars().any(|c| (c as u32) < 32) {
            return false;
        }
        let bytes = text.as_bytes();
        let windows =
            bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
        windows || text.starts_with('/')
    }

    /// `datetime.fromisoformat(value.replace("Z", "+00:00"))` with a time zone, as `private_history._time` requires.
    fn aware_time(value: &Value) -> bool {
        let Some(text) = value.as_str() else {
            return false;
        };
        if !(1..=80).contains(&text.chars().count()) {
            return false;
        }
        py::iso_aware(&text.replace('Z', "+00:00"))
    }

    /// v1 `private_history.validate_ref` (`swarmhub/private_history.py:76-87`).
    fn validate_ref(reference: &Value) -> Result<&Map<String, Value>, String> {
        let invalid = |m: &str| Err(m.to_string());
        let Some(map) = reference.as_object() else {
            return invalid("Private history reference has invalid fields");
        };
        if map.len() != REF_FIELDS.len() || !REF_FIELDS.iter().all(|k| map.contains_key(*k)) {
            return invalid("Private history reference has invalid fields");
        }
        let key_ok = map["session_key"]
            .as_str()
            .is_some_and(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        if !key_ok {
            return invalid("Private history session reference is invalid");
        }
        let machine = map["machine"].as_str();
        let provider = map["provider"].as_str();
        if !machine.is_some_and(is_node) || !matches!(provider, Some("codex" | "claude")) {
            return invalid("Private history source is unsupported");
        }
        let session_ok = map["source_session_id"]
            .as_str()
            .is_some_and(|s| (1..=512).contains(&s.chars().count()) && s.chars().all(|c| (c as u32) >= 32));
        if !session_ok {
            return invalid("Private history source session is invalid");
        }
        if !project_path_valid(machine.unwrap_or_default(), &map["project_path"]) {
            return invalid("Private history project path is invalid");
        }
        if !aware_time(&map["updated_at"]) {
            return invalid("Private history timestamp is invalid");
        }
        Ok(map)
    }

    /// v1 `private_history.context_ref_digest` (`swarmhub/private_history.py:90-92`): the sha256 of the reference
    /// as `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=True)`.
    pub(super) fn context_ref_digest(reference: &Value) -> Result<String, String> {
        let map = validate_ref(reference)?;
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        let mut text = String::from("{");
        for (i, key) in keys.iter().enumerate() {
            if i > 0 {
                text.push(',');
            }
            py::json_ascii_string(&mut text, key);
            text.push(':');
            py::json_ascii_string(&mut text, map[*key].as_str().unwrap_or_default());
        }
        text.push('}');
        Ok(hex::encode(sha2_digest(text.as_bytes())))
    }

    fn sha2_digest(bytes: &[u8]) -> [u8; 32] {
        use sha2::Digest;
        sha2::Sha256::digest(bytes).into()
    }
}

/// Python semantics over JSON values, for the ports in this module tree.
pub(crate) mod py {
    use serde_json::{Map, Value};

    use super::Raised;

    /// The value Python's `.get(key)` answers for a missing key.
    pub(crate) static NULL: Value = Value::Null;

    /// `doc.get(key)`: `null` when missing or when `doc` is not an object.
    pub(crate) fn field<'a>(doc: &'a Value, key: &str) -> &'a Value {
        doc.get(key).unwrap_or(&NULL)
    }

    /// `value or {}` where v1 calls `.get` on a value it expects to be a dict: anything that is not an object reads
    /// as an empty one.
    pub(crate) fn map_of(value: &Value) -> &Value {
        static EMPTY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        if value.is_object() {
            value
        } else {
            EMPTY.get_or_init(|| Value::Object(Map::new()))
        }
    }

    /// `value is True`.
    pub(crate) fn is_true(value: &Value) -> bool {
        value == &Value::Bool(true)
    }

    /// `value is False`.
    pub(crate) fn is_false(value: &Value) -> bool {
        value == &Value::Bool(false)
    }

    /// The strings of a JSON list.
    pub(crate) fn strs(value: &Value) -> Vec<&str> {
        value
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    /// Python `item in container` for a JSON container: list membership, dict key membership, or substring.
    /// Python compares `1 == 1.0` and `True == 1` as equal; JSON values here compare by value and number value.
    pub(crate) fn contains(container: &Value, item: &Value) -> bool {
        match container {
            Value::Array(list) => list.iter().any(|v| equal(v, item)),
            Value::Object(map) => item.as_str().is_some_and(|k| map.contains_key(k)),
            Value::String(text) => item.as_str().is_some_and(|s| text.contains(s)),
            _ => false,
        }
    }

    /// Python `==` on JSON values (numbers by value, booleans equal to 0 and 1).
    pub(crate) fn equal(a: &Value, b: &Value) -> bool {
        match (number(a), number(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        }
    }

    fn number(value: &Value) -> Option<f64> {
        match value {
            Value::Bool(b) => Some(f64::from(u8::from(*b))),
            Value::Number(n) => n.as_f64(),
            _ => None,
        }
    }

    /// A JSON number (not a boolean) as a float.
    pub(crate) fn as_f64(value: &Value) -> Option<f64> {
        match value {
            Value::Number(n) => n.as_f64(),
            _ => None,
        }
    }

    /// Python `int(value)` on a JSON value: integers stay, floats truncate, booleans are 0 and 1, strings parse;
    /// anything else raises as Python does.
    pub(crate) fn py_int(value: &Value) -> Result<i64, Raised> {
        match value {
            Value::Bool(b) => Ok(i64::from(*b)),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(i)
                } else {
                    let f = n.as_f64().unwrap_or(f64::NAN);
                    if f.is_finite() {
                        Ok(f.trunc() as i64)
                    } else {
                        Err(Raised::new("OverflowError", "cannot convert float to integer"))
                    }
                }
            }
            Value::String(s) => {
                let t = s.trim().replace('_', "");
                t.parse::<i64>()
                    .map_err(|_| Raised::new("ValueError", format!("invalid literal for int(): {s:?}")))
            }
            _ => Err(Raised::new("TypeError", "int() argument must be a string or a number")),
        }
    }

    /// Python `str(value)` for the scalars v1 formats: strings as they are, `None`, `True`, `False`, integers, and
    /// floats in Python's `repr` for the common cases.
    pub(crate) fn py_str(value: &Value) -> String {
        match value {
            Value::Null => "None".to_string(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            Value::String(s) => s.clone(),
            Value::Number(n) => {
                if n.is_f64() {
                    let f = n.as_f64().unwrap_or(0.0);
                    if f.fract() == 0.0 && f.abs() < 1e16 {
                        format!("{f:.1}")
                    } else {
                        format!("{f}")
                    }
                } else {
                    n.to_string()
                }
            }
            other => other.to_string(),
        }
    }

    /// `str.casefold()`. Rust's `to_lowercase` agrees for every ASCII and most other text; the few characters
    /// whose case folding expands (`ß` to `ss`) are folded here too.
    pub(crate) fn casefold(text: &str) -> String {
        text.to_lowercase().replace('ß', "ss")
    }

    /// `posixpath.normpath`.
    pub(crate) fn posix_normpath(path: &str) -> String {
        if path.is_empty() {
            return ".".to_string();
        }
        let initial = if path.starts_with("//") && !path.starts_with("///") {
            2
        } else if path.starts_with('/') {
            1
        } else {
            0
        };
        let mut parts: Vec<&str> = Vec::new();
        for comp in path.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            if comp != ".." || (initial == 0 && parts.is_empty()) || parts.last() == Some(&"..") {
                parts.push(comp);
            } else if !parts.is_empty() {
                parts.pop();
            }
        }
        let joined = parts.join("/");
        let out = format!("{}{}", "/".repeat(initial), joined);
        if out.is_empty() { ".".to_string() } else { out }
    }

    /// Appends `text` as a JSON string the way Python's `json.dumps(ensure_ascii=True)` writes it.
    pub(crate) fn json_ascii_string(out: &mut String, text: &str) {
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }

    /// Whether `datetime.fromisoformat(text)` parses `text` with a time zone: `YYYY-MM-DD`, a `T` or space, `HH`,
    /// optional `:MM`, `:SS` and a fraction, and an offset `+HH:MM[:SS[.ffffff]]` (or without colons).
    pub(crate) fn iso_aware(text: &str) -> bool {
        let b = text.as_bytes();
        let digits = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_digit);
        if b.len() < 11 || !digits(&b[0..4]) || b[4] != b'-' || !digits(&b[5..7]) || b[7] != b'-' || !digits(&b[8..10])
        {
            return false;
        }
        let (year, month, day) = (num(&b[0..4]), num(&b[5..7]), num(&b[8..10]));
        if year == 0 || !(1..=12).contains(&month) || day == 0 || day > days_in(year, month) {
            return false;
        }
        if !matches!(b[10], b'T' | b' ') {
            return false;
        }
        let rest = &text[11..];
        let Some(split) = rest.find(['+', '-']) else {
            return false;
        };
        let (time, offset) = (&rest[..split], &rest[split + 1..]);
        clock(time, true) && offset_ok(offset)
    }

    fn num(s: &[u8]) -> u32 {
        s.iter().fold(0, |acc, d| acc * 10 + u32::from(d - b'0'))
    }

    fn days_in(year: u32, month: u32) -> u32 {
        match month {
            2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }

    fn clock(time: &str, fraction: bool) -> bool {
        let (main, frac) = match time.split_once(['.', ',']) {
            Some((m, f)) => (m, Some(f)),
            None => (time, None),
        };
        if let Some(f) = frac
            && (!fraction || !(1..=6).contains(&f.len()) && f.len() != 9 || !f.bytes().all(|c| c.is_ascii_digit()))
        {
            return false;
        }
        let parts: Vec<&str> = if main.contains(':') {
            main.split(':').collect()
        } else {
            main.as_bytes()
                .chunks(2)
                .map(|c| std::str::from_utf8(c).unwrap_or("x"))
                .collect()
        };
        if parts.is_empty() || parts.len() > 3 || (frac.is_some() && parts.len() != 3) {
            return false;
        }
        let limits = [23, 59, 59];
        parts
            .iter()
            .zip(limits)
            .all(|(p, max)| p.len() == 2 && p.bytes().all(|c| c.is_ascii_digit()) && num(p.as_bytes()) <= max)
    }

    fn offset_ok(offset: &str) -> bool {
        clock(offset, true)
    }
}

/// Test support shared by the scheduler modules: a state of v1 documents in a `MemView`.
#[cfg(test)]
pub(crate) mod fixture {
    use kordlet_types::TsUs;
    use serde_json::{Value, json};

    use crate::config::Config;
    use crate::entities::card::Card;
    use crate::entities::node::Node;
    use crate::entities::run::Run;
    use crate::entities::step::Step;
    use crate::entities::worker::Worker;
    use crate::view::MemView;

    /// The fixed clock of the scheduler tests, in seconds.
    pub(crate) const NOW: i64 = 1_800_000_000;

    pub(crate) fn now() -> TsUs {
        TsUs::from_secs(NOW)
    }

    /// A registered worker on `demo`, online, capacity 1.
    pub(crate) fn worker(id: &str, harnesses: &[&str]) -> Value {
        json!({"id": id, "machine": format!("{id}-host"), "harnesses": harnesses, "projects": ["demo"],
            "capabilities": [], "capacity": 1, "last_seen": NOW})
    }

    /// A queued step of `run-1` on `demo`.
    pub(crate) fn job(id: &str, stage: &str, harness: Option<&str>) -> Value {
        json!({"id": id, "run_id": "run-1", "project": "demo", "stage": stage, "status": "queued", "harness": harness,
            "depends_on": [], "requirements": {}, "attempt": 0, "cycle": 0, "result": {}})
    }

    pub(crate) fn run() -> Value {
        json!({"id": "run-1", "project": "demo", "status": "implementing", "created_at": "2026-01-01T00:00:00+00:00"})
    }

    pub(crate) fn config(projects: Value) -> Config {
        Config::from_v1(&json!({"projects": projects}))
    }

    /// A view of `{runs, jobs, workers, nodes, cards, settings}`.
    pub(crate) fn view(state: &Value) -> MemView {
        let mut view = MemView::new();
        let list = |key: &str| state.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        for doc in list("runs") {
            view.put(&Run::from_v1(&doc).unwrap());
        }
        for doc in list("jobs") {
            view.put(&Step::from_v1(&doc).unwrap());
        }
        for doc in list("workers") {
            view.put(&Worker::from_v1(&doc).unwrap());
        }
        for doc in list("nodes") {
            view.put(&Node::from_v1(&doc).unwrap());
        }
        for doc in list("cards") {
            view.put(&Card::from_v1(&doc).unwrap());
        }
        if let Some(settings) = state.get("settings").and_then(Value::as_object) {
            for (key, value) in settings {
                view.put_setting(key, value.clone());
            }
        }
        view
    }

    pub(crate) fn step(doc: &Value) -> Step {
        Step::from_v1(doc).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::{Value, json};

    use super::fixture::{self, NOW, job, run, worker};
    use super::*;
    use crate::view::MemView;

    fn ids(view: &MemView, config: &Config, step: &Value) -> Vec<String> {
        let step = fixture::step(step);
        let mut ids: Vec<String> = eligible_workers(view, &step, config, fixture::now())
            .unwrap()
            .iter()
            .map(|w| w.id().to_string())
            .collect();
        ids.sort();
        ids
    }

    fn demo() -> Config {
        fixture::config(json!({"demo": {"allowed_harnesses": ["codex", "claude"]}}))
    }

    fn state(jobs: Vec<Value>, workers: Vec<Value>) -> Value {
        json!({"runs": [run()], "jobs": jobs, "workers": workers})
    }

    // A candidate replay step goes only to a worker whose last beat, at most a minute old, attested macOS or Linux,
    // egress enforcement and a canary pass within a day, and only while the controller's custody is isolated:
    // nothing runs on shared_user custody or before the fact is known.
    #[test]
    fn a_replay_goes_only_to_an_attested_worker_on_isolated_custody() {
        let now = fixture::now().0;
        let attest = |os: &str, egress: bool, canary_ago_s: i64, beat_ago_s: i64| {
            json!({"os": os, "egress_enforced": egress, "canary_at_us": now - canary_ago_s * 1_000_000,
                "dedicated_user": true, "uid": 501, "at": now - beat_ago_s * 1_000_000})
        };
        let workers = [
            "w-ok",
            "w-windows",
            "w-open",
            "w-old-canary",
            "w-old-beat",
            "w-silent",
            "w-shared-user",
            "w-other-os",
            "w-owner",
            "w-unrecorded",
            "w-no-uid",
        ];
        let j = job("job-1", crate::entities::step::REPLAY_STAGE, None);
        let registered = |w: &&str| {
            let mut doc = worker(w, &["codex"]);
            // Each registers the system it runs on; w-other-os registered Linux and attests macOS.
            let os = if *w == "w-other-os" { "linux" } else { "macos" };
            doc["capabilities"] = json!([format!("os:{os}"), "os:linux"]);
            if *w == "w-other-os" {
                doc["capabilities"] = json!(["os:linux"]);
            }
            doc
        };
        let mut s = state(vec![j.clone()], workers.iter().map(registered).collect());
        // The controller's record of each host's owner uid; w-unrecorded's host has none.
        let owners: serde_json::Map<String, Value> = workers
            .iter()
            .filter(|w| **w != "w-unrecorded")
            .map(|w| ((*w).to_string(), json!(if *w == "w-owner" { 501 } else { 502 })))
            .collect();
        s["settings"] = json!({REPLAY_OWNER_UIDS: owners});
        let mut view = fixture::view(&s);
        let custody = (
            CUSTODY_KIND.as_str().to_string(),
            CUSTODY_ID.to_string(),
            CUSTODY_FACT.to_string(),
        );
        view.volatile
            .insert(custody.clone(), json!({"isolation": "isolated", "reason": null}));
        for (w, a) in [
            ("w-ok", attest("macos", true, 3_600, 5)),
            ("w-windows", attest("windows", true, 3_600, 5)),
            ("w-open", attest("linux", false, 3_600, 5)),
            ("w-old-canary", attest("linux", true, 25 * 3_600, 5)),
            ("w-old-beat", attest("linux", true, 3_600, 120)),
            ("w-shared-user", {
                let mut a = attest("macos", true, 3_600, 5);
                a["dedicated_user"] = json!(false);
                a
            }),
            ("w-other-os", attest("macos", true, 3_600, 5)),
            ("w-owner", attest("macos", true, 3_600, 5)),
            ("w-unrecorded", attest("macos", true, 3_600, 5)),
            ("w-no-uid", {
                let mut a = attest("macos", true, 3_600, 5);
                a.as_object_mut().unwrap().remove("uid");
                a
            }),
        ] {
            view.volatile.insert(
                ("link".into(), w.into(), crate::command::link::REPLAY_ATTESTED.into()),
                a,
            );
        }
        assert_eq!(ids(&view, &demo(), &j), ["w-ok"]);
        for (w, why) in [
            ("w-windows", "macOS and Linux"),
            ("w-open", "egress"),
            ("w-old-canary", "canary"),
            ("w-old-beat", "stale"),
            ("w-silent", "attests nothing"),
            ("w-shared-user", "dedicated user"),
            ("w-other-os", "registration does not name"),
            ("w-owner", "owner's login user"),
            ("w-unrecorded", "no record of the owner"),
            ("w-no-uid", "attests no OS user"),
        ] {
            let e = replay_allows(&view, w, fixture::now()).unwrap_err();
            assert!(e.contains(why), "{w}: {e}");
        }
        // Another stage is not gated: every worker takes it.
        let other = job("job-2", "test", None);
        assert_eq!(ids(&view, &demo(), &other).len(), workers.len());
        for fact in [Some(json!({"isolation": "shared_user"})), None] {
            let mut shared = fixture::view(&s);
            shared.volatile = view.volatile.clone();
            match &fact {
                Some(f) => shared.volatile.insert(custody.clone(), f.clone()),
                None => shared.volatile.remove(&custody),
            };
            assert!(ids(&shared, &demo(), &j).is_empty(), "{fact:?}");
        }
    }

    #[test]
    fn an_online_worker_offering_the_harness_is_eligible_and_a_stale_one_is_not() {
        let mut fresh = worker("worker-1", &["codex"]);
        fresh["last_seen"] = json!(NOW - 45);
        let mut stale = worker("worker-2", &["codex"]);
        stale["last_seen"] = json!(NOW - 46);
        let other = worker("worker-3", &["claude"]);
        let j = job("job-1", "implement", Some("codex"));
        let mut view = fixture::view(&state(vec![j.clone()], vec![fresh, stale, other]));
        assert_eq!(ids(&view, &demo(), &j), ["worker-1"]);
        // The liveness table counts as contact too: a later beat there keeps the worker online.
        view.seen.insert("worker-2".into(), fixture::now());
        assert_eq!(ids(&view, &demo(), &j), ["worker-1", "worker-2"]);
        // A step without a harness (a trusted command stage) takes any harness.
        let any = job("job-2", "test", None);
        assert_eq!(ids(&view, &demo(), &any), ["worker-1", "worker-2", "worker-3"]);
    }

    #[test]
    fn enrollment_nodes_and_projects_gate_workers() {
        let mut elsewhere = worker("worker-2", &["codex"]);
        elsewhere["projects"] = json!(["other"]);
        let j = job("job-1", "implement", Some("codex"));
        let mut s = state(
            vec![j.clone()],
            vec![
                worker("worker-1", &["codex"]),
                elsewhere,
                worker("worker-3", &["codex"]),
                worker("worker-4", &["codex"]),
                worker("worker-5", &["codex"]),
            ],
        );
        s["nodes"] = json!([
            {"id": "worker-3", "enabled": false},
            {"id": "worker-4", "revoked": true},
            {"id": "worker-5", "projects": ["other"]},
        ]);
        assert_eq!(ids(&fixture::view(&s), &demo(), &j), ["worker-1"]);
        assert!(node_allows(&fixture::view(&s), &demo(), "worker-5", None));
        assert!(!node_allows(&fixture::view(&s), &demo(), "worker-3", None));
        // A node without a project list takes every configured project.
        s["nodes"] = json!([{"id": "worker-5", "enabled": true}]);
        assert!(node_allows(&fixture::view(&s), &demo(), "worker-5", Some("demo")));
        assert!(!node_allows(&fixture::view(&s), &demo(), "worker-5", Some("nowhere")));
    }

    #[test]
    fn requirements_pins_and_recovery_targets_narrow_the_pool() {
        let mut gpu = worker("worker-1", &["codex"]);
        gpu["capabilities"] = json!(["gpu"]);
        gpu["machine"] = json!("host-a");
        let workers = vec![gpu, worker("worker-2", &["codex"])];
        let mut j = job("job-1", "implement", Some("codex"));
        let view = fixture::view(&state(vec![j.clone()], workers));
        for requirements in [
            json!({"worker_id": "worker-1"}),
            json!({"machines": ["host-a"]}),
            json!({"capabilities": ["gpu"]}),
        ] {
            j["requirements"] = requirements;
            assert_eq!(ids(&view, &demo(), &j), ["worker-1"]);
        }
        j["requirements"] = json!({"capabilities": ["gpu", "tpu"]});
        assert!(ids(&view, &demo(), &j).is_empty());
        j["requirements"] = json!({});
        j["recovery_target"] = json!({"worker_id": "worker-2"});
        assert_eq!(ids(&view, &demo(), &j), ["worker-2"]);
        j["recovery_target"] = json!({});
        let pinned = fixture::config(json!({"demo": {"stage_workers": {"implement": "worker-2"}}}));
        assert_eq!(ids(&view, &pinned, &j), ["worker-2"]);
    }

    // The owner's per-machine limit lowers the worker's capacity and never raises it; a cleared limit is the worker's.
    #[test]
    fn the_machine_limit_lowers_the_workers_capacity_and_never_raises_it() {
        let busy = json!({"id": "job-9", "run_id": "run-2", "project": "demo", "stage": "implement", "status": "running",
            "worker_id": "worker-1", "depends_on": []});
        let j = job("job-1", "implement", Some("codex"));
        for (capacity, limit, open) in [
            (3, None, true),
            (3, Some(json!(1)), false),
            (3, Some(json!(2)), true),
            (1, Some(json!(8)), false),
            (3, Some(json!(0)), true),
            (3, Some(json!("2")), true),
        ] {
            let mut w = worker("worker-1", &["codex"]);
            w["capacity"] = json!(capacity);
            let mut s = state(vec![j.clone(), busy.clone()], vec![w]);
            let mut node = json!({"id": "worker-1", "enabled": true});
            if let Some(limit) = limit.clone() {
                node["max_jobs"] = limit;
            }
            s["nodes"] = json!([node]);
            let view = fixture::view(&s);
            assert_eq!(
                !ids(&view, &demo(), &j).is_empty(),
                open,
                "capacity {capacity}, limit {limit:?}"
            );
        }
    }

    #[test]
    fn capacity_parallelism_and_the_question_lane_are_counted() {
        let busy = json!({"id": "job-9", "run_id": "run-2", "project": "demo", "stage": "implement", "status": "running",
            "worker_id": "worker-1", "depends_on": []});
        let j = job("job-1", "implement", Some("codex"));
        let view = fixture::view(&state(
            vec![j.clone(), busy.clone()],
            vec![worker("worker-1", &["codex"])],
        ));
        assert!(ids(&view, &demo(), &j).is_empty(), "at capacity");
        // A question lane gives questions their own slot, and the lane's batch slots stay counted.
        let mut lane = worker("worker-1", &["codex"]);
        lane["interactive_lane"] = json!(true);
        let mut question = job("job-2", "answer", Some("codex"));
        question["evidence_only"] = json!(true);
        question["evidence_context_sha256"] = json!("ab");
        question["evidence_workers"] = json!(["worker-1"]);
        lane["evidence_answers"] = json!(true);
        lane["evidence_harnesses"] = json!(["codex"]);
        let mut config = demo();
        config.v1.insert("evidence_answer_workers".into(), json!(["worker-1"]));
        let view = fixture::view(&state(vec![j.clone(), question.clone(), busy], vec![lane]));
        assert!(ids(&view, &config, &j).is_empty());
        assert_eq!(ids(&view, &config, &question), ["worker-1"]);
        // Per-run parallel limit: default 2, at most 8, at least 1.
        let running = |n: usize| -> Vec<Value> {
            (0..n)
                .map(|i| {
                    json!({"id": format!("job-r{i}"), "run_id": "run-1", "stage": "implement",
                    "status": "running", "worker_id": format!("busy-{i}"), "depends_on": []})
                })
                .collect()
        };
        let mut big = worker("worker-1", &["codex"]);
        big["capacity"] = json!(8);
        for (max_parallel, running_now, open) in [
            (None, 1, true),
            (None, 2, false),
            (Some(20), 7, true),
            (Some(20), 8, false),
            (Some(0), 0, true),
            (Some(0), 1, false),
        ] {
            let mut jobs = running(running_now);
            jobs.push(j.clone());
            let view = fixture::view(&state(jobs, vec![big.clone()]));
            let mut policy = json!({});
            if let Some(m) = max_parallel {
                policy["max_parallel"] = json!(m);
            }
            let config = fixture::config(json!({ "demo": policy }));
            assert_eq!(
                !ids(&view, &config, &j).is_empty(),
                open,
                "{max_parallel:?} {running_now}"
            );
        }
    }

    #[test]
    fn a_worker_the_step_failed_on_is_kept_only_when_no_other_is_eligible() {
        let mut j = job("job-1", "implement", Some("codex"));
        j["failed_workers"] = json!(["worker-1"]);
        let workers = vec![worker("worker-1", &["codex"]), worker("worker-2", &["codex"])];
        let view = fixture::view(&state(vec![j.clone()], workers));
        let step = fixture::step(&j);
        assert_eq!(ids(&view, &demo(), &j), ["worker-2"]);
        let w1 = view.worker("worker-1").unwrap();
        let w2 = view.worker("worker-2").unwrap();
        assert!(matches!(
            eligible(&view, &step, &w1, &demo(), fixture::now()),
            Eligibility::Ineligible { .. }
        ));
        assert_eq!(
            eligible(&view, &step, &w2, &demo(), fixture::now()),
            Eligibility::Eligible { preferred: true }
        );
        let view = fixture::view(&state(vec![j.clone()], vec![worker("worker-1", &["codex"])]));
        assert_eq!(ids(&view, &demo(), &j), ["worker-1"]);
        let w1 = view.worker("worker-1").unwrap();
        assert_eq!(
            eligible(&view, &step, &w1, &demo(), fixture::now()),
            Eligibility::Eligible { preferred: false }
        );
    }

    #[test]
    fn merge_and_deploy_steps_go_to_their_enrolled_workers() {
        let mut publisher = worker("worker-1", &["codex"]);
        publisher["capabilities"] = json!([PR_MERGE_CAPABILITY]);
        publisher["publication_scopes"] =
            json!([{"repo": "Acme/Demo", "branches": ["main"], "policy": "pull_request"}]);
        let workers = vec![publisher, worker("worker-2", &["codex"])];
        let config = fixture::config(json!({"demo": {"managed": true, "github_repo": "acme/demo",
            "merge_policy": "pull_request", "deploy_worker": "worker-2",
            "environments": {"staging": {"deploy_worker": "worker-1"}}}}));
        let mut merge = job("job-1", "merge", None);
        merge["target_branch"] = json!("main");
        let view = fixture::view(&state(vec![merge.clone()], workers));
        assert_eq!(ids(&view, &config, &merge), ["worker-1"]);
        merge["target_branch"] = json!("release");
        assert!(ids(&view, &config, &merge).is_empty());
        let mut deploy = job("job-2", "deploy", None);
        assert_eq!(ids(&view, &config, &deploy), ["worker-2"]);
        deploy["environment"] = json!("staging");
        assert_eq!(ids(&view, &config, &deploy), ["worker-1"]);
    }

    // PUBLISHER-ANY-01: an unpinned merge step goes to every worker whose publication scope covers the repository,
    // destination and policy, and to none other; a pinned one only to its publisher.
    // EMPTY-TARGET-PR-01: a step of a run that only opens a pull request needs a scope for the repository and policy,
    // not the destination, and only when the run and the step agree on the mode.
    #[test]
    fn merge_steps_go_to_any_publisher_in_scope_and_pull_requests_need_the_repository_only() {
        let publisher = |id: &str, branches: Value| {
            let mut w = worker(id, &["codex"]);
            w["capabilities"] = json!([PR_MERGE_CAPABILITY, PR_OPEN_CAPABILITY]);
            w["publication_scopes"] = json!([{"repo": "acme/demo", "branches": branches, "policy": "pull_request"}]);
            w
        };
        let workers = vec![
            publisher("worker-1", json!(["main"])),
            publisher("worker-2", json!(["main", "release"])),
            publisher("worker-3", json!(["release"])),
            worker("worker-4", &["codex"]),
        ];
        let config = fixture::config(json!({"demo": {"managed": true, "github_repo": "acme/demo",
            "merge_policy": "pull_request"}}));
        let mut merge = job("job-1", "merge", None);
        merge["target_branch"] = json!("main");
        let view = fixture::view(&state(vec![merge.clone()], workers.clone()));
        assert_eq!(ids(&view, &config, &merge), ["worker-1", "worker-2"]);
        merge["requirements"] = json!({"worker_id": "worker-2"});
        assert_eq!(ids(&view, &config, &merge), ["worker-2"]);
        merge["requirements"] = json!({});
        // A pull request into a branch no scope names: every worker that may publish the repository.
        merge["target_branch"] = json!("develop");
        merge["publish_mode"] = json!("pull_request_only");
        let mut pr_run = run();
        pr_run["publish_mode"] = json!("pull_request_only");
        let view = fixture::view(&json!({"runs": [pr_run], "jobs": [merge.clone()], "workers": workers.clone()}));
        assert_eq!(ids(&view, &config, &merge), ["worker-1", "worker-2", "worker-3"]);
        // The step alone does not make it a pull request.
        let view = fixture::view(&state(vec![merge.clone()], workers));
        assert!(ids(&view, &config, &merge).is_empty());
    }

    // PUBLISHER-PIN-QUEUED-01: a project that names its publisher offers its merge steps to that machine only, also
    // a step queued without a pin while any available machine could publish; without a named publisher every machine
    // in scope may take it.
    #[test]
    fn a_named_publisher_alone_is_offered_the_projects_merges_even_unpinned_ones() {
        let publisher = |id: &str| {
            let mut w = worker(id, &["codex"]);
            w["capabilities"] = json!([PR_MERGE_CAPABILITY]);
            w["publication_scopes"] = json!([{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request"}]);
            w
        };
        let workers = vec![publisher("worker-1"), publisher("worker-2")];
        let mut merge = job("job-1", "merge", None);
        merge["target_branch"] = json!("main");
        let view = fixture::view(&state(vec![merge.clone()], workers));
        let any = fixture::config(json!({"demo": {"managed": true, "github_repo": "acme/demo",
            "merge_policy": "pull_request"}}));
        assert_eq!(ids(&view, &any, &merge), ["worker-1", "worker-2"]);
        let named = fixture::config(json!({"demo": {"managed": true, "github_repo": "acme/demo",
            "merge_policy": "pull_request", "merge_worker": "worker-2"}}));
        assert_eq!(ids(&view, &named, &merge), ["worker-2"]);
        let other = view.worker("worker-1").unwrap();
        assert_eq!(
            eligible(&view, &fixture::step(&merge), &other, &named, fixture::now()),
            Eligibility::Ineligible {
                reason: "the project names another publisher".to_string()
            }
        );
        // Other stages are not the publisher's.
        let test = job("job-2", "test", Some("codex"));
        let view = fixture::view(&state(
            vec![test.clone()],
            vec![publisher("worker-1"), publisher("worker-2")],
        ));
        assert_eq!(ids(&view, &named, &test), ["worker-1", "worker-2"]);
    }

    // PR-OPEN-CAPABILITY-01: a worker that advertises only the merge capability (built before pull-request-only
    // publication existed, or v1) is never offered a step that only opens a pull request, whether the step or its run
    // says so; it still takes a merge.
    #[test]
    fn a_pull_request_only_step_goes_only_to_a_worker_that_can_open_one_without_merging() {
        let publisher = |id: &str, capabilities: Value| {
            let mut w = worker(id, &["codex"]);
            w["capabilities"] = capabilities;
            w["publication_scopes"] = json!([{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request"}]);
            w
        };
        let workers = vec![
            publisher("worker-old", json!([PR_MERGE_CAPABILITY])),
            publisher("worker-new", json!([PR_MERGE_CAPABILITY, PR_OPEN_CAPABILITY])),
            publisher("worker-open-only", json!([PR_OPEN_CAPABILITY])),
        ];
        let config = fixture::config(json!({"demo": {"managed": true, "github_repo": "acme/demo",
            "merge_policy": "pull_request"}}));
        let mut merge = job("job-1", "merge", None);
        merge["target_branch"] = json!("main");
        let view = fixture::view(&state(vec![merge.clone()], workers.clone()));
        assert_eq!(ids(&view, &config, &merge), ["worker-new", "worker-old"], "a merge");
        let mut pr_run = run();
        pr_run["publish_mode"] = json!("pull_request_only");
        let mut pr_step = merge.clone();
        pr_step["publish_mode"] = json!("pull_request_only");
        for (run_doc, step) in [
            (pr_run.clone(), pr_step.clone()),
            (pr_run, merge.clone()),
            (run(), pr_step),
        ] {
            let view = fixture::view(&json!({"runs": [run_doc], "jobs": [step.clone()], "workers": workers.clone()}));
            assert_eq!(ids(&view, &config, &step), ["worker-new"], "{step}");
            let old = view.worker("worker-old").unwrap();
            let typed = fixture::step(&step);
            assert_eq!(
                eligible(&view, &typed, &old, &config, fixture::now()),
                Eligibility::Ineligible {
                    reason: "the worker cannot open a pull request without merging".to_string()
                }
            );
        }
    }

    #[test]
    fn evidence_answers_need_the_answer_lists_and_a_sealed_context() {
        let mut reader = worker("worker-1", &["codex"]);
        reader["evidence_answers"] = json!(true);
        reader["evidence_harnesses"] = json!(["claude"]);
        let mut j = job("job-1", "answer", Some("claude"));
        j["evidence_only"] = json!(true);
        j["evidence_workers"] = json!(["worker-1"]);
        let mut config = fixture::config(json!({}));
        config.v1.insert("evidence_answer_workers".into(), json!(["worker-1"]));
        let view = fixture::view(&state(vec![j.clone()], vec![reader]));
        assert!(ids(&view, &config, &j).is_empty(), "not sealed");
        j["evidence_context_sha256"] = json!("ab");
        // An evidence step reads the project policy without requiring enrollment.
        assert_eq!(ids(&view, &config, &j), ["worker-1"]);
        j["evidence_workers"] = json!([]);
        assert!(ids(&view, &config, &j).is_empty());
    }

    // BYPASS-ANSWERS-01 (owner, 2026-11-27): a machine in bypass mode is offered a sealed context-only answer (its CLI
    // gets no tools, repository or MCP servers), and still no model call.
    #[test]
    fn a_bypass_machine_is_offered_a_context_only_answer_but_no_model_call() {
        let mut reader = worker("worker-1", &["codex"]);
        reader["evidence_answers"] = json!(true);
        reader["evidence_harnesses"] = json!(["claude"]);
        reader["run_mode"] = json!("bypass");
        let mut j = job("job-1", "answer", Some("claude"));
        j["evidence_only"] = json!(true);
        j["evidence_workers"] = json!(["worker-1"]);
        j["evidence_context_sha256"] = json!("ab");
        let mut config = fixture::config(json!({}));
        config.v1.insert("evidence_answer_workers".into(), json!(["worker-1"]));
        let view = fixture::view(&state(vec![j.clone()], vec![reader.clone()]));
        assert_eq!(ids(&view, &config, &j), ["worker-1"]);
        // A private-history answer (an archive excerpt in its prompt) still waits for a machine in system mode.
        let mut private = j.clone();
        private["private_context_ref"] = json!({"session": "s-1"});
        assert!(
            ids(&view, &config, &private).is_empty(),
            "a private-history answer needs system mode"
        );
        let call = job("job-2", kordlet_types::model_call::STAGE, None);
        let view = fixture::view(&state(vec![call.clone()], vec![reader]));
        assert!(
            ids(&view, &config, &call).is_empty(),
            "a model call still needs a machine in system mode"
        );
    }

    #[test]
    fn brainstorm_steps_respect_the_wait_deadline_and_disabled_recovery() {
        let mut j = job("job-1", "brainstorm", Some("codex"));
        j["brainstorm_wait_deadline"] = json!(NOW + 1);
        let view = fixture::view(&state(vec![j.clone()], vec![worker("worker-1", &["codex"])]));
        assert_eq!(ids(&view, &demo(), &j), ["worker-1"]);
        j["brainstorm_wait_deadline"] = json!(NOW);
        assert!(ids(&view, &demo(), &j).is_empty());
        j["brainstorm_wait_deadline"] = json!(NOW + 60);
        j["attempt"] = json!(1);
        let off = fixture::config(json!({"demo": {"recovery": {"enabled": false}}}));
        assert!(ids(&view, &off, &j).is_empty());
        assert_eq!(ids(&view, &demo(), &j), ["worker-1"]);
    }

    #[test]
    fn an_unenrolled_project_raises_as_v1_does() {
        let j = job("job-1", "implement", Some("codex"));
        let view = fixture::view(&state(vec![j.clone()], vec![worker("worker-1", &["codex"])]));
        let err = eligible_workers(&view, &fixture::step(&j), &fixture::config(json!({})), fixture::now()).unwrap_err();
        assert_eq!(err.class, "ValueError");
        assert_eq!(err.message, "Project is not enrolled");
    }

    #[test]
    fn blocked_work_has_no_eligible_worker() {
        let j = job("job-1", "implement", Some("codex"));
        let workers = vec![worker("worker-1", &["codex"])];
        let check = |run: Value, extra: Value| -> Option<String> {
            let mut s = json!({"runs": [run], "jobs": [j.clone()], "workers": workers.clone()});
            if let Value::Object(extra) = extra {
                for (k, v) in extra {
                    s[k] = v;
                }
            }
            let view = fixture::view(&s);
            let run = view.run("run-1").unwrap().to_v1();
            let reason = work_block_reason(&view, &demo(), &run, fixture::now()).unwrap();
            assert_eq!(reason.is_some(), ids(&view, &demo(), &j).is_empty());
            reason
        };
        let mut r = run();
        assert_eq!(check(r.clone(), json!({})), None);
        r["task_deleted"] = json!(true);
        assert!(
            check(r.clone(), json!({}))
                .unwrap()
                .starts_with("This task was deleted")
        );
        let mut r = run();
        r["card_id"] = json!("card-1");
        let card = json!({"id": "card-1", "depends_on_cards": ["card-0"]});
        assert_eq!(check(r.clone(), json!({"cards": [card.clone()]})), None);
        let trash =
            json!({"cards": [card.clone()], "settings": {"task_lifecycle:card-0": {"deleted_at": "2026-01-01"}}});
        assert!(
            check(r.clone(), trash)
                .unwrap()
                .starts_with("A prerequisite task is in Trash")
        );
        let paused = json!({"settings": {"task_lifecycle:card-1": {"restore_paused": true}}});
        assert!(
            check(r.clone(), paused)
                .unwrap()
                .starts_with("This task was restored paused")
        );
        let mut lineage = run();
        lineage["ci_recovery_root_run_id"] = json!("run-0");
        assert_eq!(
            check(lineage, json!({})).as_deref(),
            Some("CI recovery task lineage requires owner reconciliation.")
        );
    }

    #[test]
    fn ci_recovery_children_follow_their_root_card() {
        let root = json!({"id": "run-0", "project": "demo", "status": "completed", "card_id": "card-1"});
        let mut child = run();
        child["ci_recovery_root_run_id"] = json!("run-0");
        child["ci_recovery_root_card_id"] = json!("card-1");
        child["target_branch"] = json!("main");
        let card = json!({"id": "card-1", "run_id": "run-0", "target_branch": "main", "completion_action": "merge"});
        let reason = |card: Value, settings: Value, config: &Config| {
            let s = json!({"runs": [root.clone(), child.clone()], "cards": [card], "settings": settings});
            let view = fixture::view(&s);
            work_block_reason(&view, config, &child, fixture::now())
        };
        assert_eq!(reason(card.clone(), json!({}), &demo()), Ok(None));
        let mut moved = card.clone();
        moved["run_id"] = json!("run-9");
        assert!(
            reason(moved, json!({}), &demo())
                .unwrap()
                .unwrap()
                .contains("different workflow")
        );
        let mut off = card.clone();
        off["ci_autofix"] = json!(false);
        assert!(
            reason(off, json!({}), &demo())
                .unwrap()
                .unwrap()
                .contains("CI auto-fix is disabled")
        );
        let project_off = fixture::config(json!({"demo": {"ci_autofix": false}}));
        assert!(
            reason(card.clone(), json!({}), &project_off)
                .unwrap()
                .unwrap()
                .contains("CI auto-fix")
        );
        let late = json!({"ci_recovery:run-0": {"attempts": 1, "first_failure_at": NOW - 72 * 3600 - 1}});
        assert!(
            reason(card.clone(), late, &demo())
                .unwrap()
                .unwrap()
                .contains("72-hour bound")
        );
        // The project lookup is evaluated even when the card decides, as Python evaluates the default first.
        assert_eq!(
            reason(card, json!({}), &fixture::config(json!({}))).unwrap_err().class,
            "ValueError"
        );
    }

    #[test]
    fn branch_names_and_publication_scopes_validate_as_v1() {
        for good in ["main", "release/1.2", "feature-x"] {
            assert_eq!(branch_name(&json!(good)), Ok(good.to_string()));
        }
        for bad in [
            "", "-x", "/x", ".x", "x/", "x.", "x.lock", "a..b", "a@{b", "a//b", "@", "a b", "a~b", "a/.b", "a.lock/b",
        ] {
            assert!(branch_name(&json!(bad)).is_err(), "{bad}");
        }
        assert!(branch_name(&json!(1)).is_err());
        assert!(is_normal_repo("acme/demo"));
        for bad in [
            "acme",
            "acme/demo.git",
            "a/b/c",
            "./x",
            "-a/b",
            "https://github.com/a/b",
        ] {
            assert!(!is_normal_repo(bad), "{bad}");
        }
        let scopes = json!([{"repo": "Acme/Demo", "branches": ["main", "main"], "policy": "protected_pr"}]);
        assert_eq!(
            publication_scopes(&scopes),
            Ok(vec![
                json!({"repo": "acme/demo", "branches": ["main"], "policy": "protected_pr"})
            ])
        );
        for bad in [
            json!([{"repo": "acme/demo", "branches": ["main"]}]),
            json!([{"repo": "acme/demo", "branches": [], "policy": "pull_request"}]),
            json!([{"repo": "acme/demo", "branches": ["main"], "policy": "direct"}]),
            json!("x"),
        ] {
            assert!(publication_scopes(&bad).is_err(), "{bad}");
        }
        let w = json!({"capabilities": [PR_MERGE_CAPABILITY], "publication_scopes": scopes});
        assert!(publication_scope(&w, &json!("ACME/demo"), None).is_some());
        assert!(publication_scope(&w, &json!("acme/demo"), Some("pull_request")).is_none());
        assert!(publication_scope(&json!({ "publication_scopes": scopes }), &json!("acme/demo"), None).is_none());
    }

    #[test]
    fn python_helpers_match_python() {
        for (path, want) in [
            ("//a", "//a"),
            ("///a", "/a"),
            ("a/../..", ".."),
            ("../x", "../x"),
            ("/..", "/"),
            ("", "."),
            ("/a//b/", "/a/b"),
            ("//a/./b/../c", "//a/c"),
        ] {
            assert_eq!(py::posix_normpath(path), want, "{path}");
        }
        let mut text = String::new();
        py::json_ascii_string(&mut text, "a\"é\n\u{1f600}");
        assert_eq!(text, "\"a\\\"\\u00e9\\n\\ud83d\\ude00\"");
        assert!(py::iso_aware("2026-01-01T00:00:00+00:00"));
        assert!(py::iso_aware("2026-01-01T00:00:00.123456+02:00"));
        assert!(!py::iso_aware("2026-01-01T00:00:00"));
        assert!(!py::iso_aware("2026-02-30T00:00:00+00:00"));
        assert_eq!(py::py_int(&json!(2.9)), Ok(2));
        assert_eq!(py::py_int(&json!(" 3 ")), Ok(3));
        assert_eq!(py::py_int(&json!(null)).unwrap_err().class, "TypeError");
        assert_eq!(py::py_str(&json!(2.0)), "2.0");
    }

    fn reference() -> Value {
        json!({"session_key": "a".repeat(64), "machine": "host-a", "provider": "codex", "source_session_id": "sess-é1",
            "project_path": "/home/user/demo", "updated_at": "2026-01-01T00:00:00Z"})
    }

    #[test]
    fn the_private_context_digest_is_v1s() {
        // Computed with v1's `private_history.context_ref_digest` on the same reference.
        assert_eq!(
            history::context_ref_digest(&reference()).as_deref(),
            Ok("098d22fabaf8d1273b3746265e3f49c32b50e9f3c4894f4c71ede46860ba4512")
        );
        let mut bad = reference();
        bad["provider"] = json!("other");
        assert!(history::context_ref_digest(&bad).is_err());
        assert_eq!(
            history::path_key(&json!("C:\\Users\\example\\..\\X")).as_deref(),
            Ok("c:/users/x")
        );
        assert!(history::path_key(&json!("relative")).is_err());
    }

    #[test]
    fn private_history_answers_need_a_grant_binding_the_directory() {
        let digest = history::context_ref_digest(&reference()).unwrap();
        let mut reader = worker("worker-1", &["codex"]);
        reader["evidence_answers"] = json!(true);
        reader["evidence_harnesses"] = json!(["codex"]);
        reader["private_history"] = json!(true);
        let mut j = job("job-1", "answer", Some("codex"));
        j["evidence_only"] = json!(true);
        j["evidence_context_sha256"] = json!("ab");
        j["evidence_workers"] = json!(["worker-1"]);
        j["history_project"] = json!("demo");
        j["private_context_ref"] = reference();
        j["private_context_ref_sha256"] = json!(digest);
        let mut r = run();
        r["kind"] = json!("session_history");
        let mut config = fixture::config(json!({"demo": {}}));
        config
            .v1
            .insert("session_history".into(), json!({"answer_workers": ["worker-1"]}));
        let bindings = json!({"demo": [{"machine": "host-a", "path": "/home/user", "subtree": true}]});
        let mut s = json!({"runs": [r], "jobs": [j.clone()], "workers": [reader],
            "settings": {"history_worker_projects": {"worker-1": ["demo"]}, "project_history_bindings": bindings}});
        assert_eq!(ids(&fixture::view(&s), &config, &j), ["worker-1"]);
        s["settings"]["project_history_bindings"] = json!({"demo": [{"machine": "host-a", "path": "/home/user"}]});
        assert!(ids(&fixture::view(&s), &config, &j).is_empty(), "no subtree grant");
        s["settings"]["project_history_bindings"] = bindings;
        j["private_context_ref_sha256"] = json!("0".repeat(64));
        s["jobs"] = json!([j.clone()]);
        assert!(ids(&fixture::view(&s), &config, &j).is_empty(), "digest mismatch");
    }

    // ------------------------------------------------------------------------- differential against v1

    /// Reads choices from generated bytes.
    struct Pick<'a>(&'a [u8], usize);

    impl Pick<'_> {
        fn byte(&mut self) -> u8 {
            let b = self.0.get(self.1).copied().unwrap_or(0);
            self.1 += 1;
            b
        }
        fn one<T: Clone>(&mut self, items: &[T]) -> T {
            items[self.byte() as usize % items.len()].clone()
        }
        fn chance(&mut self, percent: u8) -> bool {
            self.byte() % 100 < percent
        }
        fn subset(&mut self, items: &[&str]) -> Value {
            let picked: Vec<&str> = items.iter().copied().filter(|_| self.chance(50)).collect();
            json!(picked)
        }
    }

    const WORKERS: [&str; 4] = ["worker-1", "worker-2", "worker-3", "worker-4"];
    const STAGES: [&str; 8] = [
        "plan",
        "implement",
        "test",
        "review",
        "merge",
        "deploy",
        "answer",
        "brainstorm",
    ];

    /// A generated state for `controller.eligible`, as the pure-function shim takes it.
    fn generated(bytes: &[u8]) -> Value {
        let mut p = Pick(bytes, 0);
        let mut demo = json!({"allowed_harnesses": ["codex", "claude"]});
        if p.chance(50) {
            demo["max_parallel"] = json!(p.one(&[0, 1, 2, 3, 9]));
        }
        if p.chance(15) {
            let stage = p.one(&STAGES);
            demo["stage_workers"] = json!({ stage: p.one(&WORKERS) });
        }
        if p.chance(20) {
            demo["deploy_worker"] = json!(p.one(&WORKERS));
        }
        if p.chance(15) {
            demo["environments"] = json!({"staging": {"deploy_worker": p.one(&WORKERS)}});
        }
        if p.chance(20) {
            demo["managed"] = json!(true);
            demo["github_repo"] = json!("acme/demo");
            demo["merge_policy"] = json!(p.one(&["pull_request", "protected_pr"]));
        }
        if p.chance(15) {
            demo["recovery"] = json!({"enabled": false});
        }
        let mut config = json!({"projects": {"demo": demo, "other": {}}});
        if p.chance(50) {
            config["evidence_answer_workers"] = p.subset(&WORKERS);
        }
        let now = 1_800_000_000_i64;
        let count = 1 + p.byte() as usize % 4;
        let mut workers = Vec::new();
        let mut nodes = Vec::new();
        for id in WORKERS.iter().take(count) {
            let mut w = json!({"id": id, "machine": p.one(&["host-a", "host-b"]), "harnesses": p.subset(&["codex", "claude"]),
                "projects": p.one(&[json!(["demo"]), json!(["demo", "other"]), json!(["other"])]),
                "capacity": 1 + p.byte() % 3, "last_seen": now - p.one(&[0, 10, 44, 45, 46, 300]),
                "capabilities": p.subset(&["gpu", PR_MERGE_CAPABILITY])});
            if p.chance(30) {
                w["interactive_lane"] = json!(true);
            }
            if p.chance(40) {
                w["evidence_answers"] = json!(p.chance(80));
                w["evidence_harnesses"] = p.subset(&["codex", "claude"]);
            }
            if p.chance(30) {
                w["publication_scopes"] = json!([{"repo": "acme/demo", "branches": [p.one(&["main", "release"])],
                    "policy": p.one(&["pull_request", "protected_pr"])}]);
            }
            workers.push(w);
            if p.chance(30) {
                let mut node = json!({ "id": id });
                if p.chance(50) {
                    node["enabled"] = json!(p.chance(50));
                }
                if p.chance(20) {
                    node["revoked"] = json!(true);
                }
                if p.chance(40) {
                    node["projects"] = p.one(&[json!(["demo"]), json!(["other"]), json!([])]);
                }
                nodes.push(node);
            }
        }
        let mut run = json!({"id": "run-1", "project": p.one(&["demo", "demo", "demo", "other", "missing"]),
            "status": p.one(&["implementing", "planning", "completed"])});
        if p.chance(5) {
            run["task_deleted"] = json!(true);
        }
        if p.chance(5) {
            run["task_dependency_blocked"] = json!(true);
        }
        if p.chance(5) {
            run["kind"] = json!("session_history");
        }
        let stage = p.one(&STAGES);
        let mut job = json!({"id": "job-1", "run_id": "run-1", "project": p.one(&["demo", "demo", "other"]), "stage": stage,
            "status": "queued", "harness": p.one(&[json!("codex"), json!("claude"), Value::Null]), "depends_on": [],
            "attempt": p.byte() % 2, "failed_workers": p.subset(&WORKERS)});
        if p.chance(30) {
            let worker_id = p.one(&WORKERS);
            let machine = p.one(&["host-a", "host-b"]);
            job["requirements"] = p.one(&[
                json!({ "worker_id": worker_id }),
                json!({ "machines": [machine] }),
                json!({"capabilities": ["gpu"]}),
                json!({}),
            ]);
        }
        if p.chance(10) {
            job["recovery_target"] = json!({"worker_id": p.one(&WORKERS)});
        }
        if p.chance(25) {
            job["evidence_only"] = json!(true);
            job["evidence_workers"] = p.subset(&WORKERS);
            if p.chance(80) {
                job["evidence_context_sha256"] = json!("ab");
            }
        }
        if p.chance(20) {
            job["environment"] = json!("staging");
        }
        if p.chance(50) {
            job["target_branch"] = json!(p.one(&["main", "release"]));
        }
        if stage == "brainstorm" && p.chance(50) {
            job["brainstorm_wait_deadline"] = json!(now + p.one(&[-5, 0, 60]));
        }
        let mut jobs = vec![job];
        for i in 0..(p.byte() % 5) {
            let mut other = json!({"id": format!("job-r{i}"), "run_id": p.one(&["run-1", "run-2"]),
                "status": p.one(&["running", "running", "queued", "succeeded"]),
                "stage": p.one(&["implement", "answer", "test"]), "worker_id": p.one(&WORKERS), "depends_on": []});
            if p.chance(40) {
                other["evidence_only"] = json!(true);
            }
            jobs.push(other);
        }
        json!({"state": {"config": config, "runs": [run], "jobs": jobs, "workers": workers, "nodes": nodes},
            "run_id": "run-1", "job_id": "job-1", "now": now})
    }

    /// The port's decision on a generated request; it also checks that the per-worker `eligible` agrees.
    fn port(request: &Value) -> Value {
        let state = &request["state"];
        let view = fixture::view(state);
        let config = Config::from_v1(&state["config"]);
        let now = TsUs::from_secs(request["now"].as_i64().unwrap());
        let step = view.step("job-1").unwrap();
        let before = view.step("job-1");
        match eligible_workers(&view, &step, &config, now) {
            Err(raised) => json!({"raises": raised.class}),
            Ok(list) => {
                let mut ids: Vec<String> = list.iter().map(|w| w.id().to_string()).collect();
                ids.sort();
                for w in view.workers() {
                    let one = matches!(eligible(&view, &step, &w, &config, now), Eligibility::Eligible { .. });
                    assert_eq!(
                        one,
                        ids.contains(&w.id().to_string()),
                        "eligible() disagrees for {}",
                        w.id()
                    );
                }
                // A pure query: the documents are unchanged (v1 `test_eligible_remains_a_pure_query`).
                assert_eq!(view.step("job-1"), before);
                json!({ "value": ids })
            }
        }
    }

    #[test]
    fn differential_eligibility() {
        let strategy = prop::collection::vec(any::<u8>(), 160).prop_map(|bytes| generated(&bytes));
        let (chose, raised) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        kordlet_testkit::pyfunc::differential("controller.eligible", strategy, |request| {
            let decision = port(request);
            if decision.get("raises").is_some() {
                raised.set(raised.get() + 1);
            } else if decision["value"].as_array().is_some_and(|ids| !ids.is_empty()) {
                chose.set(chose.get() + 1);
            }
            decision
        });
        // The generator reaches both a non-empty choice and a raise, not only empty lists.
        assert!(
            chose.get() > 0 && raised.get() > 0,
            "chose {} raised {}",
            chose.get(),
            raised.get()
        );
    }
}
