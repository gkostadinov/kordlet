//! Destination updates: a verified change whose destination moved before anything was published is brought up to
//! date in a linked task (`swarmhub/ci_recovery.py:291-495`).
//!
//! The linked task applies the exact verified delta onto the current destination. A clean apply goes straight to
//! trusted tests and keeps its review ([`carried_review`], only when the added and removed lines are identical); a
//! conflict gets an agent, then fresh tests and independent review. Normal publication follows. Budgets: 4 updates
//! that needed an agent and 12 in all per original task; the owner asking for an update renews them.
//!
//! The owner's "bring up to date" reads GitHub outside the controller lock in v1. Here the read is the shell's:
//! [`update_reads`] checks the stopped merge and names the three GitHub reads, the facade performs them and submits
//! `UpdateDestination` again with what it read under the reserved body key `github` (see [`start_update`]). An
//! owner's body never carries that key: [`update_reads`] refuses it, as v1 refuses every key but `job_id` and
//! `idempotency_key`.

use kordlet_types::{NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::ci_recovery::{
    self, ChildRequest, MESSAGE, Public, QUICK_UPDATE_LIMIT, RUN, SEAMS, Seams, UPDATE_LIMIT, Work, block, clip,
    create_child, epoch_s, first_line, g, get_or, gs, has_active_work, is_false, is_sha, is_true, lifecycle_reason,
    one_task_plan, public, py_dumps, py_eq, py_int, py_num, root_run, run_block_reason, same_or_zero, sha256_hex,
    state_key, update, value_error, verified_source,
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

/// The destination-update prompt variables (`ci_recovery.py:386-391`): the request excerpt (9,000 characters) and
/// the destination branch. `destination_head` and `details` are not in v1's prompt text: `DestinationUpdateVars` in
/// `prompts.rs` declares them, and the L0 template (P1-11) must leave them out to keep v1's text byte-equal, or
/// P1-12 removes them from `DestinationUpdateVars`. `details` is always empty here.
pub fn destination_update_vars(idea: &str, target: &str, head: &str) -> DestinationUpdateVars {
    DestinationUpdateVars {
        idea: clip(idea, 9000),
        target_branch: target.to_string(),
        destination_head: head.to_string(),
        details: String::new(),
    }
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
    let mut work = Work::new(ctx);
    moved_in(&mut work, run.id(), step.id(), moved, owner, seams)?;
    Ok(work.events)
}

fn moved_in(
    work: &mut Work<'_, '_>,
    run_id: &str,
    step_id: &str,
    moved: Option<&Value>,
    owner: bool,
    seams: &Seams,
) -> Result<(), Rejection> {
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
    let signature = sha256_hex(&py_dumps(
        &json!([
            "destination",
            g(&job, "id"),
            g(&job, "attempt"),
            g(&moved, "target_head")
        ]),
        true,
    ));
    let entries = g(&state, "entries").as_array().cloned().unwrap_or_default();
    if entries.iter().any(|e| gs(e, "signature") == Some(signature.as_str())) {
        return Ok(());
    }
    let mut reason = lifecycle_reason(&work.view(), &run);
    if reason.is_none() {
        reason = run_block_reason(&work.view(), work.config(), &run, work.now())?;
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
    if let Some(reason) = reason {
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
        return Ok(());
    }
    let mut verified = run.clone();
    update(&mut verified, json!({"status": "verified"}));
    let source = verified_source(&work.view(), work.config(), &verified, 0)?;
    let project = work.project(gs(&run, "project").unwrap_or_default())?;
    let default_harness = get_or(&project, "planner_harness", &json!("codex")).clone();
    let harness = get_or(&run, "brain_harness", &default_harness).clone();
    let vars = destination_update_vars(
        gs(&root, "idea").unwrap_or_default(),
        &target,
        gs(&moved, "target_head").unwrap_or_default(),
    );
    let vars = PromptVars::DestinationUpdate(vars);
    let prompt = crate::ci_recovery::render(work.ctx, &run, &harness, vars);
    let title = format!("Bring the verified change up to date with {target}");
    let plan = one_task_plan(&title, "integrate-results", &title, &prompt, &harness);
    let deploy = is_true(g(g(&run, "terminal_permissions"), "deploy"));
    // PR-ONLY-LINEAGE-01: a run that only opens a pull request is brought up to date by a linked task that, like it,
    // has no target branch and opens its pull request from the same branch; it never merges.
    let pull_request = crate::publication::state::pull_request_only(&run);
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
    let mut child = work.run(&child_id).ok_or(Rejection::NotFound)?;
    ci_recovery::keep_publication_branch(&run, &mut child);
    let ci_autofix = get_or(&root_card, "ci_autofix", get_or(&root, "ci_autofix", &json!(true))).clone();
    let title_source = [g(&root, "publication_title"), g(&root_card, "title")]
        .into_iter()
        .find(|v| truthy(v))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| first_line(gs(&root, "idea").unwrap_or_default()).to_string());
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
    work.event(
        "destination_update.queued",
        json!({"source_run_id": run_id, "run_id": child_id, "target_head": g(&moved, "target_head"), "update": updates,
               "limit": UPDATE_LIMIT}),
        Some(&root_id),
    );
    Ok(())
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
    moved_in(&mut work, run_id, &job_id, Some(&moved), true, seams)?;
    let current = work.run(run_id).ok_or(Rejection::NotFound)?;
    let root = root_run(&work.view(), &current)?;
    let state = work
        .setting(&state_key(gs(&root, "id").unwrap_or_default()))
        .unwrap_or_else(|| json!({}));
    work.event(
        "destination_update.requested",
        json!({"job_id": job_id, "target_head": head, "actor": "operator"}),
        Some(run_id),
    );
    let reply = json!({"ok": true, "run_id": run_id, "status": g(&current, "status"),
                       "linked_run_id": g(&state, "active_run_id")});
    let mut decision = Decision::events(work.events);
    decision.reply = Reply::V1(reply);
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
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
        assert!(prompt.ends_with("Original request:\nThe original human request\nWith details"));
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
        let vars = destination_update_vars(&"x".repeat(9500), "release", E);
        assert_eq!(vars.idea.chars().count(), 9000);
        assert_eq!(
            (
                vars.target_branch.as_str(),
                vars.destination_head.as_str(),
                vars.details.as_str()
            ),
            ("release", E, "")
        );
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

    // ----- Differential tests against v1 (`cargo xtask conformance --pure destination`). -----

    const MERGE_ARGV: [&str; 2] = ["@adapter:github-merge", "@x"];

    fn v1_project() -> Value {
        json!({"authorization": "x", "allowed_harnesses": ["codex", "claude"], "test_commands": [["@python", "check.py"]],
               "completion_action": "merge", "merge_policy": "pull_request", "merge_enabled": true,
               "merge_commands": [[MERGE_ARGV[0]], [MERGE_ARGV[1]]], "merge_worker": "worker", "merge_branches": ["release"],
               "github_repo": "owner/repo"})
    }

    /// A state whose publication authority v1 grants, so the receipt checks decide.
    fn authorized_state(pending: Value) -> Value {
        let mut merge = json!({"id": "job-m", "run_id": "run-1", "project": "demo", "stage": "merge", "cycle": 0,
                               "status": "failed", "depends_on": ["job-r"], "target_branch": "release", "worker_id": null});
        if !pending.is_null() {
            update(&mut merge, json!({"publication_pending": pending}));
        }
        json!({"config": {"projects": {"demo": v1_project()}},
               "runs": [{"id": "run-1", "project": "demo", "status": "blocked", "cycle": 0, "completion_action": "merge",
                         "target_branch": "release", "tested_job_id": "job-t", "review_job_id": "job-r",
                         "verified_commit": A, "base_commit": A}],
               "jobs": [
                   {"id": "job-t", "run_id": "run-1", "project": "demo", "stage": "test", "cycle": 0, "status": "succeeded",
                    "result": {"ok": true, "summary": "ok", "data": {"git": {"head": A, "base_commit": A},
                               "commands": [{"argv": ["@python", "check.py"], "returncode": 0}]}}},
                   {"id": "job-r", "run_id": "run-1", "project": "demo", "stage": "review", "cycle": 0, "status": "succeeded",
                    "depends_on": ["job-t"], "result": {"ok": true, "summary": "{\"approved\": true}",
                                                       "data": {"git": {"head": A, "base_commit": A}}}},
                   merge],
               "workers": [{"id": "worker", "projects": ["demo"], "harnesses": ["codex"], "capabilities": ["github-pr-merge-v1"],
                            "last_seen": NOW_S, "capacity": 1, "machine": "host-a", "kind": "process",
                            "publication_scopes": [{"repo": "owner/repo", "branches": ["release"], "policy": "pull_request"}]}]})
    }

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

    /// One change to a valid destination receipt: (path, key, value); a `null` value removes the key.
    const RECEIPT_MUTATIONS: &[(&[&str], &str, &str)] = &[
        (&[], "ok", "true"),
        (&[], "ok", "0"),
        (&[], "ok", "null"),
        (&[], "error", "\"ci_failed\""),
        (&["data", "destination"], "target_branch", "\"main\""),
        (
            &["data", "destination"],
            "target_head",
            "\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        ),
        (&["data", "destination"], "target_head", "\"e\""),
        (&["data", "destination"], "verified_via", "\"model\""),
        (&["data", "destination"], "verified_via", "null"),
        (&["data", "destination"], "extra", "1"),
        (&["data", "destination"], "observed_at", "1799999300.0"),
        (&["data", "destination"], "observed_at", "1799999400.0"),
        (&["data", "destination"], "observed_at", "1800000060.0"),
        (&["data", "destination"], "observed_at", "1800000061.0"),
        (&["data", "destination"], "observed_at", "1800000000"),
        (&["data", "destination"], "observed_at", "true"),
        (&["data", "destination"], "observed_at", "\"now\""),
        (&["data", "git"], "head", "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\""),
        (&["data", "git"], "base_commit", "null"),
        (&["data"], "commands", "null"),
        (&["data"], "commands", "[]"),
        (
            &["data"],
            "commands",
            "[{\"argv\": [\"@adapter:github-merge\"], \"returncode\": 0}]",
        ),
        (
            &["data"],
            "commands",
            "[{\"argv\": [\"@adapter:github-merge\"], \"returncode\": 1.0}]",
        ),
        (
            &["data"],
            "commands",
            "[{\"argv\": [\"@adapter:github-merge\"], \"returncode\": false}]",
        ),
        (&["data"], "commands", "[{\"argv\": [\"@adapter:github-merge\"]}]"),
        (
            &["data"],
            "commands",
            "[{\"argv\": [\"@adapter:github-merge\"], \"returncode\": 0}, {\"argv\": [\"@x\"], \"returncode\": 2}]",
        ),
        (
            &["data"],
            "commands",
            "[{\"argv\": [\"@adapter:github-merge\"], \"returncode\": 1}, {\"argv\": [\"@x\"], \"returncode\": 0}]",
        ),
        (
            &["data"],
            "commands",
            "[{\"argv\": [\"@adapter:github-merge\"], \"returncode\": 1}, {\"argv\": [\"@x\"], \"returncode\": 1}, {\"argv\": [\"@y\"], \"returncode\": 1}]",
        ),
        (&["data"], "commands", "[{\"argv\": [\"@other\"], \"returncode\": 1}]"),
        (&["data"], "commands", "[\"not a command\"]"),
    ];

    fn mutate(value: &mut Value, path: &[&str], key: &str, raw: &str) {
        let mut at = value;
        for step in path {
            at = &mut at[*step];
        }
        let new: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
        if let Value::Object(map) = at {
            if new.is_null() && key != "ok" {
                map.remove(key);
            } else {
                map.insert(key.to_string(), new);
            }
        }
    }

    fn destination_request() -> impl Strategy<Value = Value> {
        (
            prop::collection::vec(0..RECEIPT_MUTATIONS.len(), 0..3),
            prop_oneof![4 => Just(json!(null)), 1 => Just(json!({"pr_number": 3}))],
        )
            .prop_map(|(changes, pending)| {
                let mut result = json!({"ok": false, "error": "destination_changed", "data": {
                    "git": {"base_commit": A, "head": A},
                    "commands": [{"argv": [MERGE_ARGV[0]], "returncode": 1}],
                    "destination": {"target_branch": "release", "target_head": E, "observed_at": NOW_S - 30.0,
                                    "verified_via": "github_api"}}});
                for index in changes {
                    let (path, key, raw) = RECEIPT_MUTATIONS[index];
                    mutate(&mut result, path, key, raw);
                }
                json!({"state": authorized_state(pending), "now": NOW_S, "run_id": "run-1", "job_id": "job-m", "result": result})
            })
    }

    #[test]
    fn differential_destination_validate_destination() {
        let accepted = std::cell::Cell::new(0u32);
        kordlet_testkit::pyfunc::differential("ci_recovery.validate_destination", destination_request(), |request| {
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
        });
        assert!(accepted.get() > 0, "some generated receipts are valid");
    }

    fn implement_job() -> impl Strategy<Value = Value> {
        (
            prop_oneof![4 => Just("implement"), 1 => Just("test")],
            prop_oneof![4 => Just("succeeded"), 1 => Just("failed")],
            prop_oneof![
                6 => Just(json!(true)),
                1 => Just(json!(false)),
                1 => Just(json!(1)),
                1 => Just(json!("true")),
                1 => Just(json!(null)),
            ],
            prop_oneof![6 => Just(0u8), 1 => Just(1u8), 1 => Just(2u8), 1 => Just(3u8)],
        )
            .prop_map(|(stage, status, mechanical, shape)| {
                let result = match shape {
                    1 => json!({}),
                    2 => json!({"ok": true, "data": {}}),
                    3 => json!({"ok": true, "data": {"integration": {}}}),
                    _ => json!({"ok": true, "data": {"integration": {"mechanical": mechanical}}}),
                };
                json!({"run_id": "run-1", "stage": stage, "status": status, "result": result})
            })
    }

    fn mechanical_request() -> impl Strategy<Value = Value> {
        (
            prop_oneof![5 => Just(json!("destination_update")), 1 => Just(json!("ci_repair")), 1 => Just(json!(null))],
            prop_oneof![
                4 => Just(json!(0)),
                1 => Just(json!(0.0)),
                1 => Just(json!(1)),
                1 => Just(json!(false)),
                2 => Just(json!(null)),
            ],
            prop::collection::vec(implement_job(), 0..3),
        )
            .prop_map(|(kind, cycle, jobs)| {
                let mut run = json!({"id": "run-1", "project": "demo", "status": "running"});
                if !kind.is_null() {
                    update(&mut run, json!({"recovery_kind": kind}));
                }
                if !cycle.is_null() {
                    update(&mut run, json!({"cycle": cycle}));
                }
                let jobs: Vec<Value> = jobs
                    .into_iter()
                    .enumerate()
                    .map(|(i, mut job)| {
                        update(&mut job, json!({"id": format!("job-{i}")}));
                        job
                    })
                    .collect();
                json!({"state": {"config": {"projects": {"demo": v1_project()}}, "runs": [run], "jobs": jobs},
                       "now": NOW_S, "run_id": "run-1"})
            })
    }

    /// One change to a carried destination update: (path, key, value); a `null` value removes the key. Numeric path
    /// segments index the state's arrays.
    const CARRIED_MUTATIONS: &[(&[&str], &str, &str)] = &[
        (&["runs", "0"], "recovery_kind", "\"ci_repair\""),
        (&["runs", "0"], "cycle", "1"),
        (
            &["runs", "0"],
            "tested_commit",
            "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        ),
        (&["runs", "0"], "continuation", "null"),
        (
            &["runs", "0", "continuation"],
            "source_head",
            "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        ),
        (
            &["runs", "0", "continuation"],
            "source_base_commit",
            "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        ),
        (&["runs", "0", "continuation"], "source_run_id", "\"run-gone\""),
        (&["runs", "0", "continuation"], "source_run_id", "null"),
        (&["jobs", "0"], "status", "\"failed\""),
        (&["jobs", "0", "result", "data", "integration"], "mechanical", "1"),
        (&["jobs", "0", "result", "data", "integration"], "identical", "false"),
        (&["jobs", "0", "result", "data", "integration"], "identical", "1"),
        (&["jobs", "0", "result", "data", "integration"], "identical", "null"),
        (
            &["jobs", "0", "result", "data", "integration"],
            "source_head",
            "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        ),
        (
            &["jobs", "0", "result", "data", "integration"],
            "source_base_commit",
            "null",
        ),
        (
            &["jobs", "0", "result", "data", "git"],
            "head",
            "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        ),
        (
            &["runs", "1"],
            "verified_commit",
            "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        ),
        (&["runs", "1"], "review_job_id", "\"job-gone\""),
        (&["runs", "1"], "review_job_id", "null"),
        (&["jobs", "1"], "run_id", "\"run-1\""),
        (&["jobs", "1"], "status", "\"failed\""),
        (
            &["jobs", "1", "result", "data", "git"],
            "head",
            "\"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"",
        ),
        (&["jobs", "1", "result"], "summary", "\"{\\\"approved\\\": false}\""),
        (&["jobs", "1", "result"], "summary", "\"{\\\"approved\\\": 1}\""),
        (&["jobs", "1", "result"], "summary", "\"The verdict is unreadable\""),
        (&["jobs", "1", "result"], "summary", "\"[1]\""),
        (&["jobs", "1", "result", "data"], "approved", "true"),
        (&["jobs", "1", "result", "data"], "approved", "false"),
    ];

    fn mutate_state(value: &mut Value, path: &[&str], key: &str, raw: &str) {
        let mut at = value;
        for step in path {
            at = match step.parse::<usize>() {
                Ok(index) => &mut at[index],
                Err(_) => &mut at[*step],
            };
        }
        let new: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
        if let Value::Object(map) = at {
            if new.is_null() {
                map.remove(key);
            } else {
                map.insert(key.to_string(), new);
            }
        }
    }

    fn carried_request() -> impl Strategy<Value = Value> {
        prop::collection::vec(0..CARRIED_MUTATIONS.len(), 0..3).prop_map(|changes| {
            let mut state = json!({"config": {"projects": {"demo": v1_project()}},
                "runs": [
                    {"id": "run-1", "project": "demo", "status": "running", "cycle": 0, "recovery_kind": "destination_update",
                     "tested_commit": F, "continuation": {"source_run_id": "run-src", "source_head": D, "source_base_commit": C}},
                    {"id": "run-src", "project": "demo", "status": "blocked", "cycle": 0, "verified_commit": D,
                     "review_job_id": "job-r"}],
                "jobs": [
                    {"id": "job-i", "run_id": "run-1", "project": "demo", "stage": "implement", "cycle": 0, "status": "succeeded",
                     "result": {"ok": true, "summary": "Applied", "data": {"git": {"base_commit": E, "head": F},
                                "integration": {"mechanical": true, "identical": true, "source_head": D, "source_base_commit": C}}}},
                    {"id": "job-r", "run_id": "run-src", "project": "demo", "stage": "review", "cycle": 0, "status": "succeeded",
                     "result": {"ok": true, "summary": "{\"approved\": true}", "data": {"git": {"head": D}}}}]});
            for index in changes {
                let (path, key, raw) = CARRIED_MUTATIONS[index];
                mutate_state(&mut state, path, key, raw);
            }
            json!({"state": state, "now": NOW_S, "run_id": "run-1"})
        })
    }

    /// Needs a `ci_recovery.carried_review` adapter in `conformance/python/pure_shim.py` (outside this package):
    /// built on `_with_controller`, it answers the carried review's job id or null. Run it with `--ignored` once
    /// the adapter exists.
    #[test]
    #[ignore = "needs the ci_recovery.carried_review adapter in conformance/python/pure_shim.py"]
    fn differential_destination_carried_review() {
        let carried = std::cell::Cell::new(0u32);
        kordlet_testkit::pyfunc::differential("ci_recovery.carried_review", carried_request(), |request| {
            let world = world_of(&request["state"]);
            match carried_review(&world.view, &world.run("run-1"), &FAKE) {
                Ok(review) => {
                    carried.set(carried.get() + u32::from(review.is_some()));
                    json!({"value": review.map(|r| r["id"].clone())})
                }
                Err(Rejection::BadRequest(_)) => json!({"raises": "ValueError"}),
                Err(other) => json!({"raises": format!("{other:?}")}),
            }
        });
        assert!(carried.get() > 0, "some generated updates carry the review");
    }

    #[test]
    fn differential_destination_caught_up_mechanically() {
        let caught_up = std::cell::Cell::new(0u32);
        kordlet_testkit::pyfunc::differential("ci_recovery.caught_up_mechanically", mechanical_request(), |request| {
            let world = world_of(&request["state"]);
            let answer = caught_up_mechanically(&world.view, &world.run("run-1"));
            caught_up.set(caught_up.get() + u32::from(answer));
            json!({"value": answer})
        });
        assert!(caught_up.get() > 0, "some generated updates applied cleanly");
    }
}
