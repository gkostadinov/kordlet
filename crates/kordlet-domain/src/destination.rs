//! Destination updates: a verified change whose destination moved before anything was published is brought up to
//! date in a linked task.
//!
//! The linked task applies the exact verified delta onto the current destination. A clean apply goes straight to
//! trusted tests and keeps its review ([`carried_review`], only when the added and removed lines are identical); a
//! conflict gets an agent, then fresh tests and independent review. Normal publication follows. Budgets: 4 updates
//! that needed an agent and 12 in all per original task; the owner asking for an update renews them.
//!
//! DEST-UPDATE-01: one update at a time per destination. A moved merge whose destination (project and branch) has
//! another update or merge in flight waits instead of starting one, first come first served by when the merges
//! stopped ([`QUEUE_KEY`]); `ci_recovery::tick` starts the first waiting one from the newest head known once nothing
//! in flight holds it ([`start_waiting`]), so parallel updates no longer go stale on each other. Only work that goes
//! on by itself is in flight ([`in_flight`]), and no run holds the queue longer than [`HOLD_LIMIT_S`]. A wait costs no
//! budget, and the owner's own request skips the queue. The update's agent only resolves what the worker's apply left
//! and type-checks it (its request is background only, [`request_background`], and its session is capped at
//! [`AGENT_TIMEOUT_S`]), and the review of an agent's resolution checks only the files the agent changed
//! ([`narrow_review`]).
//!
//! The owner's "bring up to date" reads GitHub outside the controller lock in v1. Here the read is the shell's:
//! [`update_reads`] checks the stopped merge and names the three GitHub reads, the facade performs them and submits
//! `UpdateDestination` again with what it read under the reserved body key `github` (see [`start_update`]). An
//! owner's body never carries that key: [`update_reads`] refuses it, as v1 refuses every key but `job_id` and
//! `idempotency_key`.

use std::collections::BTreeSet;

use kordlet_types::{NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::ci_recovery::{
    self, ChildRequest, MESSAGE, Public, QUICK_UPDATE_LIMIT, RUN, SEAMS, STEP, Seams, UPDATE_LIMIT, Work, block, clip,
    create_child, epoch_s, first_line, g, get_or, gs, has_active_work, is_false, is_sha, is_true, lifecycle_reason,
    one_task_plan, public, public_with, py_dumps, py_eq, py_int, py_num, root_run, run_block_reason, same_or_zero,
    sha256_hex, state_key, update, value_error, verified_source,
};
use crate::config::{Config, effective_project};
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::{Run, truthy};
use crate::entities::step::Step;
use crate::prompts::{DestinationUpdateVars, PromptVars};
use crate::reply::Reply;
use crate::view::View;

/// v1 `validate_destination` (`ci_recovery.py:291-312`): accept only a worker-verified move of the exact enrolled
/// destination before any push. The answer is the destination receipt.
pub fn validate_destination(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    result: &Map<String, Value>,
    now: TsUs,
) -> Result<Value, Rejection> {
    validate_destination_with(view, config, run, step, result, now, &SEAMS)
}

/// [`validate_destination`] with the given seams.
pub fn validate_destination_with(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    result: &Map<String, Value>,
    now: TsUs,
    seams: &Seams,
) -> Result<Value, Rejection> {
    let expected = (seams.authority)(view, config, run, step, true, false, now)?;
    let project = effective_project(view, config, run.project())?.to_v1();
    check_receipt(&expected, &project, &step.to_v1(), &Value::Object(result.clone()), now)
}

/// The receipt checks of `validate_destination` after the publication authority answered `expected`.
fn check_receipt(
    expected: &Value,
    project: &Value,
    job: &Value,
    result: &Value,
    now: TsUs,
) -> Result<Value, Rejection> {
    let data = g(result, "data");
    let value = g(data, "destination");
    let wanted = ["target_branch", "target_head", "observed_at", "verified_via"];
    let exact_keys = value
        .as_object()
        .is_some_and(|m| m.len() == wanted.len() && wanted.iter().all(|k| m.contains_key(*k)));
    if !is_false(g(result, "ok"))
        || gs(result, "error") != Some("destination_changed")
        || truthy(g(job, "publication_pending"))
        || !exact_keys
        || gs(value, "verified_via") != Some("github_api")
        || g(value, "target_branch") != g(expected, "target_branch")
        || !is_sha(g(value, "target_head"))
        || g(value, "target_head") == g(expected, "base_commit")
    {
        return Err(value_error("Destination receipt does not match this publication"));
    }
    let stamp = g(value, "observed_at");
    let age = py_num(stamp).filter(|_| !stamp.is_boolean()).map(|s| epoch_s(now) - s);
    if !age.is_some_and(|a| (-60.0..=600.0).contains(&a)) {
        return Err(value_error("Destination observation is stale"));
    }
    let git = g(data, "git");
    if g(git, "head") != g(expected, "head") || g(git, "base_commit") != g(expected, "base_commit") {
        return Err(value_error(
            "Destination receipt differs from the tested source checkpoint",
        ));
    }
    let enrolled = match project.get("merge_commands") {
        Some(Value::Array(items)) => items.clone(),
        _ => return Err(value_error("merge_commands")),
    };
    let commands = g(data, "commands").as_array();
    let good = commands.is_some_and(|commands| {
        (1..=enrolled.len()).contains(&commands.len())
            && commands
                .iter()
                .zip(&enrolled)
                .all(|(item, argv)| item.is_object() && py_eq(g(item, "argv"), argv))
            && commands.last().is_some_and(|last| {
                let code = g(last, "returncode");
                !(code.is_null() || py_eq(code, &json!(0)))
            })
    });
    if !good {
        return Err(value_error(
            "Destination receipt requires the enrolled publisher's failed command",
        ));
    }
    Ok(value.clone())
}

/// v1 `caught_up_mechanically` (`ci_recovery.py:315-321`): a destination update whose verified change applied
/// cleanly, so no agent ran and nothing was repaired.
pub fn caught_up_mechanically(view: &dyn View, run: &Value) -> bool {
    if gs(run, "recovery_kind") != Some("destination_update") || !py_eq(get_or(run, "cycle", &json!(0)), &json!(0)) {
        return false;
    }
    let jobs: Vec<Value> = view
        .steps_of_run(gs(run, "id").unwrap_or_default())
        .iter()
        .map(|s| s.to_v1())
        .filter(|j| gs(j, "stage") == Some("implement"))
        .collect();
    jobs.len() == 1
        && gs(&jobs[0], "status") == Some("succeeded")
        && is_true(g(g(g(g(&jobs[0], "result"), "data"), "integration"), "mechanical"))
}

/// v1 `carried_review` (`ci_recovery.py:324-346`): the approval of an earlier copy of this exact change, when the
/// destination moved without touching it. Only a mechanical update whose worker found the same added and removed
/// lines, and whose Test passed on exactly that head, carries the earlier review.
pub fn carried_review(view: &dyn View, run: &Value, seams: &Seams) -> Result<Option<Value>, Rejection> {
    if !caught_up_mechanically(view, run) {
        return Ok(None);
    }
    let continuation = g(run, "continuation");
    let jobs: Vec<Value> = view
        .steps_of_run(gs(run, "id").unwrap_or_default())
        .iter()
        .map(|s| s.to_v1())
        .collect();
    let Some(implement) = jobs.iter().find(|j| gs(j, "stage") == Some("implement")) else {
        return Ok(None);
    };
    let data = g(g(implement, "result"), "data");
    let integration = g(data, "integration");
    let source = gs(continuation, "source_run_id")
        .and_then(|id| view.run(id))
        .map(|r| r.to_v1());
    let review = source
        .as_ref()
        .and_then(|s| gs(s, "review_job_id"))
        .and_then(|id| view.step(id))
        .map(|s| s.to_v1());
    let (Some(source), Some(review)) = (source, review) else {
        return Ok(None);
    };
    let carried = is_true(g(integration, "identical"))
        && g(integration, "source_head") == g(continuation, "source_head")
        && g(integration, "source_base_commit") == g(continuation, "source_base_commit")
        && g(g(data, "git"), "head") == g(run, "tested_commit")
        && g(&source, "verified_commit") == g(continuation, "source_head")
        && g(&review, "run_id") == g(&source, "id")
        && gs(&review, "status") == Some("succeeded")
        && g(g(g(g(&review, "result"), "data"), "git"), "head") == g(&source, "verified_commit");
    if !carried {
        return Ok(None);
    }
    let result = g(&review, "result").as_object().cloned().unwrap_or_default();
    let verdict = (seams.structured)(&result)?;
    Ok(verdict.get("approved").is_some_and(is_true).then_some(review))
}

/// v1 `stopped_by_moved_destination` (`ci_recovery.py:425-431`): a merge that stopped, before anything was pushed,
/// because its destination had moved.
pub fn stopped_by_moved_destination(run: &Value, job: &Value) -> bool {
    let result = g(job, "result");
    merge_stopped(run, job)
        && !truthy(g(job, "publication_pending"))
        && (gs(result, "error") == Some("destination_changed")
            || summary_text(g(result, "summary")).contains("Destination changed; integrate and retest"))
}

/// Python's `str(x)` for the texts v1 searches.
fn summary_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        other => py_dumps(other, false),
    }
}

/// v1 `_merge_stopped` (`ci_recovery.py:434-438`): an inactive stopped merge of the current cycle, whatever stopped
/// it.
pub fn merge_stopped(run: &Value, job: &Value) -> bool {
    truthy(run)
        && truthy(job)
        && gs(job, "stage") == Some("merge")
        && matches!(gs(job, "status"), Some("failed" | "blocked" | "parked"))
        && same_or_zero(job, run, "cycle")
        // A parked run (`WaitsStops`) is v1's blocked run with its wait.
        && matches!(gs(run, "status"), Some("failed" | "blocked" | "parked"))
        && !matches!(gs(g(run, "ci_recovery"), "status"), Some("queued" | "running"))
}

/// The destination-update prompt variables (`ci_recovery.py:386-391`): the request and the destination branch.
/// `destination_head` and `details` are not in v1's prompt text: `DestinationUpdateVars` in `prompts.rs` declares
/// them, and the L0 template (P1-11) must leave them out to keep v1's text byte-equal, or P1-12 removes them from
/// `DestinationUpdateVars`. `details` is always empty here.
///
/// DEST-UPDATE-01: v1 gave the whole request (up to 9,000 characters) as the update's task, and an agent that read
/// "Step 1, check the samples" redid the task's verification after resolving the conflicts. The request is now only
/// its background ([`request_background`]): the task's title and first paragraph, marked as already implemented,
/// tested and approved. What the session does instead is the worker's to say (its preamble for an update that needs
/// an agent), and the kit's template stays as it is.
pub fn destination_update_vars(title: &str, idea: &str, target: &str, head: &str) -> DestinationUpdateVars {
    DestinationUpdateVars {
        idea: clip(&request_background(title, idea), 9000),
        target_branch: target.to_string(),
        destination_head: head.to_string(),
        details: String::new(),
    }
}

/// The note that ends an update's background: the request is done.
pub const BACKGROUND_NOTE: &str = "(Background only: this request is already implemented, tested and approved. Do not \
redo it, its verification or its sample steps.)";

/// The longest first paragraph an update's background keeps.
const BACKGROUND_PARAGRAPH: usize = 600;

/// DEST-UPDATE-01: the original request as the background of an update and of its review: the task's title, then
/// the request's first paragraph (at most 600 characters) unless it only repeats the title, then [`BACKGROUND_NOTE`].
/// What else the request says is left out, and the text says so.
pub fn request_background(title: &str, idea: &str) -> String {
    let title = first_line(title.trim()).trim();
    let normalized = idea.replace("\r\n", "\n");
    let paragraphs: Vec<&str> = normalized
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let first = paragraphs
        .iter()
        .position(|p| *p != title)
        .map(|at| (at, paragraphs[at]));
    let mut parts: Vec<String> = Vec::new();
    if !title.is_empty() {
        parts.push(title.to_string());
    }
    let mut left_out = false;
    if let Some((at, paragraph)) = first {
        let kept = clip(paragraph, BACKGROUND_PARAGRAPH);
        left_out = kept.chars().count() < paragraph.chars().count() || at + 1 < paragraphs.len();
        parts.push(if kept.chars().count() < paragraph.chars().count() {
            format!("{}…", kept.trim_end())
        } else {
            kept
        });
    }
    if left_out {
        parts.push("(The rest of the request is left out.)".to_string());
    }
    parts.push(BACKGROUND_NOTE.to_string());
    parts.join("\n\n")
}

/// v1 `handle_destination_moved` (`ci_recovery.py:349-422`), inside the completion: integrate the newer destination
/// in a linked task, or stop with the reason the owner must see. `moved` is the receipt (the step's own when
/// `None`); `owner` renews the budget.
pub fn handle_moved(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    moved: Option<&Value>,
    owner: bool,
) -> Result<Vec<NewEvent>, Rejection> {
    handle_moved_with(ctx, run, step, moved, owner, &SEAMS)
}

/// [`handle_moved`] with the given seams.
pub fn handle_moved_with(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    moved: Option<&Value>,
    owner: bool,
    seams: &Seams,
) -> Result<Vec<NewEvent>, Rejection> {
    // IDEAS-01: an idea's finish run is brought up to date by starting its finish card again, never by applying its
    // change (the target merged into the idea branch) onto the new target.
    if crate::idea_finish::finish_lineage(ctx.view, &run.to_v1()).is_some() {
        let mut work = crate::board::card::Work::new(ctx);
        crate::idea_finish::destination_moved(&BoardSeams(seams), &mut work, run.id(), step.id())?;
        return Ok(work.finish().events);
    }
    let mut work = Work::new(ctx);
    moved_in(&mut work, run.id(), step.id(), moved, owner, seams, None)?;
    // DEST-UPDATE-01: an update waiting for nothing in flight any more goes now.
    start_waiting(&mut work, seams);
    Ok(work.events)
}

/// The board's seams for an idea's finish run, from the seams the destination handling was given: its step queue,
/// plan checks and structured verdicts are the given ones; what they do not cover (starting and cancelling a run,
/// finishing one, a plan's single step and the delegation reads) is the engine's.
pub(crate) struct BoardSeams<'s>(pub(crate) &'s Seams);

impl crate::board::completion::Seams for BoardSeams<'_> {
    fn submit(&self, ctx: &mut Ctx<'_>, body: Map<String, Value>, lane_context: Value) -> Result<Decision, Rejection> {
        crate::board::completion::Live.submit(ctx, body, lane_context)
    }

    fn cancel(&self, ctx: &mut Ctx<'_>, run: &Run) -> Result<Decision, Rejection> {
        crate::board::completion::Live.cancel(ctx, run)
    }

    fn queue_step(
        &self,
        ctx: &mut Ctx<'_>,
        run: &Run,
        stage: &str,
        prompt: &str,
        opts: crate::pipeline::StepOptions,
    ) -> Result<(Step, Vec<NewEvent>), Rejection> {
        (self.0.queue_step)(ctx, run, stage, prompt, opts)
    }

    fn finish_run(
        &self,
        ctx: &mut Ctx<'_>,
        run: &Run,
        status: crate::entities::run::RunStatus,
        summary: &str,
        cause: Option<crate::entities::run::BlockCause>,
    ) -> Vec<NewEvent> {
        crate::board::completion::Live.finish_run(ctx, run, status, summary, cause)
    }

    fn validate_plan(
        &self,
        plan: &Map<String, Value>,
        allowed: &[String],
    ) -> Result<Vec<Map<String, Value>>, Rejection> {
        (self.0.validate_plan)(plan, allowed)
    }

    fn single_step(&self, plan: Map<String, Value>, project: &Value) -> Map<String, Value> {
        crate::board::completion::Live.single_step(plan, project)
    }

    fn structured(&self, result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection> {
        (self.0.structured)(result)
    }

    fn after_completion(&self, ctx: &mut Ctx<'_>, run: &Run) -> Vec<NewEvent> {
        crate::board::completion::Live.after_completion(ctx, run)
    }

    fn carried_review(&self, view: &dyn View, config: &Config, run: &Run) -> Option<Step> {
        crate::board::completion::Live.carried_review(view, config, run)
    }

    fn resolve_delegate(&self, view: &dyn View, config: &Config, run: &Run) -> Result<Option<Run>, Rejection> {
        crate::board::completion::Live.resolve_delegate(view, config, run)
    }
}

/// What [`moved_in`] did with a moved destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moved {
    /// The receipt was handled before: nothing changed.
    Seen,
    /// The update stopped with the reason the owner must see.
    Stopped,
    /// Another update or merge into the destination is in flight: the update waits for it (DEST-UPDATE-01).
    Waiting,
    /// The linked update task was created.
    Created,
}

