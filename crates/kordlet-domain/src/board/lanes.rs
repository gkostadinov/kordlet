//! Lane moves and lane advance (`swarmhub/board.py:575-744` and `:809-867`).
//!
//! A card's lane is the Kanban column the owner (or autopilot) moved it to; the run behind it does the work of that
//! lane, and `advance_lane` moves the card on when a step of the run finishes. Without autopilot a card stops after
//! each stage until it is moved again.

use kordlet_types::{NewEvent, new_id};
use serde_json::{Map, Value, json};

use crate::board::card::{
    Doc, LANES, Work, clip, doc_of, event, json_put, now_text, public_pure_on, py_dumps, text, truthy_at,
};
use crate::board::completion::{self, Live, MERGE_PROMPT, Seams, TEST_PROMPT};
use crate::board::{card as board_card, deps, trash};
use crate::engine::{Ctx, Decision, Rejection, VolatileOp};
use crate::entities::run::{BlockCause, Run, RunStatus, truthy};
use crate::entities::step::Step;
use crate::pipeline::StepOptions;
use crate::publication::state::{
    PUBLICATION_BRANCH_KEY, PUBLICATION_BRANCH_PREFIX, PUBLISH_MODE_KEY, PULL_REQUEST_ONLY, publication_branch_ok,
};
use crate::reply::Reply;
use crate::routing_policy;
use crate::view::{Overlay, View};
use kordlet_types::TsUs;

/// PR-BRANCH-NAME-01: the longest slug of a publication branch, before a numeric suffix.
const BRANCH_SLUG_MAX: usize = 50;

/// PR-BRANCH-NAME-01: the readable part of a publication branch: the title's ASCII letters and digits, lowercased,
/// as words joined by `-`, cut at a word boundary to at most [`BRANCH_SLUG_MAX`] characters (`task` when nothing is
/// left).
pub fn branch_slug(title: &str) -> String {
    let mut slug = String::new();
    let words = title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase);
    for word in words {
        let extra = usize::from(!slug.is_empty()) + word.len();
        if slug.len() + extra > BRANCH_SLUG_MAX {
            if slug.is_empty() {
                slug = word[..BRANCH_SLUG_MAX].to_string();
            }
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(&word);
    }
    if slug.is_empty() { "task".to_string() } else { slug }
}

/// PR-BRANCH-NAME-01: `kordlet/<slug>`, with `-2`, `-3`, ... when the name is taken: by a branch last seen on the
/// repository or by another run of the project.
pub fn branch_name_for(title: &str, taken: &std::collections::BTreeSet<String>) -> String {
    next_free(&format!("{PUBLICATION_BRANCH_PREFIX}{}", branch_slug(title)), taken)
}

/// `base`, or `base-2`, `base-3`, ...: the first name not in `taken`.
fn next_free(base: &str, taken: &std::collections::BTreeSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken.contains(name))
        .unwrap_or_else(|| base.to_string())
}

/// PR-BRANCH-OCCUPIED-01: the run field that lists the publication branches GitHub showed to hold other work; the
/// run never publishes from them again.
pub const OCCUPIED_BRANCHES_KEY: &str = "publication_branches_occupied";
/// PR-BRANCH-OCCUPIED-01: how many occupied names one run moves past before it stops for the owner.
pub const MAX_OCCUPIED_BRANCHES: usize = 5;
/// PR-BRANCH-OCCUPIED-01: the failure code of a merge step whose source branch already holds other work.
pub const BRANCH_OCCUPIED: &str = "publication_branch_occupied";

fn occupied_of(doc: &Value) -> Vec<String> {
    doc.get(OCCUPIED_BRANCHES_KEY)
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The branch a run publishes from: the name it stored, or a new one from the card's title, stored when the merge
/// step is queued so every retry reuses it. A run that queued a merge before runs stored a name keeps publishing
/// from `codex/kordlet/<run id>` (`None`), so a pull request it may already have opened is found again.
///
/// PR-BRANCH-OCCUPIED-01: a name GitHub showed to hold other work is never used again by the run; the next one is the
/// first free numeric suffix of the same name.
fn publication_branch(work: &Work<'_, '_>, run: &Doc, card: &Doc) -> Option<String> {
    let run_value = Value::Object(run.clone());
    let occupied = occupied_of(&run_value);
    if let Some(name) = text(run, PUBLICATION_BRANCH_KEY).filter(|n| publication_branch_ok(n))
        && !occupied.iter().any(|o| o == name)
    {
        return Some(name.to_string());
    }
    let run_id = text(run, "id").unwrap_or_default();
    let view = work.view();
    if occupied.is_empty() && view.steps_of_run(run_id).iter().any(|s| s.stage() == "merge") {
        return None;
    }
    let project = text(card, "project").unwrap_or_default();
    let mut taken: std::collections::BTreeSet<String> = occupied.iter().cloned().collect();
    if let Some(observed) = view.setting(&format!("github:{project}")) {
        for row in observed.get("branches").and_then(Value::as_array).into_iter().flatten() {
            if let Some(name) = row.get("name").and_then(Value::as_str) {
                taken.insert(name.to_string());
            }
        }
    }
    for other in view.query("run_project", &[kordlet_types::IndexArg::from(project)]) {
        if other.doc.get("id").and_then(Value::as_str) == Some(run_id) {
            continue;
        }
        if let Some(name) = other.doc.get(PUBLICATION_BRANCH_KEY).and_then(Value::as_str) {
            taken.insert(name.to_string());
        }
        taken.extend(occupied_of(&other.doc));
    }
    // IDEAS-01: an idea branch shares the `kordlet/` names; one a live idea holds, pushed or not, is never a run's.
    taken.extend(crate::ideas::idea_branch_names(&view, project));
    let title = text(card, "title")
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| text(card, "description").unwrap_or_default());
    let name = match occupied.first() {
        // The next suffix of the name the run first had (its own, or the one its original lent it).
        Some(first) => next_free(first, &taken),
        None => branch_name_for(title, &taken),
    };
    Some(name).filter(|n| publication_branch_ok(n))
}

/// PR-BRANCH-OCCUPIED-01: a merge step of a lane run stopped because GitHub showed its source branch to hold other
/// work (another head, or a pull request of another run) and nothing was pushed. The run records the name as
/// occupied and queues its merge again from the next free name, so a stale branch list or a reused name never blocks
/// it for good; an existing branch is never pushed over. `None` (the failure is routed as any other) for another
/// failure, a report that does not name exactly the step's and run's branch, or a run that moved past
/// [`MAX_OCCUPIED_BRANCHES`] names already.
pub fn publish_from_next_branch(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Vec<NewEvent>> {
    publish_from_next_branch_with(&Live, ctx, run, step)
}

pub(crate) fn publish_from_next_branch_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
) -> Option<Vec<NewEvent>> {
    let run_doc = doc_of(run.to_v1());
    let job = doc_of(step.to_v1());
    if text(&run_doc, "execution_mode") != Some("lane") || text(&job, "stage") != Some("merge") {
        return None;
    }
    let name = text(&job, PUBLICATION_BRANCH_KEY).filter(|n| publication_branch_ok(n))?;
    let result = job.get("result").cloned().unwrap_or(Value::Null);
    let report = result.get("data").and_then(|d| d.get(BRANCH_OCCUPIED));
    let reported = result.get("ok") != Some(&json!(true))
        && result.get("error").and_then(Value::as_str) == Some(BRANCH_OCCUPIED)
        && report.and_then(|r| r.get("source_branch")).and_then(Value::as_str) == Some(name)
        && report.and_then(|r| r.get("verified_via")).and_then(Value::as_str) == Some("github_api");
    let mut occupied = occupied_of(&Value::Object(run_doc.clone()));
    if !reported
        || text(&run_doc, "status") != Some("merging")
        || text(&run_doc, PUBLICATION_BRANCH_KEY) != Some(name)
        || occupied.len() >= MAX_OCCUPIED_BRANCHES
        || truthy_at(&job, "publication_pending")
    {
        return None;
    }
    let run_id = text(&run_doc, "id")?.to_string();
    let card = text(&run_doc, "card_id").and_then(|id| board_card::raw_in(ctx.view, id).ok())?;
    if truthy_at(&card, "deleted_at") || truthy_at(&card, "restore_paused") {
        return None;
    }
    let mut work = Work::new(ctx);
    let mut fresh = work.run(&run_id)?;
    occupied.push(name.to_string());
    fresh.insert(OCCUPIED_BRANCHES_KEY.to_string(), json!(occupied));
    fresh.insert(PUBLICATION_BRANCH_KEY.to_string(), Value::Null);
    // The run is still verified: its merge step pushed nothing.
    fresh.insert("status".to_string(), json!("verified"));
    work.put_run(&fresh);
    merge(seams, &mut work, &run_id, &card).ok()?;
    let mut queued = work.run(&run_id)?;
    let next = text(&queued, PUBLICATION_BRANCH_KEY)?.to_string();
    let summary = format!(
        "{name} already holds other work on GitHub, so nothing was pushed there; publishing from {next} instead. {}",
        text(&queued, "summary").unwrap_or_default()
    );
    queued.insert("summary".to_string(), json!(clip(&summary, 12000)));
    work.put_run(&queued);
    Some(work.finish().events)
}

fn bad<T>(message: &str) -> Result<T, Rejection> {
    Err(Rejection::BadRequest(message.to_string()))
}

/// Python's `a == b` on two `dict.get` results: a missing key and an explicit `null` are both `None`, so they are
/// equal.
fn same(a: Option<&Value>, b: Option<&Value>) -> bool {
    a.unwrap_or(&Value::Null) == b.unwrap_or(&Value::Null)
}

/// Runs one stage's work on a scratch copy of the decision: a refusal leaves the decision as it was before it.
fn attempt(
    work: &mut Work<'_, '_>,
    f: impl FnOnce(&mut Work<'_, '_>) -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    let saved = work.d.clone();
    let result = f(work);
    if result.is_err() {
        work.d = saved;
    }
    result
}

/// v1 `_job` through the seam: the new queued step, as a document, with its events added.
pub(crate) fn queue(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    run: &Doc,
    stage: &str,
    prompt: &str,
    opts: StepOptions,
) -> Result<Doc, Rejection> {
    let typed = Run::from_v1(&Value::Object(run.clone())).map_err(|_| Rejection::NotFound)?;
    let (step, events) = work.seam(|c| seams.queue_step(c, &typed, stage, prompt, opts))?;
    work.extend(events);
    Ok(doc_of(step.to_v1()))
}

/// v1 `_assign` (`board.py:575-582`): a card pinned to a machine pins its steps to it, except the review.
fn assign(work: &mut Work<'_, '_>, job: &mut Doc, card: &Doc, review: bool) {
    let mut requirements = job
        .get("requirements")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let worker = card
        .get("assignee")
        .and_then(|a| a.get("worker_id"))
        .filter(|v| truthy(v));
    if let (Some(worker), false) = (worker, review) {
        requirements.insert("worker_id".to_string(), worker.clone());
    }
    job.insert("requirements".to_string(), Value::Object(requirements));
    work.put_step(job);
}

/// v1 `_state` (`board.py:584-593`): the run takes a status and a summary, and the card the matching lane.
pub(crate) fn state(
    work: &mut Work<'_, '_>,
    run_id: &str,
    set: Doc,
    status: &str,
    summary: &str,
    lane: Option<&str>,
) -> Result<(), Rejection> {
    let mut run = work.run(run_id).ok_or(Rejection::NotFound)?;
    run.extend(set);
    run.insert("status".to_string(), json!(status));
    run.insert("summary".to_string(), json!(clip(summary, 12000)));
    run.insert("updated_at".to_string(), json!(now_text(work.now())));
    work.put_run(&run);
    let card_id = text(&run, "card_id").ok_or(Rejection::NotFound)?.to_string();
    work.clear_auto_checked(&card_id);
    let mut card = work.raw(&card_id)?;
    if let Some(lane) = lane {
        card.insert("lane".to_string(), json!(lane));
    }
    card.insert(
        "requested_lane".to_string(),
        run.get("requested_lane").cloned().unwrap_or(Value::Null),
    );
    work.put_card(card);
    Ok(())
}

fn allowed_of(work: &Work<'_, '_>, card: &Doc) -> Result<Vec<String>, Rejection> {
    Ok(board_card::allowed_harnesses(&Value::Object(completion::project_of(
        work, card,
    )?)))
}

/// v1 `_implement` (`board.py:595-605`): one step per task of the approved plan.
fn implement(seams: &dyn Seams, work: &mut Work<'_, '_>, run_id: &str, card: &Doc) -> Result<(), Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let plan = run.get("plan").and_then(Value::as_object).cloned().unwrap_or_default();
    let allowed = allowed_of(work, card)?;
    let tasks = seams.validate_plan(&plan, &allowed)?;
    let ids: Vec<(String, String)> = tasks
        .iter()
        .map(|task| {
            let task_id = text(task, "id").unwrap_or_default().to_string();
            (task_id, new_id("job", work.ctx.now, &mut *work.ctx.entropy))
        })
        .collect();
    let project_id = text(&run, "project").unwrap_or_default().to_string();
    let machines = work.seam(|c| crate::nodes::planning_machines(c.view, c.config, &project_id, c.now));
    let mapped = |task_id: &str| ids.iter().find(|(id, _)| id == task_id).map(|(_, job)| job.clone());
    for (task, (_, job_id)) in tasks.iter().zip(&ids) {
        let harness = if truthy_at(card, "assignment_explicit") {
            card.get("assignee")
                .and_then(|a| a.get("harness"))
                .and_then(Value::as_str)
                .map(str::to_string)
        } else {
            text(task, "harness").map(str::to_string)
        };
        let depends_on: Vec<String> = task
            .get("depends_on")
            .and_then(Value::as_array)
            .map(|deps| deps.iter().filter_map(|d| d.as_str().and_then(mapped)).collect())
            .unwrap_or_default();
        let run = work.run(run_id).ok_or(Rejection::NotFound)?;
        let mut requirements = crate::plan::without_computer_use(
            task.get("requirements")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        );
        // DESKTOP-AGENTS-01: a task that drives a desktop app goes to an agent that can, on a machine that has one,
        // unless the owner chose the card's agent.
        let desktop = if truthy_at(card, "assignment_explicit") {
            None
        } else {
            crate::plan::desktop_choice(task, &machines, &allowed)
        };
        let agents = desktop.as_ref().map(crate::plan::desktop_agents_of);
        let mut harness = harness;
        if let (Some(choice), Some(agents)) = (&desktop, &agents) {
            requirements.insert("machines".to_string(), json!(choice.keys().collect::<Vec<_>>()));
            if !harness.as_ref().is_some_and(|h| agents.contains(h)) {
                harness = agents.first().cloned();
            }
        }
        let choice = agents.as_ref().unwrap_or(&allowed);
        // `RoleRouting`: an Auto card's implementation takes the lead's route instead of the planner's pick.
        let task_id = text(task, "id");
        let routed = work.seam(|c| {
            routing_policy::route_step(c, &run, "implement", harness.as_deref(), choice, &requirements, task_id)
        });
        let (harness, role_route) = match routed {
            Some(routed) => {
                work.push(routed.card_event);
                (Some(routed.harness), Some(routed.record))
            }
            None => (harness, None),
        };
        let mut job = queue(
            seams,
            work,
            &run,
            "implement",
            text(task, "prompt").unwrap_or_default(),
            StepOptions {
                title: text(task, "title").map(str::to_string),
                harness,
                role_route,
                depends_on,
                job_id: Some(job_id.clone()),
                requirements,
                ..StepOptions::default()
            },
        )?;
        if let Some(agents) = desktop {
            job.insert(crate::sched::fallback::STEP_DESKTOP_AGENTS.to_string(), json!(agents));
        }
        assign(work, &mut job, card, false);
    }
    state(
        work,
        run_id,
        Map::new(),
        "implementing",
        "Implementing the approved card plan",
        Some("implement"),
    )
}

