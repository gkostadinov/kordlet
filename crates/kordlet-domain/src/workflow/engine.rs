//! The workflow engine (`ARCHITECTURE.md` 8.4, P8-04). Flag `WorkflowTemplates`.
//!
//! [`advance`] is a pure function of a template, the receipts a run holds and the phases already done: it answers
//! the phases that may start now (every receipt they require is held, they are not done), whether the run is done
//! (every receipt `done_requires` names is held), or that it is stuck (nothing can start and it is not done). A
//! phase's receipts are what it produced, never a statement. The `code-change` template's runs keep going through
//! the parity pipeline, which this template describes; other templates are advanced here.

use std::collections::BTreeSet;

use super::template::{PhaseSpec, Template};

/// What a run does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Advance {
    /// These phases may start now, in template order.
    Start(Vec<String>),
    /// Every receipt done requires is held.
    Done,
    /// Nothing can start and the run is not done: these receipts are missing.
    Stuck(Vec<String>),
}

/// The next step of a run of `template` holding `receipts`, with `done` phases finished and `running` phases under
/// way (never started twice).
pub fn advance(
    template: &Template,
    receipts: &BTreeSet<String>,
    done: &BTreeSet<String>,
    running: &BTreeSet<String>,
) -> Advance {
    // An empty requirement proves nothing: such a template is never done.
    if !template.done_requires.is_empty() && template.done_requires.iter().all(|r| receipts.contains(r)) {
        return Advance::Done;
    }
    let ready: Vec<String> = template
        .phases
        .iter()
        .filter(|p| !done.contains(&p.id) && !running.contains(&p.id))
        .filter(|p| p.requires.iter().all(|r| receipts.contains(r)))
        .map(|p: &PhaseSpec| p.id.clone())
        .collect();
    if ready.is_empty() && running.is_empty() {
        let missing = template
            .done_requires
            .iter()
            .filter(|r| !receipts.contains(*r))
            .cloned()
            .collect();
        return Advance::Stuck(missing);
    }
    Advance::Start(ready)
}

/// The lane a run is in, from its receipts: the last lane once done; otherwise the lane of its first phase not yet
/// done, or the last phase's lane when every phase ran and a receipt is still missing.
pub fn lane_of(template: &Template, receipts: &BTreeSet<String>, done: &BTreeSet<String>) -> String {
    if advance(template, receipts, done, &BTreeSet::new()) == Advance::Done {
        return template.lanes.last().cloned().unwrap_or_default();
    }
    template
        .phases
        .iter()
        .find(|p| !done.contains(&p.id))
        .or(template.phases.last())
        .map(|p| p.lane.clone())
        .unwrap_or_default()
}

// ------------------------------------------------------------------------------------------------------------------
// Runs on a template (`WorkflowTemplates`).
//
// A run names its template in [`TEMPLATE_FIELD`] (set only with the flag on, from a card or a submission that asks
// for one other than `code-change`); a run without it, or with `code-change`, is a parity run and never comes here.
// Its progress is the run's [`STATE_FIELD`]: `{"phases": {<id>: {"status", "step_id"?, "approval_id"?, "ref"?,
// "reason"?}}, "receipts": {<name>: {"phase", "at", "ref"}}, "lane"}`. A receipt is recorded only when the controller
// verified the phase that produces it ([`verify`]): an exit-code receipt, an approved review verdict, a worktree
// checkpoint, an accepted approval record bound to the run and phase, the owner's acceptance. Done is [`advance`]'s
// predicate over those receipts, and the card's lane is [`lane_of`] them.
//
// What runs each phase ([`launch_of`]):
// - `gate.command` verified by `exit_codes`: the `test` stage (the project's enrolled trusted commands);
// - `gate.review` verified by `review_schema`: the `review` stage, verified by an approved structured verdict;
// - `agent` with the `implementer` role verified by `worktree_diff`: the `implement` stage, verified by its source
//   checkpoint;
// - `gate.approval` verified by `approval_record`: an approval at the phase's tier through the approval tiers
//   (`command::approval`); the run resumes when it is decided ([`resume`]);
// - `human` verified by `acceptance_record`: the owner's acceptance ([`accept`]).
// Every other phase (an effect or an observation on a target, an agent phase whose verifier reads a structured output
// no worker stage returns yet, a screenshot capture) has no executor in this release: the run is blocked with a
// summary that names the phase and the executor it waits for, and nothing is run in its place.

use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::{Run, RunStatus};
use crate::entities::step::{Step, StepStatus};
use crate::pipeline::{self, Row, StepOptions};
use kordlet_types::NewEvent;

/// The run (and card) field naming the template.
pub const TEMPLATE_FIELD: &str = "template";
/// The run field holding a template run's progress.
pub const STATE_FIELD: &str = "workflow";
/// The step field naming the phase a step runs.
pub const PHASE_FIELD: &str = "phase";
/// The template whose runs are the parity pipeline's.
pub const PARITY: &str = "code-change";
/// The effect type of a phase approval (`policy/effect_classes.toml`).
pub const APPROVAL_EFFECT: &str = "workflow.gate";

/// A template by id: a builtin one (in tests, also one the test registered).
pub fn template(id: &str) -> Option<Template> {
    super::template::builtin(id).or_else(|| registered::find(id))
}

#[cfg(test)]
pub(crate) mod registered {
    //! Templates a test registers for its thread, so phases no builtin template reaches yet can be exercised.
    use super::Template;
    use std::cell::RefCell;

    thread_local! {
        static EXTRA: RefCell<Vec<Template>> = const { RefCell::new(Vec::new()) };
    }

    /// Registers a template for this thread; it must lint clean.
    pub fn register(t: Template) {
        assert_eq!(super::super::template::lint(&t), Vec::new(), "{}", t.id);
        EXTRA.with(|e| e.borrow_mut().push(t));
    }

    pub fn find(id: &str) -> Option<Template> {
        EXTRA.with(|e| e.borrow().iter().find(|t| t.id == id).cloned())
    }
}

#[cfg(not(test))]
mod registered {
    pub fn find(_: &str) -> Option<super::Template> {
        None
    }
}

/// The template a run or card document names, other than the parity one.
pub fn template_id(doc: &Map<String, Value>) -> Option<&str> {
    doc.get(TEMPLATE_FIELD)
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && *t != PARITY)
}

/// The template of a run or card document, other than the parity one; `None` also when the named template is not
/// known (a run never gets such a name: [`checked`] refuses it first).
pub fn of_doc(doc: &Map<String, Value>) -> Option<Template> {
    template(template_id(doc)?)
}

/// Whether a run is on a template other than the parity one.
pub fn is_template_run(run: &Run) -> bool {
    run.to_v1().as_object().is_some_and(|doc| template_id(doc).is_some())
}

/// The template a request asks for, checked: `Ok(None)` for none or `code-change` (the parity pipeline), and for any
/// value with the flag off (v1 ignores a `template` field, so the request stays v1's); the id of a known template with
/// the flag on, refused otherwise.
pub fn checked(ctx: &Ctx<'_>, asked: Option<&Value>) -> Result<Option<String>, Rejection> {
    if !ctx.flags.on(kordlet_types::Flag::WorkflowTemplates) {
        return Ok(None);
    }
    let id = match asked {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if s.is_empty() || s == PARITY => return Ok(None),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(Rejection::BadRequest("template must be a template id".into())),
    };
    if template(&id).is_none() {
        return Err(Rejection::BadRequest(format!("Unknown workflow template {id}")));
    }
    Ok(Some(id))
}

fn state_of(run: &Map<String, Value>) -> Map<String, Value> {
    run.get(STATE_FIELD)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn phase_record(state: &Map<String, Value>, phase: &str) -> Map<String, Value> {
    state
        .get("phases")
        .and_then(|p| p.get(phase))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn str_of<'v>(doc: &'v Map<String, Value>, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn phases_with(state: &Map<String, Value>, status: &str) -> BTreeSet<String> {
    state
        .get("phases")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, p)| p.get("status").and_then(Value::as_str) == Some(status))
        .map(|(id, _)| id.clone())
        .collect()
}

fn receipts_of(state: &Map<String, Value>) -> BTreeSet<String> {
    state
        .get("receipts")
        .and_then(Value::as_object)
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default()
}

fn set_phase(run: &mut Row, phase: &str, record: Value) {
    let mut state = state_of(&run.cur);
    let mut phases = state
        .get("phases")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    phases.insert(phase.to_string(), record);
    state.insert("phases".into(), Value::Object(phases));
    run.set(STATE_FIELD, Value::Object(state));
}