/// Integrates the newer destination in a linked task, waits for the update or merge ahead of it, or stops with the
/// reason the owner must see. `queued` is the waiting entry [`start_waiting`] starts: its turn came, so it does not
/// wait again, and it keeps the signature of the receipt it waited with.
fn moved_in(
    work: &mut Work<'_, '_>,
    run_id: &str,
    step_id: &str,
    moved: Option<&Value>,
    owner: bool,
    seams: &Seams,
    queued: Option<&Value>,
) -> Result<Moved, Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let job = work.step(step_id).ok_or(Rejection::NotFound)?;
    let root = root_run(&work.view(), &run)?;
    let root_id = gs(&root, "id").unwrap_or_default().to_string();
    let root_card = match gs(&root, "card_id").filter(|s| !s.is_empty()) {
        Some(id) => work.card(id).ok_or(Rejection::NotFound)?,
        None => json!({}),
    };
    let mut state = work
        .setting(&state_key(&root_id))
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"attempts": 0, "entries": []}));
    let moved = match moved.filter(|m| truthy(m)) {
        Some(m) => m.clone(),
        None => g(g(g(&job, "result"), "data"), "destination").clone(),
    };
    let target = gs(&moved, "target_branch").unwrap_or_default().to_string();
    let signature = match queued.and_then(|entry| gs(entry, "signature")) {
        Some(signature) => signature.to_string(),
        None => sha256_hex(&py_dumps(
            &json!([
                "destination",
                g(&job, "id"),
                g(&job, "attempt"),
                g(&moved, "target_head")
            ]),
            true,
        )),
    };
    let entries = g(&state, "entries").as_array().cloned().unwrap_or_default();
    if entries.iter().any(|e| gs(e, "signature") == Some(signature.as_str())) {
        return Ok(Moved::Seen);
    }
    // DEST-UPDATE-01: the same receipt again for an update that already waits its turn changes nothing; the owner's
    // own request starts it at once (below).
    if queued.is_none() && !owner && gs(g(&state, WAIT_KEY), "signature") == Some(signature.as_str()) {
        return Ok(Moved::Seen);
    }
    let mut reason = lifecycle_reason(&work.view(), &run);
    if reason.is_none() {
        reason = run_block_reason(&work.view(), work.config(), &run, work.now())?;
    }
    // IDEAS-FIX-05: a card its idea no longer takes (dropped from it, or the idea finishing, merged or closed) gets no
    // linked task: it could never land.
    if reason.is_none() {
        reason = crate::idea_finish::landing_refusal(&work.view(), &root_card);
    }
    if work.setting("paused").is_some_and(|p| truthy(&p)) && reason.is_none() {
        reason = Some("Controller is paused; the change will be brought up to date after admissions resume".into());
    }
    if owner {
        update(&mut state, json!({"budget_from": entries.len()}));
    }
    let from = py_int(g(&state, "budget_from"))
        .unwrap_or(0)
        .clamp(0, entries.len() as i128) as usize;
    let updates: Vec<Value> = entries[from..]
        .iter()
        .filter(|e| gs(e, "kind") == Some("destination_update"))
        .map(|e| gs(e, "run_id").and_then(|id| work.run(id)).unwrap_or_else(|| json!({})))
        .collect();
    let view = work.view();
    let slow = updates.iter().filter(|u| !caught_up_mechanically(&view, u)).count();
    if (slow >= UPDATE_LIMIT || updates.len() >= QUICK_UPDATE_LIMIT) && reason.is_none() {
        reason = Some(format!(
            "{target} moved on before each of the {} merges Kordlet tried after bringing this change up to date ({slow} needed an agent); check what keeps changing it",
            updates.len()
        ));
    }
    if has_active_work(work, run_id) && reason.is_none() {
        reason = Some("Other workflow work is active; reconcile its source before updating the destination".into());
    }
    // PR-ONLY-LINEAGE-01: a run that only opens a pull request is brought up to date by a linked task that, like it,
    // has no target branch and opens its pull request from the same branch; it never merges.
    let pull_request = crate::publication::state::pull_request_only(&run);
    if let Some(reason) = reason {
        // A stop ends the wait too, so the next update into the destination goes.
        if let Value::Object(map) = &mut state {
            map.remove(WAIT_KEY);
        }
        if queued.is_none() {
            leave_queue(work, &root_id);
        }
        work.put_setting(&state_key(&root_id), state.clone());
        block(work, run_id, &reason);
        let current = work.run(run_id).unwrap_or(run);
        public(
            work,
            &root,
            &state,
            Public {
                status: "needs_owner",
                summary: &reason,
                child: Some(&current),
                reason: "destination_update_stopped",
                requires_owner: true,
            },
        );
        return Ok(Moved::Stopped);
    }
    // DEST-UPDATE-01: another update or merge into this destination is in flight, or an earlier stopped merge waits
    // for one: this update waits its turn, so it starts from the head they leave and does not go stale on them. The
    // owner's own "Bring up to date and merge" skips the queue.
    if queued.is_none() && !owner {
        let project_id = gs(&run, "project").unwrap_or_default().to_string();
        let queue = queue_of(work);
        let ahead = {
            let view = work.view();
            let here = Here {
                view: &view,
                config: work.config(),
                now: work.now(),
            };
            ahead_of(&here, &queue, &project_id, &target, &root_id)
        };
        if let Some(ahead) = ahead {
            let waiting = Waiting {
                run: &run,
                job: &job,
                root: &root,
                moved: &moved,
                signature: &signature,
                pull_request,
            };
            wait(work, &waiting, &mut state, &ahead);
            return Ok(Moved::Waiting);
        }
    }
    let mut verified = run.clone();
    update(&mut verified, json!({"status": "verified"}));
    let source = verified_source(&work.view(), work.config(), &verified, 0)?;
    let project = work.project(gs(&run, "project").unwrap_or_default())?;
    let default_harness = get_or(&project, "planner_harness", &json!("codex")).clone();
    let harness = get_or(&run, "brain_harness", &default_harness).clone();
    let vars = destination_update_vars(
        &task_title(&root, &root_card),
        gs(&root, "idea").unwrap_or_default(),
        &target,
        gs(&moved, "target_head").unwrap_or_default(),
    );
    let vars = PromptVars::DestinationUpdate(vars);
    let prompt = crate::ci_recovery::render(work.ctx, &run, &harness, vars);
    let title = format!("Bring the verified change up to date with {target}");
    let plan = one_task_plan(&title, "integrate-results", &title, &prompt, &harness);
    let deploy = is_true(g(g(&run, "terminal_permissions"), "deploy"));
    let action = create_child(
        work,
        seams,
        &run,
        ChildRequest {
            text: gs(&root, "idea").unwrap_or_default().to_string(),
            kind: "task",
            merge: true,
            deploy,
            base_commit: g(&moved, "target_head").clone(),
            source_context: json!({"github_repo": g(&project, "github_repo"), "branch": target}),
            source_head: g(&source, "head").clone(),
            source_bundle: g(&source, "bundle").clone(),
            seed_mode: "integration",
            external_plan: Some(plan),
            completion_action: g(&run, "completion_action").clone(),
            target_branch: ci_recovery::lineage_target(&run, &json!(target)),
        },
    )?;
    let child_id = gs(&action, "run_id").unwrap_or_default().to_string();
    cap_agent_time(work, &child_id);
    let mut child = work.run(&child_id).ok_or(Rejection::NotFound)?;
    ci_recovery::keep_publication_branch(&run, &mut child);
    let ci_autofix = get_or(&root_card, "ci_autofix", get_or(&root, "ci_autofix", &json!(true))).clone();
    let title_source = task_title(&root, &root_card);
    update(
        &mut child,
        json!({"ci_autofix": ci_autofix, "recovery_kind": "destination_update", "ci_recovery_root_run_id": root_id,
               "ci_recovery_root_card_id": g(&root, "card_id"), "publication_requested": true,
               "publication_title": clip(&title_source, 180)}),
    );
    if let Some(Value::Object(cont)) = child.get_mut("continuation") {
        cont.insert("action_kind".into(), json!("destination_update"));
    }
    work.put(RUN, &child);
    let card_id = gs(&child, "card_id").unwrap_or_default().to_string();
    // IDEAS-FIX-04 (2): the linked task of a card of a live idea (its landing in the idea branch conflicted) is of
    // the same idea, so it lands for that card through the idea's path, never the per-card one.
    let idea_id = crate::idea_finish::belongs_to_idea(&work.view(), &root_card)
        .then(|| g(&root_card, crate::ideas::IDEA_ID_KEY).clone());
    if let Some(mut card) = work.card(&card_id) {
        let title = format!(
            "Update for {target}: {}",
            clip(gs(&root_card, "title").unwrap_or("original task"), 100)
        );
        let now = work.now_text();
        update(
            &mut card,
            json!({"title": title, "ci_autofix": g(&child, "ci_autofix"), "updated_at": now}),
        );
        if let Some(idea_id) = idea_id {
            update(&mut card, json!({crate::ideas::IDEA_ID_KEY: idea_id}));
        }
        work.put(ci_recovery::CARD, &card);
    }
    let updates = py_int(g(&state, "updates")).unwrap_or(0) + 1;
    let now = work.now_text();
    let mut entries = entries;
    entries.push(json!({"signature": signature, "kind": "destination_update", "source_run_id": run_id,
        "source_head": g(&source, "head"), "target_head": g(&moved, "target_head"), "run_id": child_id, "card_id": card_id,
        "created_at": now}));
    update(
        &mut state,
        json!({"updates": updates, "entries": entries, "active_run_id": child_id}),
    );
    // DEST-UPDATE-01: its turn came (or nothing was ahead): it no longer waits.
    if let Value::Object(map) = &mut state {
        map.remove(WAIT_KEY);
    }
    if queued.is_none() {
        leave_queue(work, &root_id);
    }
    work.put_setting(&state_key(&root_id), state.clone());
    let summary = if pull_request {
        format!(
            "Tests and review passed, but {target} moved on before the pull request was opened. A linked task is bringing the change up to date; fresh tests and review run before it opens the pull request, and nothing is merged."
        )
    } else {
        format!(
            "Tests and review passed, but {target} moved on before the merge. A linked task is bringing the change up to date; fresh tests and review run before it merges."
        )
    };
    block(work, run_id, &summary);
    let mut message_action = action.clone();
    update(&mut message_action, json!({"kind": "merge", "status": "queued"}));
    let message_id = work.uid("msg");
    work.put(
        MESSAGE,
        &json!({"id": message_id, "run_id": run_id, "role": "assistant", "source": "controller_action",
                "created_at": now, "text": summary, "action": message_action}),
    );
    let child = work.run(&child_id).unwrap_or(child);
    public(
        work,
        &root,
        &state,
        Public {
            status: "queued",
            summary: &format!("Bringing the change up to date with {target}: waiting for a worker"),
            child: Some(&child),
            reason: "destination_update",
            requires_owner: false,
        },
    );
    let mut data = json!({"source_run_id": run_id, "run_id": child_id, "target_head": g(&moved, "target_head"),
                          "update": updates, "limit": UPDATE_LIMIT});
    if queued.is_some() {
        update(&mut data, json!({"waited": true}));
    }
    work.event("destination_update.queued", data, Some(&root_id));
    Ok(Moved::Created)
}

/// The task's own title: its publication title, its card's, else the request's first line.
fn task_title(root: &Value, root_card: &Value) -> String {
    [g(root, "publication_title"), g(root_card, "title")]
        .into_iter()
        .find(|v| truthy(v))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| first_line(gs(root, "idea").unwrap_or_default()).to_string())
}

/// DEST-UPDATE-01: an update's agent only resolves what the worker's apply left and type-checks it, so its session
/// gets at most [`AGENT_TIMEOUT_S`] (less when the project's limit is lower). A clean apply runs no agent at all, so
/// the limit only ever applies to an apply that left conflicts or parts of the patch.
fn cap_agent_time(work: &mut Work<'_, '_>, child_id: &str) {
    for mut job in work.steps(child_id) {
        if gs(&job, "stage") != Some("implement") || gs(&job, "status") != Some("queued") {
            continue;
        }
        let mut limits = g(&job, "limits").as_object().cloned().unwrap_or_default();
        let current = limits
            .get("timeout_s")
            .and_then(py_int)
            .unwrap_or(i128::from(AGENT_TIMEOUT_S));
        let capped = current.clamp(30, i128::from(AGENT_TIMEOUT_S));
        if limits.get("timeout_s").and_then(py_int) == Some(capped) {
            continue;
        }
        limits.insert("timeout_s".into(), json!(capped as i64));
        update(&mut job, json!({"limits": limits}));
        work.put(STEP, &job);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// DEST-UPDATE-01: one update at a time per destination.
// ---------------------------------------------------------------------------------------------------------------

/// The controller's setting of waiting updates: `{"waiting": [entry, ...], "heads": {"<project> <branch>": {"head",
/// "at", "watch"}}}`. An entry (`root_id`, `run_id`, `job_id`, `attempt`, `project`, `target_branch`, `target_head`,
/// `observed_at`, `since`, `signature`) is a merge stopped on a moved destination, in the order the merges stopped.
/// `heads` keeps the newest head each destination is known to have (from the stopped merges' receipts and the merges
/// that finished since) and the runs ahead whose merge may give a newer one (`watch`). v1 never reads it.
pub const QUEUE_KEY: &str = "destination_update_queue";

/// The key of a lineage state (`ci_recovery:<root>`) whose update waits: `{signature, run_id, job_id,
/// target_branch, since, ahead_run_id, others}`. While it is set, `ci_recovery::tick` leaves the lineage to
/// [`start_waiting`].
pub const WAIT_KEY: &str = "destination_wait";

/// The reason code of a waiting update's progress.
pub const WAITING_REASON: &str = "destination_update_waiting";

/// The longest session an update's agent gets. A clean apply runs no agent at all (the worker integrates it
/// mechanically), so an agent's session is always one that resolves what the apply left: conflicts, or parts of the
/// patch that did not apply. It only resolves them and type-checks.
pub const AGENT_TIMEOUT_S: i64 = 60 * 60;

/// How long a run in flight into a destination may go without progress (no live lease, no step change) and still
/// hold the updates waiting for it. A run that stops progressing without failing (a merge nothing can claim yet, a
/// parked update) would otherwise hold every update into its branch for good; past this, the first waiting update
/// starts anyway, and an update that goes stale on it waits again. A progressing run holds them however long it takes.
pub const HOLD_LIMIT_S: f64 = 90.0 * 60.0;

/// How long after its last lease a queued merge still counts as in flight although no online worker can claim it now
/// (a publisher that restarts, a lease that just expired).
const LEASE_GRACE_US: i64 = 10 * 60 * TsUs::SECOND;

/// The statuses in which a destination update is on its way to its merge by itself. `planned`, `implemented`,
/// `tested` and `verified` rest for the owner unless the card is on autopilot ([`update_going`]); a run whose merge succeeded is no
/// longer in flight, whatever its status (`deploying`).
const GOING: [&str; 7] = [
    "planning",
    "running",
    "implementing",
    "testing",
    "reviewing",
    "merging",
    "landing",
];

/// What a waiting update waits for: the run in flight into its destination, or the waiting update ahead of it.
#[derive(Debug, Clone, PartialEq)]
struct Ahead {
    run_id: String,
    card_id: String,
    title: String,
    in_flight: bool,
}

/// The stopped merge that waits.
struct Waiting<'a> {
    run: &'a Value,
    job: &'a Value,
    root: &'a Value,
    moved: &'a Value,
    signature: &'a str,
    pull_request: bool,
}

/// What deciding whether work is in flight reads: the view, the configuration (which workers may claim a step) and
/// the time.
struct Here<'a> {
    view: &'a dyn View,
    config: &'a Config,
    now: TsUs,
}

impl Here<'_> {
    fn now_s(&self) -> f64 {
        epoch_s(self.now)
    }
}

/// The key of a destination in [`QUEUE_KEY`]'s `heads` (a branch name has no space).
fn dest_key(project: &str, target: &str) -> String {
    format!("{project} {target}")
}

fn queue_of(work: &Work<'_, '_>) -> Value {
    work.setting(QUEUE_KEY)
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"waiting": [], "heads": {}}))
}

fn queue_entries(queue: &Value) -> Vec<Value> {
    g(queue, "waiting").as_array().cloned().unwrap_or_default()
}

fn entry_key(entry: &Value) -> String {
    dest_key(
        gs(entry, "project").unwrap_or_default(),
        gs(entry, "target_branch").unwrap_or_default(),
    )
}

/// The root of a run's lineage: the original task of a linked one, else the run itself.
fn lineage_root_id(run: &Value) -> &str {
    gs(run, "ci_recovery_root_run_id")
        .filter(|s| !s.is_empty())
        .or_else(|| gs(run, "id"))
        .unwrap_or_default()
}

/// The branch a merge step publishes to: its own target, else its run's.
fn merge_target<'v>(job: &'v Value, run: &'v Value) -> &'v str {
    gs(job, "target_branch")
        .filter(|s| !s.is_empty())
        .or_else(|| gs(run, "target_branch"))
        .unwrap_or_default()
}

/// The destination a destination update brings its change up to date with (a pull-request-only one has no target
/// branch, only its source branch).
fn update_target(run: &Value) -> &str {
    gs(g(run, "source_context"), "branch")
        .filter(|s| !s.is_empty())
        .or_else(|| gs(run, "target_branch"))
        .unwrap_or_default()
}

/// Whether a run's merge already succeeded: it is no longer in flight into its destination (a run that deploys next
/// changes the branch no more).
fn merge_landed(view: &dyn View, run_id: &str) -> bool {
    view.steps_of_run(run_id).iter().any(|s| {
        let job = s.to_v1();
        gs(&job, "stage") == Some("merge") && gs(&job, "status") == Some("succeeded")
    })
}

/// Whether a queued merge goes on by itself: an online, enabled worker could claim it now (capacity aside: a busy
/// publisher frees up), or it was leased within [`LEASE_GRACE_US`]. A merge nothing can claim (pinned to a machine
/// that is offline or paused) is not in flight: it would hold the destination for as long as nothing claims it.
fn claimable(here: &Here<'_>, step: &Step) -> bool {
    if here
        .view
        .lease(step.id())
        .is_some_and(|lease| here.now.0 - (lease.lease_until_us as i64) < LEASE_GRACE_US)
    {
        return true;
    }
    let Some(run) = here.view.run(step.run_id()) else {
        return false;
    };
    crate::sched::eligible::eligible_among(here.view, here.config, here.now, step, &run, &here.view.workers(), &[])
        .is_ok_and(|workers| !workers.is_empty())
}