/// v1 `_test` (`board.py:607-614`).
fn test(seams: &dyn Seams, work: &mut Work<'_, '_>, run_id: &str, card: &Doc) -> Result<(), Rejection> {
    let project = completion::project_of(work, card)?;
    if !truthy_at(&project, "test_commands") {
        return bad("Trusted test commands are not enrolled");
    }
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let cycle = run.get("cycle").and_then(Value::as_i64).unwrap_or(0);
    let implementations: Vec<String> = work
        .steps_of_run(run_id)
        .iter()
        .filter(|job| {
            text(job, "stage") == Some("implement")
                && job.get("cycle").and_then(Value::as_i64).unwrap_or(0) == cycle
                && text(job, "status") != Some("superseded")
        })
        .filter_map(|job| text(job, "id").map(str::to_string))
        .collect();
    let mut job = queue(
        seams,
        work,
        &run,
        "test",
        TEST_PROMPT,
        StepOptions {
            depends_on: implementations,
            ..StepOptions::default()
        },
    )?;
    assign(work, &mut job, card, false);
    state(
        work,
        run_id,
        Map::new(),
        "testing",
        "Running trusted tests for the card",
        Some("test"),
    )
}

fn harness_of(card: &Doc) -> String {
    card.get("assignee")
        .and_then(|a| a.get("harness"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// v1 `_review` (`board.py:616-640`): an independent review, or the approval of an earlier copy of the same change.
fn review(seams: &dyn Seams, work: &mut Work<'_, '_>, run_id: &str, card: &Doc) -> Result<(), Rejection> {
    let project = completion::project_of(work, card)?;
    let default = if harness_of(card) == "codex" { "claude" } else { "codex" };
    // v1 `project.get("review_harness", default)`: a value that is there is used as it is, and one that is not text
    // is in no list of allowed agents, so the card's own agent reviews.
    let wanted = match project.get("review_harness") {
        None => Some(default.to_string()),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => None,
    };
    let allowed = board_card::allowed_harnesses(&Value::Object(project));
    let harness = match wanted {
        Some(harness) if allowed.contains(&harness) => harness,
        _ => harness_of(card),
    };
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    // The lane review is rendered from the card's kit (`PromptKey::LaneReview`), so a kit variant reaches it and its
    // claim records the kit; the builtin kit renders v1's text byte for byte.
    let steps = work.steps_of_run(run_id);
    // IDEAS-01: the finish review sees the whole idea and writes its pull request's title and description.
    let finish = crate::idea_finish::finish_of_run(&work.view(), &Value::Object(run.clone()));
    let (prompt, kit_executor) = work.seam(|c| {
        let vars = completion::lane_review_vars(c, &run, &steps, &harness);
        let (rendered, marker) =
            crate::prompts::render_step_marked(c, &run, &harness, &crate::prompts::PromptVars::LaneReview(vars));
        let mut prompt = rendered.text;
        if let Some(idea) = &finish {
            let fragment = crate::idea_finish::kit_fragment(c);
            prompt.push_str("\n\n");
            prompt.push_str(&crate::idea_finish::review_context(c.view, idea, fragment.as_deref()));
        }
        (prompt, marker)
    });
    let tested = text(&run, "tested_job_id").unwrap_or_default().to_string();
    let typed = Run::from_v1(&Value::Object(run.clone())).map_err(|_| Rejection::NotFound)?;
    let approved = if finish.is_some() {
        None
    } else {
        seams.carried_review(&work.view(), work.ctx.config, &typed)
    };
    let opts = StepOptions {
        harness: Some(harness),
        depends_on: vec![tested],
        kit_executor,
        ..StepOptions::default()
    };
    if let Some(approved) = approved {
        // The destination moved without touching this change; another review would race the branch again.
        let approved = doc_of(approved.to_v1());
        let approved_id = text(&approved, "id").unwrap_or_default().to_string();
        let mut job = queue(seams, work, &run, "review", &prompt, opts)?;
        let summary = format!(
            "The destination moved without touching this change: it is line-for-line the change that review {approved_id} approved, so that approval carries over. Trusted tests passed on the updated code."
        );
        job.insert("status".to_string(), json!("succeeded"));
        job.insert("completed_at".to_string(), json!(now_text(work.now())));
        job.insert("carried_review_job_id".to_string(), json!(approved_id));
        job.insert(
            "result".to_string(),
            json!({"ok": true, "summary": py_dumps(&json!({"approved": true, "summary": summary})),
                "data": {"git": {"base_commit": run.get("base_commit").cloned().unwrap_or(Value::Null),
                    "head": run.get("tested_commit").cloned().unwrap_or(Value::Null)}}}),
        );
        work.put_step(&job);
        let job_id = text(&job, "id").unwrap_or_default().to_string();
        work.d.events.push(event(
            "review.carried",
            json!({"job_id": job_id, "approved_job_id": approved_id}),
            Some(run_id),
        ));
        let fresh = work.run(run_id).ok_or(Rejection::NotFound)?;
        advance(seams, work, &fresh, &job, true)?;
        return Ok(());
    }
    // `RoleRouting`: an Auto card's review that will run takes the reviewer's route (a carried approval runs nothing).
    let mut opts = opts;
    let routed = work
        .seam(|c| routing_policy::route_step(c, &run, "review", opts.harness.as_deref(), &allowed, &Map::new(), None));
    if let Some(routed) = routed {
        work.push(routed.card_event);
        opts.harness = Some(routed.harness);
        opts.role_route = Some(routed.record);
    }
    let mut job = queue(seams, work, &run, "review", &prompt, opts)?;
    if finish.is_some() {
        job.insert(
            crate::idea_finish::REVIEW_OUTPUT_KEY.to_string(),
            json!(crate::idea_finish::REVIEW_OUTPUT_PULL_REQUEST),
        );
    }
    assign(work, &mut job, card, true);
    state(
        work,
        run_id,
        Map::new(),
        "reviewing",
        "Independent review of the tested card snapshot",
        Some("review"),
    )
}

/// NEW-TARGET-BRANCH-01: the branch a merge of `card` creates its missing target from: only a plain merge (a target
/// named, neither a card of an idea nor an idea's finish) into a merge branch the owner named, while it does not exist
/// ([`crate::projects::new_branch_source`]). An idea publishes into a target that exists, so its cards and its finish
/// card wait for the branch as any other target.
fn creates_target_from(view: &dyn View, project: &Map<String, Value>, run: &Value, card: &Value) -> Option<String> {
    let target = card
        .get("target_branch")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())?;
    let idea = crate::idea_finish::of_card(view, card).is_some()
        || crate::idea_finish::belongs_to_finish(view, run, card)
        || crate::idea_finish::finish_of_run(view, run).is_some();
    if idea {
        return None;
    }
    crate::projects::new_branch_source(project, target)
}

/// v1 `_merge` (`board.py:642-655`).
fn merge(seams: &dyn Seams, work: &mut Work<'_, '_>, run_id: &str, card: &Doc) -> Result<(), Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    if let Some(reason) = completion::merge_reason(&work.view(), work.ctx.config, card, Some(&run))? {
        return Err(Rejection::BadRequest(reason));
    }
    let project = completion::project_of(work, card)?;
    // EMPTY-TARGET-PR-01: a card without a target branch is published to its own branch with a pull request into
    // the branch its source came from, and nothing is merged (`merge_reason` allowed it only for a merge card).
    let pr_only = !truthy_at(card, "target_branch");
    let target = if pr_only {
        crate::publication::authority::pull_request_base(&Value::Object(project.clone()), &Value::Object(run.clone()))
            .map(Value::String)
            .ok_or_else(|| Rejection::BadRequest("The repository's default branch is unknown".to_string()))?
    } else {
        card.get("target_branch").cloned().unwrap_or(Value::Null)
    };
    // IDEAS-01: a card of an idea lands in its idea branch without a pull request; the idea's finish run publishes
    // from the idea branch with one pull request into the idea's target.
    let run_value = Value::Object(run.clone());
    let card_value = Value::Object(card.clone());
    // A finish card publishes only into its own live idea, and a card of an idea only while its idea takes it (not
    // dropped, not once the idea is finishing): either stops here with the reason, never taking the per-card path.
    let refusal = if crate::idea_finish::belongs_to_finish(&work.view(), &run_value, &card_value) {
        crate::idea_finish::finish_of_run(&work.view(), &run_value)
            .is_none()
            .then(|| "The idea of this finish card is closed or merged, so nothing is published".to_string())
    } else {
        crate::idea_finish::landing_refusal(&work.view(), &card_value)
    };
    if let Some(reason) = refusal {
        let typed = Run::from_v1(&run_value).map_err(|_| Rejection::NotFound)?;
        let events = work.seam(|c| seams.finish_run(c, &typed, RunStatus::Blocked, &reason, None));
        work.extend(events);
        return Ok(());
    }
    let landing = crate::idea_finish::of_card(&work.view(), &card_value).filter(|_| !pr_only);
    let finish = crate::idea_finish::finish_of_run(&work.view(), &run_value).filter(|_| !pr_only);
    let mode = match (&landing, &finish) {
        (Some(_), _) => Some(crate::publication::state::IDEA_BRANCH),
        (None, Some(_)) => Some(crate::publication::state::IDEA_PULL_REQUEST),
        _ => None,
    };
    // PR-BRANCH-NAME-01: the readable branch the run publishes from, named once and kept for its retries.
    let branch = match (&landing, &finish) {
        (Some(_), _) => None,
        (None, Some(idea)) => Some(idea.branch().to_string()),
        _ => publication_branch(work, &run, card),
    };
    let review_job = text(&run, "review_job_id").unwrap_or_default().to_string();
    let mut job = queue(
        seams,
        work,
        &run,
        "merge",
        MERGE_PROMPT,
        StepOptions {
            depends_on: vec![review_job.clone()],
            ..StepOptions::default()
        },
    )?;
    job.insert("target_branch".to_string(), target.clone());
    if pr_only {
        job.insert(PUBLISH_MODE_KEY.to_string(), json!(PULL_REQUEST_ONLY));
    }
    if let Some(mode) = mode {
        job.insert(PUBLISH_MODE_KEY.to_string(), json!(mode));
    }
    // IDEAS-01: the idea branch head the controller recorded (`null` before the first card lands): the worker lands
    // only on a branch that is absent while it is `null`, or that descends from it, so a branch of another publication
    // that took the name is never merged into.
    if let Some(idea) = &landing {
        job.insert(
            crate::idea_finish::IDEA_HEAD_KEY.to_string(),
            idea.head().map_or(Value::Null, |h| json!(h)),
        );
    }
    if let Some(idea) = &finish {
        let verdict = work
            .view()
            .step(&review_job)
            .and_then(|s| s.to_v1().get("result").and_then(Value::as_object).cloned())
            .and_then(|result| seams.structured(&result).ok())
            .unwrap_or_default();
        job.insert(
            crate::idea_finish::PULL_REQUEST_KEY.to_string(),
            crate::idea_finish::pull_request_text(&verdict, card, idea),
        );
        job.insert(crate::idea_finish::AUTO_MERGE_KEY.to_string(), json!(idea.auto_merge()));
        // The finish push only fast-forwards the idea branch, so the step names no head it may replace.
        job.insert("ci_autofix".to_string(), json!(idea.ci_autofix()));
    }
    if let Some(branch) = &branch {
        job.insert(PUBLICATION_BRANCH_KEY.to_string(), json!(branch));
    }
    // NEW-TARGET-BRANCH-01: a plain merge into a merge branch the owner named, before it exists, creates it from the
    // default branch's head first; the worker does that only for a branch still missing, and never moves one.
    if let Some(from) = creates_target_from(&work.view(), &project, &run_value, &card_value) {
        job.insert(kordlet_types::link::CREATE_TARGET_FROM_KEY.to_string(), json!(from));
    }
    let mut requirements = job
        .get("requirements")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(worker) = project.get("merge_worker").filter(|v| truthy(v)) {
        requirements.insert("worker_id".to_string(), worker.clone());
    }
    job.insert("requirements".to_string(), Value::Object(requirements));
    work.put_step(&job);
    let mut set = Map::new();
    set.insert("target_branch".to_string(), target.clone());
    set.insert("requested_lane".to_string(), json!("done"));
    if pr_only {
        set.insert(PUBLISH_MODE_KEY.to_string(), json!(PULL_REQUEST_ONLY));
    } else if let Some(mode) = mode {
        set.insert(PUBLISH_MODE_KEY.to_string(), json!(mode));
    } else if run.contains_key(PUBLISH_MODE_KEY) {
        set.insert(PUBLISH_MODE_KEY.to_string(), Value::Null);
    }
    if let Some(branch) = &branch {
        set.insert(PUBLICATION_BRANCH_KEY.to_string(), json!(branch));
    }
    let label = target.as_str().unwrap_or_default();
    let summary = match (&branch, pr_only) {
        (Some(branch), true) => format!("Opening a pull request from {branch} into {label}; nothing will be merged"),
        (None, true) => format!("Opening a pull request into {label}; nothing will be merged"),
        _ if landing.is_some() => format!("Landing the verified card in the idea branch {label}"),
        (Some(branch), false) if finish.is_some() => {
            format!("Opening the idea's pull request from {branch} into {label}")
        }
        _ => format!("Merging the verified card into {label}"),
    };
    state(work, run_id, set, "merging", &summary, Some("review"))?;
    // `LandingTrain`: the card joins its target's train (the controller-side form); its merge step is claimed when
    // the train lets it into the target's critical section. Off, nothing is written and the merge is v1's.
    if work.ctx.flags.on(kordlet_types::Flag::LandingTrain) {
        let run = work.run(run_id).ok_or(Rejection::NotFound)?;
        let step_id = text(&job, "id").unwrap_or_default().to_string();
        let events = work.seam(|c| crate::command::landing::board_enqueue(c, &run, &step_id));
        work.extend(events);
    }
    Ok(())
}

/// EMPTY-TARGET-PR-01: a pull-request-only merge step finished. The card is Done when GitHub confirmed the open pull
/// request of exactly the run's branch at its verified head into its destination; nothing was merged, and the
/// completion evidence and the card say so. Without that proof the run blocks as a merge without proof does.
#[allow(clippy::too_many_arguments)]
fn pull_request_opened(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    run_id: &str,
    card_id: &str,
    job: &Doc,
    project: &Doc,
    run: &Doc,
    proof: Value,
) -> Result<(), Rejection> {
    let run_value = Value::Object(run.clone());
    let target = text(run, "target_branch").unwrap_or_default().to_string();
    let head = text(run, "verified_commit").unwrap_or_default().to_string();
    let source = crate::publication::state::source_branch(&run_value);
    let project_value = Value::Object(project.clone());
    if !crate::publication::authority::pull_request_proof_verified(&project_value, &proof, &target, &head, &source) {
        let typed = Run::from_v1(&run_value).map_err(|_| Rejection::NotFound)?;
        let events = work.seam(|c| {
            seams.finish_run(
                c,
                &typed,
                RunStatus::Blocked,
                "Pull request completion lacks exact branch, head and pull request evidence; inspect before retrying",
                Some(BlockCause::MergeProofMissing),
            )
        });
        work.extend(events);
        return Ok(());
    }
    let mut stored = work.raw(card_id)?;
    stored.insert("pull_request".to_string(), proof.clone());
    work.put_card(stored);
    let mut fresh = work.run(run_id).ok_or(Rejection::NotFound)?;
    let job_id = text(job, "id").unwrap_or_default().to_string();
    fresh.insert("merge_job_id".to_string(), json!(job_id));
    work.put_run(&fresh);
    let number = proof.get("pr_number").cloned().unwrap_or(Value::Null);
    let url = proof.get("pr_url").cloned().unwrap_or(Value::Null);
    let mut evidence = Map::new();
    evidence.insert("action".to_string(), json!("pull_request"));
    evidence.insert("head".to_string(), json!(head));
    evidence.insert("target_branch".to_string(), json!(target));
    evidence.insert("source_branch".to_string(), json!(source));
    evidence.insert("pr_number".to_string(), number.clone());
    evidence.insert("pr_url".to_string(), url);
    evidence.insert("merged".to_string(), json!(false));
    evidence.insert("merge_job_id".to_string(), json!(job_id));
    evidence.insert("completed_at".to_string(), json!(now_text(work.now())));
    let summary = format!(
        "Pull request #{} opened from {source} into {target}; nothing was merged",
        crate::publication::state::py_str(&number)
    );
    attempt(work, |w| completion::complete(seams, w, run_id, &summary, evidence))
}

/// What a lane state change writes besides the run: the card's lane and the reset of the autopilot throttle.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StateChange {
    pub events: Vec<NewEvent>,
    pub volatile: Vec<VolatileOp>,
}