/// Records a verified phase: done, with each receipt it produces. Only a caller that verified the phase calls this.
fn record(ctx: &Ctx<'_>, run: &mut Row, phase: &PhaseSpec, reference: &str) {
    let mut state = state_of(&run.cur);
    let mut receipts = state
        .get("receipts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for r in &phase.produces {
        receipts.insert(
            r.clone(),
            json!({"phase": phase.id, "ref": reference, "at": pipeline::v1_now(ctx.now)}),
        );
    }
    state.insert("receipts".into(), Value::Object(receipts));
    run.set(STATE_FIELD, Value::Object(state));
    set_phase(run, &phase.id, json!({"status": "done", "ref": reference}));
}

/// Whether a phase's verifier accepts what its step reported (a v1 job dict). The worker's word that it is done is
/// never enough: each verifier reads the evidence its phase must show.
pub fn verify(phase: &PhaseSpec, job: &Value) -> Result<(), String> {
    let result = job
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if result.get("ok") != Some(&Value::Bool(true)) {
        return Err("the step did not succeed".into());
    }
    let data = result.get("data").cloned().unwrap_or(Value::Null);
    match phase.verifier.as_deref().unwrap_or_default() {
        "exit_codes" => {
            let commands = data
                .get("commands")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if commands.is_empty() {
                return Err("no exit-code evidence".into());
            }
            if commands
                .iter()
                .any(|c| c.get("returncode").and_then(Value::as_i64) != Some(0))
            {
                return Err("a trusted command did not exit 0".into());
            }
            Ok(())
        }
        "review_schema" => match crate::plan::structured(&result)
            .ok()
            .and_then(|v| v.get("approved").cloned())
        {
            Some(Value::Bool(true)) => Ok(()),
            _ => Err("the review did not approve".into()),
        },
        "worktree_diff" => {
            let git = |key: &str| {
                data.get("git")
                    .and_then(|g| g.get(key))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let (head, base) = (git("head"), git("base_commit"));
            if !(head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit())) {
                Err("no source checkpoint".into())
            } else if base.is_empty() || head.eq_ignore_ascii_case(&base) {
                // A head that is its base changed nothing: no diff is no checkpoint.
                Err("no source change: the checkpoint is its base commit".into())
            } else {
                Ok(())
            }
        }
        other => Err(format!("the {other} verifier has no step evidence to read")),
    }
}

/// How a phase runs, or why it cannot yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// A worker stage (`test`, `review`, `implement`).
    Stage(&'static str),
    /// An approval through the approval tiers.
    Approval,
    /// The owner's acceptance.
    Owner,
    /// No executor in this release: why.
    Park(String),
}

/// What runs `phase` of `t`.
pub fn launch_of(t: &Template, phase: &PhaseSpec) -> Launch {
    match (phase.kind.as_str(), phase.verifier.as_deref()) {
        ("gate.command", Some("exit_codes")) => Launch::Stage("test"),
        ("gate.review", Some("review_schema")) => Launch::Stage("review"),
        ("agent", Some("worktree_diff")) if phase.role == "implementer" => Launch::Stage("implement"),
        ("gate.approval", Some("approval_record")) => Launch::Approval,
        ("human", Some("acceptance_record")) => Launch::Owner,
        (kind, verifier) => Launch::Park(format!(
            "The {} phase of the {} workflow ({kind}, verified by {}) has no executor in this release: {}. The run \
             waits here; nothing was run in its place.",
            phase.id,
            t.id,
            verifier.unwrap_or("nothing"),
            match (kind, verifier) {
                (k, _) if k.starts_with("effect.") || k == "observe" => {
                    "effects and observations on targets need custody isolation and signed permits first"
                }
                ("agent", _) => "no worker stage returns the structured output its verifier reads yet",
                (_, Some("screenshot_receipts")) => "the screenshot capture executor is not built yet",
                _ => "no worker stage produces the receipt its verifier reads yet",
            }
        )),
    }
}