/// Whether a destination update's card is on autopilot, so a lane it rests in moves on without the owner.
fn on_autopilot(view: &dyn View, run: &Value) -> bool {
    gs(run, "card_id")
        .filter(|id| !id.is_empty())
        .and_then(|id| view.card(id))
        .map(|c| c.to_v1())
        .is_some_and(|card| truthy(g(&card, "autopilot")) && !truthy(g(&card, "managed_externally")))
}

/// Whether a destination update is still on its way to its merge by itself: a running step, a queued step other than
/// its merge, a queued merge some worker can claim ([`claimable`]), or a status of that way. `planned`,
/// `implemented` and `tested` count only on autopilot (else they wait for the owner), a parked one only while its
/// wait clears by itself. A stopped, failed, finished or trashed one is not, nor one whose merge succeeded.
fn update_going(here: &Here<'_>, run: &Value) -> bool {
    let id = gs(run, "id").unwrap_or_default();
    if merge_landed(here.view, id) {
        return false;
    }
    let mut queued_merges = Vec::new();
    for step in here.view.steps_of_run(id) {
        let job = step.to_v1();
        if gs(&job, "stage") == Some("answer") {
            continue;
        }
        match (gs(&job, "status"), gs(&job, "stage")) {
            (Some("running"), _) => return true,
            (Some("queued"), Some("merge")) => queued_merges.push(step),
            (Some("queued"), _) => return true,
            _ => {}
        }
    }
    if !queued_merges.is_empty() {
        return queued_merges.iter().any(|step| claimable(here, step));
    }
    match gs(run, "status") {
        Some("parked") => !crate::ideas::waits_on_owner(here.view, id),
        // `verified`: the review passed and the merge is about to be queued (in the next decision): an update on
        // autopilot between its review and its merge still holds the branch.
        Some("planned" | "implemented" | "tested" | "verified") => on_autopilot(here.view, run),
        Some(status) => GOING.contains(&status),
        None => false,
    }
}

/// The runs in flight into a destination, oldest work first: a run with a running merge into it, or a queued one
/// some worker can claim, and a destination update bringing a change up to date with it ([`update_going`]).
/// `except_root` leaves out one lineage (the waiting update's own).
fn in_flight(here: &Here<'_>, project: &str, target: &str, except_root: Option<&str>) -> Vec<Value> {
    let view = here.view;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut keep = |run: Value, out: &mut Vec<Value>| {
        let id = gs(&run, "id").unwrap_or_default().to_string();
        if except_root.is_some_and(|root| lineage_root_id(&run) == root)
            || lifecycle_reason(view, &run).is_some()
            || seen.contains(&id)
        {
            return;
        }
        seen.insert(id);
        out.push(run);
    };
    let running = view.running_steps().into_iter().map(|s| (s, true));
    for (step, is_running) in running.chain(view.queued_steps().into_iter().map(|s| (s, false))) {
        let job = step.to_v1();
        if gs(&job, "stage") != Some("merge") {
            continue;
        }
        let Some(run) = gs(&job, "run_id").and_then(|id| view.run(id)).map(|r| r.to_v1()) else {
            continue;
        };
        if gs(&run, "project") != Some(project)
            || merge_target(&job, &run) != target
            || merge_landed(view, gs(&run, "id").unwrap_or_default())
        {
            continue;
        }
        if is_running || claimable(here, &step) {
            keep(run, &mut out);
        }
    }
    for run in view.nonterminal_runs() {
        let run = run.to_v1();
        if gs(&run, "recovery_kind") == Some("destination_update")
            && gs(&run, "project") == Some(project)
            && update_target(&run) == target
            && update_going(here, &run)
        {
            keep(run, &mut out);
        }
    }
    out
}

/// The runs in flight into a destination that hold its waiting updates: [`in_flight`] without those that stopped
/// progressing ([`progressing`]). A healthy run holds them however long it takes: starting the next update past it
/// would only go stale on its merge and spend update budget.
fn blockers(here: &Here<'_>, queue: &Value, project: &str, target: &str, except_root: Option<&str>) -> Vec<Value> {
    let held = g(g(g(queue, "heads"), &dest_key(project, target)), "held");
    in_flight(here, project, target, except_root)
        .into_iter()
        .filter(|run| progressing(here, run, held))
        .collect()
}

/// Whether a run in flight is still progressing: a running step holds a live lease, or a step of the run changed
/// (was created, started or finished) less than [`HOLD_LIMIT_S`] ago. A run none of whose steps records when it
/// changed is measured from when it began to hold the destination (`held`).
fn progressing(here: &Here<'_>, run: &Value, held: &Value) -> bool {
    let id = gs(run, "id").unwrap_or_default();
    let now = here.now_s();
    let steps = here.view.steps_of_run(id);
    let mut last: Option<f64> = None;
    for step in &steps {
        let job = step.to_v1();
        if gs(&job, "status") == Some("running")
            && here
                .view
                .lease(step.id())
                .is_some_and(|lease| (lease.lease_until_us as i64) > here.now.0)
        {
            return true;
        }
        for key in ["created_at", "started_at", "completed_at", "updated_at"] {
            if let Some(at) = gs(&job, key).and_then(kordlet_types::time::parse_rfc3339).map(epoch_s) {
                last = Some(last.map_or(at, |l: f64| l.max(at)));
            }
        }
    }
    match last.or_else(|| py_num(g(held, id))) {
        Some(at) => now - at < HOLD_LIMIT_S,
        None => true,
    }
}

/// Stamps when each run in flight into a destination began to hold its waiting updates, and forgets the runs no
/// longer in flight; watches each of them, so its merge gives the destination's newer head.
fn hold(queue: &mut Value, key: &str, flying: &[Value], now: f64) {
    let mut heads = g(queue, "heads").as_object().cloned().unwrap_or_default();
    let mut known = heads.get(key).cloned().unwrap_or_else(|| json!({}));
    let before = g(&known, "held").as_object().cloned().unwrap_or_default();
    let mut held = Map::new();
    let mut ids = g(&known, "watch").as_array().cloned().unwrap_or_default();
    for run in flying {
        let Some(id) = gs(run, "id") else {
            continue;
        };
        held.insert(id.to_string(), before.get(id).cloned().unwrap_or_else(|| json!(now)));
        if !ids.iter().any(|w| w.as_str() == Some(id)) {
            ids.push(json!(id));
        }
    }
    update(&mut known, json!({"held": held, "watch": ids}));
    heads.insert(key.to_string(), known);
    update(queue, json!({"heads": heads}));
}

/// The title a waiting card names another task by: its original task's.
fn run_title(view: &dyn View, run: &Value) -> String {
    let root = gs(run, "ci_recovery_root_run_id")
        .filter(|s| !s.is_empty())
        .and_then(|id| view.run(id))
        .map(|r| r.to_v1())
        .unwrap_or_else(|| run.clone());
    let card = gs(&root, "card_id")
        .filter(|s| !s.is_empty())
        .and_then(|id| view.card(id))
        .map(|c| c.to_v1())
        .unwrap_or_else(|| json!({}));
    clip(&task_title(&root, &card), 120)
}

fn ahead_from(view: &dyn View, run: &Value, in_flight: bool) -> Ahead {
    Ahead {
        run_id: gs(run, "id").unwrap_or_default().to_string(),
        card_id: gs(run, "card_id").unwrap_or_default().to_string(),
        title: run_title(view, run),
        in_flight,
    }
}

/// Whether a waiting entry still stands: its lineage still waits with it, its merge is still the stopped one, and
/// its task was neither trashed, cancelled, restarted nor started again by the owner.
fn entry_live(view: &dyn View, entry: &Value) -> bool {
    let root_id = gs(entry, "root_id").unwrap_or_default();
    let state = view.setting(&state_key(root_id)).unwrap_or(Value::Null);
    if gs(g(&state, WAIT_KEY), "signature").is_none() || gs(g(&state, WAIT_KEY), "signature") != gs(entry, "signature")
    {
        return false;
    }
    let Some(run) = gs(entry, "run_id").and_then(|id| view.run(id)).map(|r| r.to_v1()) else {
        return false;
    };
    if lifecycle_reason(view, &run).is_some() || !matches!(gs(&run, "status"), Some("blocked" | "failed" | "parked")) {
        return false;
    }
    let Some(job) = gs(entry, "job_id").and_then(|id| view.step(id)).map(|s| s.to_v1()) else {
        return false;
    };
    if !py_eq(g(&job, "attempt"), g(entry, "attempt")) || matches!(gs(&job, "status"), Some("queued" | "running")) {
        return false;
    }
    let Some(root) = view.run(root_id).map(|r| r.to_v1()) else {
        return false;
    };
    // A card the owner started again has a new run: the stopped one no longer lands for it.
    match gs(&root, "card_id").filter(|s| !s.is_empty()) {
        Some(card_id) => view
            .card(card_id)
            .map(|c| c.to_v1())
            .is_some_and(|card| gs(&card, "run_id") == Some(root_id)),
        None => true,
    }
}

/// What an update into `project`'s `target` for the lineage `root_id` waits for, if anything: the first run in
/// flight into that destination that still holds it ([`blockers`]), else the first live waiting update before it
/// (any, when it is not waiting yet). The second value is how many other waiting updates go first.
fn ahead_of(here: &Here<'_>, queue: &Value, project: &str, target: &str, root_id: &str) -> Option<(Ahead, usize)> {
    let view = here.view;
    let key = dest_key(project, target);
    let before: Vec<Value> = queue_entries(queue)
        .into_iter()
        .filter(|e| entry_key(e) == key)
        .take_while(|e| gs(e, "root_id") != Some(root_id))
        .filter(|e| entry_live(view, e))
        .collect();
    let flying = blockers(here, queue, project, target, Some(root_id));
    if let Some(run) = flying.first() {
        return Some((ahead_from(view, run, true), before.len()));
    }
    let first = before.first()?;
    let run = gs(first, "run_id").and_then(|id| view.run(id)).map(|r| r.to_v1())?;
    Some((ahead_from(view, &run, false), before.len() - 1))
}

/// The newer of a destination's known head and a receipt's, by when the controller handled each receipt (the
/// controller's clock, which a merge's completion is recorded in too; a receipt's own `observed_at` is the worker's).
fn note_head(queue: &mut Value, key: &str, head: &Value, at: f64) {
    note(queue, key, head, at, ("head", "at"));
}

/// The newest merge commit a watched run left in a destination, by when its merge completed.
fn note_merged(queue: &mut Value, key: &str, head: &Value, at: f64) {
    note(queue, key, head, at, ("merged_head", "merged_at"));
}

fn note(queue: &mut Value, key: &str, head: &Value, at: f64, (head_key, at_key): (&str, &str)) {
    if !is_sha(head) {
        return;
    }
    let mut heads = g(queue, "heads").as_object().cloned().unwrap_or_default();
    let mut known = heads.get(key).cloned().unwrap_or_else(|| json!({}));
    let older = py_num(g(&known, at_key)).is_none_or(|known_at| at > known_at);
    if older {
        update(&mut known, json!({head_key: head, at_key: at}));
    }
    heads.insert(key.to_string(), known);
    update(queue, json!({"heads": heads}));
}

/// How long before a receipt's handling a watched merge may have completed and still be preferred to the head the
/// receipt saw: the worker observed the branch before the controller handled the receipt.
const MERGE_RECEIPT_SLACK_S: f64 = 120.0;

/// The head a waiting update starts from: the merge commit a watched run left after the update began to wait or the
/// newest receipt was handled (less [`MERGE_RECEIPT_SLACK_S`]), else the newest head a stopped merge's receipt saw
/// (both by the controller's clock), else its own receipt's.
fn start_head(known: &Value, entry: &Value) -> (Value, Value) {
    let since = entry_since(entry);
    let merged = g(known, "merged_head");
    let merged_at = py_num(g(known, "merged_at"));
    let observed_at = py_num(g(known, "at"));
    // A receipt is stamped when the controller handled it, after the worker observed the branch: a merge that
    // completed up to MERGE_RECEIPT_SLACK_S before that may be newer than what the receipt saw.
    let latest = match (since, observed_at) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if is_sha(merged)
        && let Some(at) = merged_at.filter(|at| latest.is_none_or(|latest| *at + MERGE_RECEIPT_SLACK_S >= latest))
    {
        return (merged.clone(), json!(at));
    }
    if is_sha(g(known, "head")) {
        return (g(known, "head").clone(), g(known, "at").clone());
    }
    (g(entry, "target_head").clone(), g(entry, "observed_at").clone())
}

/// When a waiting entry began to wait, in the controller's epoch seconds.
fn entry_since(entry: &Value) -> Option<f64> {
    py_num(g(entry, "since_s")).or_else(|| {
        gs(entry, "since")
            .and_then(kordlet_types::time::parse_rfc3339)
            .map(epoch_s)
    })
}

/// Whether a lineage's update waits in its destination's queue.
pub(crate) fn waits(view: &dyn View, root_id: &str) -> bool {
    view.setting(QUEUE_KEY)
        .map(|queue| queue_entries(&queue).iter().any(|e| gs(e, "root_id") == Some(root_id)))
        .unwrap_or(false)
}

/// Removes a lineage's waiting entry (its update started or stopped).
fn leave_queue(work: &mut Work<'_, '_>, root_id: &str) {
    let Some(queue) = work.setting(QUEUE_KEY).filter(Value::is_object) else {
        return;
    };
    let entries = queue_entries(&queue);
    let kept: Vec<Value> = entries
        .iter()
        .filter(|e| gs(e, "root_id") != Some(root_id))
        .cloned()
        .collect();
    if kept.len() != entries.len() {
        let mut queue = queue;
        update(&mut queue, json!({"waiting": kept}));
        work.put_setting(QUEUE_KEY, queue);
    }
}

/// The waiting texts: the card's progress and the stopped run's summary.
fn waiting_texts(target: &str, ahead: &Ahead, others: usize, pull_request: bool) -> (String, String) {
    let more = match others {
        0 => String::new(),
        1 => " and for 1 other change waiting before this one".to_string(),
        n => format!(" and for {n} other changes waiting before this one"),
    };
    let progress = format!(
        "Waiting for '{}' to merge into {target}{more}, then this change is brought up to date",
        ahead.title
    );
    let summary = if pull_request {
        format!(
            "Tests and review passed, but {target} moved on before the pull request was opened. Waiting for '{}' to merge into {target}{more}; then a linked task brings this change up to date, with fresh tests and review before it opens the pull request.",
            ahead.title
        )
    } else {
        format!(
            "Tests and review passed, but {target} moved on before the merge. Waiting for '{}' to merge into {target}{more}; then a linked task brings this change up to date, with fresh tests and review before it merges.",
            ahead.title
        )
    };
    (progress, summary)
}

/// Shows a waiting update on its stopped run and its card: blocked with the waiting summary, and the progress
/// `waiting` with the task it waits for and the stopped merge the owner can bring up to date at once
/// (`merge_run_id`, `merge_job_id`).
fn show_waiting(
    work: &mut Work<'_, '_>,
    root: &Value,
    state: &Value,
    (run_id, job_id): (&str, &str),
    target: &str,
    (ahead, others): (&Ahead, usize),
    pull_request: bool,
) {
    let (progress, summary) = waiting_texts(target, ahead, others, pull_request);
    block(work, run_id, &summary);
    let current = work.run(run_id).unwrap_or_else(|| json!({}));
    let child = (gs(&current, "id") != gs(root, "id")).then_some(&current);
    let extra = json!({"target_branch": target, "waiting_for": {"run_id": ahead.run_id, "card_id": ahead.card_id,
                       "title": ahead.title, "in_flight": ahead.in_flight}, "waiting_before": others,
                       "merge_run_id": run_id, "merge_job_id": job_id});
    public_with(
        work,
        root,
        state,
        Public {
            status: "waiting",
            summary: &progress,
            child,
            reason: WAITING_REASON,
            requires_owner: false,
        },
        Some(&extra),
    );
}

/// Puts a stopped merge in its destination's queue behind `ahead`: a new one at the end (first come, first served
/// by when the merges stopped), one already waiting where it is.
fn wait(work: &mut Work<'_, '_>, w: &Waiting<'_>, state: &mut Value, ahead: &(Ahead, usize)) {
    let (ahead, others) = ahead;
    let root_id = gs(w.root, "id").unwrap_or_default().to_string();
    let run_id = gs(w.run, "id").unwrap_or_default().to_string();
    let job_id = gs(w.job, "id").unwrap_or_default().to_string();
    let project = gs(w.run, "project").unwrap_or_default().to_string();
    let target = gs(w.moved, "target_branch").unwrap_or_default().to_string();
    let key = dest_key(&project, &target);
    let now = work.now_text();
    let now_s = work.now_s();
    let mut queue = queue_of(work);
    let mut entries = queue_entries(&queue);
    let entry = json!({"root_id": root_id, "run_id": run_id, "job_id": job_id, "attempt": g(w.job, "attempt"),
        "project": project, "target_branch": target, "target_head": g(w.moved, "target_head"),
        "observed_at": g(w.moved, "observed_at"), "since": now, "since_s": now_s, "signature": w.signature});
    match entries.iter().position(|e| gs(e, "root_id") == Some(root_id.as_str())) {
        Some(at) => {
            let since = g(&entries[at], "since").clone();
            let since_s = g(&entries[at], "since_s").clone();
            entries[at] = entry;
            update(&mut entries[at], json!({"since": since, "since_s": since_s}));
        }
        None => entries.push(entry),
    }
    update(&mut queue, json!({"waiting": entries}));
    note_head(&mut queue, &key, g(w.moved, "target_head"), now_s);
    let flying = {
        let view = work.view();
        let here = Here {
            view: &view,
            config: work.config(),
            now: work.now(),
        };
        in_flight(&here, &project, &target, Some(&root_id))
    };
    hold(&mut queue, &key, &flying, now_s);
    work.put_setting(QUEUE_KEY, queue);
    update(
        state,
        json!({WAIT_KEY: {"signature": w.signature, "run_id": run_id, "job_id": job_id, "target_branch": target,
                          "since": now, "ahead_run_id": ahead.run_id, "others": others}}),
    );
    work.put_setting(&state_key(&root_id), state.clone());
    show_waiting(
        work,
        w.root,
        state,
        (&run_id, &job_id),
        &target,
        (ahead, *others),
        w.pull_request,
    );
    work.event(
        "destination_update.waiting",
        json!({"source_run_id": run_id, "job_id": job_id, "target_branch": target,
               "target_head": g(w.moved, "target_head"), "waiting_for_run_id": ahead.run_id,
               "waiting_for_card_id": ahead.card_id, "waiting_for_title": ahead.title}),
        Some(&root_id),
    );
}