/// v1 `BoardManager._state(run, status, summary, lane)` for the modules that call it (failure routing, operator
/// repair, recovery): `run` is the caller's run document with its own changes already made, as after v1's
/// `run.update(...)`, and it is written whole; the card then takes `lane` and the run's `requested_lane`.
pub fn run_state(
    view: &dyn View,
    now: TsUs,
    run: &Doc,
    status: &str,
    summary: &str,
    lane: Option<&str>,
) -> Result<StateChange, Rejection> {
    let id = text(run, "id").ok_or(Rejection::NotFound)?.to_string();
    let mut after = run.clone();
    after.insert("status".to_string(), json!(status));
    after.insert("summary".to_string(), json!(clip(summary, 12000)));
    after.insert("updated_at".to_string(), json!(now_text(now)));
    let before = view.run(&id).map(|r| doc_of(r.to_v1()));
    let mut change = StateChange::default();
    change
        .events
        .extend(json_put(crate::entities::run::KIND, &id, before.as_ref(), &after));
    let card_id = text(&after, "card_id").ok_or(Rejection::NotFound)?.to_string();
    let mut overlay = Overlay::new(view);
    overlay.apply_events(&change.events);
    let mut card = board_card::raw_in(&overlay, &card_id)?;
    if let Some(lane) = lane {
        card.insert("lane".to_string(), json!(lane));
    }
    card.insert(
        "requested_lane".to_string(),
        after.get("requested_lane").cloned().unwrap_or(Value::Null),
    );
    change.events.extend(board_card::card_put(&overlay, now, card));
    change.volatile.push(VolatileOp {
        kind: crate::entities::card::KIND,
        id: card_id,
        key: board_card::AUTO_CHECKED.to_string(),
        value: None,
    });
    Ok(change)
}

/// v1 `BoardManager._assign` (`board.py:575-582`) as a function of the requirements: a card pinned to a machine
/// pins its steps to it, except a review.
pub fn pin_requirements(card: &Doc, requirements: &Doc, review: bool) -> Doc {
    let mut pinned = requirements.clone();
    let worker = card
        .get("assignee")
        .and_then(|a| a.get("worker_id"))
        .filter(|v| truthy(v));
    if let (Some(worker), false) = (worker, review) {
        pinned.insert("worker_id".to_string(), worker.clone());
    }
    pinned
}

// --- move_card ----------------------------------------------------------------------------------------------------

/// v1 `BoardManager.move_card` (`board.py:657-744`).
pub fn move_card(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    move_card_with(&Live, ctx, card_id, body)
}

/// IDEAS-01: starts a card again from Plan whatever lane its run left it in (an idea's finish card that is brought up
/// to date again): its run, finished or not, is cancelled and archived and a new lane run is submitted.
pub(crate) fn restart_from_plan(seams: &dyn Seams, work: &mut Work<'_, '_>, card_id: &str) -> Result<(), Rejection> {
    let before = public_of(work, card_id)?;
    to_plan(seams, work, card_id, before)
}

fn public_of(work: &Work<'_, '_>, card_id: &str) -> Result<Doc, Rejection> {
    public_pure_on(&work.view(), work.ctx.config, work.ctx.now, work.raw(card_id)?)
}

fn cancel_run(seams: &dyn Seams, work: &mut Work<'_, '_>, run_id: &str) -> Result<(), Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let typed = Run::from_v1(&Value::Object(run)).map_err(|_| Rejection::NotFound)?;
    let decision = work.seam(|c| seams.cancel(c, &typed))?;
    work.absorb(decision);
    Ok(())
}

/// Archives the card's run id in `run_history`, as v1 does with `setdefault("run_history", []).append(run_id)`.
fn archive_run(card: &mut Doc) {
    let id = card.get("run_id").cloned().unwrap_or(Value::Null);
    match card.get_mut("run_history") {
        Some(Value::Array(history)) => history.push(id),
        _ => {
            card.insert("run_history".to_string(), json!([id]));
        }
    }
}

fn bump_revision(card: &mut Doc) {
    let revision = card.get("revision").and_then(Value::as_i64).unwrap_or(0);
    card.insert("revision".to_string(), json!(revision + 1));
}

pub(crate) fn move_card_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    card_id: &str,
    body: &Doc,
) -> Result<Decision, Rejection> {
    let lane = match body.get("lane") {
        Some(Value::String(s)) if LANES.contains(&s.as_str()) => s.clone(),
        _ => return bad("Unknown board lane"),
    };
    let mut before = public_pure_on(ctx.view, ctx.config, ctx.now, board_card::raw_in(ctx.view, card_id)?)?;
    if truthy_at(&before, "deleted_at") {
        return Err(Rejection::Conflict(
            "This task is in Trash. Restore it first.".to_string(),
        ));
    }
    if truthy_at(&before, "managed_externally") {
        return Err(Rejection::Conflict(board_card::EXTERNAL_REASON.to_string()));
    }
    // `WorkflowTemplates`: a templated card moves through its template's lanes on its receipts alone; the owner can
    // only start it again or put it back.
    if crate::workflow::engine::template_id(&before).is_some() && !matches!(lane.as_str(), "plan" | "backlog") {
        return Err(Rejection::Conflict(
            "A workflow card moves on its verified receipts; move it to Plan to start it again or to Backlog"
                .to_string(),
        ));
    }
    let status = text(&before, "status").unwrap_or_default();
    let in_flight = matches!(
        status,
        "planning" | "implementing" | "testing" | "reviewing" | "completed"
    );
    if (text(&before, "lane") == Some(lane.as_str()) && in_flight)
        || (lane == "done"
            && text(&before, "requested_lane") == Some("done")
            && matches!(status, "merging" | "deploying"))
    {
        return Ok(Decision::reply(Reply::V1(Value::Object(before))));
    }
    let allowed = before
        .get("available_transitions")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|l| l.as_str() == Some(lane.as_str())));
    if !allowed {
        let reason = before
            .get("transition_blocked")
            .and_then(|b| b.get(&lane))
            .and_then(Value::as_str)
            .unwrap_or("Card is not ready for that lane");
        return Err(Rejection::Conflict(reason.to_string()));
    }
    let mut work = Work::new(ctx);
    if text(&before, "lane") == Some(crate::dedupe::HELD_LANE) {
        // `PlanDedupe`: the owner starts a card held as a likely duplicate anyway; it gets back the autopilot it was
        // created with, and its record says the owner started it.
        let mut raw = work.raw(card_id)?;
        let mut record = raw.get(crate::dedupe::RECORD).cloned().unwrap_or_else(|| json!({}));
        let requested = record.get("autopilot_requested").cloned().unwrap_or(Value::Null);
        raw.insert("autopilot".to_string(), requested);
        if let Some(map) = record.as_object_mut() {
            map.insert("started_anyway_at".to_string(), json!(now_text(work.now())));
        }
        raw.insert(crate::dedupe::RECORD.to_string(), record);
        work.put_card(raw);
        before = public_of(&work, card_id)?;
    }
    match lane.as_str() {
        "plan" => to_plan(seams, &mut work, card_id, before)?,
        "backlog" => {
            if let Some(run_id) = text(&before, "run_id").filter(|id| !id.is_empty()).map(str::to_string) {
                cancel_run(seams, &mut work, &run_id)?;
            }
            let mut raw = work.raw(card_id)?;
            archive_run(&mut raw);
            raw.insert("run_id".to_string(), Value::Null);
            raw.insert("lane".to_string(), json!("backlog"));
            raw.insert("requested_lane".to_string(), Value::Null);
            bump_revision(&mut raw);
            work.put_card(raw);
        }
        _ => to_stage(seams, &mut work, card_id, &lane)?,
    }
    if matches!(work.d.reply, Reply::RejectedAfterCommit(_)) {
        return Ok(work.finish());
    }
    let shown = public_of(&work, card_id)?;
    work.d.reply = Reply::V1(Value::Object(shown));
    Ok(work.finish())
}

/// The move to Plan: the card's old run is cancelled and archived, and a new lane run is submitted for it.
///
/// v1 does this in several transactions, so a refusal at the end keeps what the earlier ones did: the decision then
/// carries the work done so far and answers the refusal after its commit.
fn to_plan(seams: &dyn Seams, work: &mut Work<'_, '_>, card_id: &str, before: Doc) -> Result<(), Rejection> {
    let mut card = before;
    if let Some(run_id) = text(&card, "run_id").filter(|id| !id.is_empty()).map(str::to_string) {
        cancel_run(seams, work, &run_id)?;
        let mut old = work.raw(card_id)?;
        archive_run(&mut old);
        old.insert("run_id".to_string(), Value::Null);
        bump_revision(&mut old);
        work.put_card(old);
        card = public_of(work, card_id)?;
    }
    if truthy_at(&card, "restore_paused") {
        let mut lifecycle = trash::lifecycle(&work.view(), card_id);
        lifecycle.insert("restore_paused".to_string(), json!(false));
        work.set_setting(&trash::lifecycle_key(card_id), Value::Object(lifecycle));
        let mut raw = work.raw(card_id)?;
        raw.remove("completion");
        raw.remove("merge");
        work.put_card(raw);
        card = public_of(work, card_id)?;
    }
    let title = text(&card, "title").unwrap_or_default().to_string();
    let description = text(&card, "description").unwrap_or_default().to_string();
    // AUTO-TITLE-01: a placeholder or a plan's title adds nothing the description does not say, as v1's title made
    // from the description's first line did not.
    let idea = if description.starts_with(&title) || board_card::renamed_by_plan(&card) {
        description
    } else {
        format!("{title}\n\n{description}")
    };
    let project = text(&card, "project").unwrap_or_default().to_string();
    let assignee = card.get("assignee").cloned().unwrap_or(Value::Null);
    let mut lane_context = json!({
        "card_id": card_id,
        "assignee": assignee,
        "autopilot": card.get("autopilot").cloned().unwrap_or(Value::Null),
        "ci_autofix": card.get("ci_autofix").cloned().unwrap_or(json!(true)),
        "target_branch": card.get("target_branch").cloned().unwrap_or(Value::Null),
        "completion_action": card.get("completion_action").cloned().unwrap_or(Value::Null),
        "terminal_permissions": card.get("terminal_permissions").cloned().unwrap_or(json!({})),
    });
    // COMPUTER-USE-REQUEST-01: the card's request in force goes to its run (a card without one has v1's lane context).
    if let (Some(request), Some(context)) = (
        crate::board::card::request_in_force(&card),
        lane_context.as_object_mut(),
    ) {
        context.insert(
            kordlet_types::link::COMPUTER_USE_REQUEST_KEY.to_string(),
            request.to_json(),
        );
    }
    // IDEAS-01: a card that starts from another branch than its target (an idea's finish card) says which.
    if let (Some(branch), Some(context)) = (
        card.get(crate::idea_finish::SOURCE_BRANCH_KEY).filter(|b| truthy(b)),
        lane_context.as_object_mut(),
    ) {
        context.insert(crate::idea_finish::SOURCE_BRANCH_KEY.to_string(), branch.clone());
    }
    // `WorkflowTemplates`: a templated card's run is on its template (a card without one has v1's lane context).
    if let (Some(id), Some(context)) = (
        crate::workflow::engine::template_id(&card),
        lane_context.as_object_mut(),
    ) {
        context.insert(crate::workflow::engine::TEMPLATE_FIELD.to_string(), json!(id));
    }
    let revision = card.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let body = doc_of(json!({
        "project": project,
        "idea": idea,
        "source": format!("kanban:{card_id}"),
        "brain_harness": assignee.get("harness").cloned().unwrap_or(Value::Null),
        "external_plan": card.get("external_plan").cloned().unwrap_or(Value::Null),
        "base_commit": card.get("base_commit").cloned().unwrap_or(Value::Null),
        "idempotency_key": format!("{card_id}:plan:{revision}"),
    }));
    let has_dependencies = truthy_at(&card, "depends_on_cards");
    let refusal = if has_dependencies {
        // The dependency checks of `_prepare_dependencies`, answered here before a run exists, so a refusal does not
        // leave a half-made run (v1's whole submit rolls back). They run on the run as the planner's `_job` leaves it,
        // with its source already frozen: in a project with source synchronization that is what the prerequisites'
        // sources are compared with.
        let target = card.get("target_branch").cloned().unwrap_or(Value::Null);
        let preflight = deps::planner_run(&work.view(), work.ctx.config, &project, target)
            .and_then(|prospective| work.seam(|c| deps::plan_with(seams, c, &card, &prospective, "planner")));
        preflight.err().map(Rejection::BadRequest)
    } else {
        None
    };
    let result = match refusal {
        Some(rejection) => Err(rejection),
        None => work.seam(|c| seams.submit(c, body, lane_context)),
    };
    match result {
        Ok(decision) => work.absorb(decision),
        Err(rejection) => {
            if has_dependencies && matches!(rejection, Rejection::BadRequest(_) | Rejection::Conflict(_)) {
                let message = match &rejection {
                    Rejection::BadRequest(m) | Rejection::Conflict(m) => m.clone(),
                    _ => String::new(),
                };
                let mut raw = work.raw(card_id)?;
                raw.insert("dependency_preflight_error".to_string(), json!(clip(&message, 400)));
                work.put_card(raw);
            }
            work.d.reply = Reply::RejectedAfterCommit(rejection);
            return Ok(());
        }
    }
    let raw = work.raw(card_id)?;
    if let Some(run_id) = text(&raw, "run_id").filter(|id| !id.is_empty()).map(str::to_string) {
        // submit linked the run atomically and may already have advanced an external plan.
        for step in work.steps_of_run(&run_id) {
            if text(&step, "status") == Some("queued") {
                let mut step = step;
                assign(work, &mut step, &raw, false);
            }
        }
    }
    Ok(())
}

/// The move to Implement, Test, Review or Done on the card's current run.
fn to_stage(seams: &dyn Seams, work: &mut Work<'_, '_>, card_id: &str, lane: &str) -> Result<(), Rejection> {
    let raw = work.raw(card_id)?;
    let run_id = text(&raw, "run_id")
        .filter(|id| !id.is_empty())
        .ok_or(Rejection::NotFound)?
        .to_string();
    let mut run = work.run(&run_id).ok_or(Rejection::NotFound)?;
    run.insert("requested_lane".to_string(), json!(lane));
    if lane == "implement" && text(&run, "status") == Some("failed") {
        let cycle = run.get("cycle").and_then(Value::as_i64).unwrap_or(0);
        run.insert("cycle".to_string(), json!(cycle + 1));
    }
    work.put_run(&run);
    match lane {
        "implement" => implement(seams, work, &run_id, &raw),
        "test" => test(seams, work, &run_id, &raw),
        "review" => review(seams, work, &run_id, &raw),
        _ => {
            if raw.get("completion_action").and_then(Value::as_str).unwrap_or("merge") == "verify" {
                return completion::verify(seams, work, &run_id, &raw);
            }
            let project = text(&raw, "project").unwrap_or_default().to_string();
            let branches = board_card::branches(&work.view(), work.ctx.config, &project, work.now())?;
            let target = raw
                .get("target_branch")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            // EMPTY-TARGET-PR-01: a card without a target opens its pull request into the branch its source came from,
            // which must exist as a target would; when that branch is unknown, `merge_reason` says so below.
            // IDEAS-01: a live idea branch need not exist on GitHub yet: the first card's publication creates it.
            // NEW-TARGET-BRANCH-01: nor a merge branch the owner named before it existed, for a plain merge, which
            // creates it; an idea's card or finish card into it waits until it exists, and says so.
            let policy = completion::project_of(work, &raw)?;
            let checked = if target.is_empty() {
                crate::publication::authority::pull_request_base(
                    &Value::Object(policy.clone()),
                    &Value::Object(run.clone()),
                )
            } else {
                let created_by_merge = crate::ideas::is_idea_branch(&policy, &target)
                    || creates_target_from(
                        &work.view(),
                        &policy,
                        &Value::Object(run.clone()),
                        &Value::Object(raw.clone()),
                    )
                    .is_some();
                (!created_by_merge).then_some(target)
            };
            if let Some(target) = checked {
                let verified = branches.get("available") == Some(&json!(true))
                    && branches.get("branches").and_then(Value::as_array).is_some_and(|list| {
                        list.iter()
                            .any(|b| b.get("name").and_then(Value::as_str) == Some(target.as_str()))
                    });
                if !verified && crate::projects::new_branch_source(&policy, &target).is_some() {
                    return bad(&format!(
                        "{target} does not exist yet; a plain card's merge creates it, and an idea publishes into it once it exists"
                    ));
                }
                if !verified {
                    return bad("Requested target branch could not be verified through GitHub");
                }
            }
            let run = work.run(&run_id);
            if let Some(reason) = completion::completion_reason(&work.view(), work.ctx.config, &raw, run.as_ref())? {
                return Err(Rejection::BadRequest(reason));
            }
            merge(seams, work, &run_id, &raw)
        }
    }
}