/// The steps that produced the receipts `phase` requires: what its own step depends on.
fn depends_on(t: &Template, state: &Map<String, Value>, phase: &PhaseSpec) -> Vec<String> {
    t.phases
        .iter()
        .filter(|p| p.produces.iter().any(|r| phase.requires.contains(r)))
        .filter(|p| matches!(launch_of(t, p), Launch::Stage(_)))
        .map(|p| phase_record(state, &p.id))
        .filter(|r| str_of(r, "status") == "done")
        .map(|r| str_of(&r, "ref").to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

/// The card a run carries, as stored.
fn card_of(ctx: &Ctx<'_>, run: &Row) -> Option<Map<String, Value>> {
    let id = run.str("card_id");
    (!id.is_empty()).then(|| pipeline::raw_card(ctx.view, id)).flatten()
}

/// Starts a phase: `Ok(Some(why))` when the run now waits for someone, `Err` for a refusal of the decision itself.
/// A phase with no executor is marked blocked and answered as `Conflict` with its reason.
fn launch(
    ctx: &mut Ctx<'_>,
    out: &mut Vec<NewEvent>,
    run: &mut Row,
    t: &Template,
    phase: &PhaseSpec,
) -> Result<Option<String>, Rejection> {
    match launch_of(t, phase) {
        Launch::Stage(stage) => {
            let p = pipeline::project_policy(ctx.view, ctx.config, run.str("project"))?;
            let allowed = crate::plan::allowed_harnesses(&p);
            let deps = depends_on(t, &state_of(&run.cur), phase);
            // A card pinned to a machine pins its steps to it, except a review (`board::lanes::pin_requirements`).
            let requirements = card_of(ctx, run)
                .map(|card| crate::board::lanes::pin_requirements(&card, &Map::new(), false))
                .unwrap_or_default();
            let mut step = match stage {
                "review" => pipeline::on_top_mut(ctx, out, |ctx, out| {
                    pipeline::queue_review(ctx, out, run, &p, &allowed, deps, None)
                })?,
                "test" => {
                    let opts = StepOptions {
                        depends_on: deps,
                        requirements,
                        ..StepOptions::default()
                    };
                    pipeline::on_top_mut(ctx, out, |ctx, out| {
                        pipeline::job(ctx, out, run, "test", pipeline::TEST_PROMPT, opts)
                    })?
                }
                _ => {
                    let brain = run.str("brain_harness").to_string();
                    let harness = if allowed.contains(&brain) {
                        brain
                    } else {
                        allowed.first().cloned().unwrap_or(brain)
                    };
                    let task = format!(
                        "{}\n\nThis is the {} phase of the {} workflow.",
                        run.str("idea"),
                        phase.id,
                        t.id
                    );
                    let (rendered, kit_executor) = crate::prompts::render_step_marked(
                        ctx,
                        &run.cur,
                        &harness,
                        &crate::prompts::PromptVars::ImplementTask(crate::prompts::ImplementTaskVars { task }),
                    );
                    let opts = StepOptions {
                        title: Some(phase.id.clone()),
                        harness: Some(harness),
                        kit_executor,
                        depends_on: deps,
                        requirements,
                        ..StepOptions::default()
                    };
                    let prompt = rendered.text;
                    pipeline::on_top_mut(ctx, out, |ctx, out| pipeline::job(ctx, out, run, stage, &prompt, opts))?
                }
            };
            step.set(PHASE_FIELD, json!(phase.id));
            step.put(out);
            set_phase(run, &phase.id, json!({"status": "running", "step_id": step.id()}));
            Ok(None)
        }
        Launch::Approval => {
            let tier = phase
                .tier
                .as_deref()
                .and_then(crate::tier::Tier::parse)
                .unwrap_or(crate::tier::Tier::T2);
            let project = run.str("project").to_string();
            let held: Vec<String> = receipts_of(&state_of(&run.cur)).into_iter().collect();
            let target = format!("project:{project}");
            let payload = json!({"effect_type": APPROVAL_EFFECT, "targets": [target],
                "params": {"run_id": run.id(), "template": t.id, "phase": phase.id, "receipts": held}});
            let args = crate::command::approval::RequestArgs {
                kind: "workflow".into(),
                tier,
                subject: format!("workflow:{}:{}", run.id(), phase.id),
                payload,
                preview: format!("The {} phase of the {} workflow for {project}", phase.id, t.id),
                targets: vec![target],
                blast_radius: "project".into(),
                requested_by: "system".into(),
                ttl_s: 7 * 86_400,
            };
            let requested = crate::engine::on_top(ctx, out, |ctx| {
                crate::command::approval::handle(ctx, crate::command::approval::Cmd::Request(Box::new(args)))
            });
            let decision = match requested {
                Ok(d) => d,
                Err(Rejection::BadRequest(why) | Rejection::Conflict(why) | Rejection::Forbidden(why)) => {
                    let reason = format!("The {} phase's approval could not be requested: {why}", phase.id);
                    set_phase(run, &phase.id, json!({"status": "blocked", "reason": reason}));
                    return Err(Rejection::Conflict(reason));
                }
                Err(other) => return Err(other),
            };
            let id = match &decision.reply {
                crate::Reply::Approval(crate::command::approval::Reply::Requested { id, .. }) => id.clone(),
                _ => String::new(),
            };
            out.extend(decision.events);
            set_phase(run, &phase.id, json!({"status": "running", "approval_id": id}));
            Ok(Some(format!("Waiting for your approval of the {} phase", phase.id)))
        }
        Launch::Owner => {
            set_phase(run, &phase.id, json!({"status": "running", "owner": true}));
            Ok(Some(format!("Waiting for your acceptance of the {} phase", phase.id)))
        }
        Launch::Park(reason) => {
            set_phase(run, &phase.id, json!({"status": "blocked", "reason": reason}));
            Err(Rejection::Conflict(reason))
        }
    }
}

/// Moves a template run on from its receipts: done, stuck, or the phases that may start now are started. A phase that
/// cannot start yet blocks the run with its reason.
fn proceed(ctx: &mut Ctx<'_>, out: &mut Vec<NewEvent>, run: &mut Row, t: &Template) -> Result<(), Rejection> {
    let state = state_of(&run.cur);
    let receipts = receipts_of(&state);
    let done = phases_with(&state, "done");
    let running = phases_with(&state, "running");
    let mut waiting: Option<String> = None;
    match advance(t, &receipts, &done, &running) {
        Advance::Done => {
            let text = format!(
                "The {} workflow is done: {} verified.",
                t.id,
                t.done_requires.join(", ")
            );
            set_lane(ctx, out, run, t);
            pipeline::finish(ctx, out, run, RunStatus::Completed, &text, None);
            return Ok(());
        }
        Advance::Stuck(missing) => {
            let text = format!(
                "The {} workflow cannot go on: no phase can produce {}.",
                t.id,
                missing.join(", ")
            );
            set_lane(ctx, out, run, t);
            pipeline::finish(ctx, out, run, RunStatus::Blocked, &text, None);
            return Ok(());
        }
        Advance::Start(ids) => {
            for id in ids {
                let Some(phase) = t.phases.iter().find(|p| p.id == id) else {
                    continue;
                };
                // A launch that is refused writes nothing of its own: what it wrote before the refusal is dropped.
                let (mark, saved) = (out.len(), run.clone());
                match launch(ctx, out, run, t, phase) {
                    Ok(Some(why)) => waiting = Some(why),
                    Ok(None) => {}
                    Err(refused) => {
                        // Any refusal (no executor, a missing project policy, a step that cannot be rendered) blocks
                        // the run naming the phase, so the receipt just recorded is kept and nothing hangs running.
                        // A phase with no executor and an approval that could not be requested name it already.
                        out.truncate(mark);
                        *run = saved;
                        let reason = match (refused, launch_of(t, phase)) {
                            (Rejection::Conflict(reason), Launch::Park(_) | Launch::Approval) => reason,
                            (other, _) => format!(
                                "The {} phase of the {} workflow could not start: {}. The run waits here; nothing was \
                                 run in its place.",
                                phase.id,
                                t.id,
                                refusal_text(&other)
                            ),
                        };
                        set_phase(run, &phase.id, json!({"status": "blocked", "reason": reason}));
                        set_lane(ctx, out, run, t);
                        stop_steps(ctx, out, run);
                        pipeline::finish(ctx, out, run, RunStatus::Blocked, &reason, None);
                        return Ok(());
                    }
                }
            }
        }
    }
    set_lane(ctx, out, run, t);
    run.set("status", json!("running"));
    let summary = waiting.unwrap_or_else(|| {
        let running = phases_with(&state_of(&run.cur), "running");
        format!(
            "The {} workflow is running {}",
            t.id,
            running.into_iter().collect::<Vec<_>>().join(", ")
        )
    });
    run.set("summary", json!(summary));
    run.set("updated_at", json!(pipeline::v1_now(ctx.now)));
    run.put(out);
    Ok(())
}

/// A refusal as text, for a summary.
fn refusal_text(r: &Rejection) -> String {
    match r {
        Rejection::BadRequest(why) | Rejection::Forbidden(why) | Rejection::Conflict(why) => why.clone(),
        Rejection::NotFound => "something it needs was not found".into(),
        Rejection::RateLimited => "it was rate limited".into(),
    }
}

/// Stops the run's other work once it finished: its queued and running steps are cancelled (as an operator cancel
/// does), so a parallel phase's step neither runs nor comes back for a finished run, and their phases are marked
/// cancelled, so that after an owner retry they start again instead of waiting on a step that will never report.
fn stop_steps(ctx: &mut Ctx<'_>, out: &mut Vec<NewEvent>, run: &mut Row) {
    let steps = crate::engine::on_top(ctx, out, |ctx| ctx.view.steps_of_run(run.id()));
    let state = state_of(&run.cur);
    for active in steps
        .iter()
        .filter(|s| matches!(s.status(), Some(StepStatus::Queued | StepStatus::Running)))
    {
        let mut row = Row::of_step(active);
        row.set("status", json!("cancelled"));
        row.put(out);
        let phase = row.str(PHASE_FIELD).to_string();
        let current = phase_record(&state, &phase);
        if !phase.is_empty() && str_of(&current, "step_id") == active.id() && str_of(&current, "status") == "running" {
            set_phase(run, &phase, json!({"status": "cancelled", "step_id": active.id()}));
        }
    }
}

/// Fails the run at `phase` with `text`.
fn fail(ctx: &mut Ctx<'_>, out: &mut Vec<NewEvent>, run: &mut Row, t: &Template, text: &str) {
    set_lane(ctx, out, run, t);
    stop_steps(ctx, out, run);
    pipeline::finish(ctx, out, run, RunStatus::Failed, text, None);
}

/// The run's lane (and its card's) from its receipts ([`lane_of`]).
fn set_lane(ctx: &mut Ctx<'_>, out: &mut Vec<NewEvent>, run: &mut Row, t: &Template) {
    let mut state = state_of(&run.cur);
    let lane = lane_of(t, &receipts_of(&state), &phases_with(&state, "done"));
    state.insert("lane".into(), json!(lane));
    run.set(STATE_FIELD, Value::Object(state));
    run.put(out);
    let card_id = run.str("card_id").to_string();
    if card_id.is_empty() {
        return;
    }
    let stored = crate::engine::on_top(ctx, out, |ctx| {
        ctx.view.card(&card_id).and_then(|c| c.to_v1().as_object().cloned())
    });
    // Only the card's current run draws its lane: a run the card has moved on from changes nothing on it.
    let Some(stored) = stored.filter(|c| c.get("run_id").and_then(Value::as_str) == Some(run.id())) else {
        return;
    };
    let mut card = crate::engine::on_top(ctx, out, |ctx| pipeline::apply_lifecycle(ctx.view, stored.clone()));
    if card.get("lane").and_then(Value::as_str) == Some(lane.as_str()) {
        return;
    }
    card.insert("lane".into(), json!(lane));
    pipeline::put_card(ctx, out, &stored, card);
}

/// Starts a new template run (`pipeline::submit`): its first phases. The run row is already written.
pub fn start(ctx: &mut Ctx<'_>, out: &mut Vec<NewEvent>, run: &mut Row, t: &Template) -> Result<(), Rejection> {
    run.set(STATE_FIELD, json!({"phases": {}, "receipts": {}}));
    proceed(ctx, out, run, t)
}

/// A step of a template run finished (`pipeline::try_advance` on success, `failure_routing` on failure): its phase is
/// verified and recorded and the run moves on, or the run fails naming the phase. `None` for a run that is not on a
/// template, and for a follow-up answer on one (the pipeline's, as on every run).
pub fn on_step(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Result<Vec<NewEvent>, Rejection>> {
    let doc = run.to_v1().as_object().cloned().unwrap_or_default();
    let t = of_doc(&doc)?;
    let job = step.to_v1();
    let phase_id = job
        .get(PHASE_FIELD)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if phase_id.is_empty() && step.stage() == "answer" {
        return None;
    }
    let mut out = Vec::new();
    let mut row = Row::of_run(run);
    let Some(phase) = t.phases.iter().find(|p| p.id == phase_id) else {
        return Some(Ok(out));
    };
    // Only the phase's own step moves it: a stale step (one the phase no longer waits on) changes nothing.
    let current = phase_record(&state_of(&row.cur), &phase.id);
    if str_of(&current, "step_id") != step.id() || !matches!(str_of(&current, "status"), "running" | "failed") {
        return Some(Ok(out));
    }
    // A finished run moves only when the failed phase's own step was run again and succeeded now: never on a sibling
    // phase's step that was still under way when the run failed (an owner retry reopens the run first).
    let retried = row.str("status") == "failed"
        && str_of(&current, "status") == "failed"
        && step.status() == Some(StepStatus::Succeeded);
    if crate::entities::run::is_terminal_text(row.get("status").as_str()) && !retried {
        return Some(Ok(out));
    }
    let decided = (|| {
        match verify(phase, &job) {
            Ok(()) => {
                record(ctx, &mut row, phase, step.id());
                proceed(ctx, &mut out, &mut row, &t)?;
            }
            Err(why) => {
                set_phase(
                    &mut row,
                    &phase.id,
                    json!({"status": "failed", "step_id": step.id(), "reason": why}),
                );
                let summary = job
                    .get("result")
                    .and_then(|r| r.get("summary"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let text = format!(
                    "The {} phase of the {} workflow failed ({why}).\n{}",
                    phase.id,
                    t.id,
                    crate::plan::py::clip(summary, 2000)
                );
                fail(ctx, &mut out, &mut row, &t, &text);
            }
        }
        Ok(())
    })();
    Some(decided.map(|()| out))
}

/// A failed step of a template run (`failure_routing::try_on_failure`, first): an agent or review step that lost its
/// harness to an availability failure is retried while it has attempts left, as v1 retries one; any other failure
/// fails the run at the step's phase ([`on_step`]). Never a code repair: a template run has no repair cycle.
pub fn on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Result<Vec<NewEvent>, Rejection>> {
    if !is_template_run(run) {
        return None;
    }
    // A finished run retries nothing: a step that fails after it finished changes nothing.
    if crate::entities::run::is_terminal_text(run.to_v1().get("status").and_then(Value::as_str)) {
        return Some(Ok(Vec::new()));
    }
    let mut job = Row::of_step(step);
    let state = run.to_v1().as_object().map(state_of).unwrap_or_default();
    let current = phase_record(&state, job.str(PHASE_FIELD));
    // Only the phase's own step is retried (`failed` once the owner retried it); a stale one changes nothing.
    let own = str_of(&current, "step_id") == step.id() && matches!(str_of(&current, "status"), "running" | "failed");
    if own && matches!(step.stage(), "implement" | "review") {
        let category = job
            .get("result")
            .get("data")
            .and_then(|d| d.get("failure"))
            .and_then(|f| f.get("category"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let attempts_left = pipeline::int_or(&job.cur, "attempt", 0) < pipeline::int_or(&job.cur, "max_attempts", 0);
        if attempts_left && crate::failure_routing::AVAILABILITY.contains(&category.as_str()) {
            let mut out = Vec::new();
            let mut row = Row::of_run(run);
            return Some(
                crate::operator::retry_rows(ctx, &mut out, &mut row, &mut job, "harness_unavailable", false)
                    .map(|()| out),
            );
        }
    }
    on_step(ctx, run, step)
}

/// Resumes a template run whose phase approval was decided: accepted, the phase is recorded and the run moves on;
/// declined, expired or superseded, the run fails naming the phase. Nothing while it is pending. The approval counts
/// only when its payload names this run and phase: an accepted approval of anything else proves nothing here.
pub fn resume(ctx: &mut Ctx<'_>, run_id: &str) -> Result<Decision, Rejection> {
    let run = ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    let doc = run.to_v1().as_object().cloned().unwrap_or_default();
    let t = of_doc(&doc).ok_or(Rejection::NotFound)?;
    let mut out = Vec::new();
    let mut row = Row::of_run(&run);
    if crate::entities::run::is_terminal_text(row.get("status").as_str()) {
        return Ok(Decision::events(out));
    }
    let state = state_of(&row.cur);
    for phase in &t.phases {
        let current = phase_record(&state, &phase.id);
        let approval = str_of(&current, "approval_id").to_string();
        if approval.is_empty() || str_of(&current, "status") != "running" {
            continue;
        }
        let Some(record_doc) = ctx.view.entity(crate::entities::approval::KIND, &approval) else {
            continue;
        };
        let params = record_doc.get("payload").and_then(|p| p.get("params"));
        let bound = record_doc
            .get("payload")
            .and_then(|p| p.get("effect_type"))
            .and_then(Value::as_str)
            == Some(APPROVAL_EFFECT)
            && params.and_then(|p| p.get("run_id")).and_then(Value::as_str) == Some(run_id)
            && params.and_then(|p| p.get("phase")).and_then(Value::as_str) == Some(phase.id.as_str());
        if !bound {
            continue;
        }
        let status = record_doc
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match status.as_str() {
            // A consumed approval was accepted first (`command::approval`: only an accepted one is consumed).
            "accepted" | "consumed" => {
                record(ctx, &mut row, phase, &approval);
                proceed(ctx, &mut out, &mut row, &t)?;
                return Ok(Decision::events(out));
            }
            "declined" | "expired" | "superseded" => {
                set_phase(
                    &mut row,
                    &phase.id,
                    json!({"status": "failed", "approval_id": approval, "reason": status}),
                );
                let text = format!(
                    "The {} phase of the {} workflow was not approved ({status}).",
                    phase.id, t.id
                );
                fail(ctx, &mut out, &mut row, &t, &text);
                return Ok(Decision::events(out));
            }
            _ => {}
        }
    }
    Ok(Decision::events(out))
}

/// The run an owner's acceptance names: the run itself, or a card's current run.
pub fn run_of_target(view: &dyn crate::view::View, card_id: Option<&str>, run_id: Option<&str>) -> Option<String> {
    match (card_id.filter(|c| !c.is_empty()), run_id.filter(|r| !r.is_empty())) {
        (_, Some(run)) => Some(run.to_string()),
        (Some(card), None) => view
            .card(card)
            .and_then(|c| c.to_v1().get("run_id").and_then(Value::as_str).map(str::to_string))
            .filter(|r| !r.is_empty()),
        (None, None) => None,
    }
}

/// The owner's acceptance (or refusal) of a `human` phase of a template run: accepted, the phase's receipts are
/// recorded (by the owner, never a model) and the run moves on; refused, the run fails naming the phase. Only the
/// owner decides: `actor` is the authenticated submitter and is recorded.
pub fn accept(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    phase_id: &str,
    accepted: bool,
    actor: &str,
) -> Result<Decision, Rejection> {
    if !(actor == "owner" || actor.starts_with("owner:")) {
        return Err(Rejection::Forbidden("Only the owner accepts a workflow phase".into()));
    }
    let run = ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    let doc = run.to_v1().as_object().cloned().unwrap_or_default();
    let t = of_doc(&doc).ok_or(Rejection::NotFound)?;
    let phase = t
        .phases
        .iter()
        .find(|p| p.id == phase_id && launch_of(&t, p) == Launch::Owner)
        .ok_or_else(|| Rejection::BadRequest("No such owner phase in this workflow".into()))?;
    let mut row = Row::of_run(&run);
    let current = phase_record(&state_of(&row.cur), phase_id);
    let waiting =
        str_of(&current, "status") == "running" && !crate::entities::run::is_terminal_text(row.get("status").as_str());
    if !waiting {
        return Err(Rejection::Conflict(
            "That phase is not waiting for your acceptance".into(),
        ));
    }
    let mut out = Vec::new();
    if accepted {
        record(ctx, &mut row, phase, actor);
        proceed(ctx, &mut out, &mut row, &t)?;
    } else {
        set_phase(
            &mut row,
            phase_id,
            json!({"status": "failed", "reason": "refused by the owner", "by": actor}),
        );
        let text = format!("You did not accept the {phase_id} phase of the {} workflow.", t.id);
        fail(ctx, &mut out, &mut row, &t, &text);
    }
    let mut d = Decision::events(out);
    d.reply = crate::Reply::V1(json!({"ok": true, "run_id": run_id, "phase": phase_id, "accepted": accepted}));
    Ok(d)
}

/// The template run whose phase approval `approval_id` decides, from the approval's payload.
pub fn runs_of_approval(view: &dyn crate::view::View, approval_id: &str) -> Option<String> {
    let doc = view.entity(crate::entities::approval::KIND, approval_id)?;
    let payload = doc.get("payload")?;
    if payload.get("effect_type").and_then(Value::as_str) != Some(APPROVAL_EFFECT) {
        return None;
    }
    payload.get("params")?.get("run_id")?.as_str().map(str::to_string)
}

/// The lane of a template run (a v1 run dict) from its receipts ([`lane_of`]); `None` for a run not on a template. An
/// owner retry of a templated card puts it here, never in a standard-pipeline lane.
pub fn lane_of_run(run: &Map<String, Value>) -> Option<String> {
    let t = of_doc(run)?;
    let state = state_of(run);
    Some(lane_of(&t, &receipts_of(&state), &phases_with(&state, "done")))
}

/// The step a template run's review checks (`stage == review` with a [`PHASE_FIELD`]): the newest succeeded step it
/// depends on that reports a source head, i.e. the phase that produced the receipt the review requires (an
/// implementer's checkpoint, a test's tested head). `None` for any other step and for a review that depends on no
/// such step: the newest succeeded test is then v1's choice (`pipeline::expected_commit`, `sched::workspace`).
pub fn review_source<'j>(job: &Map<String, Value>, jobs: &'j [Value]) -> Option<&'j Value> {
    if job.get("stage").and_then(Value::as_str) != Some("review") || str_of(job, PHASE_FIELD).is_empty() {
        return None;
    }
    let deps: Vec<&str> = job
        .get("depends_on")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    jobs.iter().rev().find(|j| {
        j.get("id").and_then(Value::as_str).is_some_and(|id| deps.contains(&id))
            && j.get("status").and_then(Value::as_str) == Some("succeeded")
            && j.pointer("/result/data/git/head")
                .and_then(Value::as_str)
                .is_some_and(|h| !h.is_empty())
    })
}

/// The fallback for a missed approval reaction (`System::Tick`, flag on): every template run still waiting on a phase
/// approval that is no longer pending is resumed ([`resume`]), as the card family's reaction to `approval.decided` or
/// `approval.expired` would have. Nothing for a run whose approvals are all pending.
pub fn sweep(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    let mut out = Vec::new();
    if !ctx.flags.on(kordlet_types::Flag::WorkflowTemplates) {
        return out;
    }
    let runs: Vec<String> = ctx
        .view
        .nonterminal_runs()
        .iter()
        .filter(|r| is_template_run(r))
        .filter(|r| {
            let state = r.to_v1().as_object().map(state_of).unwrap_or_default();
            state
                .get("phases")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(_, p)| p.as_object())
                .filter(|p| str_of(p, "status") == "running")
                .map(|p| str_of(p, "approval_id"))
                .filter(|id| !id.is_empty())
                .any(|id| {
                    ctx.view
                        .entity(crate::entities::approval::KIND, id)
                        .is_some_and(|a| a.get("status").and_then(Value::as_str) != Some("pending"))
                })
        })
        .map(|r| r.id().to_string())
        .collect();
    for run_id in runs {
        if let Ok(d) = crate::engine::on_top(ctx, &out, |ctx| resume(ctx, &run_id)) {
            out.extend(d.events);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::template::{BUILTIN, builtin, parse};

    /// Runs a template to the end in the simulator: each started phase produces its receipts.
    fn simulate(t: &Template) -> (Advance, usize) {
        let mut receipts = BTreeSet::new();
        let mut done = BTreeSet::new();
        for step in 0..100 {
            match advance(t, &receipts, &done, &BTreeSet::new()) {
                Advance::Start(phases) => {
                    for id in phases {
                        let p = t.phases.iter().find(|p| p.id == id).unwrap();
                        receipts.extend(p.produces.iter().cloned());
                        done.insert(id);
                    }
                }
                other => return (other, step),
            }
        }
        (Advance::Stuck(vec!["loop".into()]), 100)
    }

    #[test]
    fn each_template_completes_with_its_required_receipts() {
        for (id, text) in BUILTIN {
            let t = parse(text).unwrap();
            let (end, steps) = simulate(&t);
            assert_eq!(end, Advance::Done, "{id}");
            assert!(steps >= 1);
        }
    }

    #[test]
    fn a_missing_receipt_leaves_the_run_stuck_never_done() {
        let t = builtin("ops-change").unwrap();
        // Every phase ran, but the read-back produced no postcondition.
        let receipts: BTreeSet<String> = ["facts", "effect_plan", "rollback_point", "permit", "effect_receipt"]
            .into_iter()
            .map(String::from)
            .collect();
        let done: BTreeSet<String> = t.phases.iter().map(|p| p.id.clone()).collect();
        assert_eq!(
            advance(&t, &receipts, &done, &BTreeSet::new()),
            Advance::Stuck(vec!["postcondition".into(), "preservation".into()])
        );
        assert_eq!(
            lane_of(&t, &receipts, &done),
            "verify",
            "a stuck run is never drawn in done"
        );
        assert_eq!(lane_of(&t, &BTreeSet::new(), &BTreeSet::new()), "observe");
        // A running phase is never started twice.
        let running: BTreeSet<String> = ["observe".to_string()].into();
        assert_eq!(
            advance(&t, &BTreeSet::new(), &BTreeSet::new(), &running),
            Advance::Start(vec![])
        );
    }

    // --- runs on a template ---------------------------------------------------------------------------------------

    use crate::approval::{Channel, Principal};
    use crate::engine::Command;
    use crate::pipeline::testing::{World, tests_ok};
    use crate::view::View;
    use kordlet_types::{Envelope, Flag, Flags};

    fn flagged() -> World {
        let mut w = World::new();
        w.flags = Flags::from_iter([Flag::WorkflowTemplates]);
        w
    }

    fn submit(w: &mut World, template: &str) -> Result<Decision, Rejection> {
        let mut body = json!({"project": "demo", "idea": "Check the login page", "idempotency_key": "one"});
        if !template.is_empty() {
            body["template"] = json!(template);
        }
        w.decide(Command::Run(crate::command::run::Cmd::Submit {
            body: body.as_object().cloned().unwrap_or_default(),
            terminal_permissions: None,
            lane_context: None,
        }))
    }

    fn run_on(w: &mut World, template: &str) -> String {
        let d = submit(w, template).expect("submitted");
        match d.reply {
            crate::Reply::V1(v) => v["id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        }
    }

    fn doc(w: &World, run_id: &str) -> Value {
        w.run(run_id).to_v1()
    }

    fn phase_of(w: &World, run_id: &str, phase: &str) -> Value {
        doc(w, run_id)[STATE_FIELD]["phases"][phase].clone()
    }

    fn receipts(w: &World, run_id: &str) -> Vec<String> {
        doc(w, run_id)[STATE_FIELD]["receipts"]
            .as_object()
            .map(|r| r.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// A template whose phases all have an executor: a build, an approval, an implementer, a review, the owner.
    fn gated() -> Template {
        let t = parse(
            r#"id = "gated"
version = 1
lanes = ["inbox", "build", "approve", "implement", "review", "accept", "done"]
done_requires = ["review_receipt", "acceptance"]
[[phase]]
id = "build"
kind = "gate.command"
role = "trusted_commands"
lane = "build"
verifier = "exit_codes"
produces = ["build_receipt"]
[[phase]]
id = "permit"
kind = "gate.approval"
role = "owner"
lane = "approve"
tier = "T2"
verifier = "approval_record"
requires = ["build_receipt"]
produces = ["permit"]
[[phase]]
id = "patch"
kind = "agent"
role = "implementer"
lane = "implement"
verifier = "worktree_diff"
requires = ["permit"]
produces = ["checkpoint"]
[[phase]]
id = "check"
kind = "gate.review"
role = "reviewer"
lane = "review"
verifier = "review_schema"
requires = ["checkpoint"]
produces = ["review_receipt"]
[[phase]]
id = "accept"
kind = "human"
role = "owner"
lane = "accept"
verifier = "acceptance_record"
requires = ["review_receipt"]
produces = ["acceptance"]
"#,
        )
        .unwrap();
        registered::register(t.clone());
        t
    }

    fn approval_of(w: &World, run_id: &str, phase: &str) -> String {
        phase_of(w, run_id, phase)["approval_id"].as_str().unwrap().to_string()
    }

    fn decided(w: &World, id: &str, kind: &str) -> Envelope {
        Envelope {
            seq: 1,
            v1_cursor: None,
            id: "e1".into(),
            ts: w.now,
            stream: format!("approval:{id}"),
            stream_rev: 2,
            kind: kind.into(),
            ver: 1,
            actor: "owner".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"id": id}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        }
    }

    /// The owner decides the phase approval and the card family's reaction resumes the run.
    fn decide_approval(w: &mut World, run_id: &str, phase: &str, accepted: bool) {
        let id = approval_of(w, run_id, phase);
        w.decide(Command::Approval(crate::command::approval::Cmd::Decide {
            id: id.clone(),
            accepted,
            principal: Principal::Owner(Channel::Web),
            assertion: None,
        }))
        .expect("decided");
        let envelope = decided(w, &id, "approval.decided");
        let (flags, config) = (w.flags.clone(), w.config.clone());
        let subs = crate::command::card::react(&w.view, std::slice::from_ref(&envelope), w.now, &flags, &config);
        assert_eq!(subs.len(), 1, "one resume of the run");
        assert!(
            matches!(&subs[0].command, Command::Card(crate::command::card::Cmd::WorkflowResume { run_id: r }) if r == run_id)
        );
        let d = crate::engine::decide(&mut w.ctx(), subs[0].clone()).unwrap();
        w.commit(&d);
    }

    fn accept_cmd(run_id: &str, phase: &str, accepted: bool, actor: &str) -> Command {
        Command::Card(crate::command::card::Cmd::WorkflowAccept {
            card_id: None,
            run_id: Some(run_id.into()),
            phase: phase.into(),
            accepted,
            actor: actor.into(),
        })
    }

    /// Decides `command` submitted by `actor`.
    fn decide_as(w: &mut World, command: Command, actor: &str) -> Result<Decision, Rejection> {
        let d = crate::engine::decide(
            &mut w.ctx(),
            crate::engine::Submission::new(command, crate::Actor::new(actor)),
        )?;
        w.commit(&d);
        Ok(d)
    }

    /// An implementer's result with a checkpoint that changed its base.
    fn patched() -> Value {
        json!({"ok": true, "summary": "Patched",
            "data": {"git": {"base_commit": crate::pipeline::testing::A40, "head": crate::pipeline::testing::B40,
                "bundle": "patch.bundle"}}})
    }

    /// Two gates that run beside each other.
    fn pair() -> Template {
        let t = parse(
            r#"id = "pair"
version = 1
lanes = ["inbox", "check", "done"]
done_requires = ["unit_receipt", "lint_receipt"]
[[phase]]
id = "unit"
kind = "gate.command"
role = "trusted_commands"
lane = "check"
verifier = "exit_codes"
produces = ["unit_receipt"]
[[phase]]
id = "lint"
kind = "gate.command"
role = "trusted_commands"
lane = "check"
verifier = "exit_codes"
produces = ["lint_receipt"]
"#,
        )
        .unwrap();
        registered::register(t.clone());
        t
    }

    fn step_of_phase(w: &World, run_id: &str, phase: &str) -> Step {
        w.steps(run_id)
            .into_iter()
            .rfind(|s| s.to_v1()[PHASE_FIELD] == phase)
            .unwrap_or_else(|| panic!("no {phase} step"))
    }

    fn set_step_status(w: &mut World, step: &Step, status: &str) {
        let mut row = Row::of_step(step);
        row.set("status", json!(status));
        let mut out = Vec::new();
        row.put(&mut out);
        w.apply(&out);
    }

    #[test]
    fn a_sibling_step_that_finishes_after_the_run_failed_never_revives_it() {
        let mut w = flagged();
        pair();
        let run_id = run_on(&mut w, "pair");
        let (unit, lint) = (step_of_phase(&w, &run_id, "unit"), step_of_phase(&w, &run_id, "lint"));
        set_step_status(&mut w, &lint, "running");
        w.finish(unit.id(), json!({"ok": false, "summary": "2 tests failed"}));
        assert_eq!(doc(&w, &run_id)["status"], "failed");
        // The sibling still under way was stopped with the run, and its phase will start again after a retry.
        assert_eq!(w.view.step(lint.id()).unwrap().status(), Some(StepStatus::Cancelled));
        assert_eq!(phase_of(&w, &run_id, "lint")["status"], "cancelled");
        // Its late success changes nothing: the run stays failed and nothing restarts without the owner.
        w.finish(lint.id(), tests_ok());
        assert_eq!(doc(&w, &run_id)["status"], "failed");
        assert!(receipts(&w, &run_id).is_empty());
        assert_eq!(w.steps(&run_id).len(), 2);
        // A failure of a finished run's step is not retried either.
        let mut w2 = flagged();
        w2.project_mut().insert("max_attempts".into(), json!(2));
        gated();
        let gated_run = run_on(&mut w2, "gated");
        let build = w2.step_of(&gated_run, "test");
        w2.finish(build.id(), tests_ok());
        decide_approval(&mut w2, &gated_run, "permit", true);
        let patch = w2.step_of(&gated_run, "implement");
        let mut finished = Row::of_run(&w2.run(&gated_run));
        finished.set("status", json!("failed"));
        let mut out = Vec::new();
        finished.put(&mut out);
        w2.apply(&out);
        w2.finish(
            patch.id(),
            json!({"ok": false, "summary": "quota", "data": {"failure": {"category": "quota"}}}),
        );
        assert_ne!(w2.view.step(patch.id()).unwrap().status(), Some(StepStatus::Queued));
        // The owner's retry reopens the run: the retried phase is verified and the stopped one starts again.
        let retried = crate::operator::retry(
            &mut w.ctx(),
            &run_id,
            json!({"job_id": unit.id(), "idempotency_key": "retry-1"})
                .as_object()
                .unwrap(),
        )
        .expect("retried");
        w.commit(&retried);
        assert_eq!(doc(&w, &run_id)["status"], "running");
        w.finish(unit.id(), tests_ok());
        assert_eq!(receipts(&w, &run_id), ["unit_receipt"]);
        let again = step_of_phase(&w, &run_id, "lint");
        assert_ne!(again.id(), lint.id(), "a fresh step for the stopped phase");
        w.finish(again.id(), tests_ok());
        assert_eq!(doc(&w, &run_id)["status"], "completed");
    }

    #[test]
    fn a_review_after_an_implementer_checks_the_implementers_checkpoint() {
        let mut w = flagged();
        gated();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        decide_approval(&mut w, &run_id, "permit", true);
        let patch = w.step_of(&run_id, "implement");
        w.finish(patch.id(), patched());
        let review = w.step_of(&run_id, "review");
        let job = review.to_v1().as_object().cloned().unwrap();
        // The build's tested head is the base, not the patch: the review checks the patch.
        assert_eq!(
            crate::pipeline::expected_commit(&w.view, &job),
            json!(crate::pipeline::testing::B40)
        );
        match crate::sched::workspace::workspace_of(&w.view, &w.config, &review) {
            crate::sched::workspace::WorkspaceDecision::Ready(ws) => {
                assert_eq!(ws["expected_commit"], json!(crate::pipeline::testing::B40));
                assert_eq!(ws["bundles"], json!(["patch.bundle"]));
            }
            other => panic!("{other:?}"),
        }
        // A run's other steps keep v1's choice: the newest succeeded test.
        assert_eq!(review_source(&build.to_v1().as_object().cloned().unwrap(), &[]), None);
    }

    #[test]
    fn a_phase_that_cannot_start_blocks_the_run_naming_it() {
        let mut w = flagged();
        gated();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        // The project is gone when the approved phase would start: the run is blocked, not left running.
        w.config.projects.remove("demo");
        decide_approval(&mut w, &run_id, "permit", true);
        let run = doc(&w, &run_id);
        assert_eq!(run["status"], "blocked");
        let summary = run["summary"].as_str().unwrap();
        assert!(
            summary.contains("The patch phase of the gated workflow could not start"),
            "{summary}"
        );
        assert_eq!(phase_of(&w, &run_id, "patch")["status"], "blocked");
        assert_eq!(
            receipts(&w, &run_id),
            ["build_receipt", "permit"],
            "the approval is kept"
        );
        assert_eq!(w.steps(&run_id).len(), 1, "nothing ran in its place");
    }

    #[test]
    fn a_decided_approval_whose_reaction_was_missed_resumes_on_the_tick() {
        let mut w = flagged();
        gated();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        let tick = || Command::System(crate::command::system::Cmd::Tick);
        // Pending: the tick resumes nothing.
        w.decide(tick()).unwrap();
        assert_eq!(phase_of(&w, &run_id, "permit")["status"], "running");
        // Decided with no reaction: the tick resumes the run.
        let id = approval_of(&w, &run_id, "permit");
        w.decide(Command::Approval(crate::command::approval::Cmd::Decide {
            id,
            accepted: true,
            principal: Principal::Owner(Channel::Web),
            assertion: None,
        }))
        .unwrap();
        w.decide(tick()).unwrap();
        assert_eq!(receipts(&w, &run_id), ["build_receipt", "permit"]);
        assert_eq!(w.step_of(&run_id, "implement").to_v1()[PHASE_FIELD], "patch");
        // With the flag off the tick sweeps nothing.
        let mut off = World::new();
        assert!(sweep(&mut off.ctx()).is_empty());
    }

    #[test]
    fn with_the_flag_off_a_template_field_is_ignored_as_v1_does() {
        let mut parity = World::new();
        let expected = format!("{:?}", submit(&mut parity, "").unwrap());
        for template in [json!("research"), json!("nonesuch"), json!(7), json!({"id": "x"})] {
            let mut w = World::new();
            let body = json!({"project": "demo", "idea": "Check the login page", "idempotency_key": "one",
                "template": template});
            let d = w
                .decide(Command::Run(crate::command::run::Cmd::Submit {
                    body: body.as_object().cloned().unwrap_or_default(),
                    terminal_permissions: None,
                    lane_context: None,
                }))
                .unwrap_or_else(|e| panic!("{template}: {e:?}"));
            assert_eq!(format!("{d:?}"), expected, "{template}");
        }
        let d = World::new()
            .decide(Command::Card(crate::command::card::Cmd::Create {
                body: json!({"project": "demo", "description": "Visual QA", "template": 7})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                actor: "owner".into(),
                terminal_permissions: Map::new(),
            }))
            .expect("created");
        match d.reply {
            crate::Reply::V1(v) => assert!(v.get(TEMPLATE_FIELD).is_none(), "{v}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_acceptance_counts_only_as_its_submitter() {
        let mut w = flagged();
        gated();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        decide_approval(&mut w, &run_id, "permit", true);
        let patch = w.step_of(&run_id, "implement");
        w.finish(patch.id(), patched());
        let review = w.step_of(&run_id, "review");
        w.finish(review.id(), json!({"ok": true, "summary": "{\"approved\": true}"}));
        // A command that names the owner is refused when someone else submits it.
        for submitter in ["system", "brain:x", "node:alpha"] {
            assert!(
                matches!(
                    decide_as(&mut w, accept_cmd(&run_id, "accept", true, "owner"), submitter),
                    Err(Rejection::Forbidden(_))
                ),
                "{submitter}"
            );
        }
        assert_eq!(doc(&w, &run_id)["status"], "running");
        decide_as(&mut w, accept_cmd(&run_id, "accept", true, "owner:web"), "owner:web").unwrap();
        assert_eq!(doc(&w, &run_id)["status"], "completed");
        assert_eq!(
            doc(&w, &run_id)[STATE_FIELD]["receipts"]["acceptance"]["ref"],
            "owner:web"
        );
    }

    #[test]
    fn a_checkpoint_that_is_its_base_is_no_source_change() {
        let t = gated();
        let patch = t.phases.iter().find(|p| p.id == "patch").unwrap();
        let (a, b) = (crate::pipeline::testing::A40, crate::pipeline::testing::B40);
        let job = |base: &str, head: &str| json!({"result": {"ok": true, "data": {"git": {"base_commit": base, "head": head}}}});
        assert!(verify(patch, &job(a, a)).unwrap_err().contains("no source change"));
        assert!(verify(patch, &job("", b)).unwrap_err().contains("no source change"));
        assert!(verify(patch, &job(a, b)).is_ok());
    }

    #[test]
    fn an_owner_retry_keeps_a_templated_card_on_its_templates_lanes() {
        let mut w = flagged();
        let d = w
            .decide(Command::Card(crate::command::card::Cmd::Create {
                body: json!({"project": "demo", "description": "Visual QA of the login page", "template": "qa-visual"})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                actor: "owner".into(),
                terminal_permissions: Map::new(),
            }))
            .unwrap();
        let card_id = match d.reply {
            crate::Reply::V1(v) => v["id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };
        let run_id = w.view.card(&card_id).unwrap().to_v1()["run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), json!({"ok": false, "summary": "2 tests failed"}));
        assert_eq!(doc(&w, &run_id)["status"], "failed");
        let retried = crate::operator::retry(
            &mut w.ctx(),
            &run_id,
            json!({"job_id": build.id(), "idempotency_key": "retry-1"})
                .as_object()
                .unwrap(),
        )
        .expect("retried");
        w.commit(&retried);
        let card = w.view.card(&card_id).unwrap().to_v1();
        assert_eq!(
            (&card["lane"], &card["requested_lane"]),
            (&json!("build"), &json!("build"))
        );
        assert_eq!(doc(&w, &run_id)["status"], "running");
        // A run the card has moved on from no longer draws its lane.
        let mut moved = Row::stored(crate::entities::card::KIND, card.clone());
        moved.set("run_id", json!("another-run"));
        let mut out = Vec::new();
        moved.put(&mut out);
        w.apply(&out);
        w.finish(build.id(), tests_ok());
        assert_eq!(doc(&w, &run_id)[STATE_FIELD]["lane"], "capture");
        assert_eq!(w.view.card(&card_id).unwrap().to_v1()["lane"], "build");
    }

    #[test]
    fn a_code_change_run_and_every_run_without_a_template_is_the_parity_pipeline() {
        let mut parity = World::new();
        let expected = format!("{:?}", submit(&mut parity, "").unwrap());
        for (mut w, template) in [(flagged(), ""), (flagged(), PARITY), (World::new(), PARITY)] {
            assert_eq!(
                format!("{:?}", submit(&mut w, template).unwrap()),
                expected,
                "{template}"
            );
        }
        // With the flag an unknown template is refused.
        assert!(matches!(
            submit(&mut flagged(), "nonesuch"),
            Err(Rejection::BadRequest(_))
        ));
        assert!(matches!(
            checked(&flagged().ctx(), Some(&json!(7))),
            Err(Rejection::BadRequest(_))
        ));
    }

    #[test]
    fn a_run_parks_at_its_first_phase_that_has_no_executor_naming_it() {
        for (template, phase, lane) in [
            ("research", "gather", "gather"),
            ("ops-change", "observe", "observe"),
            ("experiment", "hypothesise", "design"),
        ] {
            let mut w = flagged();
            let run_id = run_on(&mut w, template);
            let run = doc(&w, &run_id);
            assert_eq!(run["status"], "blocked", "{template}");
            let summary = run["summary"].as_str().unwrap();
            assert!(
                summary.contains(&format!("The {phase} phase of the {template} workflow"))
                    && summary.contains("no executor"),
                "{summary}"
            );
            assert_eq!(phase_of(&w, &run_id, phase)["status"], "blocked");
            assert_eq!(run[STATE_FIELD]["lane"], lane);
            assert_eq!(run[TEMPLATE_FIELD], template);
            assert!(w.steps(&run_id).is_empty(), "nothing ran in its place");
            assert!(receipts(&w, &run_id).is_empty());
        }
    }

    #[test]
    fn qa_visual_builds_with_the_trusted_tests_then_parks_at_capture() {
        let mut w = flagged();
        let run_id = run_on(&mut w, "qa-visual");
        assert_eq!(doc(&w, &run_id)["status"], "running");
        let build = w.step_of(&run_id, "test");
        assert_eq!(build.to_v1()[PHASE_FIELD], "build");
        assert_eq!(build.prompt.as_deref(), Some(pipeline::TEST_PROMPT));
        assert_eq!(doc(&w, &run_id)[STATE_FIELD]["lane"], "build");
        w.finish(build.id(), tests_ok());
        assert_eq!(receipts(&w, &run_id), ["build_receipt"]);
        let receipt = &doc(&w, &run_id)[STATE_FIELD]["receipts"]["build_receipt"];
        assert_eq!(
            (&receipt["phase"], &receipt["ref"]),
            (&json!("build"), &json!(build.id()))
        );
        let run = doc(&w, &run_id);
        assert_eq!(run["status"], "blocked");
        assert!(run["summary"].as_str().unwrap().contains("screenshot capture executor"));
        assert_eq!(run[STATE_FIELD]["lane"], "capture");
        assert_eq!(w.steps(&run_id).len(), 1, "no review without screenshots");
    }

    #[test]
    fn a_step_without_its_evidence_fails_the_phase_and_records_no_receipt() {
        let mut w = flagged();
        let run_id = run_on(&mut w, "qa-visual");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), json!({"ok": true, "summary": "Tests pass"}));
        let run = doc(&w, &run_id);
        assert_eq!(run["status"], "failed");
        assert!(run["summary"].as_str().unwrap().contains("no exit-code evidence"));
        assert!(receipts(&w, &run_id).is_empty());
        assert_eq!(phase_of(&w, &run_id, "build")["status"], "failed");
        // A failed test is never repaired on a template run: the run fails at the phase.
        let mut w = flagged();
        let run_id = run_on(&mut w, "qa-visual");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), json!({"ok": false, "summary": "2 tests failed"}));
        assert_eq!(doc(&w, &run_id)["status"], "failed");
        assert_eq!(w.steps(&run_id).len(), 1, "no implement repair");
        // The verifiers read evidence, never the worker's word.
        let t = gated();
        let phase = |id: &str| t.phases.iter().find(|p| p.id == id).unwrap().clone();
        for (p, job, why) in [
            (
                phase("check"),
                json!({"result": {"ok": true, "summary": "{\"approved\": false}"}}),
                "did not approve",
            ),
            (
                phase("check"),
                json!({"result": {"ok": true, "summary": "Looks fine to me"}}),
                "did not approve",
            ),
            (
                phase("build"),
                json!({"result": {"ok": true, "data": {"commands": [{"returncode": 1}]}}}),
                "exit 0",
            ),
            (
                phase("patch"),
                json!({"result": {"ok": true, "data": {"git": {"head": "main"}}}}),
                "checkpoint",
            ),
            (phase("accept"), json!({"result": {"ok": true}}), "no step evidence"),
        ] {
            assert!(verify(&p, &job).unwrap_err().contains(why), "{}", p.id);
        }
        assert!(
            verify(
                &phase("check"),
                &json!({"result": {"ok": true, "summary": "{\"approved\": true}"}})
            )
            .is_ok()
        );
    }

    #[test]
    fn an_approval_phase_waits_for_the_owner_and_done_comes_only_from_receipts() {
        let mut w = flagged();
        gated();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        // The approval is requested through the tiers, bound to this run and phase.
        let id = approval_of(&w, &run_id, "permit");
        let approval = w.view.entity(crate::entities::approval::KIND, &id).unwrap();
        assert_eq!(approval["tier"], "T2");
        assert_eq!(approval["payload"]["effect_type"], APPROVAL_EFFECT);
        assert_eq!(approval["payload"]["params"]["phase"], "permit");
        assert_eq!(runs_of_approval(&w.view, &id).as_deref(), Some(run_id.as_str()));
        assert_eq!(
            doc(&w, &run_id)["summary"],
            "Waiting for your approval of the permit phase"
        );
        assert_eq!(doc(&w, &run_id)[STATE_FIELD]["lane"], "approve");
        // A resume while it is pending changes nothing.
        let pending = w
            .decide(Command::Card(crate::command::card::Cmd::WorkflowResume {
                run_id: run_id.clone(),
            }))
            .unwrap();
        assert!(pending.events.is_empty());
        decide_approval(&mut w, &run_id, "permit", true);
        assert_eq!(receipts(&w, &run_id), ["build_receipt", "permit"]);
        let patch = w.step_of(&run_id, "implement");
        assert_eq!(patch.to_v1()[PHASE_FIELD], "patch");
        assert!(
            patch
                .prompt
                .as_deref()
                .unwrap()
                .contains("This is the patch phase of the gated workflow")
        );
        w.finish(patch.id(), patched());
        let review = w.step_of(&run_id, "review");
        assert_eq!(review.depends_on.get().cloned(), Some(vec![patch.id().to_string()]));
        w.finish(
            review.id(),
            json!({"ok": true, "summary": "{\"approved\": true, \"summary\": \"fine\"}"}),
        );
        assert_eq!(doc(&w, &run_id)["status"], "running", "not done without the acceptance");
        assert_eq!(
            doc(&w, &run_id)["summary"],
            "Waiting for your acceptance of the accept phase"
        );
        // Only the owner accepts, and only a phase that waits.
        for actor in ["brain", "agent:x", "system"] {
            assert!(matches!(
                w.decide(accept_cmd(&run_id, "accept", true, actor)),
                Err(Rejection::Forbidden(_))
            ));
        }
        assert!(matches!(
            w.decide(accept_cmd(&run_id, "check", true, "owner")),
            Err(Rejection::BadRequest(_))
        ));
        w.decide(accept_cmd(&run_id, "accept", true, "owner")).unwrap();
        let run = doc(&w, &run_id);
        assert_eq!(run["status"], "completed");
        assert_eq!(run[STATE_FIELD]["lane"], "done");
        assert_eq!(run[STATE_FIELD]["receipts"]["acceptance"]["ref"], "owner");
        assert!(matches!(
            w.decide(accept_cmd(&run_id, "accept", true, "owner")),
            Err(Rejection::Conflict(_))
        ));
    }

    #[test]
    fn a_declined_approval_or_a_refused_acceptance_fails_the_run_at_its_phase() {
        let mut w = flagged();
        gated();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        decide_approval(&mut w, &run_id, "permit", false);
        let run = doc(&w, &run_id);
        assert_eq!(run["status"], "failed");
        assert!(
            run["summary"]
                .as_str()
                .unwrap()
                .contains("permit phase of the gated workflow was not approved")
        );
        assert_eq!(receipts(&w, &run_id), ["build_receipt"]);
        // The owner's refusal.
        let mut w = flagged();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        decide_approval(&mut w, &run_id, "permit", true);
        let patch = w.step_of(&run_id, "implement");
        w.finish(patch.id(), patched());
        let review = w.step_of(&run_id, "review");
        w.finish(review.id(), json!({"ok": true, "summary": "{\"approved\": true}"}));
        decide_as(&mut w, accept_cmd(&run_id, "accept", false, "owner:web"), "owner:web").unwrap();
        let run = doc(&w, &run_id);
        assert_eq!(run["status"], "failed");
        assert!(!receipts(&w, &run_id).contains(&"acceptance".to_string()));
        // Another approval (not a phase approval) resumes nothing, and with the flag off nothing reacts.
        let envelope = decided(&w, "ap-other", "approval.decided");
        let (flags, config) = (w.flags.clone(), w.config.clone());
        assert!(
            crate::command::card::react(&w.view, std::slice::from_ref(&envelope), w.now, &flags, &config).is_empty()
        );
        let id = phase_of(&w, &run_id, "permit")["ref"].as_str().unwrap().to_string();
        assert!(runs_of_approval(&w.view, &id).is_some());
        let envelope = decided(&w, &id, "approval.decided");
        assert!(crate::command::card::react(&w.view, &[envelope], w.now, &Flags::none(), &config).is_empty());
    }

    #[test]
    fn an_unavailable_harness_is_retried_and_another_failure_fails_the_phase() {
        let mut w = flagged();
        w.project_mut().insert("max_attempts".into(), json!(2));
        gated();
        let run_id = run_on(&mut w, "gated");
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        decide_approval(&mut w, &run_id, "permit", true);
        let patch = w.step_of(&run_id, "implement");
        w.finish(
            patch.id(),
            json!({"ok": false, "summary": "quota", "data": {"failure": {"category": "quota"}}}),
        );
        assert_eq!(w.step_of(&run_id, "implement").status(), Some(StepStatus::Queued));
        assert_eq!(doc(&w, &run_id)["status"], "running");
        w.finish(patch.id(), json!({"ok": false, "summary": "It broke"}));
        let run = doc(&w, &run_id);
        assert_eq!(run["status"], "failed");
        assert!(
            run["summary"]
                .as_str()
                .unwrap()
                .contains("The patch phase of the gated workflow failed")
        );
    }

    #[test]
    fn a_templated_card_runs_on_its_templates_lanes_and_moves_only_on_receipts() {
        let create = |template: &str| {
            Command::Card(crate::command::card::Cmd::Create {
                body: json!({"project": "demo", "description": "Visual QA of the login page", "template": template})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                actor: "owner".into(),
                terminal_permissions: Map::new(),
            })
        };
        let mut w = flagged();
        let d = w.decide(create("qa-visual")).unwrap();
        let card_id = match d.reply {
            crate::Reply::V1(v) => v["id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };
        let public = |w: &World| {
            let raw = crate::board::card::raw_in(&w.view, &card_id).unwrap();
            crate::board::card::public_pure_on(&w.view, &w.config, w.now, raw).unwrap()
        };
        let card = public(&w);
        assert_eq!(card[TEMPLATE_FIELD], "qa-visual");
        assert_eq!(card["lane"], "build");
        let run_id = card["run_id"].as_str().unwrap().to_string();
        assert_eq!(doc(&w, &run_id)[TEMPLATE_FIELD], "qa-visual");
        assert_eq!(card["available_transitions"], json!([]));
        let board = crate::board::card::board_listing(
            &w.view,
            &w.config,
            w.now,
            &crate::board::card::BoardQuery::default(),
            &[],
            &|_| crate::board::card::PublicInputs::default(),
        )
        .unwrap();
        assert_eq!(
            board["lanes"],
            json!([
                "backlog",
                "plan",
                "implement",
                "test",
                "review",
                "build",
                "capture",
                "accept",
                "done"
            ])
        );
        let mv = |lane: &str| {
            Command::Card(crate::command::card::Cmd::Move {
                card_id: card_id.clone(),
                body: json!({"lane": lane}).as_object().cloned().unwrap_or_default(),
            })
        };
        assert!(matches!(w.decide(mv("test")), Err(Rejection::Conflict(_))));
        let build = w.step_of(&run_id, "test");
        w.finish(build.id(), tests_ok());
        let card = public(&w);
        assert_eq!(
            (card["lane"].as_str(), card["status"].as_str()),
            (Some("capture"), Some("blocked"))
        );
        assert_eq!(card["available_transitions"], json!(["backlog", "plan"]));
        assert!(matches!(w.decide(mv("done")), Err(Rejection::Conflict(_))));
    }
}