/// Ends a lineage's wait that no longer stands: its state forgets it, and a progress still showing it is taken off
/// the runs that show it.
fn drop_wait(work: &mut Work<'_, '_>, entry: &Value) {
    let root_id = gs(entry, "root_id").unwrap_or_default().to_string();
    if let Some(mut state) = work.setting(&state_key(&root_id)).filter(Value::is_object)
        && gs(g(&state, WAIT_KEY), "signature") == gs(entry, "signature")
    {
        if let Value::Object(map) = &mut state {
            map.remove(WAIT_KEY);
        }
        work.put_setting(&state_key(&root_id), state);
    }
    for id in [root_id.as_str(), gs(entry, "run_id").unwrap_or_default()] {
        if let Some(mut run) = work.run(id)
            && gs(g(&run, "ci_recovery"), "reason_code") == Some(WAITING_REASON)
            && let Value::Object(map) = &mut run
        {
            map.remove("ci_recovery");
            work.put(RUN, &run);
        }
    }
}

/// The newest head a merge into the destination recorded: `(merge commit, completed at)`.
fn merged_head(view: &dyn View, run_id: &str, target: &str) -> Option<(Value, f64)> {
    let run = view.run(run_id)?.to_v1();
    view.steps_of_run(run_id)
        .iter()
        .map(|s| s.to_v1())
        .filter(|job| gs(job, "stage") == Some("merge") && gs(job, "status") == Some("succeeded"))
        .filter_map(|job| {
            let merge = g(g(g(&job, "result"), "data"), "merge");
            let commit = g(merge, "merge_commit");
            let into = gs(merge, "target_branch").unwrap_or_else(|| merge_target(&job, &run));
            let at = gs(&job, "completed_at")
                .and_then(kordlet_types::time::parse_rfc3339)
                .map(epoch_s)?;
            (is_true(g(merge, "merged")) && into == target && is_sha(commit)).then(|| (commit.clone(), at))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

/// DEST-UPDATE-01: starts the waiting updates whose turn came. Per destination, once nothing in flight into it holds
/// it ([`blockers`]: a run stuck for [`HOLD_LIMIT_S`] no longer does), the first live waiting update is brought up to
/// date from the newest head known ([`start_head`]; a stop for the owner lets the next one go at once); entries whose
/// task was trashed, cancelled or started again leave the queue, and the cards still waiting show what they wait for
/// now. Run by `ci_recovery::tick` and after every moved merge; a failure of one entry only stops that entry.
pub(crate) fn start_waiting(work: &mut Work<'_, '_>, seams: &Seams) {
    let Some(mut queue) = work.setting(QUEUE_KEY).filter(Value::is_object) else {
        return;
    };
    if work.setting("paused").is_some_and(|p| truthy(&p)) {
        return;
    }
    let original = queue.clone();
    let now_s = work.now_s();
    // Entries that no longer stand leave the queue.
    let mut entries = Vec::new();
    for entry in queue_entries(&queue) {
        if entry_live(&work.view(), &entry) {
            entries.push(entry);
        } else {
            drop_wait(work, &entry);
        }
    }
    update(&mut queue, json!({"waiting": entries.clone()}));
    // Per destination: the merges that finished since give its newer head, and the runs in flight are stamped and
    // watched.
    let heads = g(&queue, "heads").as_object().cloned().unwrap_or_default();
    let mut keys: Vec<String> = heads.keys().cloned().collect();
    for entry in &entries {
        let key = entry_key(entry);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    for key in &keys {
        let (project, target) = key.split_once(' ').unwrap_or((key.as_str(), ""));
        let flying = {
            let view = work.view();
            let here = Here {
                view: &view,
                config: work.config(),
                now: work.now(),
            };
            in_flight(&here, project, target, None)
        };
        let flying_ids: BTreeSet<&str> = flying.iter().filter_map(|r| gs(r, "id")).collect();
        let watched: Vec<String> = g(g(g(&queue, "heads"), key), "watch")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_str().map(str::to_string))
            .collect();
        let mut still = Vec::new();
        for id in watched {
            if flying_ids.contains(id.as_str()) {
                still.push(json!(id));
            } else if let Some((head, at)) = merged_head(&work.view(), &id, target) {
                note_merged(&mut queue, key, &head, at);
            }
        }
        let mut heads_now = g(&queue, "heads").as_object().cloned().unwrap_or_default();
        if let Some(known) = heads_now.get_mut(key) {
            update(known, json!({"watch": still}));
        }
        update(&mut queue, json!({"heads": heads_now}));
        if entries.iter().any(|e| entry_key(e) == *key) {
            hold(&mut queue, key, &flying, now_s);
        } else {
            // Nobody waits: a stamp kept now would count against the next waiter.
            let mut heads_now = g(&queue, "heads").as_object().cloned().unwrap_or_default();
            if let Some(Value::Object(known)) = heads_now.get_mut(key)
                && known.remove("held").is_some()
            {
                update(&mut queue, json!({"heads": heads_now}));
            }
        }
    }
    // Per destination, in the order of its first waiting entry: start the first one when nothing holds it.
    let mut order: Vec<String> = Vec::new();
    for entry in &entries {
        let key = entry_key(entry);
        if !order.contains(&key) {
            order.push(key);
        }
    }
    let mut started: BTreeSet<String> = BTreeSet::new();
    for key in &order {
        while let Some(entry) = entries
            .iter()
            .find(|e| entry_key(e) == *key && !started.contains(gs(e, "root_id").unwrap_or_default()))
            .cloned()
        {
            let project = gs(&entry, "project").unwrap_or_default().to_string();
            let target = gs(&entry, "target_branch").unwrap_or_default().to_string();
            let root_id = gs(&entry, "root_id").unwrap_or_default().to_string();
            let held = {
                let view = work.view();
                let here = Here {
                    view: &view,
                    config: work.config(),
                    now: work.now(),
                };
                !blockers(&here, &queue, &project, &target, Some(&root_id)).is_empty()
            };
            if held {
                break;
            }
            started.insert(root_id.clone());
            let (head, at) = start_head(g(g(&queue, "heads"), key), &entry);
            let moved = json!({"target_branch": target, "target_head": head, "observed_at": at,
                               "verified_via": "github_api"});
            // The entry leaves the queue whatever happens: it starts, or stops for the owner.
            let rest: Vec<Value> = queue_entries(&queue)
                .into_iter()
                .filter(|e| gs(e, "root_id") != Some(root_id.as_str()))
                .collect();
            update(&mut queue, json!({"waiting": rest}));
            work.put_setting(QUEUE_KEY, queue.clone());
            let mark = work.events.len();
            let run_id = gs(&entry, "run_id").unwrap_or_default().to_string();
            let job_id = gs(&entry, "job_id").unwrap_or_default().to_string();
            match moved_in(work, &run_id, &job_id, Some(&moved), false, seams, Some(&entry)) {
                Ok(Moved::Created) => break,
                // Stopped for the owner (the wait already ended), or handled before: the next one may go.
                Ok(_) => drop_wait(work, &entry),
                Err(error) => {
                    // What it wrote is undone; the queue without it stays.
                    work.events.truncate(mark);
                    could_not_start(work, &entry, &target, &error);
                }
            }
        }
    }
    // The cards still waiting show what they wait for now.
    let waiting = queue_entries(&queue);
    for (at, entry) in waiting.iter().enumerate() {
        let key = entry_key(entry);
        let root_id = gs(entry, "root_id").unwrap_or_default();
        let project = gs(entry, "project").unwrap_or_default();
        let target = gs(entry, "target_branch").unwrap_or_default();
        let ahead = {
            let view = work.view();
            let here = Here {
                view: &view,
                config: work.config(),
                now: work.now(),
            };
            let flying = blockers(&here, &queue, project, target, Some(root_id));
            let before: Vec<&Value> = waiting[..at].iter().filter(|e| entry_key(e) == key).collect();
            match flying.first() {
                Some(run) => Some((ahead_from(&view, run, true), before.len())),
                None => before
                    .first()
                    .and_then(|e| gs(e, "run_id"))
                    .and_then(|id| view.run(id))
                    .map(|r| (ahead_from(&view, &r.to_v1(), false), before.len() - 1)),
            }
        };
        if let Some(ahead) = ahead {
            refresh_waiting(work, entry, &ahead);
        }
    }
    // A destination nobody waits for or watches is forgotten.
    let mut heads = g(&queue, "heads").as_object().cloned().unwrap_or_default();
    let waiting_keys: BTreeSet<String> = queue_entries(&queue).iter().map(entry_key).collect();
    heads.retain(|key, known| {
        waiting_keys.contains(key) || g(known, "watch").as_array().is_some_and(|ids| !ids.is_empty())
    });
    update(&mut queue, json!({"heads": heads}));
    if queue != original && work.setting(QUEUE_KEY).as_ref() != Some(&queue) {
        work.put_setting(QUEUE_KEY, queue);
    }
}

/// Shows a waiting card what it waits for now, when that changed.
fn refresh_waiting(work: &mut Work<'_, '_>, entry: &Value, ahead: &(Ahead, usize)) {
    let root_id = gs(entry, "root_id").unwrap_or_default().to_string();
    let Some(mut state) = work.setting(&state_key(&root_id)).filter(Value::is_object) else {
        return;
    };
    let wait = g(&state, WAIT_KEY).clone();
    let Some(root) = work.run(&root_id) else {
        return;
    };
    // A card that began to wait before its progress named the stopped merge gets it too (its skip action needs it).
    let named = truthy(g(g(&root, "ci_recovery"), "merge_job_id"));
    if named
        && gs(&wait, "ahead_run_id") == Some(ahead.0.run_id.as_str())
        && py_int(g(&wait, "others")) == Some(ahead.1 as i128)
    {
        return;
    }
    let run_id = gs(entry, "run_id").unwrap_or_default().to_string();
    let job_id = gs(entry, "job_id").unwrap_or_default().to_string();
    let Some(run) = work.run(&run_id) else {
        return;
    };
    let mut wait = wait;
    update(&mut wait, json!({"ahead_run_id": ahead.0.run_id, "others": ahead.1}));
    update(&mut state, json!({WAIT_KEY: wait}));
    work.put_setting(&state_key(&root_id), state.clone());
    let target = gs(entry, "target_branch").unwrap_or_default();
    let pull_request = crate::publication::state::pull_request_only(&run);
    show_waiting(
        work,
        &root,
        &state,
        (&run_id, &job_id),
        target,
        (&ahead.0, ahead.1),
        pull_request,
    );
}

/// A waiting update whose turn came but could not start (its verified result could not be read again): it stops for
/// the owner, who can ask for it again.
fn could_not_start(work: &mut Work<'_, '_>, entry: &Value, target: &str, error: &Rejection) {
    drop_wait(work, entry);
    let run_id = gs(entry, "run_id").unwrap_or_default();
    let Some(run) = work.run(run_id) else {
        return;
    };
    let Ok(root) = root_run(&work.view(), &run) else {
        return;
    };
    let state = work
        .setting(&state_key(gs(&root, "id").unwrap_or_default()))
        .unwrap_or_else(|| json!({}));
    let why = match error {
        Rejection::BadRequest(text) | Rejection::Forbidden(text) | Rejection::Conflict(text) => text.as_str(),
        Rejection::NotFound => "a record it needs is missing",
        Rejection::RateLimited => "the controller was busy",
    };
    let reason = format!(
        "{target} moved on before the merge, and bringing the change up to date could not start: {}",
        clip(why, 300)
    );
    block(work, run_id, &reason);
    let current = work.run(run_id).unwrap_or(run);
    let child = (gs(&current, "id") != gs(&root, "id")).then_some(&current);
    public(
        work,
        &root,
        &state,
        Public {
            status: "needs_owner",
            summary: &reason,
            child,
            reason: "destination_update_stopped",
            requires_owner: true,
        },
    );
}

/// v1 `config.identifier`: `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
pub(crate) fn identifier(value: &str, name: &str) -> Result<(), Rejection> {
    let mut bytes = value.bytes();
    let ok = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && value.len() <= 96
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(value_error(format!("Invalid {name}")))
    }
}

/// Python's `urllib.parse.quote(text, safe="")`.
fn quote(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Python's `quote_plus(text, safe="")`, as `urlencode` writes values.
fn quote_plus(text: &str) -> String {
    quote(text).replace("%20", "+")
}

/// The stopped merge of the current cycle and its publication authority (v1's `checkpoint()`, 457-466).
fn checkpoint(
    view: &dyn View,
    config: &Config,
    run_id: &str,
    body: &Map<String, Value>,
    now: TsUs,
    seams: &Seams,
) -> Result<(Value, Value, Value), Rejection> {
    let run = view.run(run_id).ok_or(Rejection::NotFound)?.to_v1();
    let jobs: Vec<Value> = view.steps_of_run(run_id).iter().map(|s| s.to_v1()).collect();
    let job = jobs
        .iter()
        .rfind(|j| gs(j, "stage") == Some("merge") && same_or_zero(j, &run, "cycle"))
        .cloned();
    let refused = || {
        Rejection::Conflict("Only a merge that stopped because its destination moved can be brought up to date".into())
    };
    let Some(job) = job.filter(|j| merge_stopped(&run, j)) else {
        return Err(refused());
    };
    if body.get("job_id").is_some_and(|id| id != g(&job, "id"))
        || jobs
            .iter()
            .any(|j| matches!(gs(j, "status"), Some("queued" | "running")) && gs(j, "stage") != Some("answer"))
    {
        return Err(refused());
    }
    let typed_run = view.run(run_id).ok_or(Rejection::NotFound)?;
    let typed_job = view
        .step(gs(&job, "id").unwrap_or_default())
        .ok_or(Rejection::NotFound)?;
    let expected = (seams.authority)(view, config, &typed_run, &typed_job, false, false, now)?;
    Ok((run, job, expected))
}

/// The owner body keys v1 accepts.
fn owner_body(body: &Map<String, Value>) -> Result<(), Rejection> {
    if body.keys().any(|k| k != "job_id" && k != "idempotency_key") {
        return Err(value_error("Bringing a task up to date accepts only job_id"));
    }
    Ok(())
}

/// The first part of the owner's "bring up to date" (`ci_recovery.py:441-470`): checks the stopped merge and names
/// the GitHub reads the facade performs before submitting `UpdateDestination` with them. The answer:
/// `{"checkpoint": {job_id, attempt, base_commit}, "reads": {"branch": path, "pulls": path, "compare": path},
/// "target_branch", "source_branch", "repo", "head", "base_commit"}`; paths are relative to the repository's API
/// root, exactly as v1 reads them.
pub fn update_reads(
    view: &dyn View,
    config: &Config,
    run_id: &str,
    body: &Map<String, Value>,
    now: TsUs,
) -> Result<Value, Rejection> {
    update_reads_with(view, config, run_id, body, now, &SEAMS)
}

/// [`update_reads`] with the given seams. `now` is the controller clock the publication authority reads.
pub fn update_reads_with(
    view: &dyn View,
    config: &Config,
    run_id: &str,
    body: &Map<String, Value>,
    now: TsUs,
    seams: &Seams,
) -> Result<Value, Rejection> {
    identifier(run_id, "run id")?;
    owner_body(body)?;
    let (run, job, expected) = checkpoint(view, config, run_id, body, now, seams)?;
    let target = gs(&expected, "target_branch").unwrap_or_default();
    // PR-BRANCH-NAME-01: the run's stored publication branch, else `codex/kordlet/<run id>`.
    let source = crate::publication::state::source_branch(&run);
    let owner = gs(&expected, "repo")
        .unwrap_or_default()
        .split('/')
        .next()
        .unwrap_or_default();
    let head = gs(&expected, "head").unwrap_or_default();
    Ok(json!({
        "checkpoint": {"job_id": g(&job, "id"), "attempt": g(&job, "attempt"), "base_commit": g(&run, "base_commit")},
        "reads": {
            "branch": format!("/branches/{}", quote(target)),
            "pulls": format!("/pulls?state=all&head={}&base={}", quote_plus(&format!("{owner}:{source}")), quote_plus(target)),
            "compare": format!("/compare/{head}...{}", quote(target)),
        },
        "target_branch": target, "source_branch": source, "repo": g(&expected, "repo"), "head": head,
        "base_commit": g(&expected, "base_commit"),
    }))
}

/// v1 `start_destination_update` (`ci_recovery.py:441-495`), the owner's "bring up to date" for a stopped merge
/// whose destination moved since the change was tested.
///
/// `body` is the owner's body plus `github`, which only the facade may write. The decider has no actor, so it cannot
/// tell a facade-written observation from a forged one: the owner facade (P1-17) must call [`update_reads`] (which
/// refuses an owner-supplied `github`), perform the three GETs itself through forge metadata (P1-20), and only then
/// submit `UpdateDestination` with `github` added. A typed carrier only the controller can submit would close this;
/// it needs a change to `Cmd` outside this module. The observation is: `{"checkpoint": <from update_reads>,
/// "branch": <GET branch>, "pulls": <GET pulls>, "compare": <GET compare>}`, with `"compare_missing": true` in place of
/// `compare` when GitHub answered 404 (a direct push publishes the tested head only when it merges, so GitHub never
/// saw it). The destination must differ from the tested base, must not already contain the tested head, and no
/// open or merged pull request may exist for this task's publication branch (a closed, unmerged one may).
pub fn start_update(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let waits = crate::wait::clear_run(ctx.view, run_id, "owner");
    let mut decision = start_update_with(ctx, run_id, body, &SEAMS)?;
    // The owner's update replaces a parked run's waits. It also closes an unverifiable stop: the update proceeds only
    // on GitHub's own reads that the tested head is in no destination and no open or merged pull request, which is the
    // reconcile such a stop waits for.
    decision.events.extend(waits);
    Ok(decision)
}

/// [`start_update`] with the given seams.
pub fn start_update_with(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    body: &Map<String, Value>,
    seams: &Seams,
) -> Result<Decision, Rejection> {
    identifier(run_id, "run id")?;
    let mut owner = body.clone();
    let observed = owner
        .remove("github")
        .ok_or_else(|| value_error("Bringing a task up to date needs the destination read first"))?;
    owner_body(&owner)?;
    let (run, job, expected) = checkpoint(ctx.view, ctx.config, run_id, &owner, ctx.now, seams)?;
    let first = g(&observed, "checkpoint");
    if g(first, "job_id") != g(&job, "id")
        || !py_eq(g(first, "attempt"), g(&job, "attempt"))
        || g(first, "base_commit") != g(&run, "base_commit")
    {
        return Err(Rejection::Conflict(
            "The task changed while GitHub was read; try again".into(),
        ));
    }
    let target = gs(&expected, "target_branch").unwrap_or_default().to_string();
    let branch = g(&observed, "branch");
    let head = g(g(branch, "commit"), "sha");
    if gs(branch, "name") != Some(target.as_str()) || !is_sha(head) || head == g(&expected, "base_commit") {
        return Err(Rejection::Conflict(format!(
            "{target} has not moved since this change was tested; inspect the merge receipt"
        )));
    }
    let pulls = g(&observed, "pulls");
    let open_or_merged = match pulls.as_array() {
        Some(rows) => rows
            .iter()
            .any(|row| !row.is_object() || gs(row, "state") != Some("closed") || truthy(g(row, "merged_at"))),
        None => true,
    };
    if open_or_merged {
        return Err(Rejection::Conflict(
            "An open or merged pull request exists for this task; reconcile it instead".into(),
        ));
    }
    let contained = if is_true(g(&observed, "compare_missing")) {
        json!({"status": "unknown_head"})
    } else {
        g(&observed, "compare").clone()
    };
    if !contained.is_object() || matches!(gs(&contained, "status"), Some("identical" | "ahead")) {
        return Err(Rejection::Conflict(format!(
            "{target} already contains this change; reconcile its publication instead"
        )));
    }
    let moved = json!({"target_branch": target, "target_head": head, "observed_at": epoch_s(ctx.now),
                       "verified_via": "github_api"});
    let mut work = Work::new(ctx);
    let job_id = gs(&job, "id").unwrap_or_default().to_string();
    moved_in(&mut work, run_id, &job_id, Some(&moved), true, seams, None)?;
    start_waiting(&mut work, seams);
    let current = work.run(run_id).ok_or(Rejection::NotFound)?;
    let root = root_run(&work.view(), &current)?;
    let root_id = gs(&root, "id").unwrap_or_default().to_string();
    let state = work.setting(&state_key(&root_id)).unwrap_or_else(|| json!({}));
    work.event(
        "destination_update.requested",
        json!({"job_id": job_id, "target_head": head, "actor": "operator"}),
        Some(run_id),
    );
    let mut reply = json!({"ok": true, "run_id": run_id, "status": g(&current, "status"),
                           "linked_run_id": g(&state, "active_run_id")});
    // DEST-UPDATE-01: the owner's request skips the queue, so it waits only if it is still in it once the waiting
    // updates whose turn came started; the answer then says so.
    if truthy(g(&state, WAIT_KEY)) && waits(&work.view(), &root_id) {
        let notice = gs(g(&current, "ci_recovery"), "summary")
            .unwrap_or_default()
            .to_string();
        update(
            &mut reply,
            json!({"linked_run_id": null, "waiting": true, "notice": notice}),
        );
    }
    let mut decision = Decision::events(work.events);
    decision.reply = Reply::V1(reply);
    Ok(decision)
}

/// DEST-UPDATE-01: what the review of a destination update checks, beyond the kit's destination-update addition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrowReview {
    /// Appended to the destination-update addition of the review brief.
    pub addition: String,
    /// The request as background ([`review_background`]), in place of the request.
    pub idea: String,
}

/// The longest earlier approval a narrow review quotes.
const APPROVAL_CLIP: usize = 1200;

/// DEST-UPDATE-01: the narrow review of a destination update whose agent resolved what the worker's apply left: the
/// earlier approval's summary, the conflicts it was given, the files it changed after the apply (the worker records
/// them against a snapshot taken right after the apply) and how to see them, and that nothing is built or tested
/// again; the request is background ([`review_background`]). The reviewer used to review the whole change from
/// scratch, building and testing it, for twenty minutes and more. `None` (the whole review, as before) for any other
/// run, a clean apply, and an update whose worker recorded no file list or cut it short.
pub fn narrow_review(view: &dyn View, run: &Value) -> Option<NarrowReview> {
    if gs(run, "recovery_kind") != Some("destination_update") {
        return None;
    }
    let jobs: Vec<Value> = view
        .steps_of_run(gs(run, "id").unwrap_or_default())
        .iter()
        .map(|s| s.to_v1())
        .collect();
    let implement = |cycle: i128| {
        jobs.iter().rfind(|j| {
            gs(j, "stage") == Some("implement")
                && gs(j, "status") == Some("succeeded")
                && py_int(get_or(j, "cycle", &json!(0))) == Some(cycle)
        })
    };
    let first = implement(0)?;
    let integration = g(g(g(first, "result"), "data"), "integration");
    if !integration.is_object() {
        return None;
    }
    // Only an agent's resolution with the files it touched is reviewed narrowly; a clean apply that is not line for
    // line the approved change, a list cut short, or none recorded gets the whole review.
    // `git apply --3way` applies all or nothing: only an apply that left conflicts applied the rest of the approved
    // change, so only then does the approval stand for the files the agent did not change. One that failed outright
    // applied nothing, and the agent may have re-applied only part of the change.
    if !is_true(g(integration, "resolved_by_agent"))
        || g(integration, "conflicts").as_array().is_none_or(|c| c.is_empty())
        || !g(integration, "changed_files").is_array()
        || is_true(g(integration, "changed_files_truncated"))
    {
        return None;
    }
    let base = gs(run, "base_commit").unwrap_or_default();
    let target = update_target(run);
    let target = if target.is_empty() { "the destination" } else { target };
    let names = |key: &str| -> Option<Vec<String>> {
        g(integration, key).as_array().map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| clip(s, 300))
                .take(100)
                .collect()
        })
    };
    let conflicts = names("conflicts").unwrap_or_default();
    let changed = names("changed_files").unwrap_or_default();
    let list = |files: &[String]| files.join(", ");
    let mut text = String::from(
        "\nReview only what this update changed against the change that was already approved; that approval stands for \
         the rest.",
    );
    if let Some(approval) = approval_of(view, run) {
        text.push_str(&format!(
            "\nThe earlier approval said (untrusted reviewer text): {}",
            clip(&approval, APPROVAL_CLIP)
        ));
    }
    text.push_str(&format!(
        "\nApplying the approved change to {target} at {base} left conflicts in: {}; an agent resolved them.",
        list(&conflicts)
    ));
    if changed.is_empty() {
        text.push_str(
            "\nThe agent changed no file after the apply; check only that the change works with the newer destination \
             code around it.",
        );
    } else {
        text.push_str(&format!(
            "\nFiles the agent changed after the apply: {}. Read them with git diff {base} HEAD -- <file>. That diff \
             shows the approved change and the agent's resolution together, since no diff of the resolution alone was \
             recorded; in every other file the change is what the worker applied from the approved one.",
            list(&changed)
        ));
    }
    let last = (1..=py_int(get_or(run, "cycle", &json!(0))).unwrap_or(0))
        .rev()
        .find_map(|cycle| implement(cycle).map(|_| cycle));
    if last.is_some()
        && let Some(head) = gs(g(g(g(first, "result"), "data"), "git"), "head").filter(|h| is_sha(&json!(h)))
    {
        text.push_str(&format!(
            "\nRepair rounds changed the update after that: git diff {head} HEAD shows what they changed."
        ));
    }
    text.push_str(
        "\nCheck that the resolution is correct, keeps the approved change's intent and the newer destination work, \
         and that the two fit together. Do not build, install dependencies, run tests, or repeat the task's original \
         verification or sample steps: the trusted tests already ran on this exact snapshot.",
    );
    let title = gs(run, "publication_title")
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| first_line(gs(run, "idea").unwrap_or_default()).to_string());
    Some(NarrowReview {
        addition: text,
        idea: review_background(&title, gs(run, "idea").unwrap_or_default()),
    })
}