// --- advance_lane -------------------------------------------------------------------------------------------------

/// v1 `advance_lane` (`board.py:809-867`): `None` when the run is not a lane run or the stage is an answer, so the
/// standard pipeline goes on (v1 returns `False`).
///
/// v1 raises out of the completion when something it does is refused (the trusted tests were un-enrolled in
/// between, the planner chose an agent the project does not allow, the reviewer's answer cannot be read), which
/// rolls the whole completion back and leaves the step running. This seam returns events and cannot refuse, so it
/// differs from v1 in one way: a refusal keeps what was decided before it and leaves the refused work out. The step
/// still finishes, the card stays where the finished step put it, and autopilot's tick tries the next lane again and
/// says why when it cannot. [`try_advance_lane`] is the form that refuses as v1 does, for a caller that can roll
/// the completion back (P1-03's `try_advance`; P1-12 wires it).
pub fn advance_lane(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Vec<NewEvent>> {
    advance_lane_with(&Live, ctx, run, step)
}

/// [`advance_lane`], with the refusal v1 raises: nothing is decided, and the completion that called it is refused.
pub fn try_advance_lane(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Result<Option<Vec<NewEvent>>, Rejection> {
    try_advance_lane_with(&Live, ctx, run, step)
}

pub(crate) fn advance_lane_with(seams: &dyn Seams, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Vec<NewEvent>> {
    // The lenient form never refuses; the fallback only keeps the type honest.
    lane_advance(seams, ctx, run, step, false).unwrap_or_else(|_| Some(Vec::new()))
}

pub(crate) fn try_advance_lane_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
) -> Result<Option<Vec<NewEvent>>, Rejection> {
    lane_advance(seams, ctx, run, step, true)
}

fn lane_advance(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    strict: bool,
) -> Result<Option<Vec<NewEvent>>, Rejection> {
    let run = doc_of(run.to_v1());
    let job = doc_of(step.to_v1());
    if text(&run, "execution_mode") != Some("lane") {
        return Ok(None);
    }
    // v1 looks at the card first: on a deleted or paused card even an answer is "handled" by doing nothing, and a
    // card that cannot be read stops the completion.
    match text(&run, "card_id").map(|id| board_card::raw_in(ctx.view, id)) {
        Some(Ok(card)) if !truthy_at(&card, "deleted_at") && !truthy_at(&card, "restore_paused") => {}
        Some(Err(refusal)) if strict => return Err(refusal),
        None if strict => return Err(Rejection::NotFound),
        _ => return Ok(Some(Vec::new())),
    }
    if text(&job, "stage") == Some("answer") {
        return Ok(None);
    }
    let mut work = Work::new(ctx);
    // A refused stage leaves its own work out (`attempt` restores the decision), and what was decided before stays.
    let advanced = advance(seams, &mut work, &run, &job, strict);
    if strict {
        advanced?;
    }
    Ok(Some(work.finish().events))
}

/// The body of `advance_lane` for a lane run that was not deleted.
fn advance(seams: &dyn Seams, work: &mut Work<'_, '_>, run: &Doc, job: &Doc, strict: bool) -> Result<(), Rejection> {
    let run_id = text(run, "id").unwrap_or_default().to_string();
    let card_id = text(run, "card_id").ok_or(Rejection::NotFound)?.to_string();
    let card = work.raw(&card_id)?;
    if truthy_at(&card, "deleted_at") || truthy_at(&card, "restore_paused") {
        return Ok(());
    }
    let stage = text(job, "stage").unwrap_or_default().to_string();
    let result = job
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let project = completion::project_of(work, &card)?;
    let autopilot = truthy_at(run, "autopilot");
    let requested = text(run, "requested_lane").unwrap_or_default().to_string();
    let card_action = card
        .get("completion_action")
        .and_then(Value::as_str)
        .unwrap_or("merge")
        .to_string();
    let git = |key: &str| {
        result
            .get("data")
            .and_then(|d| board_card::path(d, &["git", key]))
            .cloned()
    };
    match stage.as_str() {
        "plan" => {
            let structured = seams.structured(&result)?;
            // PLAN-MACHINES-01: as `pipeline::try_advance`, the machines the plan names become the machines' own names.
            let project_id = text(run, "project").unwrap_or_default().to_string();
            let machines = work.seam(|c| crate::nodes::project_machines(c.view, c.config, &project_id));
            let structured = crate::plan::resolve_machines(&structured, &machines).unwrap_or(structured);
            // AUTO-TITLE-01: the name the plan gives the card's work (a folded plan keeps only its tasks).
            let named = board_card::plan_title(structured.get("title"));
            let plan = seams.single_step(structured, &Value::Object(project));
            let summary = match plan.get("summary") {
                None => "Plan ready".to_string(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            let mut set = Map::new();
            set.insert("plan".to_string(), Value::Object(plan));
            set.insert(
                "base_commit".to_string(),
                git("base_commit").ok_or(Rejection::NotFound)?,
            );
            state(work, &run_id, set, "planned", &summary, Some("plan"))?;
            if autopilot {
                attempt(work, |w| implement(seams, w, &run_id, &card))?;
            }
            // After the steps were queued, so nothing written from the card as it was read above undoes the name.
            if let Some(title) = named {
                board_card::retitle_from_plan(work, &card_id, &run_id, &title)?;
            }
        }
        "implement" => {
            let cycle = run.get("cycle").and_then(Value::as_i64).unwrap_or(0);
            let mut jobs = work.steps_of_run(&run_id);
            // The finished step counts as finished even when the view still shows its attempt.
            if let Some(own) = jobs.iter_mut().find(|j| text(j, "id") == text(job, "id")) {
                *own = job.clone();
            }
            // A replan's superseded implementations (`recovery::wrapper`) are not the cycle's any more.
            let done = jobs
                .iter()
                .filter(|j| {
                    text(j, "stage") == Some("implement")
                        && j.get("cycle").and_then(Value::as_i64).unwrap_or(0) == cycle
                        && text(j, "status") != Some("superseded")
                })
                .all(|j| text(j, "status") == Some("succeeded"));
            if done {
                state(
                    work,
                    &run_id,
                    Map::new(),
                    "implemented",
                    "Implementation ready for trusted tests",
                    Some("implement"),
                )?;
                if (autopilot || matches!(requested.as_str(), "test" | "review"))
                    && truthy_at(&project, "test_commands")
                {
                    attempt(work, |w| test(seams, w, &run_id, &card))?;
                }
            }
        }
        "test" => {
            let mut set = Map::new();
            set.insert("tested_commit".to_string(), git("head").ok_or(Rejection::NotFound)?);
            set.insert(
                "tested_job_id".to_string(),
                job.get("id").cloned().unwrap_or(Value::Null),
            );
            state(
                work,
                &run_id,
                set,
                "tested",
                "Trusted tests passed; independent review is next",
                Some("test"),
            )?;
            if autopilot || requested == "review" {
                attempt(work, |w| review(seams, w, &run_id, &card))?;
            }
        }
        "review" => {
            let tested = work
                .run(&run_id)
                .and_then(|r| r.get("tested_commit").cloned())
                .unwrap_or(Value::Null);
            let mut set = Map::new();
            set.insert("verified_commit".to_string(), tested);
            set.insert(
                "review_job_id".to_string(),
                job.get("id").cloned().unwrap_or(Value::Null),
            );
            // v1 reads the summary with `structured(...)`, which raises when the answer is not a JSON object. The
            // completion has read the verdict already, so this fails only for a result no worker reported.
            let said = match seams.structured(&result) {
                Ok(read) => read
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_default(),
                Err(refusal) if strict => return Err(refusal),
                Err(_) => String::new(),
            };
            state(
                work,
                &run_id,
                set,
                "verified",
                &format!("Tests and independent review passed. {said}"),
                Some("review"),
            )?;
            if autopilot && card_action == "verify" {
                let fresh = work.raw(&card_id)?;
                attempt(work, |w| completion::verify(seams, w, &run_id, &fresh))?;
            }
        }
        "merge" => {
            let proof = result
                .get("data")
                .and_then(|d| d.get("merge"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let verified = work.run(&run_id).and_then(|r| r.get("verified_commit").cloned());
            let current = work.run(&run_id).ok_or(Rejection::NotFound)?;
            let current_value = Value::Object(current.clone());
            if crate::publication::state::pull_request_only(&current_value) {
                return pull_request_opened(seams, work, &run_id, &card_id, job, &project, &current, proof);
            }
            // IDEAS-01: the finish run's pull request (its idea live or not: a finish card never takes the per-card
            // path), and a card landing in its idea branch.
            if crate::publication::state::idea_pull_request(&current_value)
                || crate::idea_finish::belongs_to_finish(&work.view(), &current_value, &Value::Object(card.clone()))
            {
                return crate::idea_finish::finish_result(seams, work, &run_id, &card_id, job, &project, proof);
            }
            let landing = crate::idea_finish::of_run(&work.view(), &current_value)
                .filter(|_| crate::publication::state::idea_branch(&current_value));
            let landed_proof = proof.clone();
            let landed_ok = landing.as_ref().is_none_or(|idea| {
                verified
                    .as_ref()
                    .and_then(Value::as_str)
                    .is_some_and(|head| crate::idea_finish::idea_branch_proof_ok(idea, &proof, head))
            });
            let exact = proof.get("merged") == Some(&json!(true))
                && same(proof.get("target_branch"), card.get("target_branch"))
                && same(proof.get("head"), verified.as_ref())
                && landed_ok;
            if !exact {
                let fresh = work.run(&run_id).ok_or(Rejection::NotFound)?;
                let typed = Run::from_v1(&Value::Object(fresh)).map_err(|_| Rejection::NotFound)?;
                let events = work.seam(|c| {
                    seams.finish_run(
                        c,
                        &typed,
                        RunStatus::Blocked,
                        "Merge completion lacks exact target/head evidence; inspect before retrying",
                        Some(BlockCause::MergeProofMissing),
                    )
                });
                work.extend(events);
                return Ok(());
            }
            let mut stored = work.raw(&card_id)?;
            stored.insert("merge".to_string(), proof);
            work.put_card(stored);
            let mut fresh = work.run(&run_id).ok_or(Rejection::NotFound)?;
            fresh.insert(
                "merge_job_id".to_string(),
                job.get("id").cloned().unwrap_or(Value::Null),
            );
            work.put_run(&fresh);
            let job_id = text(job, "id").unwrap_or_default().to_string();
            let card = work.raw(&card_id)?;
            if card_action == "deploy" {
                attempt(work, |w| completion::deploy(seams, w, &run_id, &card, &job_id))?;
            } else {
                let target = card.get("target_branch").cloned().unwrap_or(Value::Null);
                let mut evidence = Map::new();
                evidence.insert("action".to_string(), json!("merge"));
                evidence.insert(
                    "head".to_string(),
                    fresh.get("verified_commit").cloned().unwrap_or(Value::Null),
                );
                evidence.insert("target_branch".to_string(), target.clone());
                evidence.insert("merge_job_id".to_string(), json!(job_id));
                evidence.insert("completed_at".to_string(), json!(now_text(work.now())));
                let summary = format!("Verified source merged into {}", target.as_str().unwrap_or_default());
                attempt(work, |w| completion::complete(seams, w, &run_id, &summary, evidence))?;
                if let Some(idea) = landing {
                    attempt(work, |w| {
                        crate::idea_finish::landed(seams, w, &idea, &run_id, &landed_proof)
                    })?;
                }
            }
        }
        "deploy" => {
            let health = result
                .get("data")
                .and_then(|d| d.get("health"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let fresh = work.run(&run_id).ok_or(Rejection::NotFound)?;
            let healthy = card_action == "deploy"
                && truthy_at(&card, "merge")
                && health.get("ok") == Some(&json!(true))
                && same(health.get("url"), project.get("health_url"))
                && same(health.get("revision"), fresh.get("verified_commit"));
            if !healthy {
                let typed = Run::from_v1(&Value::Object(fresh)).map_err(|_| Rejection::NotFound)?;
                let events = work.seam(|c| {
                    seams.finish_run(
                        c,
                        &typed,
                        RunStatus::Blocked,
                        "Deployment completion lacks exact source and healthy-revision evidence",
                        Some(BlockCause::DeployProofMissing),
                    )
                });
                work.extend(events);
                return Ok(());
            }
            let mut evidence = Map::new();
            evidence.insert("action".to_string(), json!("deploy"));
            evidence.insert(
                "head".to_string(),
                fresh.get("verified_commit").cloned().unwrap_or(Value::Null),
            );
            evidence.insert(
                "target_branch".to_string(),
                card.get("target_branch").cloned().unwrap_or(Value::Null),
            );
            evidence.insert(
                "merge_job_id".to_string(),
                fresh.get("merge_job_id").cloned().unwrap_or(Value::Null),
            );
            evidence.insert(
                "deploy_job_id".to_string(),
                job.get("id").cloned().unwrap_or(Value::Null),
            );
            evidence.insert("health".to_string(), health);
            evidence.insert("completed_at".to_string(), json!(now_text(work.now())));
            attempt(work, |w| {
                completion::complete(
                    seams,
                    w,
                    &run_id,
                    "Exact source was tested, reviewed, merged and deployed. Revision-bound health check passed.",
                    evidence,
                )
            })?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::board::completion::fixtures::{BASE, World};

    fn id_of(card: &Doc) -> String {
        text(card, "id").unwrap_or_default().to_string()
    }

    fn is(card: &Doc, key: &str, want: Value) {
        assert_eq!(card.get(key), Some(&want), "{key} of {card:?}");
    }

    fn transitions(card: &Doc) -> Vec<String> {
        card["available_transitions"]
            .as_array()
            .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    }

    fn run_of(w: &World, card: &str) -> String {
        text(&w.card(card), "run_id").unwrap_or_default().to_string()
    }

    #[test]
    fn one_prompt_defaults_to_autopilot_and_an_immediate_plan() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Add CSV export\nKeep filtering intact"}))
            .unwrap();
        is(&card, "autopilot", json!(true));
        is(&card, "title", json!("Add CSV export"));
        is(&card, "lane", json!("plan"));
        is(&card, "status", json!("planning"));
        assert!(text(&card, "run_id").is_some());
        w.plan("claude");
        // Autopilot goes on to implementation without a second move.
        let job = w.claim().expect("an implement step");
        assert_eq!(text(&job, "stage"), Some("implement"));
        assert_eq!(text(&job, "harness"), Some("claude"));
    }

    #[test]
    fn a_manual_card_stops_until_the_owner_moves_it() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Add CSV export", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        w.plan("claude");
        is(&w.card(&id), "status", json!("planned"));
        assert!(w.claim().is_none(), "nothing starts on its own");
        // The refusal names where the card can go instead of v1's "Card is not ready for that lane".
        assert_eq!(
            w.mv(&id, "review"),
            Err(Rejection::Conflict(
                "From here this task can move only to To do, Plan or Implement".to_string()
            ))
        );
        w.mv(&id, "implement").unwrap();
        let job = w.claim().expect("implement");
        assert_eq!(text(&job, "harness"), Some("claude"));
        w.finish(&job, true, "Finished", json!({}));
        is(&w.card(&id), "status", json!("implemented"));
        assert!(w.claim().is_none());
    }

    #[test]
    fn a_repeated_move_does_not_duplicate_the_active_stage() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Idempotent stage intent", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let again = w.mv(&id_of(&card), "plan").unwrap();
        assert_eq!(again["run_id"], card["run_id"]);
        let run = text(&card, "run_id").unwrap();
        assert_eq!(w.steps(run).len(), 1);
        assert_eq!(w.fake.called("submit"), 1);
    }

    #[test]
    fn a_mode_change_during_planning_applies_from_the_next_stage() {
        let mut w = World::new();
        let card = w.create(json!({"description": "Toggle during planning"})).unwrap();
        let id = id_of(&card);
        let job = w.claim().unwrap();
        w.update(&id, json!({"autopilot": false})).unwrap();
        w.finish(&job, true, &World::plan_json("codex"), json!({}));
        is(&w.card(&id), "status", json!("planned"));
        assert!(w.claim().is_none());
    }

    #[test]
    fn a_failed_manual_stage_does_not_start_the_next_one() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Manual test fixture", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let tests = w.claim().unwrap();
        w.finish(&tests, false, "Tests fail", json!({}));
        let run = run_of(&w, &id);
        w.patch(crate::entities::run::KIND, &run, json!({"status": "failed"}));
        let state = w.card(&id);
        is(&state, "lane", json!("test"));
        is(&state, "status", json!("failed"));
        assert_eq!(transitions(&state), ["backlog", "plan", "test"]);
        assert!(w.claim().is_none());
    }

    #[test]
    fn an_autopilot_card_goes_from_plan_to_done_when_it_only_verifies() {
        let mut w = World::with_policy(
            json!({"authorization": "Fixture only", "allowed_harnesses": ["codex", "claude"],
            "test_commands": [["t"]], "completion_action": "verify"}),
        );
        let card = w.create(json!({"description": "Verify only"})).unwrap();
        let id = id_of(&card);
        w.plan("claude");
        for stage in ["implement", "test", "review"] {
            let job = w.claim().unwrap_or_else(|| panic!("a {stage} step"));
            assert_eq!(text(&job, "stage"), Some(stage));
            let summary = if stage == "review" {
                "{\"approved\":true,\"summary\":\"ok\"}"
            } else {
                "Finished"
            };
            w.finish(&job, true, summary, json!({}));
        }
        let done = w.card(&id);
        is(&done, "lane", json!("done"));
        is(&done, "status", json!("completed"));
        assert_eq!(done["completion"]["action"], "verify");
        assert_eq!(done["completion"]["head"], BASE);
        assert_eq!(w.fake.called("after_completion"), 1);
        // A request for Done on a finished card changes nothing.
        let again = w.mv(&id, "done").unwrap();
        assert_eq!(again["id"], done["id"]);
    }

    #[test]
    fn a_stage_is_pinned_to_the_cards_machine() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Small task", "assignee": {"harness": "claude", "worker_id": "worker"}}))
            .unwrap();
        let run = text(&card, "run_id").unwrap().to_string();
        let planner = w.steps(&run).remove(0);
        assert_eq!(planner["harness"], "claude");
        assert_eq!(planner["requirements"]["worker_id"], "worker");
        assert!(planner["worker_id"].is_null());
        w.plan("codex");
        let implement = w.steps(&run).into_iter().find(|s| s["stage"] == "implement").unwrap();
        // The assignment is explicit, so the card's agent replaces the plan's choice.
        assert_eq!(implement["harness"], "claude");
        assert_eq!(implement["requirements"]["worker_id"], "worker");
    }

    // PLAN-MACHINES-01: a card's plan that names an OS word records and queues the machines of that system, as the
    // pipeline's plan does.
    #[test]
    fn a_cards_plan_names_the_machines_by_their_own_names() {
        let mut w = World::new();
        let windows = json!({"id": "win-worker", "machine": "win-box", "harnesses": ["codex"], "projects": ["demo"],
            "capacity": 1, "capabilities": ["os:windows"]});
        w.view.put(&crate::entities::worker::Worker::from_v1(&windows).unwrap());
        let card = w.create(json!({"description": "Check it on Windows"})).unwrap();
        let run = text(&card, "run_id").unwrap().to_string();
        let job = w.claim().expect("a planner step");
        let plan = json!({"summary": "Plan ready", "tasks": [{"id": "check", "title": "Check", "harness": "codex",
            "prompt": "Check it on Windows", "depends_on": [], "requirements": {"machines": ["win"]}}]});
        w.finish(&job, true, &plan.to_string(), json!({}));
        let stored = w.view.run(&run).unwrap().to_v1();
        assert_eq!(
            stored["plan"]["tasks"][0]["requirements"]["machines"],
            json!(["win-box"])
        );
        let implement = w.steps(&run).into_iter().find(|s| s["stage"] == "implement").unwrap();
        assert_eq!(implement["requirements"]["machines"], json!(["win-box"]));
    }

    /// AUTO-TITLE-01: the queued planner step of the card's run finishes with `plan`; answers the events of its
    /// advance.
    fn finish_plan(w: &mut World, card_id: &str, plan: Value) -> Vec<NewEvent> {
        let run_id = text(&w.card(card_id), "run_id").unwrap_or_default().to_string();
        let job = w
            .steps(&run_id)
            .into_iter()
            .find(|s| text(s, "stage") == Some("plan") && text(s, "status") == Some("queued"))
            .expect("a planner step");
        let id = text(&job, "id").unwrap_or_default().to_string();
        let completed = now_text(w.now);
        w.patch(
            crate::entities::step::KIND,
            &id,
            json!({"status": "succeeded", "completed_at": completed, "result": {"ok": true,
                "summary": plan.to_string(), "data": {"git": {"base_commit": BASE, "head": BASE}}}}),
        );
        let step = w.view.step(&id).expect("step");
        let run = w.view.run(text(&job, "run_id").unwrap_or_default()).expect("run");
        let events = {
            let mut ctx = Ctx {
                view: &w.view,
                now: w.now,
                config: &w.config,
                flags: &w.flags,
                prompts: &crate::board::completion::fixtures::NoKit,
                entropy: &mut w.entropy,
            };
            advance_lane_with(&w.fake, &mut ctx, &run, &step).unwrap_or_default()
        };
        w.view.apply_events(&events);
        events
    }

    fn titled(title: Option<&str>) -> Value {
        let mut plan = json!({"summary": "Plan ready", "tasks": [{"id": "feature", "title": "Feature",
            "prompt": "Implement the requested feature", "harness": "codex", "depends_on": []}]});
        if let Some(title) = title {
            plan["title"] = json!(title);
        }
        plan
    }

    fn retitles(events: &[NewEvent]) -> Vec<Value> {
        events
            .iter()
            .filter_map(|e| match &e.event {
                kordlet_types::Event::V1(v1) if v1.kind() == "card.retitled" => {
                    Some(json!({"run_id": v1.run_id(), "data": v1.data()}))
                }
                _ => None,
            })
            .collect()
    }

    // AUTO-TITLE-01: a card made without a title is named by its accepted plan: it takes the plan's title (plain, at
    // most 60 characters) and the source `plan`, and the run's timeline says so; its run was asked for the description
    // alone, the placeholder adding nothing.
    #[test]
    fn a_cards_plan_names_a_card_made_without_a_title() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Add a CSV export to the reports page. Users ask for it weekly."}))
            .unwrap();
        let id = id_of(&card);
        let run = text(&card, "run_id").unwrap().to_string();
        assert_eq!(
            text(&w.run_doc(&run), "idea"),
            Some("Add a CSV export to the reports page. Users ask for it weekly.")
        );
        let events = finish_plan(&mut w, &id, titled(Some("CSV export for reports.")));
        let named = w.card(&id);
        assert_eq!(
            (&named["title"], &named["title_source"]),
            (&json!("CSV export for reports"), &json!("plan"))
        );
        assert_eq!(
            retitles(&events),
            [
                json!({"run_id": run, "data": {"card_id": id, "from": "Add a CSV export to the reports page",
                "to": "CSV export for reports", "source": "plan"}})
            ]
        );
        // The implementation was queued as before.
        assert!(w.steps(&run).iter().any(|s| s["stage"] == "implement"));
    }

    // AUTO-TITLE-01: an owner's title, or a card's from before titles had a source, is never renamed; a plan without a
    // title changes nothing; a later plan renames a title an earlier plan gave.
    #[test]
    fn a_plan_renames_only_a_placeholder_or_an_earlier_plans_title() {
        let mut w = World::new();
        let card = w
            .create(json!({"title": "Exports", "description": "Add a CSV export"}))
            .unwrap();
        let events = finish_plan(&mut w, &id_of(&card), titled(Some("CSV export")));
        assert_eq!(w.card(&id_of(&card))["title"], "Exports");
        assert!(retitles(&events).is_empty());
        let card = w.create(json!({"description": "Add a JSON export"})).unwrap();
        let id = id_of(&card);
        w.patch(crate::entities::card::KIND, &id, json!({"title_source": null}));
        let events = finish_plan(&mut w, &id, titled(Some("JSON export")));
        assert_eq!(
            w.card(&id)["title"],
            "Add a JSON export",
            "a card without a source is the owner's"
        );
        assert!(retitles(&events).is_empty());
        let card = w.create(json!({"description": "Add an XML export"})).unwrap();
        let id = id_of(&card);
        for (plan, title, source) in [
            (titled(None), "Add an XML export", "derived"),
            (titled(Some("  ")), "Add an XML export", "derived"),
            (titled(Some("XML export")), "XML export", "plan"),
        ] {
            let run = text(&w.card(&id), "run_id").unwrap().to_string();
            finish_plan(&mut w, &id, plan);
            let named = w.card(&id);
            assert_eq!(
                (&named["title"], &named["title_source"]),
                (&json!(title), &json!(source))
            );
            // Back to Backlog and planned again, as a replan of the card would be.
            let revision = w.card(&id)["revision"].as_i64().unwrap_or(0);
            w.patch(crate::entities::run::KIND, &run, json!({"status": "cancelled"}));
            w.patch(
                crate::entities::card::KIND,
                &id,
                json!({"run_id": null, "lane": "backlog", "revision": revision + 1}),
            );
            w.mv(&id, "plan").unwrap();
        }
        let events = finish_plan(&mut w, &id, titled(Some("XML and YAML export")));
        assert_eq!(w.card(&id)["title"], "XML and YAML export");
        assert_eq!(retitles(&events)[0]["data"]["from"], "XML export");
    }

    #[test]
    fn done_waits_for_a_merge_the_worker_proves_for_the_exact_target() {
        let mut w = World::new();
        let card = w.verified();
        let id = id_of(&card);
        assert!(transitions(&card).contains(&"done".to_string()));
        // Without a fresh observed branch list the target cannot be verified.
        assert_eq!(
            w.mv(&id, "done"),
            Err(Rejection::BadRequest(
                "Requested target branch could not be verified through GitHub".to_string()
            ))
        );
        w.observe_branches(&["main"]);
        let merging = w.mv(&id, "done").unwrap();
        is(&merging, "lane", json!("review"));
        is(&merging, "status", json!("merging"));
        let job = w.claim().unwrap();
        assert_eq!(job["target_branch"], "main");
        // Another head does not complete the card.
        w.finish(
            &job,
            true,
            "Finished",
            json!({"merge": {"merged": true, "target_branch": "main", "head": "b".repeat(40)}}),
        );
        assert_eq!(w.fake.called("finish:blocked:Some(MergeProofMissing)"), 1);
        assert_ne!(w.card(&id)["lane"], "done");
    }

    // NEW-TARGET-BRANCH-01: a card into a release branch the owner named before it existed starts from the default
    // branch, reaches Done without GitHub listing the branch, and its merge step creates the branch from the default
    // branch; once the branch exists, a card into it starts from it and its merge creates nothing.
    #[test]
    fn a_card_into_a_new_branch_starts_from_the_default_branch_and_its_merge_creates_it() {
        let mut w = World::new();
        w.set_policy("default_branch", json!("main"));
        w.set_policy("merge_branches", json!(["main", "releases/v1.8.0"]));
        w.set_policy(
            "source_sync",
            json!({"remote": "origin", "branches": ["main", "releases/v1.8.0"], "default_branch": "main"}),
        );
        w.set_policy(
            "new_branches",
            json!({"releases/v1.8.0": {"from": "main", "created": null}}),
        );
        let to_done = |w: &mut World| {
            let card = w
                .create(
                    json!({"description": "Add CSV export", "autopilot": false, "lane": "plan",
                    "target_branch": "releases/v1.8.0", "publish_mode": "per_card"}),
                )
                .expect("card");
            let id = id_of(&card);
            w.plan("claude");
            w.mv(&id, "implement").expect("implement");
            let job = w.claim().expect("implement step");
            w.finish(&job, true, "Finished", json!({}));
            w.mv(&id, "test").expect("test");
            let job = w.claim().expect("test step");
            w.finish(
                &job,
                true,
                "Finished",
                json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
            );
            w.mv(&id, "review").expect("review");
            let job = w.claim().expect("review step");
            w.finish(&job, true, "{\"approved\":true,\"summary\":\"Reviewed\"}", json!({}));
            let run_id = run_of(w, &id);
            (id, run_id)
        };
        let (id, run_id) = to_done(&mut w);
        assert_eq!(
            w.run_doc(&run_id)["source_context"],
            json!({"github_repo": "owner/repo", "branch": "main"}),
            "the run starts from the branch the new one is made from"
        );
        assert_eq!(w.run_doc(&run_id)["target_branch"], "releases/v1.8.0");
        // GitHub does not list the branch: Done still merges, and the merge creates it.
        w.observe_branches(&["main"]);
        let merging = w.mv(&id, "done").expect("done");
        is(&merging, "status", json!("merging"));
        let job = w.claim().expect("merge step");
        assert_eq!(job["target_branch"], "releases/v1.8.0");
        assert_eq!(job[kordlet_types::link::CREATE_TARGET_FROM_KEY], "main");

        // Created: the next card starts from the branch itself and its merge creates nothing.
        w.set_policy(
            "new_branches",
            json!({"releases/v1.8.0": {"from": "main", "created": {"commit": BASE, "observed_at": "2023-11-14T22:00:00+00:00"}}}),
        );
        let (second, second_run) = to_done(&mut w);
        assert_eq!(
            w.run_doc(&second_run)["source_context"],
            json!({"github_repo": "owner/repo", "branch": "releases/v1.8.0"})
        );
        w.observe_branches(&["main", "releases/v1.8.0"]);
        w.mv(&second, "done").expect("done");
        let job = w.claim().expect("merge step");
        assert!(job.get(kordlet_types::link::CREATE_TARGET_FROM_KEY).is_none());
    }

    #[test]
    fn the_exact_merge_receipt_completes_the_card() {
        let mut w = World::new();
        let card = w.verified();
        let id = id_of(&card);
        w.observe_branches(&["main"]);
        w.mv(&id, "done").unwrap();
        let job = w.claim().unwrap();
        w.finish(
            &job,
            true,
            "Finished",
            json!({"commands": [{"argv": ["/trusted/merge-helper"], "returncode": 0}],
                "merge": {"merged": true, "target_branch": "main", "head": BASE}}),
        );
        let done = w.card(&id);
        is(&done, "lane", json!("done"));
        assert_eq!(done["completion"]["action"], "merge");
        assert_eq!(done["completion"]["merge_job_id"], job["id"]);
        assert_eq!(done["merge"]["head"], BASE);
        assert_eq!(w.run_doc(text(&done, "run_id").unwrap())["merge_job_id"], job["id"]);
    }

    /// EMPTY-TARGET-PR-01: a verified card whose target branch was cleared, in a project whose default branch is
    /// `main`, moved to Done: its merge step, claimed.
    fn pull_request_card(w: &mut World) -> (String, Doc) {
        let card = w.verified();
        let id = id_of(&card);
        w.update(&id, json!({"target_branch": ""})).unwrap();
        w.set_policy("default_branch", json!("main"));
        w.observe_branches(&["main"]);
        let merging = w.mv(&id, "done").unwrap();
        is(&merging, "status", json!("merging"));
        is(&merging, "target_branch", Value::Null);
        (id, w.claim().unwrap())
    }

    fn opened(source: &str, number: u64) -> Value {
        json!({"pull_request_opened": true, "merged": false, "method": "pull_request_only", "target_branch": "main",
            "head": BASE, "source_branch": source, "pr_number": number,
            "pr_url": format!("https://github.com/owner/repo/pull/{number}"), "verified_via": "github_api"})
    }

    #[test]
    fn a_card_without_a_target_opens_a_pull_request_and_is_done_without_merging() {
        let mut w = World::new();
        let (id, job) = pull_request_card(&mut w);
        assert_eq!(job["stage"], "merge");
        assert_eq!(job["target_branch"], "main");
        assert_eq!(job["publish_mode"], "pull_request_only");
        assert_eq!(job["publication_branch"], "kordlet/add-csv-export");
        let run = w.run_doc(&run_of(&w, &id));
        assert_eq!(
            (
                run["target_branch"].clone(),
                run["publish_mode"].clone(),
                run["publication_branch"].clone()
            ),
            (
                json!("main"),
                json!("pull_request_only"),
                json!("kordlet/add-csv-export")
            )
        );
        assert!(
            text(&run, "summary")
                .unwrap()
                .starts_with("Opening a pull request from kordlet/add-csv-export into main")
        );
        w.finish(
            &job,
            true,
            "Finished",
            json!({"merge": opened("kordlet/add-csv-export", 7)}),
        );
        let done = w.card(&id);
        is(&done, "lane", json!("done"));
        assert_eq!(done["completion"]["action"], "pull_request");
        assert_eq!(done["completion"]["merged"], false);
        assert_eq!(done["completion"]["target_branch"], "main");
        assert_eq!(done["completion"]["source_branch"], "kordlet/add-csv-export");
        assert_eq!(done["completion"]["pr_number"], 7);
        assert_eq!(done["completion"]["pr_url"], "https://github.com/owner/repo/pull/7");
        assert_eq!(done["completion"]["merge_job_id"], job["id"]);
        assert_eq!(done["pull_request"]["pr_number"], 7);
        assert!(done.get("merge").is_none_or(Value::is_null), "nothing was merged");
        assert_eq!(w.fake.called("finish:completed"), 1);
    }

    #[test]
    fn a_pull_request_proof_never_completes_a_merge_and_a_merge_never_completes_a_pull_request() {
        for proof in [
            json!({"merged": true, "target_branch": "main", "head": BASE, "verified_via": "github_api"}),
            opened("kordlet/other-branch", 7),
            opened("codex/kordlet/run-1", 7),
            {
                let mut p = opened("kordlet/add-csv-export", 7);
                p["head"] = json!("b".repeat(40));
                p
            },
            {
                let mut p = opened("kordlet/add-csv-export", 7);
                p["pr_url"] = json!("https://github.com/owner/other/pull/7");
                p
            },
            {
                let mut p = opened("kordlet/add-csv-export", 7);
                p["merged"] = json!(true);
                p
            },
        ] {
            let mut w = World::new();
            let (id, job) = pull_request_card(&mut w);
            w.finish(&job, true, "Finished", json!({"merge": proof.clone()}));
            assert_eq!(w.fake.called("finish:blocked:Some(MergeProofMissing)"), 1, "{proof}");
            assert_ne!(w.card(&id)["lane"], "done", "{proof}");
        }
        // A card with a target merges, and a pull request that was only opened does not complete it.
        let mut w = World::new();
        let card = w.verified();
        let id = id_of(&card);
        w.observe_branches(&["main"]);
        w.mv(&id, "done").unwrap();
        let job = w.claim().unwrap();
        assert!(job.get("publish_mode").is_none(), "a card with a target merges");
        w.finish(
            &job,
            true,
            "Finished",
            json!({"merge": opened("kordlet/add-csv-export", 7)}),
        );
        assert_eq!(w.fake.called("finish:blocked:Some(MergeProofMissing)"), 1);
        assert_ne!(w.card(&id)["lane"], "done");
    }

    #[test]
    fn publication_branch_names_are_readable_ascii_words() {
        assert_eq!(branch_slug("Fix the login bug!"), "fix-the-login-bug");
        assert_eq!(branch_slug("  Add CSV export (v2) "), "add-csv-export-v2");
        assert_eq!(branch_slug("Über café 42"), "ber-caf-42");
        assert_eq!(branch_slug("🚀 ✨"), "task");
        assert_eq!(branch_slug(""), "task");
        let long = branch_slug(&"word ".repeat(30));
        assert!(
            long.len() <= BRANCH_SLUG_MAX && long.ends_with("word") && !long.ends_with('-'),
            "{long}"
        );
        let one = branch_slug(&"a".repeat(80));
        assert_eq!(one.len(), BRANCH_SLUG_MAX);
        for title in [
            "Fix the login bug!",
            "Über café 42",
            "🚀",
            &"word ".repeat(30),
            &"a".repeat(80),
        ] {
            let name = branch_name_for(title, &std::collections::BTreeSet::new());
            assert!(crate::publication::state::publication_branch_ok(&name), "{name}");
            assert!(
                crate::publication::authority::branch_name(&json!(name)).is_ok(),
                "{name}"
            );
        }
        let taken: std::collections::BTreeSet<String> = ["kordlet/fix-it".to_string(), "kordlet/fix-it-2".to_string()]
            .into_iter()
            .collect();
        assert_eq!(branch_name_for("Fix it", &taken), "kordlet/fix-it-3");
        assert_eq!(branch_name_for("Fix that", &taken), "kordlet/fix-that");
        let name = branch_name_for(
            &"a".repeat(80),
            &(2..=9)
                .map(|n| format!("kordlet/{}-{n}", "a".repeat(50)))
                .chain([format!("kordlet/{}", "a".repeat(50))])
                .collect(),
        );
        assert_eq!(name, format!("kordlet/{}-10", "a".repeat(50)));
        assert!(crate::publication::state::publication_branch_ok(&name));
    }

    // IDEAS-FIX-01 (1): a run never names its publication branch after a live idea's branch, even one GitHub does not
    // show yet (the idea's first card has not landed).
    #[test]
    fn a_run_never_publishes_from_a_live_idea_branch() {
        let mut w = World::new();
        w.patch(
            crate::entities::brainstorm::KIND,
            "draft-1",
            json!({"id": "draft-1", "project": "demo", "title": "Add CSV export", "status": "committed",
                "idea": {"branch": "kordlet/add-csv-export", "target_branch": "main", "status": "active",
                    "head": null, "card_ids": [], "dropped_card_ids": []}}),
        );
        let card = w.verified();
        let id = id_of(&card);
        w.observe_branches(&["main"]);
        w.mv(&id, "done").unwrap();
        let job = w.claim().unwrap();
        assert_eq!(job["publication_branch"], "kordlet/add-csv-export-2");
    }

    // PR-BRANCH-NAME-01: a run names its branch once, from its card's title, avoiding a branch seen on the repository
    // and another run's name, and keeps it for its retries; a run that queued a merge before it stored a name keeps
    // `codex/kordlet/<run id>`.
    #[test]
    fn a_run_names_its_publication_branch_once_and_keeps_it() {
        let mut w = World::new();
        let first = w.verified();
        let first_id = id_of(&first);
        w.observe_branches(&["main", "kordlet/add-csv-export"]);
        w.mv(&first_id, "done").unwrap();
        let job = w.claim().unwrap();
        assert_eq!(
            job["publication_branch"], "kordlet/add-csv-export-2",
            "taken on the repository"
        );
        w.finish(
            &job,
            true,
            "Finished",
            json!({"merge": {"merged": true, "target_branch": "main", "head": BASE}}),
        );
        assert_eq!(w.card(&first_id)["lane"], "done");
        let second = w.verified();
        let second_id = id_of(&second);
        w.observe_branches(&["main", "kordlet/add-csv-export"]);
        w.mv(&second_id, "done").unwrap();
        let run_id = run_of(&w, &second_id);
        assert_eq!(
            w.run_doc(&run_id)["publication_branch"],
            "kordlet/add-csv-export-3",
            "taken by the first run"
        );
        // The stored name is what a later merge step of the run uses.
        let decide = |w: &mut World, run_id: &str, card_id: &str| -> Option<String> {
            let run = w.run_doc(run_id);
            let card = board_card::raw_in(&w.view, card_id).unwrap();
            let mut out = None;
            w.run(|_, ctx| {
                let work = Work::new(ctx);
                out = publication_branch(&work, &run, &card);
                Ok(Decision::empty())
            })
            .unwrap();
            out
        };
        assert_eq!(
            decide(&mut w, &run_id, &second_id).as_deref(),
            Some("kordlet/add-csv-export-3")
        );
        // A run whose merge was queued before it stored a name keeps the run-id branch.
        w.patch(crate::entities::run::KIND, &run_id, json!({"publication_branch": null}));
        assert_eq!(decide(&mut w, &run_id, &second_id), None);
        assert_eq!(
            crate::publication::state::source_branch(&Value::Object(w.run_doc(&run_id))),
            format!("codex/kordlet/{run_id}")
        );
    }

    // PR-BRANCH-OCCUPIED-01: a merge step that GitHub showed to have an occupied source branch (nothing pushed) gives
    // the name up for good and is queued again from the next free suffix, in the same mode; another run never picks
    // a name a run gave up; a report about another name, another failure, or a run that gave up five names already is
    // routed as any failure.
    #[test]
    fn an_occupied_publication_branch_is_given_up_for_the_next_free_name() {
        fn fail_occupied(w: &mut World, job: &Doc, branch: &str) {
            w.finish(job, false, "occupied", json!({}));
            w.patch(
                crate::entities::step::KIND,
                text(job, "id").unwrap(),
                json!({"result": {"ok": false, "error": BRANCH_OCCUPIED, "summary": "occupied",
                    "data": {BRANCH_OCCUPIED: {"source_branch": branch, "verified_via": "github_api",
                                               "occupied_by": {"branch_head": "b".repeat(40)}},
                             "failure": {"category": "publication", "reason": BRANCH_OCCUPIED}}}}),
            );
        }
        fn rename(w: &mut World, job: &Doc) -> bool {
            let step = w.view.step(text(job, "id").unwrap()).expect("step");
            let run = w.view.run(text(job, "run_id").unwrap()).expect("run");
            let events = {
                let mut ctx = Ctx {
                    view: &w.view,
                    now: w.now,
                    config: &w.config,
                    flags: &w.flags,
                    prompts: &crate::board::completion::fixtures::NoKit,
                    entropy: &mut w.entropy,
                };
                publish_from_next_branch_with(&w.fake, &mut ctx, &run, &step)
            };
            let renamed = events.is_some();
            w.view.apply_events(&events.unwrap_or_default());
            renamed
        }
        let mut w = World::new();
        let (id, job) = pull_request_card(&mut w);
        let run_id = run_of(&w, &id);
        fail_occupied(&mut w, &job, "kordlet/add-csv-export");
        assert!(rename(&mut w, &job));
        let run = w.run_doc(&run_id);
        assert_eq!(run["publication_branch"], "kordlet/add-csv-export-2");
        assert_eq!(run[OCCUPIED_BRANCHES_KEY], json!(["kordlet/add-csv-export"]));
        assert_eq!(run["publish_mode"], "pull_request_only");
        assert!(
            text(&run, "summary").unwrap().starts_with(
                "kordlet/add-csv-export already holds other work on GitHub, so nothing was pushed there; publishing from kordlet/add-csv-export-2 instead."
            ),
            "{run:?}"
        );
        let next = w.claim().expect("the merge is queued again");
        assert_eq!(
            (
                next["stage"].clone(),
                next["publication_branch"].clone(),
                next["publish_mode"].clone(),
                next["target_branch"].clone()
            ),
            (
                json!("merge"),
                json!("kordlet/add-csv-export-2"),
                json!("pull_request_only"),
                json!("main")
            )
        );
        // A report that names another branch, or another failure, is not a rename.
        fail_occupied(&mut w, &next, "kordlet/something-else");
        assert!(!rename(&mut w, &next));
        w.patch(
            crate::entities::step::KIND,
            text(&next, "id").unwrap(),
            json!({"result": {"ok": false, "error": "pull_request_changed", "summary": "changed"}}),
        );
        assert!(!rename(&mut w, &next));
        // The next occupied name moves on again, never back to a name the run gave up.
        fail_occupied(&mut w, &next, "kordlet/add-csv-export-2");
        assert!(rename(&mut w, &next));
        let run = w.run_doc(&run_id);
        assert_eq!(run["publication_branch"], "kordlet/add-csv-export-3");
        assert_eq!(
            run[OCCUPIED_BRANCHES_KEY],
            json!(["kordlet/add-csv-export", "kordlet/add-csv-export-2"])
        );
        let third = w.claim().expect("queued again");
        assert_eq!(third["publication_branch"], "kordlet/add-csv-export-3");
        // Another run of the project avoids the names this run gave up as well as the one it publishes from.
        let other = w.verified();
        let other_id = id_of(&other);
        w.observe_branches(&["main"]);
        w.mv(&other_id, "done").unwrap();
        assert_eq!(
            w.run_doc(&run_of(&w, &other_id))["publication_branch"],
            "kordlet/add-csv-export-4"
        );
        // A run that gave up five names stops for the owner.
        let mut w = World::new();
        let (id, job) = pull_request_card(&mut w);
        let run_id = run_of(&w, &id);
        let names: Vec<String> = (1..=MAX_OCCUPIED_BRANCHES)
            .map(|n| format!("kordlet/gone-{n}"))
            .collect();
        w.patch(
            crate::entities::run::KIND,
            &run_id,
            json!({OCCUPIED_BRANCHES_KEY: names}),
        );
        fail_occupied(&mut w, &job, "kordlet/add-csv-export");
        assert!(!rename(&mut w, &job));
    }

    #[test]
    fn a_never_merge_policy_overrides_done() {
        let mut w = World::new();
        let card = w.verified();
        let id = id_of(&card);
        w.set_policy("merge_policy", json!("never"));
        w.observe_branches(&["main"]);
        assert!(!transitions(&w.card(&id)).contains(&"done".to_string()));
        assert_eq!(
            w.mv(&id, "done"),
            Err(Rejection::Conflict(
                "This project's isolation policy forbids merging".to_string()
            ))
        );
        is(&w.card(&id), "lane", json!("review"));
    }

    #[test]
    fn missing_merge_enrolment_never_falls_back_to_verify() {
        let mut w = World::new();
        let card = w.verified();
        let id = id_of(&card);
        w.set_policy("merge_enabled", json!(false));
        let state = w.card(&id);
        is(&state, "lane", json!("review"));
        assert!(
            state["transition_blocked"]["done"]
                .as_str()
                .unwrap()
                .contains("not enrolled")
        );
        assert!(w.mv(&id, "done").is_err());
    }

    #[test]
    fn a_policy_that_restricts_the_card_blocks_it_and_one_that_allows_more_changes_nothing() {
        let mut w = World::new();
        let card = w.verified();
        let id = id_of(&card);
        assert_eq!(card["completion_action"], "merge");
        w.set_policy("completion_action", json!("deploy"));
        w.set_policy("auto_deploy", json!(true));
        // The card keeps the merge it was made with.
        let state = w.card(&id);
        assert_eq!(state["completion_action"], "merge");
        assert!(transitions(&state).contains(&"done".to_string()));
        w.set_policy("completion_action", json!("verify"));
        let restricted = w.card(&id);
        assert!(
            restricted["transition_blocked"]["done"]
                .as_str()
                .unwrap()
                .contains("restricts")
        );
    }

    fn deploy_world() -> World {
        let mut w = World::new();
        w.set_policy("completion_action", json!("deploy"));
        w.set_policy("auto_deploy", json!(true));
        w.set_policy("deploy_commands", json!([["deploy-fixture"]]));
        w.set_policy("health_url", json!("https://example.invalid/health"));
        w.set_policy("health_commit_field", json!("revision"));
        w
    }

    #[test]
    fn a_merge_then_a_revision_bound_deploy_and_health_before_done() {
        let mut w = deploy_world();
        let card = w.verified();
        let id = id_of(&card);
        assert_eq!(card["completion_action"], "deploy");
        w.observe_branches(&["main"]);
        w.mv(&id, "done").unwrap();
        let merge = w.claim().unwrap();
        w.finish(
            &merge,
            true,
            "Finished",
            json!({"merge": {"merged": true, "target_branch": "main", "head": BASE}}),
        );
        let deploying = w.card(&id);
        is(&deploying, "lane", json!("review"));
        is(&deploying, "status", json!("deploying"));
        // A second request for Done while deploying changes nothing.
        assert_eq!(w.mv(&id, "done").unwrap()["status"], "deploying");
        let deploy = w.claim().unwrap();
        assert_eq!(deploy["stage"], "deploy");
        assert_eq!(deploy["depends_on"], json!([merge["id"]]));
        // The wrong revision does not complete.
        w.finish(
            &deploy,
            true,
            "Finished",
            json!({"health": {"url": "https://example.invalid/health", "ok": true, "revision": "b".repeat(40)}}),
        );
        assert_ne!(w.card(&id)["lane"], "done");
        assert_eq!(w.fake.called("finish:blocked:Some(DeployProofMissing)"), 1);
    }

    #[test]
    fn the_right_revision_and_healthy_url_complete_a_deploy() {
        let mut w = deploy_world();
        let card = w.verified();
        let id = id_of(&card);
        w.observe_branches(&["main"]);
        w.mv(&id, "done").unwrap();
        let merge = w.claim().unwrap();
        w.finish(
            &merge,
            true,
            "Finished",
            json!({"merge": {"merged": true, "target_branch": "main", "head": BASE}}),
        );
        let deploy = w.claim().unwrap();
        let health = json!({"url": "https://example.invalid/health", "ok": true, "revision": BASE});
        w.finish(&deploy, true, "Finished", json!({"health": health}));
        let done = w.card(&id);
        is(&done, "lane", json!("done"));
        assert_eq!(done["completion"]["action"], "deploy");
        assert_eq!(done["completion"]["health"]["ok"], true);
        assert_eq!(
            w.stages(text(&done, "run_id").unwrap()),
            ["plan", "implement", "test", "review", "merge", "deploy"]
        );
    }

    #[test]
    fn deployment_that_the_card_may_not_do_is_blocked_before_merging() {
        let mut w = deploy_world();
        let card = w
            .create(json!({"description": "Needs deploy", "autopilot": false, "lane": "plan", "target_branch": "main"}))
            .unwrap();
        let id = id_of(&card);
        // The card's role may merge but not deploy.
        w.patch(
            crate::entities::card::KIND,
            &id,
            json!({"terminal_permissions": {"merge": true, "deploy": false}}),
        );
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "review").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "{\"approved\":true,\"summary\":\"ok\"}", json!({}));
        w.observe_branches(&["main"]);
        let blocked = w.card(&id)["transition_blocked"]["done"].as_str().unwrap().to_string();
        assert!(blocked.contains("not authorized"), "{blocked}");
        assert!(matches!(w.mv(&id, "done"), Err(Rejection::Conflict(_))));
        assert!(w.claim().is_none(), "nothing was queued");
    }

    #[test]
    fn an_external_plan_goes_straight_to_implementation_and_is_idempotent() {
        let mut w = World::new();
        let plan: Value = serde_json::from_str(&World::plan_json("claude")).unwrap();
        let body = json!({"description": "External plan", "external_plan": plan, "base_commit": BASE,
            "idempotency_key": "external-card"});
        let card = w.create(body.clone()).unwrap();
        is(&card, "lane", json!("implement"));
        is(&card, "status", json!("implementing"));
        let again = w.create(body).unwrap();
        assert_eq!(again["id"], card["id"]);
        let job = w.claim().unwrap();
        assert_eq!(job["stage"], "implement");
        assert_eq!(job["harness"], "claude");
        let manual = w
            .create(
                json!({"description": "Manual external plan", "external_plan": plan, "base_commit": BASE,
                "autopilot": false, "lane": "plan", "idempotency_key": "external-manual"}),
            )
            .unwrap();
        is(&manual, "lane", json!("plan"));
        is(&manual, "status", json!("planned"));
    }

    #[test]
    fn a_review_that_carries_over_is_recorded_and_advances_the_card() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Destination moved", "autopilot": false, "lane": "plan", "target_branch": "main"}))
            .unwrap();
        let id = id_of(&card);
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let tests = w.claim().unwrap();
        w.finish(&tests, true, "Finished", json!({}));
        let earlier = Step::from_v1(&json!({"id": "job-earlier", "stage": "review"})).unwrap();
        *w.fake.carried.borrow_mut() = Some(earlier);
        w.mv(&id, "review").unwrap();
        let run = run_of(&w, &id);
        let review = w.steps(&run).into_iter().find(|s| s["stage"] == "review").unwrap();
        assert_eq!(review["status"], "succeeded");
        assert_eq!(review["carried_review_job_id"], "job-earlier");
        assert_eq!(review["depends_on"], json!([tests["id"]]));
        is(&w.card(&id), "status", json!("verified"));
        assert_eq!(w.run_doc(&run)["review_job_id"], review["id"]);
        assert_eq!(w.run_doc(&run)["verified_commit"], BASE);
        assert!(w.claim().is_none(), "no second review is queued");
    }

    #[test]
    fn a_review_goes_to_the_other_agent_without_the_machine_pin() {
        let mut w = World::new();
        let card = w
            .create(
                json!({"description": "Review elsewhere", "autopilot": false, "lane": "plan",
                "assignee": {"harness": "codex", "worker_id": "worker"}}),
            )
            .unwrap();
        let id = id_of(&card);
        w.plan("codex");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let tests = w.claim().unwrap();
        w.finish(&tests, true, "Finished", json!({}));
        w.mv(&id, "review").unwrap();
        let run = run_of(&w, &id);
        let review = w.steps(&run).into_iter().find(|s| s["stage"] == "review").unwrap();
        assert_eq!(review["harness"], "claude");
        assert!(review["requirements"].get("worker_id").is_none());
        let prompt = review["prompt"].as_str().unwrap();
        assert!(prompt.starts_with("Independently review the exact tested card snapshot"));
        assert!(prompt.ends_with("\nTask:\nReview elsewhere"));
        assert!(
            review.get(crate::prompts::KIT_EXECUTOR).is_none(),
            "the builtin kit records no kit"
        );
    }

    // G3: a lane review is rendered from the card's kit, so a card on a promoted kit variant gets its review from that
    // kit and the step records it (its claim then grants and records that kit), as the pipeline's review does.
    #[test]
    fn a_lane_review_is_rendered_from_the_cards_kit() {
        use kordlet_types::events::kit::{ChampionSet, KitEvent};
        let mut w = World::new();
        let variant = "v".repeat(64);
        w.view.apply_events(&[kordlet_types::NewEvent {
            stream: "kit:project:demo".into(),
            event: kordlet_types::Event::Kit(KitEvent::ChampionSet(ChampionSet {
                scope: "project:demo".into(),
                variant: Some(variant),
                previous: None,
                reason: "promoted".into(),
                at_us: w.now.0 - 3_600 * TsUs::SECOND,
                cause: None,
            })),
            actor: "eval".into(),
            cause: None,
            corr: None,
        }]);
        let card = w
            .create(
                json!({"description": "Review on the kit", "autopilot": false, "lane": "plan",
                "assignee": {"harness": "codex"}}),
            )
            .unwrap();
        let id = id_of(&card);
        w.plan("codex");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let tests = w.claim().unwrap();
        w.finish(&tests, true, "Finished", json!({}));
        w.mv(&id, "review").unwrap();
        let run = run_of(&w, &id);
        let review = w.steps(&run).into_iter().find(|s| s["stage"] == "review").unwrap();
        assert_eq!(
            review.get(crate::prompts::KIT_EXECUTOR),
            Some(&json!("claude")),
            "the review's kit is the card's, rendered for its reviewer"
        );
        assert!(
            review["prompt"]
                .as_str()
                .unwrap()
                .ends_with("\nTask:\nReview on the kit")
        );
    }

    /// An Auto card from its planner to its review, with `flags`: the stage, harness and routing record of each step.
    fn auto_card_steps(flags: kordlet_types::Flags, assignee: Value) -> Vec<(String, String, Value)> {
        let mut w = World::new();
        w.flags = flags;
        let mut body = json!({"description": "Route me", "autopilot": false, "lane": "plan"});
        if !assignee.is_null() {
            body["assignee"] = assignee;
            body["assignment_explicit"] = json!(true);
        }
        let id = id_of(&w.create(body).unwrap());
        w.plan("codex");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let tests = w.claim().unwrap();
        w.finish(&tests, true, "Finished", json!({}));
        w.mv(&id, "review").unwrap();
        let run = run_of(&w, &id);
        w.steps(&run)
            .iter()
            .map(|s| {
                (
                    text(s, "stage").unwrap_or_default().to_string(),
                    text(s, "harness").unwrap_or_default().to_string(),
                    s.get(routing_policy::STEP_KEY).cloned().unwrap_or(Value::Null),
                )
            })
            .collect()
    }

    // P5-07 with `RoleRouting` on: an Auto card's implementation takes Claude Code (the planner picked Codex), and its
    // review the other provider; each records its decision, and they share the run's one draw. A card whose owner
    // chose Codex keeps Codex everywhere v1 gives it, and its review keeps v1's independent pick. (This fixture's
    // submit queues the planner itself; the routed planner is `pipeline`'s test.)
    #[test]
    fn role_routing_routes_an_auto_cards_steps_and_keeps_a_chosen_agent() {
        let on = kordlet_types::Flags::from_iter([kordlet_types::Flag::RoleRouting]);
        let steps = auto_card_steps(on.clone(), Value::Null);
        let harnesses: Vec<(&str, &str)> = steps.iter().map(|(s, h, _)| (s.as_str(), h.as_str())).collect();
        assert_eq!(
            harnesses,
            [
                ("plan", "codex"),
                ("implement", "claude"),
                ("test", ""),
                ("review", "codex")
            ]
        );
        let draws: Vec<&Value> = steps
            .iter()
            .filter(|(_, _, r)| !r.is_null())
            .map(|(_, _, r)| &r["draw"])
            .collect();
        assert_eq!(draws.len(), 2);
        assert!(draws.iter().all(|d| *d == draws[0] && d.is_f64()), "{draws:?}");
        for (stage, harness, record) in steps.iter().filter(|(_, _, r)| !r.is_null()) {
            let d: kordlet_types::RouteDecision = serde_json::from_value(record["decision"].clone()).unwrap();
            assert!(d.validate().is_ok(), "{stage}");
            assert_eq!(&d.candidates[d.chosen].id, harness, "{stage}");
            assert_eq!(record["pinned"], json!(false));
        }
        assert_eq!(
            steps[3].2["decision"]["candidates"].as_array().map(Vec::len),
            Some(1),
            "independent"
        );
        let chosen = auto_card_steps(on, json!({"harness": "codex"}));
        let harnesses: Vec<(&str, &str)> = chosen.iter().map(|(s, h, _)| (s.as_str(), h.as_str())).collect();
        assert_eq!(
            harnesses,
            [
                ("plan", "codex"),
                ("implement", "codex"),
                ("test", ""),
                ("review", "claude")
            ]
        );
        for (_, _, record) in chosen.iter().filter(|(_, _, r)| !r.is_null()) {
            assert_eq!(
                (
                    &record["pinned"],
                    &record["explored"],
                    &record["decision"]["propensities"]
                ),
                (&json!(true), &json!(false), &json!([1.0]))
            );
        }
    }

    // The exploration draw is the card's: its first routed step stores it on the card, and the steps of a later run
    // of the same card (a replan) reuse it, so a card explores at most once however many runs it has.
    #[test]
    fn role_routing_draws_once_per_card_across_its_runs() {
        let mut w = World::new();
        w.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::RoleRouting]);
        let id = id_of(
            &w.create(json!({"description": "Route me", "autopilot": false, "lane": "plan"}))
                .unwrap(),
        );
        let draw_of = |w: &World, run: &str| {
            w.steps(run)
                .iter()
                .find(|s| s["stage"] == "implement")
                .map(|s| s[routing_policy::STEP_KEY]["draw"].clone())
                .unwrap()
        };
        w.plan("codex");
        w.mv(&id, "implement").unwrap();
        let first = run_of(&w, &id);
        let stored = w
            .doc(&crate::entities::card::KIND, &id)
            .get(routing_policy::CARD_DRAW_KEY)
            .cloned()
            .expect("the card's draw");
        assert_eq!(draw_of(&w, &first), stored);
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "plan").unwrap();
        let second = run_of(&w, &id);
        assert_ne!(first, second, "a new run");
        w.plan("codex");
        w.mv(&id, "implement").unwrap();
        assert_eq!(draw_of(&w, &second), stored, "the later run reuses the card's draw");
        assert_eq!(
            w.doc(&crate::entities::card::KIND, &id)
                .get(routing_policy::CARD_DRAW_KEY),
            Some(&stored)
        );
    }

    // With `RoleRouting` off (parity mode) every step is queued as v1 queues it: the planner's pick, v1's review rule,
    // and no routing record anywhere.
    #[test]
    fn role_routing_off_queues_every_step_as_v1() {
        let steps = auto_card_steps(kordlet_types::Flags::none(), Value::Null);
        let harnesses: Vec<(&str, &str)> = steps.iter().map(|(s, h, _)| (s.as_str(), h.as_str())).collect();
        assert_eq!(
            harnesses,
            [
                ("plan", "codex"),
                ("implement", "codex"),
                ("test", ""),
                ("review", "claude")
            ]
        );
        assert!(steps.iter().all(|(_, _, r)| r.is_null()));
    }

    fn step_of(w: &World, run: &str, stage: &str) -> Step {
        let doc = w.steps(run).into_iter().find(|s| s["stage"] == stage).unwrap();
        Step::from_v1(&Value::Object(doc)).unwrap()
    }

    #[test]
    fn advance_lane_leaves_other_runs_answers_and_deleted_cards_alone() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "A lane run", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let run = text(&card, "run_id").unwrap().to_string();
        let planner = step_of(&w, &run, "plan");
        // A run that is not a lane run is the standard pipeline's.
        let plain = Run::from_v1(&json!({"id": "run-x", "status": "planning"})).unwrap();
        let answer = Step::from_v1(&json!({"id": "job-a", "stage": "answer", "status": "succeeded"})).unwrap();
        let lane_run = Run::from_v1(&Value::Object(w.run_doc(&run))).unwrap();
        let seen = w.run(|fake, ctx| {
            assert!(advance_lane_with(fake, ctx, &plain, &planner).is_none());
            assert!(advance_lane_with(fake, ctx, &lane_run, &answer).is_none());
            Ok(Decision::empty())
        });
        assert!(seen.is_ok());
        // A deleted card does not move on.
        w.view.put_setting(
            &trash::lifecycle_key(text(&card, "id").unwrap()),
            json!({"deleted_at": "2026-01-01T00:00:00Z"}),
        );
        let job = w.claim().unwrap();
        w.finish(&job, true, &World::plan_json("claude"), json!({}));
        assert_eq!(w.run_doc(&run)["status"], "planning");
    }

    #[test]
    fn an_answer_on_a_deleted_lane_card_is_handled_by_doing_nothing_as_in_v1() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "A lane run", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let run = Run::from_v1(&Value::Object(w.run_doc(text(&card, "run_id").unwrap()))).unwrap();
        let answer = Step::from_v1(&json!({"id": "job-a", "stage": "answer", "status": "succeeded"})).unwrap();
        let handled = |w: &mut World| {
            let mut seen = None;
            let _ = w.run(|fake, ctx| {
                seen = Some(advance_lane_with(fake, ctx, &run, &answer));
                Ok(Decision::empty())
            });
            seen.unwrap()
        };
        assert_eq!(handled(&mut w), None, "a live card's answer is the standard pipeline's");
        w.view.put_setting(
            &trash::lifecycle_key(text(&card, "id").unwrap()),
            json!({"deleted_at": "2026-01-01T00:00:00Z"}),
        );
        assert_eq!(handled(&mut w), Some(Vec::new()), "a deleted card's is not");
        // A run whose card cannot be read stops the completion the same way.
        let orphan = Run::from_v1(&json!({"id": "run-o", "execution_mode": "lane", "card_id": "ghost"})).unwrap();
        let mut out = None;
        let _ = w.run(|fake, ctx| {
            out = Some(advance_lane_with(fake, ctx, &orphan, &answer));
            Ok(Decision::empty())
        });
        assert_eq!(out, Some(Some(Vec::new())));
    }

    #[test]
    fn implementation_waits_for_every_step_of_the_cycle() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Two parts", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let job = w.claim().unwrap();
        let plan = json!({"summary": "Two", "tasks": [
            {"id": "a", "title": "A", "prompt": "Part A", "harness": "claude", "depends_on": []},
            {"id": "b", "title": "B", "prompt": "Part B", "harness": "codex", "depends_on": ["a"]}]});
        w.finish(&job, true, &plan.to_string(), json!({}));
        w.mv(&id, "implement").unwrap();
        let run = run_of(&w, &id);
        let implements: Vec<Doc> = w
            .steps(&run)
            .into_iter()
            .filter(|s| s["stage"] == "implement")
            .collect();
        assert_eq!(implements.len(), 2);
        assert_eq!(implements[1]["depends_on"], json!([implements[0]["id"]]));
        let first = w.claim().unwrap();
        w.finish(&first, true, "Done A", json!({}));
        is(&w.card(&id), "status", json!("implementing"));
        let second = w.claim().unwrap();
        w.finish(&second, true, "Done B", json!({}));
        is(&w.card(&id), "status", json!("implemented"));
    }

    // A replan supersedes the replaced plan's implementations in the same cycle (`recovery::wrapper`): on autopilot
    // the lane run is implemented once the implementations that still count succeeded, and its Test depends on those
    // alone (a dependency on a superseded step would never be ready).
    #[test]
    fn a_superseded_implementation_does_not_hold_the_lane() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Two parts", "autopilot": true, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let job = w.claim().unwrap();
        let plan = json!({"summary": "Two", "tasks": [
            {"id": "a", "title": "A", "prompt": "Part A", "harness": "claude", "depends_on": []},
            {"id": "b", "title": "B", "prompt": "Part B", "harness": "codex", "depends_on": []}]});
        w.finish(&job, true, &plan.to_string(), json!({}));
        let run = run_of(&w, &id);
        let implements: Vec<Doc> = w
            .steps(&run)
            .into_iter()
            .filter(|s| s["stage"] == "implement")
            .collect();
        assert_eq!(implements.len(), 2);
        let replaced = implements[1]["id"].as_str().unwrap().to_string();
        w.patch(
            crate::entities::step::KIND,
            &replaced,
            json!({"status": "superseded", "superseded_by": "job-new-plan"}),
        );
        let first = w.claim().unwrap();
        assert_eq!(first["id"], implements[0]["id"], "a superseded step is never claimed");
        w.finish(&first, true, "Done A", json!({}));
        let test: Vec<Doc> = w.steps(&run).into_iter().filter(|s| s["stage"] == "test").collect();
        assert_eq!(test.len(), 1, "Test started");
        assert_eq!(test[0]["depends_on"], json!([implements[0]["id"]]));
    }

    #[test]
    fn a_failed_card_starts_a_new_cycle_in_its_lane() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Repair visible lane", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let run = run_of(&w, &id);
        let job = w.claim().unwrap();
        w.finish(&job, false, "Broke", json!({}));
        w.patch(crate::entities::run::KIND, &run, json!({"status": "failed"}));
        assert_eq!(transitions(&w.card(&id)), ["backlog", "plan", "implement"]);
        w.mv(&id, "implement").unwrap();
        assert_eq!(w.run_doc(&run)["cycle"], 1);
        let again = w.claim().unwrap();
        assert_eq!(again["cycle"], 1);
    }

    #[test]
    fn other_modules_move_a_lane_run_through_run_state() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Repair visible lane", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let run_id = run_of(&w, &id);
        // v1's failure routing: the run is changed in place, then `_state` writes it and the card's lane.
        let mut run = w.run_doc(&run_id);
        run.insert("cycle".to_string(), json!(1));
        run.insert("requested_lane".to_string(), json!("implement"));
        let change = run_state(
            &w.view,
            w.now,
            &run,
            "implementing",
            "Repairing test findings",
            Some("implement"),
        )
        .unwrap();
        let stamp = (card_stamp_kind(), id.clone(), board_card::AUTO_CHECKED.to_string());
        w.view.volatile.insert(stamp.clone(), json!(1));
        w.view.apply_events(&change.events);
        for op in &change.volatile {
            assert_eq!(
                (op.id.as_str(), op.key.as_str(), op.value.clone()),
                (id.as_str(), "auto_checked", None)
            );
        }
        let shown = w.card(&id);
        assert_eq!(
            (
                shown["lane"].clone(),
                shown["status"].clone(),
                shown["requested_lane"].clone()
            ),
            (json!("implement"), json!("implementing"), json!("implement"))
        );
        assert_eq!(w.run_doc(&run_id)["cycle"], 1);
        assert_eq!(w.run_doc(&run_id)["summary"], "Repairing test findings");
        // A run that is not a card's is refused, and a missing card is not found.
        let loose = obj_of(json!({"id": run_id}));
        assert_eq!(
            run_state(&w.view, w.now, &loose, "x", "y", None),
            Err(Rejection::NotFound)
        );
        let long = "é".repeat(13000);
        let clipped = run_state(&w.view, w.now, &run, "implementing", &long, None).unwrap();
        w.view.apply_events(&clipped.events);
        assert_eq!(w.run_doc(&run_id)["summary"].as_str().unwrap().chars().count(), 12000);
        assert_eq!(w.card(&id)["lane"], "implement", "no lane given leaves the lane alone");
    }

    fn card_stamp_kind() -> String {
        "card".to_string()
    }

    fn obj_of(value: Value) -> Doc {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn a_pinned_card_pins_its_steps_but_not_its_review() {
        let pinned = obj_of(json!({"assignee": {"harness": "codex", "worker_id": "worker"}}));
        let free = obj_of(json!({"assignee": {"harness": "codex"}}));
        let wanted = obj_of(json!({"machines": ["m"]}));
        assert_eq!(
            pin_requirements(&pinned, &wanted, false),
            obj_of(json!({"machines": ["m"], "worker_id": "worker"}))
        );
        assert_eq!(pin_requirements(&pinned, &wanted, true), wanted);
        assert_eq!(pin_requirements(&free, &wanted, false), wanted);
        assert_eq!(
            pin_requirements(&pinned, &obj_of(json!({"worker_id": "other"})), false)["worker_id"],
            "worker"
        );
    }

    #[test]
    fn moving_to_backlog_cancels_the_run_and_archives_it() {
        let mut w = World::new();
        let card = w
            .create(json!({"description": "Back to the backlog", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        let run = text(&card, "run_id").unwrap().to_string();
        w.plan("claude");
        let back = w.mv(&id, "backlog").unwrap();
        is(&back, "lane", json!("backlog"));
        assert!(back["run_id"].is_null());
        assert_eq!(back["run_history"], json!([run]));
        assert_eq!(back["revision"], 1);
        assert_eq!(w.run_doc(&run)["status"], "cancelled");
        assert_eq!(w.fake.called("cancel"), 1);
        // Planning again submits a new run under a new key.
        let again = w.mv(&id, "plan").unwrap();
        assert_ne!(again["run_id"], json!(run));
        assert_eq!(again["revision"], 1);
    }

    /// Marks a claimed step as finished without letting the board advance it: the completion that has been written
    /// but not yet read by `advance_lane`.
    fn finished_unread(w: &mut World, job: &Doc, summary: &str) -> (Run, Step) {
        let id = text(job, "id").unwrap().to_string();
        w.patch(
            crate::entities::step::KIND,
            &id,
            json!({"status": "succeeded", "result": {"ok": true, "summary": summary,
                "data": {"git": {"base_commit": BASE, "head": BASE}}}}),
        );
        let step = w.view.step(&id).unwrap();
        let run = w.view.run(text(job, "run_id").unwrap()).unwrap();
        (run, step)
    }

    /// A manual card whose independent review is claimed: the step that a worker is about to finish.
    fn card_in_review(w: &mut World) -> (String, String, Doc) {
        let card = w
            .create(json!({"description": "Reviewed", "autopilot": false, "lane": "plan",
                "assignee": {"harness": "claude"}}))
            .unwrap();
        let id = id_of(&card);
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let tests = w.claim().unwrap();
        w.finish(&tests, true, "Finished", json!({}));
        w.mv(&id, "review").unwrap();
        let review = w.claim().unwrap();
        let run = run_of(w, &id);
        (id, run, review)
    }

    #[test]
    fn a_refused_next_stage_refuses_the_completion_only_where_the_caller_can_roll_it_back() {
        // The plan chose an agent the project does not allow, so autopilot cannot start the implementation.
        let mut w =
            World::with_policy(json!({"authorization": "x", "allowed_harnesses": ["codex"], "test_commands": [["t"]]}));
        let card = w.create(json!({"description": "Disallowed harness"})).unwrap();
        let id = id_of(&card);
        let run_id = run_of(&w, &id);
        let job = w.claim().unwrap();
        let (run, step) = finished_unread(&mut w, &job, &World::plan_json("claude"));
        let refusal = Rejection::BadRequest("Planner chose a disallowed harness".to_string());
        // As v1: the raise rolls the completion back, so nothing is decided.
        let checked = w.run(|fake, ctx| {
            try_advance_lane_with(fake, ctx, &run, &step).map(|events| Decision::events(events.unwrap_or_default()))
        });
        assert_eq!(checked.err(), Some(refusal));
        assert_eq!(
            w.card(&id)["status"],
            "planning",
            "the checked form left everything as it was"
        );
        // The seam form cannot refuse: it keeps what was decided before the refusal and leaves the stage out.
        let kept = w.run(|fake, ctx| {
            Ok(Decision::events(
                advance_lane_with(fake, ctx, &run, &step).unwrap_or_default(),
            ))
        });
        assert!(kept.is_ok_and(|d| !d.events.is_empty()));
        assert_eq!(w.card(&id)["status"], "planned");
        assert_eq!(w.stages(&run_id), ["plan"], "no half-queued stage");
    }

    #[test]
    fn the_checked_form_answers_what_the_seam_form_answers_when_nothing_is_refused() {
        let mut w = World::new();
        let (_, _, review) = card_in_review(&mut w);
        let (run, step) = finished_unread(&mut w, &review, "{\"approved\":true,\"summary\":\"Fine\"}");
        let checked = w.run(|fake, ctx| {
            Ok(Decision::events(
                try_advance_lane_with(fake, ctx, &run, &step)
                    .unwrap()
                    .unwrap_or_default(),
            ))
        });
        let before = w.view.run(run.id()).unwrap();
        assert_eq!(before.status.get().map(|s| s.as_str()), Some("verified"));
        assert!(checked.is_ok());
        // Not a lane run, an answer, and a card that is gone: v1's `False`, `False` and `KeyError`.
        let plain = Run::from_v1(&json!({"id": "run-x", "status": "planning"})).unwrap();
        let answer = Step::from_v1(&json!({"id": "job-a", "stage": "answer", "status": "succeeded"})).unwrap();
        let orphan = Run::from_v1(&json!({"id": "run-y", "execution_mode": "lane", "card_id": "card-gone"})).unwrap();
        let seen = w.run(|fake, ctx| {
            assert_eq!(try_advance_lane_with(fake, ctx, &plain, &step), Ok(None));
            assert_eq!(try_advance_lane_with(fake, ctx, &run, &answer), Ok(None));
            assert_eq!(
                try_advance_lane_with(fake, ctx, &orphan, &step),
                Err(Rejection::NotFound)
            );
            assert_eq!(
                advance_lane_with(fake, ctx, &orphan, &step),
                Some(Vec::new()),
                "the seam form stops the completion's lane work and says nothing"
            );
            Ok(Decision::empty())
        });
        assert!(seen.is_ok());
    }

    #[test]
    fn a_review_answer_that_cannot_be_read_refuses_the_checked_completion_and_not_the_seam() {
        let mut w = World::new();
        let (id, run_id, review) = card_in_review(&mut w);
        let (run, step) = finished_unread(&mut w, &review, "no json in this answer");
        let unreadable = Rejection::BadRequest("Expected a JSON object from the agent".to_string());
        let checked = w.run(|fake, ctx| {
            try_advance_lane_with(fake, ctx, &run, &step).map(|events| Decision::events(events.unwrap_or_default()))
        });
        assert_eq!(checked.err(), Some(unreadable), "v1's `structured` raises");
        assert_eq!(w.card(&id)["status"], "reviewing");
        // The completion has read the verdict before it calls the lane, so the seam form only misses the summary.
        let kept = w.run(|fake, ctx| {
            Ok(Decision::events(
                advance_lane_with(fake, ctx, &run, &step).unwrap_or_default(),
            ))
        });
        assert!(kept.is_ok());
        assert_eq!(w.card(&id)["status"], "verified");
        assert_eq!(w.run_doc(&run_id)["summary"], "Tests and independent review passed. ");
    }

    #[test]
    fn the_reviewer_is_the_projects_choice_or_else_the_cards_own_agent() {
        // v1 `project.get("review_harness", default)`: a value that is there is used as it is, and one that is
        // not an allowed agent (whatever its type) sends the review to the card's own.
        let reviewer = |configured: Option<Value>| -> String {
            let mut policy = crate::board::completion::fixtures::demo_policy();
            if let Some(value) = configured {
                policy["review_harness"] = value;
            }
            let mut w = World::with_policy(policy);
            let (_, run_id, _) = card_in_review(&mut w);
            let review = w.steps(&run_id).into_iter().find(|s| s["stage"] == "review").unwrap();
            review["harness"].as_str().unwrap().to_string()
        };
        assert_eq!(reviewer(None), "codex", "the other agent by default");
        assert_eq!(reviewer(Some(json!("claude"))), "claude");
        assert_eq!(reviewer(Some(json!("codex"))), "codex");
        for odd in [json!("elsewhere"), json!(null), json!(5), json!(true), json!(["codex"])] {
            assert_eq!(reviewer(Some(odd.clone())), "claude", "{odd} is not an allowed agent");
        }
    }

    #[test]
    fn a_missing_key_and_a_null_are_the_same_value_as_python_sees_them() {
        assert!(same(None, None));
        assert!(same(None, Some(&Value::Null)));
        assert!(same(Some(&Value::Null), None));
        assert!(same(Some(&json!("main")), Some(&json!("main"))));
        assert!(!same(Some(&json!("main")), None));
        assert!(!same(Some(&json!("main")), Some(&Value::Null)));
    }

    #[test]
    fn a_merge_receipt_without_a_target_matches_a_card_without_one_as_in_v1() {
        let finished = |proof: Value| {
            let mut w = World::new();
            let card = w.verified();
            let id = id_of(&card);
            w.observe_branches(&["main"]);
            w.mv(&id, "done").unwrap();
            // The card's target went away after the merge was queued.
            w.patch(crate::entities::card::KIND, &id, json!({"target_branch": null}));
            let job = w.claim().unwrap();
            w.finish(&job, true, "Finished", json!({"merge": proof}));
            (
                w.card(&id)["lane"].clone(),
                w.fake.called("finish:blocked:Some(MergeProofMissing)"),
            )
        };
        // v1: `None == None`, so a proof that names no target is exact for a card that has none.
        assert_eq!(finished(json!({"merged": true, "head": BASE})), (json!("done"), 0));
        assert_eq!(
            finished(json!({"merged": true, "target_branch": null, "head": BASE})),
            (json!("done"), 0)
        );
        // A proof for some target is not.
        let (lane, blocked) = finished(json!({"merged": true, "target_branch": "main", "head": BASE}));
        assert_ne!(lane, json!("done"));
        assert_eq!(blocked, 1);
    }
}