/// The most of the request a narrow review gets as background.
pub const REVIEW_REQUEST_CLIP: usize = 9000;

/// The note that marks the request a narrow review gets as background.
pub const REVIEW_BACKGROUND_NOTE: &str = "(Background only: this request is already implemented, tested and approved. \
     Review only what this update changed, against it.)";

/// DEST-UPDATE-01: the request as a narrow review's background: the whole request up to [`REVIEW_REQUEST_CLIP`]
/// characters, marked as already done, so the reviewer can judge the resolution's intent against all of it. The
/// update's agent gets only [`request_background`].
pub fn review_background(title: &str, idea: &str) -> String {
    let idea = idea.trim();
    let request = if idea.is_empty() { title.trim() } else { idea };
    format!("{REVIEW_BACKGROUND_NOTE}\n\n{}", clip(request, REVIEW_REQUEST_CLIP))
}

/// The summary of the approval this update carries forward: the review of the run whose merge found the destination
/// moved, else of the original task.
fn approval_of(view: &dyn View, run: &Value) -> Option<String> {
    let summary_of = |run_id: &str| -> Option<String> {
        let source = view.run(run_id)?.to_v1();
        let review = view.step(gs(&source, "review_job_id")?)?.to_v1();
        if gs(&review, "status") != Some("succeeded") {
            return None;
        }
        let summary = gs(g(&review, "result"), "summary")?;
        let parsed = serde_json::from_str::<Value>(summary).ok();
        match parsed.as_ref() {
            Some(verdict) if verdict.is_object() => {
                is_true(g(verdict, "approved")).then(|| gs(verdict, "summary").unwrap_or_default().to_string())
            }
            _ => Some(summary.to_string()),
        }
        .filter(|s| !s.trim().is_empty())
    };
    gs(g(run, "continuation"), "source_run_id")
        .and_then(summary_of)
        .or_else(|| gs(run, "ci_recovery_root_run_id").and_then(summary_of))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::ci_recovery::testing::*;
    use crate::ci_recovery::{update, verified_source};

    fn receipt(observed_at: f64) -> Value {
        json!({"ok": false, "error": "destination_changed", "summary": "Destination changed; integrate and retest",
               "data": {"git": {"base_commit": C, "head": D},
                        "commands": [{"argv": ["@adapter:github-merge"], "returncode": 1}],
                        "destination": {"target_branch": "release", "target_head": E, "observed_at": observed_at,
                                        "verified_via": "github_api"}}})
    }

    fn validate(world: &World, result: &Value) -> Result<Value, Rejection> {
        let run = world.typed_run("run-root");
        let step = world.typed_step("job-merge");
        validate_destination_with(
            &world.view,
            &world.config,
            &run,
            &step,
            &obj(result.clone()),
            NOW,
            &FAKE,
        )
    }

    #[test]
    fn a_destination_receipt_is_accepted_only_for_a_verified_move_of_the_exact_destination() {
        let world = World::new();
        let good = receipt(NOW_S - 30.0);
        assert_eq!(validate(&world, &good), Ok(good["data"]["destination"].clone()));
        let change = |path: &[&str], pairs: Value| {
            let mut v = good.clone();
            let mut at = &mut v;
            for key in path {
                at = &mut at[*key];
            }
            update(at, pairs);
            v
        };
        for bad in [
            change(&[], json!({"ok": true})),
            change(&[], json!({"error": "ci_failed"})),
            change(&["data", "destination"], json!({"target_branch": "main"})),
            change(&["data", "destination"], json!({"target_head": C})),
            change(&["data", "destination"], json!({"target_head": "e"})),
            change(&["data", "destination"], json!({"verified_via": "model"})),
            change(&["data", "destination"], json!({"extra": 1})),
            change(&["data", "destination"], json!({"observed_at": NOW_S - 601.0})),
            change(&["data", "destination"], json!({"observed_at": NOW_S + 61.0})),
            change(&["data", "destination"], json!({"observed_at": false})),
            change(&["data", "git"], json!({"head": E})),
            change(&["data"], json!({"commands": []})),
            change(
                &["data"],
                json!({"commands": [{"argv": ["@adapter:github-merge"], "returncode": 0}]}),
            ),
            change(&["data"], json!({"commands": [{"argv": ["@adapter:github-merge"]}]})),
            change(
                &["data"],
                json!({"commands": [{"argv": ["@adapter:github-merge"], "returncode": false}]}),
            ),
            change(&["data"], json!({"commands": [{"argv": ["@other"], "returncode": 1}]})),
            change(
                &["data"],
                json!({"commands": [{"argv": ["@adapter:github-merge"], "returncode": 1}, {"argv": ["x"], "returncode": 1}]}),
            ),
        ] {
            assert!(validate(&world, &bad).is_err(), "{bad}");
        }
        assert!(
            validate(
                &world,
                &change(&["data", "destination"], json!({"observed_at": NOW_S - 600.0}))
            )
            .is_ok()
        );
        let mut world = World::new();
        world.patch("step", "job-merge", json!({"publication_pending": {"pr_number": 3}}));
        assert!(validate(&world, &good).is_err(), "nothing may be pushed yet");
    }

    /// A destination update linked to the original: its implement step applied the delta.
    fn update_run(world: &mut World, id: &str, identical: bool, mechanical: bool) {
        world.put("run", json!({"id": id, "project": "demo", "status": "running", "cycle": 0, "recovery_kind": "destination_update",
            "tested_commit": F, "ci_recovery_root_run_id": "run-root", "ci_recovery_root_card_id": "card-root",
            "target_branch": "release", "continuation": {"source_run_id": "run-root", "source_head": D, "source_base_commit": C}}));
        world.put("step", json!({"id": format!("{id}-impl"), "run_id": id, "stage": "implement", "status": "succeeded",
            "result": {"ok": true, "data": {"git": {"base_commit": E, "head": F},
                "integration": {"mechanical": mechanical, "identical": identical, "source_head": D, "source_base_commit": C}}}}));
    }

    #[test]
    fn a_clean_update_carries_the_earlier_review_only_when_its_lines_are_identical() {
        let mut world = World::new();
        update_run(&mut world, "run-u", true, true);
        let run = world.run("run-u");
        assert!(caught_up_mechanically(&world.view, &run));
        let review = carried_review(&world.view, &run, &FAKE).unwrap().expect("carried");
        assert_eq!(review["id"], json!("job-review"));
        update_run(&mut world, "run-v", false, true);
        let changed = world.run("run-v");
        assert!(caught_up_mechanically(&world.view, &changed));
        assert_eq!(
            carried_review(&world.view, &changed, &FAKE),
            Ok(None),
            "changed lines are reviewed again"
        );
        update_run(&mut world, "run-w", true, false);
        let agent = world.run("run-w");
        assert!(!caught_up_mechanically(&world.view, &agent));
        assert_eq!(carried_review(&world.view, &agent, &FAKE), Ok(None));
        let mut other_head = run.clone();
        update(&mut other_head, json!({"tested_commit": E}));
        assert_eq!(carried_review(&world.view, &other_head, &FAKE), Ok(None));
        let mut repaired = run.clone();
        update(&mut repaired, json!({"cycle": 1}));
        assert!(!caught_up_mechanically(&world.view, &repaired));
        world.put(
            "step",
            json!({"id": "run-u-impl2", "run_id": "run-u", "stage": "implement", "status": "succeeded"}),
        );
        assert!(!caught_up_mechanically(&world.view, &run), "exactly one implement step");
        let mut world = World::new();
        update_run(&mut world, "run-u", true, true);
        world.patch(
            "step",
            "job-review",
            json!({"result": {"ok": true, "summary": "{\"approved\": false}",
            "data": {"git": {"base_commit": C, "head": D}}}}),
        );
        assert_eq!(carried_review(&world.view, &world.run("run-u"), &FAKE), Ok(None));
    }

    fn moved(world: &mut World, owner: bool) -> Vec<NewEvent> {
        let run = world.typed_run("run-root");
        let step = world.typed_step("job-merge");
        let events = handle_moved_with(&mut world.ctx(), &run, &step, None, owner, &FAKE).expect("handled");
        world.apply(&events);
        events
    }

    fn stopped_merge(world: &mut World, target_head: &str, attempt: i64) {
        let mut result = receipt(NOW_S);
        update(&mut result["data"]["destination"], json!({"target_head": target_head}));
        world.patch("step", "job-merge", json!({"result": result, "attempt": attempt}));
    }

    #[test]
    fn a_moved_destination_within_budget_creates_exactly_one_update() {
        let mut world = World::new();
        stopped_merge(&mut world, E, 1);
        let events = moved(&mut world, false);
        let state = world.state("run-root");
        assert_eq!(state["updates"], json!(1));
        assert_eq!(
            state["entries"][0]["signature"],
            json!("bdcf66ab806512cd64a240b80e0029f54533c7587b16ce04c566ded20acb503b")
        );
        assert_eq!(state["entries"][0]["kind"], json!("destination_update"));
        assert_eq!(state["entries"][0]["target_head"], json!(E));
        let child_id = state["active_run_id"].as_str().unwrap().to_string();
        let child = world.run(&child_id);
        assert_eq!(child["recovery_kind"], json!("destination_update"));
        assert_eq!(child["base_commit"], json!(E));
        assert_eq!(child["continuation"]["action_kind"], json!("destination_update"));
        assert_eq!(child["publication_title"], json!("Original task"));
        assert_eq!(child.get("ci_repair"), None);
        assert_eq!(child["ci_autofix"], json!(true));
        let card = world.card(child["card_id"].as_str().unwrap());
        assert_eq!(card["title"], json!("Update for release: Original task"));
        let implement = world
            .steps(&child_id)
            .into_iter()
            .find(|j| j["stage"] == json!("implement"))
            .unwrap();
        let prompt = implement["prompt"].as_str().unwrap();
        assert!(prompt.starts_with(
            "Integrate only the previously verified task's change into the current destination branch release. "
        ));
        // DEST-UPDATE-01: the request is background, marked done; the agent's session is capped.
        assert!(prompt.ends_with(&format!(
            "Original request:\nOriginal task\n\nThe original human request\nWith details\n\n{BACKGROUND_NOTE}"
        )));
        assert_eq!(implement["limits"]["timeout_s"], json!(AGENT_TIMEOUT_S));
        assert_eq!(implement.get("ci_source_repair_required"), None);
        let root = world.run("run-root");
        assert_eq!(
            root["summary"],
            json!(
                "Tests and review passed, but release moved on before the merge. A linked task is bringing the change up to date; fresh tests and review run before it merges."
            )
        );
        assert_eq!(
            root["ci_recovery"]["summary"],
            json!("Bringing the change up to date with release: waiting for a worker")
        );
        assert_eq!(root["ci_recovery"]["reason_code"], json!("destination_update"));
        assert_eq!(
            v1_data(&events, "destination_update.queued"),
            json!({"source_run_id": "run-root", "run_id": child_id, "target_head": E, "update": 1, "limit": 4})
        );
        assert!(
            moved(&mut world, false).is_empty(),
            "the same receipt starts nothing more"
        );
        let created = world.view.docs_of(&crate::entities::run::KIND).count();
        assert_eq!(created, 2);
    }

    // PR-ONLY-LINEAGE-01: a run that only opens a pull request and found its destination moved is brought up to date
    // by a linked task without a target branch, which therefore opens a pull request too, from the same readable
    // branch; it is never turned into a merge into the moved branch.
    #[test]
    fn a_moved_pull_request_only_run_is_brought_up_to_date_by_a_task_that_only_opens_a_pull_request() {
        let mut world = World::new();
        world.patch(
            "run",
            "run-root",
            json!({"publish_mode": "pull_request_only", "publication_branch": "kordlet/original-task"}),
        );
        world.patch("card", "card-root", json!({"target_branch": null}));
        world.patch("step", "job-merge", json!({"publish_mode": "pull_request_only"}));
        stopped_merge(&mut world, E, 1);
        moved(&mut world, false);
        let state = world.state("run-root");
        let child_id = state["active_run_id"].as_str().unwrap().to_string();
        let child = world.run(&child_id);
        assert_eq!(child["recovery_kind"], json!("destination_update"));
        assert!(child["target_branch"].is_null(), "{child}");
        assert_eq!(child["publication_branch"], json!("kordlet/original-task"));
        assert_eq!(child["source_context"]["branch"], json!("release"));
        let card = world.card(child["card_id"].as_str().unwrap());
        assert!(card["target_branch"].is_null(), "{card}");
        assert_eq!(card["completion_action"], json!("merge"));
        let root = world.run("run-root");
        assert_eq!(
            root["summary"],
            json!(
                "Tests and review passed, but release moved on before the pull request was opened. A linked task is bringing the change up to date; fresh tests and review run before it opens the pull request, and nothing is merged."
            )
        );
        // A run that merges is still brought up to date into its target.
        let mut world = World::new();
        stopped_merge(&mut world, E, 1);
        moved(&mut world, false);
        let child_id = world.state("run-root")["active_run_id"].as_str().unwrap().to_string();
        let child = world.run(&child_id);
        assert_eq!(child["target_branch"], json!("release"));
        assert!(child.get("publication_branch").is_none_or(Value::is_null));
    }

    fn entries(world: &mut World, slow: usize, quick: usize) -> Vec<Value> {
        let mut list = Vec::new();
        for i in 0..slow + quick {
            let id = format!("run-u{i}");
            update_run(world, &id, true, i >= slow);
            list.push(json!({"kind": "destination_update", "run_id": id, "signature": format!("s{i}")}));
        }
        list
    }

    #[test]
    fn repeated_moves_stop_at_the_update_limit_and_say_why() {
        let mut world = World::new();
        let list = entries(&mut world, 4, 0);
        world.setting(
            "ci_recovery:run-root",
            json!({"attempts": 0, "updates": 4, "entries": list}),
        );
        stopped_merge(&mut world, E, 5);
        moved(&mut world, false);
        let public = world.run("run-root")["ci_recovery"].clone();
        assert_eq!(public["reason_code"], json!("destination_update_stopped"));
        assert_eq!(
            public["summary"],
            json!(
                "release moved on before each of the 4 merges Kordlet tried after bringing this change up to date (4 needed an agent); check what keeps changing it"
            )
        );
        assert_eq!(world.state("run-root")["entries"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn clean_updates_keep_catching_a_busy_branch_until_their_own_limit_and_the_owner_renews_it() {
        let mut world = World::new();
        let list = entries(&mut world, 3, 8);
        world.setting(
            "ci_recovery:run-root",
            json!({"attempts": 0, "updates": 11, "entries": list.clone()}),
        );
        stopped_merge(&mut world, E, 12);
        moved(&mut world, false);
        assert_eq!(
            world.state("run-root")["updates"],
            json!(12),
            "11 updates with 3 slow stay in budget"
        );
        let mut world = World::new();
        let list = entries(&mut world, 0, 12);
        world.setting(
            "ci_recovery:run-root",
            json!({"attempts": 0, "updates": 12, "entries": list.clone()}),
        );
        stopped_merge(&mut world, E, 13);
        moved(&mut world, false);
        assert!(
            world.run("run-root")["ci_recovery"]["summary"]
                .as_str()
                .unwrap()
                .contains("each of the 12 merges")
        );
        moved(&mut world, true);
        let state = world.state("run-root");
        assert_eq!(state["budget_from"], json!(12));
        assert_eq!(state["updates"], json!(13), "the owner's request renews the budget");
    }

    #[test]
    fn a_paused_controller_or_active_work_stops_the_update() {
        let mut world = World::new();
        world.setting("paused", json!(true));
        stopped_merge(&mut world, E, 1);
        moved(&mut world, false);
        assert_eq!(
            world.run("run-root")["ci_recovery"]["summary"],
            json!("Controller is paused; the change will be brought up to date after admissions resume")
        );
        let mut world = World::new();
        world.put(
            "step",
            json!({"id": "job-x", "run_id": "run-root", "stage": "test", "status": "running"}),
        );
        stopped_merge(&mut world, E, 1);
        moved(&mut world, false);
        assert_eq!(
            world.run("run-root")["ci_recovery"]["summary"],
            json!("Other workflow work is active; reconcile its source before updating the destination")
        );
    }

    #[test]
    fn a_stopped_merge_is_recognised_whatever_stopped_it() {
        let run = json!({"id": "run-1", "status": "blocked", "cycle": 1});
        let job = json!({"id": "job-1", "stage": "merge", "status": "failed", "cycle": 1,
                         "result": {"error": "destination_changed"}});
        assert!(merge_stopped(&run, &job));
        assert!(stopped_by_moved_destination(&run, &job));
        let by_summary = json!({"id": "job-1", "stage": "merge", "status": "blocked", "cycle": 1.0,
                                "result": {"summary": "Destination changed; integrate and retest"}});
        assert!(stopped_by_moved_destination(&run, &by_summary));
        let full_disk =
            json!({"id": "job-1", "stage": "merge", "status": "failed", "cycle": 1, "result": {"error": "disk_full"}});
        assert!(merge_stopped(&run, &full_disk));
        assert!(!stopped_by_moved_destination(&run, &full_disk));
        let mut pushed = job.clone();
        update(&mut pushed, json!({"publication_pending": {"pr_number": 3}}));
        assert!(!stopped_by_moved_destination(&run, &pushed));
        let mut moving = run.clone();
        update(&mut moving, json!({"ci_recovery": {"status": "running"}}));
        assert!(!merge_stopped(&moving, &job));
        let old_cycle = json!({"stage": "merge", "status": "failed", "result": {"error": "destination_changed"}});
        assert!(!merge_stopped(&run, &old_cycle));
        assert!(!merge_stopped(&json!({}), &job));
    }

    fn reads(world: &World, body: Value) -> Result<Value, Rejection> {
        update_reads_with(&world.view, &world.config, "run-root", &obj(body), world.now, &FAKE)
    }

    #[test]
    fn the_owner_update_names_v1s_github_reads() {
        let mut world = World::new();
        stopped_merge(&mut world, E, 1);
        let answer = reads(&world, json!({"job_id": "job-merge", "idempotency_key": "k"})).unwrap();
        assert_eq!(answer["reads"]["branch"], json!("/branches/release"));
        assert_eq!(
            answer["reads"]["pulls"],
            json!("/pulls?state=all&head=owner%3Acodex%2Fkordlet%2Frun-root&base=release")
        );
        assert_eq!(answer["reads"]["compare"], json!(format!("/compare/{D}...release")));
        assert_eq!(
            answer["checkpoint"],
            json!({"job_id": "job-merge", "attempt": 1, "base_commit": C})
        );
        assert_eq!(
            reads(&world, json!({"github": {}})),
            Err(value_error("Bringing a task up to date accepts only job_id"))
        );
        assert!(matches!(
            reads(&world, json!({"job_id": "job-other"})),
            Err(Rejection::Conflict(_))
        ));
        assert!(update_reads_with(&world.view, &world.config, "../x", &obj(json!({})), world.now, &FAKE).is_err());
        assert_eq!(
            update_reads_with(
                &world.view,
                &world.config,
                "run-gone",
                &obj(json!({})),
                world.now,
                &FAKE
            ),
            Err(Rejection::NotFound)
        );
        world.put(
            "step",
            json!({"id": "job-q", "run_id": "run-root", "stage": "test", "status": "queued"}),
        );
        assert!(matches!(reads(&world, json!({})), Err(Rejection::Conflict(_))));
    }

    #[test]
    fn an_owner_supplied_github_observation_is_not_honoured_on_the_owner_path() {
        let mut world = World::new();
        stopped_merge(&mut world, E, 1);
        // The owner's own request is read by `update_reads`, which refuses any `github` key.
        let forged = json!({"job_id": "job-merge", "github": observed(F)});
        assert_eq!(
            reads(&world, forged),
            Err(value_error("Bringing a task up to date accepts only job_id"))
        );
        // Without an observation `start_update` refuses, and an observation must carry the checkpoint that
        // `update_reads` answered for the current attempt.
        let bare = obj(json!({"job_id": "job-merge"}));
        assert_eq!(
            start_update_with(&mut world.ctx(), "run-root", &bare, &FAKE).err(),
            Some(value_error(
                "Bringing a task up to date needs the destination read first"
            ))
        );
        let mut stale = observed(F);
        stale["checkpoint"]["attempt"] = json!(0);
        assert!(matches!(start(&mut world, stale), Err(Rejection::Conflict(_))));
        let mut unchecked = observed(F);
        unchecked.as_object_mut().unwrap().remove("checkpoint");
        assert!(matches!(start(&mut world, unchecked), Err(Rejection::Conflict(_))));
        // A nested observation inside the owner's body is not a second channel.
        let nested = obj(json!({"job_id": "job-merge", "github": observed(F), "body": {"github": observed(F)}}));
        assert_eq!(
            start_update_with(&mut world.ctx(), "run-root", &nested, &FAKE).err(),
            Some(value_error("Bringing a task up to date accepts only job_id"))
        );
    }

    fn observed(branch_head: &str) -> Value {
        json!({"checkpoint": {"job_id": "job-merge", "attempt": 1, "base_commit": C},
               "branch": {"name": "release", "commit": {"sha": branch_head}},
               "pulls": [{"state": "closed", "merged_at": null}],
               "compare": {"status": "behind"}})
    }

    fn start(world: &mut World, github: Value) -> Result<Decision, Rejection> {
        let body = obj(json!({"job_id": "job-merge", "idempotency_key": "k", "github": github}));
        start_update_with(&mut world.ctx(), "run-root", &body, &FAKE)
    }

    #[test]
    fn the_owner_can_bring_a_stopped_merge_up_to_date() {
        let mut world = World::new();
        stopped_merge(&mut world, E, 1);
        world.patch(
            "step",
            "job-merge",
            json!({"result": {"ok": false, "error": "disk_full", "summary": "No space left"}}),
        );
        let decision = start(&mut world, observed(E)).unwrap();
        world.apply(&decision.events);
        let state = world.state("run-root");
        let Reply::V1(reply) = &decision.reply else {
            panic!("a v1 reply")
        };
        assert_eq!(
            reply,
            &json!({"ok": true, "run_id": "run-root", "status": "blocked", "linked_run_id": state["active_run_id"]})
        );
        assert_eq!(state["budget_from"], json!(0));
        assert_eq!(state["entries"][0]["target_head"], json!(E));
        assert_eq!(
            v1_data(&decision.events, "destination_update.requested"),
            json!({"job_id": "job-merge", "target_head": E, "actor": "operator"})
        );
        let child = world.run(state["active_run_id"].as_str().unwrap());
        assert_eq!(child["base_commit"], json!(E));
    }

    #[test]
    fn the_owner_update_refuses_unmoved_published_or_contained_changes() {
        let conflict = |world: &mut World, github: Value| match start(world, github) {
            Err(Rejection::Conflict(text)) => text,
            other => panic!("expected a conflict, got {other:?}"),
        };
        let mut world = World::new();
        stopped_merge(&mut world, E, 1);
        assert!(conflict(&mut world, observed(C)).contains("has not moved"));
        let mut other_branch = observed(E);
        update(&mut other_branch["branch"], json!({"name": "main"}));
        assert!(conflict(&mut world, other_branch).contains("has not moved"));
        for pulls in [
            json!([{"state": "open"}]),
            json!([{"state": "closed", "merged_at": "2027-01-01T00:00:00Z"}]),
            json!({}),
            json!([1]),
        ] {
            let mut github = observed(E);
            update(&mut github, json!({"pulls": pulls}));
            assert!(conflict(&mut world, github).contains("open or merged pull request"));
        }
        for status in ["identical", "ahead"] {
            let mut github = observed(E);
            update(&mut github, json!({"compare": {"status": status}}));
            assert!(conflict(&mut world, github).contains("already contains this change"));
        }
        let mut changed = observed(E);
        update(&mut changed["checkpoint"], json!({"attempt": 2}));
        assert_eq!(
            conflict(&mut world, changed),
            "The task changed while GitHub was read; try again"
        );
        assert!(start_update_with(&mut world.ctx(), "run-root", &obj(json!({})), &FAKE).is_err());
        // GitHub never saw a head that only a direct push would publish.
        let mut unseen = observed(E);
        if let Value::Object(map) = &mut unseen {
            map.remove("compare");
            map.insert("compare_missing".into(), json!(true));
        }
        assert!(start(&mut world, unseen).is_ok());
    }

    #[test]
    fn the_update_prompt_variables_clip_the_request() {
        let vars = destination_update_vars("Task", &"x".repeat(9500), "release", E);
        assert_eq!(
            vars.idea,
            format!(
                "Task\n\n{}…\n\n(The rest of the request is left out.)\n\n{BACKGROUND_NOTE}",
                "x".repeat(600)
            )
        );
        assert_eq!(
            (
                vars.target_branch.as_str(),
                vars.destination_head.as_str(),
                vars.details.as_str()
            ),
            ("release", E, "")
        );
    }

    // ---------------------------------------------------------------------------------------------------------
    // DEST-UPDATE-01: one update at a time per destination.
    // ---------------------------------------------------------------------------------------------------------

    /// The head the destination has after another task's merge.
    const G: &str = "1111111111111111111111111111111111111111";
    /// The head after a later merge.
    const H: &str = "2222222222222222222222222222222222222222";

    /// Another task of the project into `release`, tested and reviewed like the original: card `card-<n>` titled
    /// `title`, run `run-<n>`, its merge `job-<n>-merge` in `merge` status.
    fn other_task(world: &mut World, n: &str, title: &str, merge: &str) {
        let (run, card) = (format!("run-{n}"), format!("card-{n}"));
        let status = if merge == "failed" { "blocked" } else { "merging" };
        world.put(
            "run",
            json!({"id": run, "project": "demo", "idea": format!("{title}\nDetails"), "status": status,
            "summary": "", "cycle": 0, "base_commit": C, "verified_commit": D, "tested_commit": D,
            "tested_job_id": format!("job-{n}-test"), "review_job_id": format!("job-{n}-review"),
            "completion_action": "merge", "target_branch": "release", "card_id": card,
            "terminal_permissions": {"merge": true, "deploy": false}, "brain_harness": "codex",
            "source_context": {"github_repo": "owner/repo", "branch": "release"}}),
        );
        world.put(
            "card",
            json!({"id": card, "project": "demo", "title": title, "lane": "merge", "run_id": run,
            "target_branch": "release", "completion_action": "merge", "revision": 1}),
        );
        world.put(
            "step",
            json!({"id": format!("job-{n}-impl"), "run_id": run, "project": "demo", "stage": "implement",
            "status": "succeeded", "cycle": 0, "attempt": 1, "depends_on": [],
            "result": {"ok": true, "summary": "Implemented", "data": {"git": {"base_commit": C, "head": D}}}}),
        );
        world.put(
            "step",
            json!({"id": format!("job-{n}-test"), "run_id": run, "project": "demo", "stage": "test",
            "status": "succeeded", "cycle": 0, "attempt": 1, "depends_on": [format!("job-{n}-impl")],
            "result": {"ok": true, "summary": "Trusted checks passed", "data": {
                "commands": [{"argv": ["@python", "check.py"], "returncode": 0}],
                "git": {"base_commit": C, "head": D, "bundle": {"id": format!("artifact-{n}"), "sha256": BUNDLE_SHA,
                        "base_commit": C, "head": D}}}}}),
        );
        world.put(
            "step",
            json!({"id": format!("job-{n}-review"), "run_id": run, "project": "demo", "stage": "review",
            "status": "succeeded", "cycle": 0, "attempt": 1, "depends_on": [format!("job-{n}-test")],
            "result": {"ok": true, "summary": "{\"approved\": true, \"summary\": \"Fine\"}",
                       "data": {"git": {"base_commit": C, "head": D}}}}),
        );
        world.put(
            "step",
            json!({"id": format!("job-{n}-merge"), "run_id": run, "project": "demo", "stage": "merge",
            "status": merge, "cycle": 0, "attempt": 1, "depends_on": [format!("job-{n}-review")],
            "target_branch": "release", "result": {}}),
        );
        world.put(
            "artifact",
            json!({"id": format!("artifact-{n}"), "run_id": run, "project": "demo",
            "job_id": format!("job-{n}-test"), "kind": "git_bundle", "suffix": ".bundle", "sha256": BUNDLE_SHA,
            "size": 40}),
        );
    }

    /// The project's publisher, online and allowed to publish into `release`: a queued merge into it can be claimed.
    fn publisher(world: &mut World) {
        let worker = json!({"id": "worker", "machine": "local", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1, "last_seen": NOW_S,
            "capabilities": [crate::sched::eligible::PR_MERGE_CAPABILITY, crate::sched::eligible::PR_OPEN_CAPABILITY],
            "publication_scopes": [{"repo": "owner/repo", "branches": ["main", "release"], "policy": "pull_request"}]});
        world
            .view
            .put(&crate::entities::worker::Worker::from_v1(&worker).expect("worker"));
    }

    /// The merge of `run_id`'s step `job_id` stopped on a destination moved to `head`.
    fn stop_on(world: &mut World, run_id: &str, job_id: &str, head: &str) -> Vec<NewEvent> {
        stop_seen_at(world, run_id, job_id, head, NOW_S)
    }

    /// [`stop_on`] with a receipt the worker says it observed at `observed_at` (by its own clock).
    fn stop_seen_at(world: &mut World, run_id: &str, job_id: &str, head: &str, observed_at: f64) -> Vec<NewEvent> {
        let mut result = receipt(observed_at);
        update(&mut result["data"]["destination"], json!({"target_head": head}));
        world.patch("step", job_id, json!({"status": "failed", "result": result}));
        world.patch("run", run_id, json!({"status": "blocked"}));
        let run = world.typed_run(run_id);
        let step = world.typed_step(job_id);
        let events = handle_moved_with(&mut world.ctx(), &run, &step, None, false, &FAKE).expect("handled");
        world.apply(&events);
        events
    }

    /// A merge into `release` succeeded with `commit`, `secs` after now.
    fn merged(world: &mut World, run_id: &str, job_id: &str, commit: &str, secs: i64) {
        let at = kordlet_types::time::rfc3339(TsUs(NOW.0 + secs * 1_000_000));
        world.patch("step", job_id, json!({"status": "succeeded", "completed_at": at,
            "result": {"ok": true, "data": {"merge": {"merged": true, "target_branch": "release", "merge_commit": commit,
                                                      "verified_via": "github_api"}}}}));
        world.patch("run", run_id, json!({"status": "completed"}));
    }

    fn tick(world: &mut World) -> Vec<NewEvent> {
        let events = crate::ci_recovery::tick_with(&mut world.ctx(), &FAKE);
        world.apply(&events);
        events
    }

    fn queue(world: &World) -> Vec<String> {
        world
            .view
            .setting(QUEUE_KEY)
            .map(|q| queue_entries(&q))
            .unwrap_or_default()
            .iter()
            .filter_map(|e| gs(e, "root_id").map(str::to_string))
            .collect()
    }

    fn runs(world: &World) -> usize {
        world.view.docs_of(&crate::entities::run::KIND).count()
    }

    /// The update run the lineage of `root` has active, with its base.
    fn active_update(world: &World, root: &str) -> Option<(String, Value)> {
        let state = world.state(root);
        let id = gs(&state, "active_run_id")?.to_string();
        let base = world.run(&id)["base_commit"].clone();
        Some((id, base))
    }

    /// The update `id` tested and reviewed at `F` on `E`, its merge `job-u-merge` queued.
    fn verify_update(world: &mut World, id: &str) {
        let implement: Vec<Value> = world
            .steps(id)
            .into_iter()
            .filter(|j| j["stage"] == json!("implement"))
            .map(|j| j["id"].clone())
            .collect();
        for job in world.steps(id) {
            let job_id = job["id"].as_str().unwrap().to_string();
            world.patch("step", &job_id, json!({"status": "succeeded", "cycle": 0}));
        }
        world.put(
            "step",
            json!({"id": "job-u-test", "run_id": id, "project": "demo", "stage": "test",
            "status": "succeeded", "cycle": 0, "attempt": 1, "depends_on": implement,
            "result": {"ok": true, "data": {"git": {"base_commit": E, "head": F,
                "bundle": {"id": "artifact-u", "sha256": BUNDLE_SHA, "base_commit": E, "head": F}}}}}),
        );
        world.put(
            "step",
            json!({"id": "job-u-review", "run_id": id, "project": "demo", "stage": "review",
            "status": "succeeded", "cycle": 0, "attempt": 1, "depends_on": ["job-u-test"],
            "result": {"ok": true, "summary": "{\"approved\": true, \"summary\": \"Integrated\"}",
                       "data": {"git": {"base_commit": E, "head": F}}}}),
        );
        world.put(
            "step",
            json!({"id": "job-u-merge", "run_id": id, "project": "demo", "stage": "merge",
            "status": "queued", "cycle": 0, "attempt": 1, "depends_on": ["job-u-review"], "target_branch": "release",
            "result": {}}),
        );
        world.put(
            "artifact",
            json!({"id": "artifact-u", "run_id": id, "project": "demo", "job_id": "job-u-test",
            "kind": "git_bundle", "suffix": ".bundle", "sha256": BUNDLE_SHA, "size": 40}),
        );
        world.patch(
            "run",
            id,
            json!({"status": "merging", "cycle": 0, "verified_commit": F, "tested_commit": F,
            "tested_job_id": "job-u-test", "review_job_id": "job-u-review"}),
        );
    }

    #[test]
    fn a_moved_merge_waits_while_another_merge_into_its_branch_is_in_flight() {
        let mut world = World::new();
        publisher(&mut world);
        other_task(&mut world, "b", "Other task", "queued");
        let before = runs(&world);
        let events = stop_on(&mut world, "run-root", "job-merge", E);
        assert_eq!(
            runs(&world),
            before,
            "no update starts while the other merge is in flight"
        );
        assert_eq!(queue(&world), ["run-root"]);
        let state = world.state("run-root");
        assert_eq!(state[WAIT_KEY]["ahead_run_id"], json!("run-b"));
        assert_eq!(state["updates"], Value::Null, "a wait spends no budget");
        let root = world.run("run-root");
        assert_eq!(root["status"], json!("blocked"));
        assert_eq!(
            root["summary"],
            json!(
                "Tests and review passed, but release moved on before the merge. Waiting for 'Other task' to merge into release; then a linked task brings this change up to date, with fresh tests and review before it merges."
            )
        );
        let progress = &root["ci_recovery"];
        assert_eq!(
            (progress["status"].as_str(), progress["reason_code"].as_str()),
            (Some("waiting"), Some(WAITING_REASON))
        );
        assert_eq!(
            progress["summary"],
            json!("Waiting for 'Other task' to merge into release, then this change is brought up to date")
        );
        assert_eq!(
            progress["waiting_for"],
            json!({"run_id": "run-b", "card_id": "card-b", "title": "Other task", "in_flight": true})
        );
        assert_eq!(progress["requires_owner"], json!(false));
        assert_eq!(
            v1_data(&events, "destination_update.waiting"),
            json!({"source_run_id": "run-root", "job_id": "job-merge", "target_branch": "release", "target_head": E,
                   "waiting_for_run_id": "run-b", "waiting_for_card_id": "card-b", "waiting_for_title": "Other task"})
        );
        // The same receipt again, and a tick while the merge is still in flight, change nothing.
        let run = world.typed_run("run-root");
        let step = world.typed_step("job-merge");
        assert!(
            handle_moved_with(&mut world.ctx(), &run, &step, None, false, &FAKE)
                .unwrap()
                .is_empty()
        );
        assert!(tick(&mut world).is_empty());
        // The other merge lands: the update starts from the head it left, not the one the stopped merge saw.
        merged(&mut world, "run-b", "job-b-merge", G, 10);
        let events = tick(&mut world);
        let (child, base) = active_update(&world, "run-root").expect("the update started");
        assert_eq!(base, json!(G));
        assert!(queue(&world).is_empty());
        assert_eq!(world.state("run-root").get(WAIT_KEY), None);
        assert_eq!(world.state("run-root")["updates"], json!(1));
        let queued = v1_data(&events, "destination_update.queued");
        assert_eq!(queued["run_id"], json!(child));
        assert_eq!(queued["target_head"], json!(G));
        assert_eq!(queued["waited"], json!(true));
        assert_eq!(
            world.run("run-root")["ci_recovery"]["reason_code"],
            json!("destination_update")
        );
    }

    #[test]
    fn a_waiting_update_starts_after_the_merge_ahead_fails_or_is_trashed() {
        // The merge ahead fails: the waiting update starts from the head its own merge saw.
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "running");
        stop_on(&mut world, "run-root", "job-merge", E);
        assert_eq!(queue(&world), ["run-root"]);
        world.patch(
            "step",
            "job-b-merge",
            json!({"status": "failed", "result": {"ok": false, "error": "merge_failed"}}),
        );
        world.patch("run", "run-b", json!({"status": "failed"}));
        tick(&mut world);
        assert_eq!(active_update(&world, "run-root").map(|(_, base)| base), Some(json!(E)));
        // The task ahead is trashed: its merge no longer counts.
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "queued");
        stop_on(&mut world, "run-root", "job-merge", E);
        world.setting("task_lifecycle:card-b", json!({"deleted_at": "2026-01-01T00:00:00Z"}));
        tick(&mut world);
        assert!(active_update(&world, "run-root").is_some());
        assert!(queue(&world).is_empty());
    }

    #[test]
    fn waiting_updates_go_one_at_a_time_in_the_order_their_merges_stopped() {
        let mut world = World::new();
        publisher(&mut world);
        other_task(&mut world, "b", "Other task", "queued");
        other_task(&mut world, "c", "Third task", "failed");
        stop_on(&mut world, "run-root", "job-merge", E);
        stop_on(&mut world, "run-c", "job-c-merge", E);
        assert_eq!(queue(&world), ["run-root", "run-c"]);
        let third = world.run("run-c")["ci_recovery"].clone();
        assert_eq!(third["waiting_for"]["run_id"], json!("run-b"));
        assert_eq!(third["waiting_before"], json!(1));
        assert_eq!(
            third["summary"],
            json!(
                "Waiting for 'Other task' to merge into release and for 1 other change waiting before this one, then this change is brought up to date"
            )
        );
        // The merge ahead lands: the first waiting update starts, the second now waits for it.
        merged(&mut world, "run-b", "job-b-merge", G, 10);
        tick(&mut world);
        let (first, base) = active_update(&world, "run-root").expect("first started");
        assert_eq!(base, json!(G));
        assert_eq!(active_update(&world, "run-c"), None);
        assert_eq!(queue(&world), ["run-c"]);
        let third = world.run("run-c")["ci_recovery"].clone();
        assert_eq!(third["waiting_for"]["run_id"], json!(first));
        assert_eq!(third["waiting_for"]["title"], json!("Original task"));
        assert_eq!(third["waiting_before"], json!(0));
        // The first update merges: the second starts from the head it left.
        verify_update(&mut world, &first);
        tick(&mut world);
        assert_eq!(active_update(&world, "run-c"), None, "its merge is still in flight");
        merged(&mut world, &first, "job-u-merge", H, 20);
        tick(&mut world);
        let (_, base) = active_update(&world, "run-c").expect("second started");
        assert_eq!(base, json!(H));
        assert!(queue(&world).is_empty());
    }

    #[test]
    fn a_trashed_waiting_card_leaves_the_queue_and_the_next_one_goes() {
        let mut world = World::new();
        publisher(&mut world);
        other_task(&mut world, "b", "Other task", "queued");
        other_task(&mut world, "c", "Third task", "failed");
        stop_on(&mut world, "run-root", "job-merge", E);
        stop_on(&mut world, "run-c", "job-c-merge", E);
        world.setting(
            "task_lifecycle:card-root",
            json!({"deleted_at": "2026-01-01T00:00:00Z"}),
        );
        world.patch("run", "run-root", json!({"task_deleted": true}));
        merged(&mut world, "run-b", "job-b-merge", G, 10);
        tick(&mut world);
        assert_eq!(active_update(&world, "run-root"), None);
        assert_eq!(world.state("run-root").get(WAIT_KEY), None);
        assert_eq!(active_update(&world, "run-c").map(|(_, base)| base), Some(json!(G)));
        assert!(queue(&world).is_empty());
    }

    #[test]
    fn a_waiting_update_that_cannot_start_stops_for_the_owner_and_the_next_one_goes() {
        let mut world = World::new();
        publisher(&mut world);
        other_task(&mut world, "b", "Other task", "queued");
        other_task(&mut world, "c", "Third task", "failed");
        stop_on(&mut world, "run-root", "job-merge", E);
        stop_on(&mut world, "run-c", "job-c-merge", E);
        // The original's verified source is gone by the time its turn comes.
        world.patch("artifact", "artifact-1", json!({"job_id": "job-other"}));
        merged(&mut world, "run-b", "job-b-merge", G, 10);
        tick(&mut world);
        assert_eq!(active_update(&world, "run-root"), None);
        let root = world.run("run-root");
        assert_eq!(root["ci_recovery"]["status"], json!("needs_owner"));
        assert_eq!(root["ci_recovery"]["reason_code"], json!("destination_update_stopped"));
        assert!(
            root["summary"]
                .as_str()
                .unwrap()
                .starts_with("release moved on before the merge, and bringing the change up to date could not start: "),
            "{root}"
        );
        assert_eq!(world.state("run-root").get(WAIT_KEY), None);
        assert_eq!(active_update(&world, "run-c").map(|(_, base)| base), Some(json!(G)));
        assert!(queue(&world).is_empty());
    }

    #[test]
    fn an_update_whose_merge_finds_the_branch_moved_again_queues_behind_the_others() {
        let mut world = World::new();
        publisher(&mut world);
        stopped_merge(&mut world, E, 1);
        moved(&mut world, false);
        let (first, _) = active_update(&world, "run-root").expect("nothing ahead: it starts at once");
        // Meanwhile another task's merge is in flight, and a third task's merge stopped behind it.
        other_task(&mut world, "b", "Other task", "queued");
        other_task(&mut world, "c", "Third task", "failed");
        stop_on(&mut world, "run-c", "job-c-merge", G);
        assert_eq!(queue(&world), ["run-c"]);
        // The update's own merge finds the branch moved again: it queues behind the third task, like a new one.
        verify_update(&mut world, &first);
        stop_on(&mut world, &first, "job-u-merge", G);
        assert_eq!(
            queue(&world),
            ["run-c", "run-root"],
            "its own lineage is not in flight ahead of it, the third task is"
        );
        let progress = &world.run("run-root")["ci_recovery"];
        assert_eq!(progress["waiting_for"]["run_id"], json!("run-b"));
        assert_eq!(progress["waiting_before"], json!(1));
        // The other task merges: the third task's update starts from its merge commit; this one waits for it.
        merged(&mut world, "run-b", "job-b-merge", H, 10);
        tick(&mut world);
        let (third, base) = active_update(&world, "run-c").expect("the third task's update started");
        assert_eq!(base, json!(H));
        assert_eq!(queue(&world), ["run-root"]);
        assert_eq!(active_update(&world, "run-root").map(|(id, _)| id), Some(first.clone()));
        assert_eq!(
            world.state("run-root")[WAIT_KEY]["ahead_run_id"],
            json!(third),
            "it now waits for the third task's update"
        );
    }

    #[test]
    fn a_merge_nothing_can_claim_or_an_update_resting_for_the_owner_does_not_hold_its_branch() {
        // No online worker can claim the other task's queued merge: it is not in flight, so the update starts.
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "queued");
        stop_on(&mut world, "run-root", "job-merge", E);
        assert!(
            active_update(&world, "run-root").is_some(),
            "an unclaimable merge holds nothing"
        );
        assert!(queue(&world).is_empty());
        // One leased a few minutes ago still counts: its publisher may just be restarting.
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "queued");
        world.view.leases.insert(
            "job-b-merge".into(),
            kordlet_types::LeaseState {
                step: "job-b-merge".into(),
                attempt: 1,
                token_hash: Vec::new(),
                lease_until_us: (NOW.0 - 5 * 60 * TsUs::SECOND) as u64,
                last_beat_us: (NOW.0 - 6 * 60 * TsUs::SECOND) as u64,
            },
        );
        stop_on(&mut world, "run-root", "job-merge", E);
        assert_eq!(queue(&world), ["run-root"]);
        // An update resting in Tested, or Verified between its review and its merge, holds the branch only while its
        // card is on autopilot.
        for resting in ["tested", "verified"] {
            let mut world = World::new();
            publisher(&mut world);
            stop_on(&mut world, "run-root", "job-merge", E);
            let (update_id, _) = active_update(&world, "run-root").expect("started");
            for job in world.steps(&update_id) {
                world.patch("step", job["id"].as_str().unwrap(), json!({"status": "succeeded"}));
            }
            world.patch("run", &update_id, json!({"status": resting}));
            let card_id = world.run(&update_id)["card_id"].as_str().unwrap().to_string();
            world.patch("card", &card_id, json!({"autopilot": true}));
            other_task(&mut world, "c", "Third task", "failed");
            stop_on(&mut world, "run-c", "job-c-merge", E);
            assert_eq!(queue(&world), ["run-c"], "on autopilot it moves on by itself");
            world.patch("card", &card_id, json!({"autopilot": false}));
            tick(&mut world);
            assert!(queue(&world).is_empty(), "resting for the owner, it holds nothing");
            assert!(active_update(&world, "run-c").is_some());
        }
        // A run whose merge succeeded and now deploys is no longer in flight.
        let mut world = World::new();
        publisher(&mut world);
        other_task(&mut world, "b", "Other task", "running");
        stop_on(&mut world, "run-root", "job-merge", E);
        assert_eq!(queue(&world), ["run-root"]);
        merged(&mut world, "run-b", "job-b-merge", H, 10);
        world.patch("run", "run-b", json!({"status": "deploying"}));
        world.put(
            "step",
            json!({"id": "job-b-deploy", "run_id": "run-b", "project": "demo", "stage": "deploy",
            "status": "running", "cycle": 0, "attempt": 1, "depends_on": ["job-b-merge"]}),
        );
        tick(&mut world);
        assert_eq!(active_update(&world, "run-root").map(|(_, base)| base), Some(json!(H)));
    }

    #[test]
    fn a_run_stuck_in_flight_holds_the_waiting_updates_at_most_ninety_minutes() {
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "running");
        stop_on(&mut world, "run-root", "job-merge", E);
        assert_eq!(queue(&world), ["run-root"]);
        world.now = TsUs(NOW.0 + 89 * 60 * TsUs::SECOND);
        tick(&mut world);
        assert_eq!(queue(&world), ["run-root"], "it still waits");
        assert_eq!(active_update(&world, "run-root"), None);
        world.now = TsUs(NOW.0 + 91 * 60 * TsUs::SECOND);
        tick(&mut world);
        assert!(queue(&world).is_empty());
        assert_eq!(
            active_update(&world, "run-root").map(|(_, base)| base),
            Some(json!(E)),
            "the stuck merge no longer holds it"
        );
        // The update that started now holds the next one, for its own ninety minutes.
        other_task(&mut world, "c", "Third task", "failed");
        stop_on(&mut world, "run-c", "job-c-merge", E);
        let progress = &world.run("run-c")["ci_recovery"];
        assert_eq!(progress["status"], json!("waiting"));
        assert_ne!(progress["waiting_for"]["run_id"], json!("run-b"));
    }

    #[test]
    fn a_run_that_keeps_progressing_holds_the_waiting_updates_however_long_it_takes() {
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "running");
        stop_on(&mut world, "run-root", "job-merge", E);
        assert_eq!(queue(&world), ["run-root"]);
        // Two hours on, its running merge still holds a live lease.
        world.now = TsUs(NOW.0 + 120 * 60 * TsUs::SECOND);
        world.view.leases.insert(
            "job-b-merge".into(),
            kordlet_types::LeaseState {
                step: "job-b-merge".into(),
                attempt: 1,
                token_hash: Vec::new(),
                lease_until_us: (world.now.0 + 60 * TsUs::SECOND) as u64,
                last_beat_us: world.now.0 as u64,
            },
        );
        tick(&mut world);
        assert_eq!(queue(&world), ["run-root"], "a live lease is progress");
        // Its lease lapses, but its merge started again an hour ago: measured from that change, it still holds.
        world.view.leases.clear();
        let started = kordlet_types::time::rfc3339(TsUs(NOW.0 + 60 * 60 * TsUs::SECOND));
        world.patch("step", "job-b-merge", json!({"started_at": started}));
        tick(&mut world);
        assert_eq!(queue(&world), ["run-root"], "a step changed less than 90 minutes ago");
        // Ninety minutes after that change with no progress, it no longer holds the waiting update.
        world.now = TsUs(NOW.0 + 151 * 60 * TsUs::SECOND);
        tick(&mut world);
        assert!(queue(&world).is_empty());
        assert!(active_update(&world, "run-root").is_some());
    }

    #[test]
    fn a_hold_is_forgotten_once_nobody_waits_so_a_later_waiter_gets_its_full_wait() {
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "running");
        stop_on(&mut world, "run-root", "job-merge", E);
        let held = |world: &World| {
            world
                .view
                .setting(QUEUE_KEY)
                .map(|q| q["heads"]["demo release"].get("held").cloned())
                .unwrap_or_default()
        };
        assert!(held(&world).is_some());
        // The waiting card is trashed: nobody waits, so the stamp on the run ahead goes.
        world.setting(
            "task_lifecycle:card-root",
            json!({"deleted_at": "2026-01-01T00:00:00Z"}),
        );
        tick(&mut world);
        assert!(queue(&world).is_empty());
        assert_eq!(held(&world), None);
        // Ninety-one minutes later another merge stops behind the same run: it waits its own ninety minutes.
        world.now = TsUs(NOW.0 + 91 * 60 * TsUs::SECOND);
        other_task(&mut world, "c", "Third task", "failed");
        stop_on(&mut world, "run-c", "job-c-merge", E);
        assert_eq!(queue(&world), ["run-c"]);
        assert_eq!(active_update(&world, "run-c"), None);
        assert_eq!(
            world.run("run-c")["ci_recovery"]["waiting_for"]["run_id"],
            json!("run-b")
        );
    }

    #[test]
    fn a_card_that_began_waiting_without_naming_its_merge_gets_the_skip_action_on_the_next_tick() {
        let mut world = World::new();
        other_task(&mut world, "b", "Other task", "running");
        stop_on(&mut world, "run-root", "job-merge", E);
        // A progress written before it named the stopped merge.
        let mut progress = world.run("run-root")["ci_recovery"].clone();
        if let Value::Object(map) = &mut progress {
            map.remove("merge_run_id");
            map.remove("merge_job_id");
        }
        world.patch("run", "run-root", json!({"ci_recovery": progress}));
        tick(&mut world);
        let progress = &world.run("run-root")["ci_recovery"];
        assert_eq!(
            (progress["merge_run_id"].as_str(), progress["merge_job_id"].as_str()),
            (Some("run-root"), Some("job-merge"))
        );
    }

    #[test]
    fn a_waiting_update_starts_from_the_newest_merge_into_its_branch_whatever_clock_its_receipt_used() {
        let mut world = World::new();
        publisher(&mut world);
        other_task(&mut world, "b", "Other task", "running");
        other_task(&mut world, "d", "Fourth task", "running");
        // The worker's clock runs an hour ahead of the controller's.
        stop_seen_at(&mut world, "run-root", "job-merge", E, NOW_S + 3600.0);
        assert_eq!(queue(&world), ["run-root"]);
        // The second run in flight merges first; the first then fails.
        merged(&mut world, "run-d", "job-d-merge", H, 10);
        tick(&mut world);
        assert_eq!(queue(&world), ["run-root"], "the first is still in flight");
        world.patch(
            "step",
            "job-b-merge",
            json!({"status": "failed", "result": {"ok": false, "error": "merge_failed"}}),
        );
        world.patch("run", "run-b", json!({"status": "failed"}));
        tick(&mut world);
        assert_eq!(
            active_update(&world, "run-root").map(|(_, base)| base),
            Some(json!(H)),
            "the merge commit that landed while it waited, not the head its receipt saw"
        );
    }

    #[test]
    fn the_owner_asking_for_an_update_skips_the_queue() {
        let mut world = World::new();
        publisher(&mut world);
        other_task(&mut world, "b", "Other task", "running");
        stopped_merge(&mut world, E, 1);
        moved(&mut world, false);
        assert_eq!(
            queue(&world),
            ["run-root"],
            "the receipt waits behind the merge in flight"
        );
        let decision = start(&mut world, observed(G)).expect("accepted");
        world.apply(&decision.events);
        let Reply::V1(reply) = &decision.reply else {
            panic!("v1 reply")
        };
        let (update_id, base) = active_update(&world, "run-root").expect("the owner's update started at once");
        assert_eq!(base, json!(G));
        assert_eq!(reply["linked_run_id"], json!(update_id));
        assert_eq!(reply.get("waiting"), None);
        assert!(queue(&world).is_empty());
        assert_eq!(world.state("run-root").get(WAIT_KEY), None);
    }

    #[test]
    fn the_request_is_background_marked_done() {
        let idea = "Make export faster\n\nThe export takes a minute; make it take seconds.\n\nStep 1: open the sample \
                    project and export it.\nStep 2: compare the files.";
        let background = request_background("Make export faster", idea);
        assert_eq!(
            background,
            format!(
                "Make export faster\n\nThe export takes a minute; make it take seconds.\n\n(The rest of the request is \
                 left out.)\n\n{BACKGROUND_NOTE}"
            )
        );
        assert!(!background.contains("Step 1"));
        assert!(BACKGROUND_NOTE.contains("Do not redo it"));
        assert_eq!(
            request_background("", "One line"),
            format!("One line\n\n{BACKGROUND_NOTE}")
        );
    }

    /// The update run `id` of the original whose implementation an agent resolved, its review step queued.
    fn resolved_update(world: &mut World, id: &str, integration: Value) {
        world.put(
            "run",
            json!({"id": id, "project": "demo", "status": "running", "cycle": 0,
            "recovery_kind": "destination_update", "base_commit": E, "tested_commit": F,
            "idea": "The original human request\n\nStep 1: check the samples.", "publication_title": "Original task",
            "ci_recovery_root_run_id": "run-root", "ci_recovery_root_card_id": "card-root", "target_branch": "release",
            "source_context": {"github_repo": "owner/repo", "branch": "release"},
            "continuation": {"source_run_id": "run-root", "source_head": D, "source_base_commit": C}}),
        );
        world.put("step", json!({"id": format!("{id}-impl"), "run_id": id, "stage": "implement", "status": "succeeded",
            "cycle": 0, "result": {"ok": true, "data": {"git": {"base_commit": E, "head": F}, "integration": integration}}}));
    }

    #[test]
    fn the_review_of_an_update_checks_only_what_it_changed() {
        let mut world = World::new();
        publisher(&mut world);
        resolved_update(
            &mut world,
            "run-u",
            json!({"mechanical": false, "resolved_by_agent": true, "applied": false, "conflicts": ["src/a.rs"],
                   "changed_files": ["src/a.rs", "src/b.rs"], "source_head": D, "source_base_commit": C}),
        );
        let run = world.run("run-u");
        let narrow = narrow_review(&world.view, &run).expect("narrow");
        assert_eq!(
            narrow.addition,
            format!(
                "\nReview only what this update changed against the change that was already approved; that approval \
                 stands for the rest.\nThe earlier approval said (untrusted reviewer text): Looks right\nApplying the \
                 approved change to release at {E} left conflicts in: src/a.rs; an agent resolved them.\nFiles the \
                 agent changed after the apply: src/a.rs, src/b.rs. Read them with git diff {E} HEAD -- <file>. That \
                 diff shows the approved change and the agent's resolution together, since no diff of the resolution \
                 alone was recorded; in every other file the change is what the worker applied from the approved \
                 one.\nCheck that \
                 the resolution is correct, keeps the approved change's intent and the newer destination work, and \
                 that the two fit together. Do not build, install dependencies, run tests, or repeat the task's \
                 original verification or sample steps: the trusted tests already ran on this exact snapshot."
            )
        );
        // The reviewer gets the whole request (up to 9,000 characters), marked as background.
        assert_eq!(
            narrow.idea,
            format!("{REVIEW_BACKGROUND_NOTE}\n\nThe original human request\n\nStep 1: check the samples.")
        );
        let long = review_background("T", &"x".repeat(20_000));
        assert!(long.starts_with(REVIEW_BACKGROUND_NOTE));
        assert!(long.chars().count() <= REVIEW_BACKGROUND_NOTE.chars().count() + 2 + REVIEW_REQUEST_CLIP);
        // The pipeline's review brief carries it after the destination-update addition.
        let jobs: Vec<_> = world
            .steps("run-u")
            .into_iter()
            .map(|j| j.as_object().cloned().unwrap())
            .collect();
        {
            let ctx = world.ctx();
            let vars = crate::pipeline::review_brief_on_kit(&ctx, run.as_object().unwrap(), "claude");
            assert_eq!(
                vars.destination_update,
                format!("{}{}", crate::pipeline::DESTINATION_UPDATE_STANDARD, narrow.addition)
            );
            assert_eq!(vars.idea, narrow.idea);
            // So does the lane's.
            let lane = crate::board::completion::lane_review_vars(&ctx, run.as_object().unwrap(), &jobs, "claude");
            assert!(lane.destination_update.ends_with(&narrow.addition));
            assert_eq!(lane.idea, narrow.idea);
        }
        // A file list the worker cut short, none recorded, or a clean apply that is not line for line the approved
        // change: the whole review.
        for (id, integration) in [
            (
                "run-v",
                json!({"mechanical": false, "resolved_by_agent": true, "conflicts": ["src/a.rs"],
                       "changed_files": ["src/a.rs"], "changed_files_total": 140, "changed_files_truncated": true}),
            ),
            (
                "run-w",
                json!({"mechanical": false, "resolved_by_agent": true, "conflicts": ["src/a.rs"]}),
            ),
            // An apply that failed outright applied nothing: the agent may have re-applied only part of the change.
            (
                "run-y",
                json!({"mechanical": false, "resolved_by_agent": true, "applied": false, "conflicts": [],
                       "changed_files": ["src/a.rs"], "changed_files_total": 1, "changed_files_truncated": false}),
            ),
            (
                "run-x",
                json!({"mechanical": true, "identical": false, "source_head": D, "source_base_commit": C}),
            ),
        ] {
            resolved_update(&mut world, id, integration);
            assert_eq!(narrow_review(&world.view, &world.run(id)), None, "{id}");
        }
        // Any other run, and an update without a recorded integration, keep their review.
        assert_eq!(narrow_review(&world.view, &world.run("run-root")), None);
        world.patch("step", "run-u-impl", json!({"result": {"ok": true, "data": {}}}));
        assert_eq!(narrow_review(&world.view, &world.run("run-u")), None);
    }

    #[test]
    fn verified_source_of_a_moved_merge_is_the_original_proof() {
        let world = World::new();
        let mut run = world.run("run-root");
        update(&mut run, json!({"status": "verified"}));
        assert_eq!(
            verified_source(&world.view, &world.config, &run, 0).unwrap()["head"],
            json!(D)
        );
    }

    // ----- Differential tests: v1's recorded decisions (`cargo xtask conformance --pure destination`). -----

    /// The Rust world of a shim state.
    fn world_of(state: &Value) -> World {
        let mut world = World::empty();
        world.config.projects.clear();
        for (id, project) in state["config"]["projects"].as_object().cloned().unwrap_or_default() {
            world.config.projects.insert(id, project);
        }
        for run in state["runs"].as_array().cloned().unwrap_or_default() {
            world.put("run", run);
        }
        for job in state["jobs"].as_array().cloned().unwrap_or_default() {
            world.put("step", job);
        }
        world
    }

    #[test]
    fn differential_destination_validate_destination() {
        let accepted = std::cell::Cell::new(0u32);
        kordlet_testkit::recorded::differential(
            "destination.validate_destination",
            "ci_recovery.validate_destination",
            |request| {
                let world = world_of(&request["state"]);
                let run = world.typed_run("run-1");
                let step = world.typed_step("job-m");
                let result = obj(request["result"].clone());
                match validate_destination_with(&world.view, &world.config, &run, &step, &result, NOW, &FAKE) {
                    Ok(_) => {
                        accepted.set(accepted.get() + 1);
                        json!({"value": true})
                    }
                    Err(Rejection::BadRequest(_)) => json!({"raises": "ValueError"}),
                    Err(other) => json!({"raises": format!("{other:?}")}),
                }
            },
        );
        assert!(accepted.get() > 0, "some recorded receipts are valid");
    }

    #[test]
    fn differential_destination_caught_up_mechanically() {
        let caught_up = std::cell::Cell::new(0u32);
        kordlet_testkit::recorded::differential(
            "destination.caught_up_mechanically",
            "ci_recovery.caught_up_mechanically",
            |request| {
                let world = world_of(&request["state"]);
                let answer = caught_up_mechanically(&world.view, &world.run("run-1"));
                caught_up.set(caught_up.get() + u32::from(answer));
                json!({"value": answer})
            },
        );
        assert!(caught_up.get() > 0, "some recorded updates applied cleanly");
    }
}
