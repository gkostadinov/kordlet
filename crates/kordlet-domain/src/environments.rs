//! Named deployment environments, deploy approvals and deployments (`swarmhub/environments.py`).
//!
//! Staging deploys automatically once verified work is done. Production waits for the owner's approval unless the
//! owner asked for it directly, or the project sets `approval: false` for it; every other environment needs no
//! approval unless the project sets `approval: true`. An approval is bound to the verified head it was requested
//! for and cannot deploy another. Both deploy the exact verified commit with enrolled commands and a revision-bound
//! health check: health counts only when it reports the enrolled URL and exactly the deployed revision. An
//! unconfirmed or lost outcome is reported and never replayed.

use kordlet_types::NewEvent;
use serde_json::{Map, Value, json};

use crate::ci_recovery::{
    MESSAGE, RUN, SEAMS, STEP, Seams, Work, clip, g, get_or, gs, has, is_true, py_dumps, py_space, update, value_error,
};
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::{Run, truthy};
use crate::entities::step::Step;
use crate::pipeline::StepOptions;
use crate::reply::Reply;

/// v1 `KEYS`: the deployment settings of an environment.
pub const KEYS: [&str; 4] = ["deploy_commands", "health_url", "health_commit_field", "deploy_worker"];

/// v1 `ALIASES`: the names an owner may use for an environment.
pub const ALIASES: [(&str, &str); 6] = [
    ("staging", "staging"),
    ("stage", "staging"),
    ("stg", "staging"),
    ("production", "production"),
    ("prod", "production"),
    ("live", "production"),
];

/// v1 `configured`: the project's enrolled environments.
pub fn configured(project: &Value) -> Map<String, Value> {
    match project.get("environments") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

/// v1 `settings`: the deployment settings of one environment; `None` keeps the legacy project-level enrollment.
pub fn settings(project: &Value, name: Option<&str>) -> Result<Value, Rejection> {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        let mut values = Map::new();
        for key in KEYS {
            values.insert(key.into(), g(project, key).clone());
        }
        values.insert("auto_deploy".into(), g(project, "auto_deploy").clone());
        return Ok(Value::Object(values));
    };
    let envs = configured(project);
    let Some(env @ Value::Object(_)) = envs.get(name) else {
        return Err(value_error(format!(
            "Environment {name} is not enrolled for this project"
        )));
    };
    let mut values = Map::new();
    for key in KEYS {
        values.insert(key.into(), g(env, key).clone());
    }
    values.insert("auto_deploy".into(), json!(true));
    Ok(Value::Object(values))
}

/// v1 `auto_environment`: `staging` when it deploys automatically, else the first automatic environment.
///
/// Accepted difference from v1: v1 takes the first in the project file's order, but the configuration's maps keep
/// keys sorted (`serde_json` without `preserve_order`), so with several automatic environments and no `staging`
/// this is the first by name. Keeping file order needs the configuration loader to keep an ordered environment
/// list, outside this module.
pub fn auto_environment(project: &Value) -> Option<String> {
    let names: Vec<String> = configured(project)
        .into_iter()
        .filter(|(_, env)| env.is_object() && is_true(g(env, "auto")))
        .map(|(name, _)| name)
        .collect();
    if names.iter().any(|n| n == "staging") {
        return Some("staging".into());
    }
    names.into_iter().next()
}

/// v1 `needs_approval`: production unless it says `approval: false`; any other only with `approval: true`.
pub fn needs_approval(project: &Value, name: &str) -> bool {
    let env = configured(project).get(name).cloned().unwrap_or_else(|| json!({}));
    let default = json!(name == "production");
    *get_or(&env, "approval", &default) != Value::Bool(false)
}

// ---------------------------------------------------------------------------------------------------------------
// Deploy intent: v1's `_INTENT`, written out because the domain links no regex engine.
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum P {
    /// A case-insensitive literal (lower-case ASCII).
    Lit(&'static str),
    /// `\s*`
    Ws0,
    /// `\s+`
    Ws1,
    /// `\w+`
    Word1,
    /// `\b` after a word character.
    Boundary,
    /// `(...)?`
    Opt(&'static [P]),
    /// `(a|b|...)`
    Alt(&'static [&'static [P]]),
    /// The `env` group.
    Env,
}

const ENVS: [&str; 6] = ["staging", "stage", "stg", "production", "prod", "live"];

const VERB: &[&[P]] = &[
    &[P::Lit("deploy")],
    &[P::Lit("ship")],
    &[P::Lit("release")],
    &[P::Lit("push")],
    &[P::Lit("roll"), P::Ws0, P::Lit("out")],
    &[P::Lit("promote")],
];
const OBJECT: &[&[P]] = &[
    &[P::Lit("it")],
    &[P::Lit("this")],
    &[P::Lit("that")],
    &[P::Lit("these"), P::Ws1, P::Lit("changes")],
    &[P::Lit("the"), P::Ws1, P::Word1],
];
const PREPOSITION: &[&[P]] = &[&[P::Lit("to")], &[P::Lit("on")], &[P::Lit("onto")], &[P::Lit("into")]];
const POLITE: &[&[P]] = &[&[P::Lit("now")], &[P::Lit("please")]];
const INTENT: &[P] = &[
    P::Ws0,
    P::Opt(&[P::Lit("please"), P::Ws1]),
    P::Alt(VERB),
    P::Ws1,
    P::Opt(&[P::Alt(OBJECT)]),
    P::Ws0,
    P::Opt(&[P::Alt(PREPOSITION)]),
    P::Ws0,
    P::Env,
    P::Boundary,
    P::Opt(&[P::Ws1, P::Alt(POLITE)]),
];

fn ci(c: char, p: char) -> bool {
    c.to_ascii_lowercase() == p
        || matches!(
            (p, c),
            ('i', '\u{130}') | ('i', '\u{131}') | ('s', '\u{17f}') | ('k', '\u{212a}')
        )
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Backtracking match of `pats` then `rest` at `at`; `k` is called with the position after everything matched.
fn m(
    chars: &[char],
    pats: &[P],
    at: usize,
    env: &mut Option<usize>,
    k: &mut dyn FnMut(usize, &mut Option<usize>) -> bool,
) -> bool {
    let Some((first, tail)) = pats.split_first() else {
        return k(at, env);
    };
    let mut next = |i: usize, env: &mut Option<usize>| m(chars, tail, i, env, k);
    match *first {
        P::Lit(word) => {
            let mut i = at;
            for p in word.chars() {
                if !chars.get(i).is_some_and(|&c| ci(c, p)) {
                    return false;
                }
                i += 1;
            }
            next(i, env)
        }
        P::Ws0 | P::Ws1 | P::Word1 => {
            let class: fn(char) -> bool = if matches!(first, P::Word1) { word_char } else { py_space };
            let min = usize::from(!matches!(first, P::Ws0));
            let mut end = at;
            while chars.get(end).is_some_and(|&c| class(c)) {
                end += 1;
            }
            (at + min..=end).rev().any(|i| next(i, env))
        }
        P::Boundary => {
            let before = at
                .checked_sub(1)
                .and_then(|i| chars.get(i))
                .is_some_and(|&c| word_char(c));
            let after = chars.get(at).is_some_and(|&c| word_char(c));
            before != after && next(at, env)
        }
        P::Opt(inner) => m(chars, inner, at, env, &mut next) || next(at, env),
        P::Alt(alternatives) => alternatives.iter().any(|alt| m(chars, alt, at, env, &mut next)),
        P::Env => ENVS.iter().enumerate().any(|(index, word)| {
            let mut i = at;
            for p in word.chars() {
                if !chars.get(i).is_some_and(|&c| ci(c, p)) {
                    return false;
                }
                i += 1;
            }
            let saved = *env;
            *env = Some(index);
            if next(i, env) {
                return true;
            }
            *env = saved;
            false
        }),
    }
}

/// v1 `deploy_intent`: the environment an owner's "deploy to staging" or "ship it to prod" names, or `None`.
pub fn deploy_intent(text: &str) -> Option<&'static str> {
    let chars: Vec<char> = text.chars().collect();
    let mut env = None;
    let tail = |i: usize, _: &mut Option<usize>| chars[i..].iter().all(|&c| py_space(c) || ".!?".contains(c));
    let mut tail = tail;
    if m(&chars, INTENT, 0, &mut env, &mut tail) {
        return env.map(|i| ALIASES[i].1);
    }
    None
}

// ---------------------------------------------------------------------------------------------------------------
// Deciders.
// ---------------------------------------------------------------------------------------------------------------

/// Python's `str.title`.
fn title(text: &str) -> String {
    let mut out = String::new();
    let mut previous_cased = false;
    for c in text.chars() {
        if c.is_alphabetic() {
            if previous_cased {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
            previous_cased = true;
        } else {
            out.push(c);
            previous_cased = false;
        }
    }
    out
}

/// Python's `str(x)` of a document value.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        other => py_dumps(other, false),
    }
}

/// v1 `_message`: a deploy message in the run's chat.
fn message(work: &mut Work<'_, '_>, run_id: &str, text: &str, extra: Value) -> Value {
    let mut msg = json!({"id": work.uid("msg"), "run_id": run_id, "role": "assistant", "text": text,
                         "created_at": work.now_text(), "status": "answered", "source": "controller_deploy"});
    update(&mut msg, extra);
    work.put(MESSAGE, &msg);
    msg
}

fn deploy_in_progress(work: &Work<'_, '_>, run_id: &str) -> bool {
    work.steps(run_id)
        .iter()
        .any(|j| gs(j, "stage") == Some("deploy") && matches!(gs(j, "status"), Some("queued" | "running")))
}

/// v1 `block_reason`: why this run cannot deploy to `name` now, or `None`.
fn block_reason_in(work: &Work<'_, '_>, run: &Value, name: &str) -> Result<Option<String>, Rejection> {
    let Ok(project) = work.project(gs(run, "project").unwrap_or_default()) else {
        return Ok(Some("This task's project is no longer enrolled".into()));
    };
    let envs = configured(&project);
    if !envs.contains_key(name) {
        let mut names: Vec<&String> = envs.keys().collect();
        names.sort();
        let tail = if envs.is_empty() {
            "; add `environments` to the project enrollment".to_string()
        } else {
            format!(
                " (enrolled: {})",
                names.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            )
        };
        return Ok(Some(format!(
            "No {name} environment is enrolled for this project{tail}."
        )));
    }
    let values = settings(&project, Some(name))?;
    if !truthy(g(&values, "deploy_commands"))
        || !truthy(g(&values, "health_url"))
        || !truthy(g(&values, "health_commit_field"))
    {
        return Ok(Some(format!(
            "The {name} environment needs enrolled deploy commands and a revision-bound health check."
        )));
    }
    if !truthy(g(run, "verified_commit")) {
        return Ok(Some(
            "Only work that passed trusted tests and independent review can be deployed.".into(),
        ));
    }
    if name == "production" && !matches!(gs(g(run, "completion"), "action"), Some("merge" | "deploy")) {
        return Ok(Some(
            "Production deploys require the verified change to be merged first.".into(),
        ));
    }
    if deploy_in_progress(work, gs(run, "id").unwrap_or_default()) {
        return Ok(Some("A deployment for this task is already in progress.".into()));
    }
    Ok(None)
}

/// v1 `block_reason`.
pub fn block_reason(ctx: &mut Ctx<'_>, run: &Run, name: &str) -> Result<Option<String>, Rejection> {
    let work = Work::new(ctx);
    block_reason_in(&work, &run.to_v1(), name)
}

/// v1 `start`, inside a decision: queue a deploy of the exact verified commit. The answer is the step's document.
fn start_in(work: &mut Work<'_, '_>, seams: &Seams, run_id: &str, name: &str, actor: &str) -> Result<Value, Rejection> {
    let run = work.typed_run(run_id).ok_or(Rejection::NotFound)?;
    let head = run.to_v1().get("verified_commit").cloned().unwrap_or(Value::Null);
    let prompt = format!(
        "Deploy the exact verified source to {name} using only enrolled commands, then verify the deployed revision and health."
    );
    let opts = StepOptions {
        title: Some(format!("Deploy to {name}")),
        ..StepOptions::default()
    };
    let (job, events) = work.seam(|ctx| (seams.queue_step)(ctx, &run, "deploy", &prompt, opts))?;
    work.events.extend(events);
    let job_id = job.id().to_string();
    let mut job = work.step(&job_id).ok_or(Rejection::NotFound)?;
    update(&mut job, json!({"environment": name, "deploy_head": head}));
    work.put(STEP, &job);
    let mut run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let now = work.now_text();
    update(
        &mut run,
        json!({"deployment": {"environment": name, "status": "queued", "job_id": job_id, "head": head,
                              "requested_by": actor, "requested_at": now}}),
    );
    work.put(RUN, &run);
    work.event(
        "deploy.queued",
        json!({"job_id": job_id, "environment": name, "head": head, "actor": actor}),
        Some(run_id),
    );
    Ok(job)
}

/// v1 `environments.start` (`swarmhub/environments.py:77-87`): queue a deploy of the exact verified commit.
pub fn start(ctx: &mut Ctx<'_>, run: &Run, name: &str, actor: &str) -> Result<Vec<NewEvent>, Rejection> {
    start_with(ctx, run, name, actor, &SEAMS)
}

/// [`start`] with the given seams.
pub fn start_with(
    ctx: &mut Ctx<'_>,
    run: &Run,
    name: &str,
    actor: &str,
    seams: &Seams,
) -> Result<Vec<NewEvent>, Rejection> {
    let mut work = Work::new(ctx);
    start_in(&mut work, seams, run.id(), name, actor)?;
    Ok(work.events)
}

/// v1 `_public_job` of a step document written in this decision.
fn public_job(work: &Work<'_, '_>, seams: &Seams, job_id: &str) -> Value {
    let view = work.view();
    let Some(step) = work.typed_step(job_id) else {
        return Value::Null;
    };
    let retry = match work.typed_run(step.run_id()) {
        Some(run) => (seams.retry_advice)(&view, work.config(), &run, Some(&step), work.now()),
        None => Value::Null,
    };
    step.public_v1(retry, None)
}

fn short(value: &Value) -> String {
    clip(&py_str(value), 12)
}

fn request_in(
    work: &mut Work<'_, '_>,
    seams: &Seams,
    run_id: &str,
    name: &str,
    actor: &str,
    owner: bool,
    always_ask: bool,
) -> Result<Value, Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    if let Some(reason) = block_reason_in(work, &run, name)? {
        let msg = message(
            work,
            run_id,
            &format!("Can't deploy to {name}: {reason}"),
            json!({"status": "blocked"}),
        );
        return Ok(json!({"message": msg}));
    }
    let project = work.project(gs(&run, "project").unwrap_or_default())?;
    let head = g(&run, "verified_commit").clone();
    if always_ask
        && let Some(pending) = g(&run, "approvals").as_array().and_then(|a| {
            a.iter().find(|x| {
                gs(x, "status") == Some("pending") && gs(x, "environment") == Some(name) && g(x, "head") == &head
            })
        })
    {
        // The same deploy already waits for the owner: answer that one rather than asking twice.
        return Ok(json!({"approval": pending.clone()}));
    }
    if !always_ask && (owner || !needs_approval(&project, name)) {
        let job = start_in(work, seams, run_id, name, actor)?;
        let job_id = g(&job, "id").clone();
        let text = format!(
            "Deploying `{}` to **{name}**. I'll report the health check here.",
            short(&head)
        );
        let msg = message(work, run_id, &text, json!({"job_id": job_id}));
        let public = public_job(work, seams, job_id.as_str().unwrap_or_default());
        return Ok(json!({"message": msg, "job": public}));
    }
    let approval = json!({"id": work.uid("approval"), "environment": name, "head": head, "status": "pending",
                          "requested_by": actor, "created_at": work.now_text()});
    let mut current = run;
    let mut approvals = g(&current, "approvals").as_array().cloned().unwrap_or_default();
    approvals.push(approval.clone());
    update(&mut current, json!({"approvals": approvals}));
    work.put(RUN, &current);
    work.event(
        "approval.requested",
        json!({"approval_id": g(&approval, "id"), "environment": name, "head": head}),
        Some(run_id),
    );
    let text = format!(
        "**{} deploy of `{}` is waiting for your approval.**",
        title(name),
        short(&head)
    );
    let msg = message(
        work,
        run_id,
        &text,
        json!({"approval_id": g(&approval, "id"), "status": "awaiting_approval"}),
    );
    Ok(json!({"message": msg, "approval": approval}))
}

/// v1 `environments.request` (`environments.py:90-106`): "deploy to <env>" starts now when the owner asked or the
/// environment needs no approval, and otherwise records a pending approval bound to the verified head. The answer
/// is v1's dict: the message, and the public job or the approval.
pub fn request(
    ctx: &mut Ctx<'_>,
    run: &Run,
    name: &str,
    actor: &str,
    owner: bool,
) -> Result<(Vec<NewEvent>, Value), Rejection> {
    request_with(ctx, run, name, actor, owner, &SEAMS)
}

/// [`request`] with the given seams.
pub fn request_with(
    ctx: &mut Ctx<'_>,
    run: &Run,
    name: &str,
    actor: &str,
    owner: bool,
    seams: &Seams,
) -> Result<(Vec<NewEvent>, Value), Rejection> {
    let mut work = Work::new(ctx);
    let answer = request_in(&mut work, seams, run.id(), name, actor, owner, false)?;
    Ok((work.events, answer))
}

/// A deploy someone other than the owner asks for on the owner's behalf, such as an MCP participant
/// (`ARCHITECTURE.md` 9.5, `effect.request`): never started at once, whatever the environment's own approval
/// setting says. It records a pending approval bound to the run's verified head, which only the owner's decision
/// ([`decide`]) turns into a deploy of exactly that head with the enrolled commands. The same deploy already waiting
/// is answered as it is. A run that cannot deploy answers `{"message"}` with the reason, as [`request`] does.
pub fn request_approval(
    ctx: &mut Ctx<'_>,
    run: &Run,
    name: &str,
    actor: &str,
) -> Result<(Vec<NewEvent>, Value), Rejection> {
    request_approval_with(ctx, run, name, actor, &SEAMS)
}

/// [`request_approval`] with the given seams.
pub fn request_approval_with(
    ctx: &mut Ctx<'_>,
    run: &Run,
    name: &str,
    actor: &str,
    seams: &Seams,
) -> Result<(Vec<NewEvent>, Value), Rejection> {
    let mut work = Work::new(ctx);
    let answer = request_in(&mut work, seams, run.id(), name, actor, false, true)?;
    Ok((work.events, answer))
}

/// v1 `environments.decide` (`swarmhub/environments.py:109-140`): the owner approves or rejects a pending deploy.
/// An approval deploys only the head it was requested for; a decided approval answers as it is.
pub fn decide(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    approval_id: &str,
    body: &Map<String, Value>,
    actor: &str,
) -> Result<Decision, Rejection> {
    decide_with(ctx, run_id, approval_id, body, actor, &SEAMS)
}

/// [`decide`] with the given seams.
pub fn decide_with(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    approval_id: &str,
    body: &Map<String, Value>,
    actor: &str,
    seams: &Seams,
) -> Result<Decision, Rejection> {
    let decision = body.get("decision").and_then(Value::as_str);
    if !matches!(decision, Some("approve" | "reject")) {
        return Err(value_error("decision must be approve or reject"));
    }
    let mut work = Work::new(ctx);
    let mut run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let mut approvals = g(&run, "approvals").as_array().cloned().unwrap_or_default();
    let index = approvals
        .iter()
        .position(|a| gs(a, "id") == Some(approval_id))
        .ok_or(Rejection::NotFound)?;
    let approval = approvals[index].clone();
    if gs(&approval, "status") != Some("pending") {
        return Ok(Decision::reply(Reply::V1(
            json!({"approval": approval, "run_id": run_id}),
        )));
    }
    if g(&approval, "head") != g(&run, "verified_commit") {
        return Err(Rejection::Conflict(
            "The verified source changed since this approval was requested".into(),
        ));
    }
    let environment = gs(&approval, "environment").unwrap_or_default().to_string();
    let now = work.now_text();
    let mut result = Map::new();
    let decided = if decision == Some("reject") {
        let mut decided = approval.clone();
        update(
            &mut decided,
            json!({"status": "rejected", "decided_at": now, "decided_by": actor}),
        );
        approvals[index] = decided.clone();
        update(&mut run, json!({"approvals": approvals}));
        work.put(RUN, &run);
        let msg = message(
            &mut work,
            run_id,
            &format!("{} deploy declined. Nothing was deployed.", title(&environment)),
            json!({}),
        );
        result.insert("message".into(), msg);
        decided
    } else {
        if let Some(reason) = block_reason_in(&work, &run, &environment)? {
            return Err(Rejection::Conflict(reason));
        }
        let mut decided = approval.clone();
        update(
            &mut decided,
            json!({"status": "approved", "decided_at": now, "decided_by": actor}),
        );
        approvals[index] = decided.clone();
        update(&mut run, json!({"approvals": approvals}));
        work.put(RUN, &run);
        let job = start_in(&mut work, seams, run_id, &environment, actor)?;
        let job_id = g(&job, "id").clone();
        result.insert(
            "job".into(),
            public_job(&work, seams, job_id.as_str().unwrap_or_default()),
        );
        let text = format!(
            "Approved. Deploying `{}` to **{environment}**.",
            short(g(&approval, "head"))
        );
        let msg = message(&mut work, run_id, &text, json!({"job_id": job_id}));
        result.insert("message".into(), msg);
        decided
    };
    result.insert("approval".into(), decided.clone());
    result.insert("run_id".into(), json!(run_id));
    let status = gs(&decided, "status").unwrap_or_default();
    work.event(
        &format!("approval.{status}"),
        json!({"approval_id": approval_id, "environment": environment}),
        Some(run_id),
    );
    let mut out = Decision::events(work.events);
    out.reply = Reply::V1(Value::Object(result));
    Ok(out)
}

/// v1 `environments.after_completion` (`swarmhub/environments.py:143-153`): verified work deploys to the project's
/// automatic environment (normally staging) as soon as its task is Done.
///
/// Caller contract: the run is read from `ctx.view` first, and the argument is only a fallback when the view has no
/// such document. The caller must therefore pass a view that already holds the completion (layer its own events
/// with `engine::on_top` before calling), or the run is read with its old status and verified commit.
pub fn after_completion(ctx: &mut Ctx<'_>, run: &Run) -> Vec<NewEvent> {
    after_completion_with(ctx, run, &SEAMS)
}

/// [`after_completion`] with the given seams.
pub fn after_completion_with(ctx: &mut Ctx<'_>, run: &Run, seams: &Seams) -> Vec<NewEvent> {
    // R1 (flag `R1DeployNeedsLandedProof`): a verification-only Done merged nothing, so its head is not on the branch
    // the environment tracks; it never deploys automatically.
    if ctx.flags.on(kordlet_types::Flag::R1DeployNeedsLandedProof) {
        let doc = run.to_v1();
        let landed = doc
            .get("completion")
            .and_then(|c| c.get("action"))
            .and_then(Value::as_str)
            .is_some_and(|a| a == "merge" || a == "deploy");
        if !landed {
            return Vec::new();
        }
    }
    let mut work = Work::new(ctx);
    let run_id = run.id().to_string();
    let attempt = |work: &mut Work<'_, '_>| -> Result<(), Rejection> {
        let current = work.run(&run_id).unwrap_or_else(|| run.to_v1());
        let Ok(project) = work.project(gs(&current, "project").unwrap_or_default()) else {
            return Ok(());
        };
        let Some(name) = auto_environment(&project) else {
            return Ok(());
        };
        if block_reason_in(work, &current, &name)?.is_some() {
            return Ok(());
        }
        let job = start_in(work, seams, &run_id, &name, "kordlet")?;
        let text = format!(
            "Task done. Deploying `{}` to **{name}** automatically.",
            short(g(&current, "verified_commit"))
        );
        message(work, &run_id, &text, json!({"job_id": g(&job, "id")}));
        Ok(())
    };
    let mark = work.events.len();
    if let Err(error) = attempt(&mut work) {
        // v1 lets the error leave `complete`; here the automatic deploy is dropped and the owner is told why.
        work.events.truncate(mark);
        let text = format!(
            "Task done, but the automatic deploy could not start: {}",
            rejection_text(&error)
        );
        message(&mut work, &run_id, &text, json!({"status": "blocked"}));
    }
    work.events
}

/// The text of a rejection, for an owner message.
fn rejection_text(error: &Rejection) -> String {
    match error {
        Rejection::BadRequest(text) | Rejection::Forbidden(text) | Rejection::Conflict(text) => text.clone(),
        Rejection::NotFound => "Not found".into(),
        Rejection::RateLimited => "Too many requests".into(),
    }
}

/// v1 `environments.finished` (`environments.py:156-175`): a deploy step reported success; only exact
/// revision-bound health evidence makes it healthy. A healthy deploy to the automatic environment asks for
/// production next, when production is enrolled and the run may go there.
///
/// Caller contract: the run and step are read from `ctx.view` first, and the arguments are only a fallback when the
/// view has no such document. The caller must therefore pass a view that already holds the step's result and the
/// run's latest state (layer its own events with `engine::on_top` before calling), or a step that has just
/// succeeded is read with its old status and empty result.
pub fn finished(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    finished_with(ctx, run, step, &SEAMS)
}

/// [`finished`] with the given seams.
pub fn finished_with(ctx: &mut Ctx<'_>, run: &Run, step: &Step, seams: &Seams) -> Vec<NewEvent> {
    let mut work = Work::new(ctx);
    match finished_in(&mut work, seams, run, step) {
        Ok(()) => work.events,
        Err(_) => Vec::new(),
    }
}

/// The deploy step finished but its environment can no longer be read (the project left enrollment or the
/// environment was removed after the deploy was queued). v1 raised out of `complete` and the lost lease later
/// reported an unknown outcome; here the outcome is recorded as unverified at once and the owner is told why.
fn unreadable(
    work: &mut Work<'_, '_>,
    run_id: &str,
    job: &Value,
    name: &str,
    error: &Rejection,
) -> Result<(), Rejection> {
    let reason = clip(&rejection_text(error), 300);
    let now = work.now_text();
    let record = json!({"environment": name, "head": g(job, "deploy_head"), "job_id": g(job, "id"), "status": "unverified",
                        "health": {}, "error": reason, "completed_at": now});
    let mut current = work.run(run_id).ok_or(Rejection::NotFound)?;
    let mut deployments = g(&current, "deployments").as_array().cloned().unwrap_or_default();
    deployments.push(record.clone());
    let mut deployment = match g(&current, "deployment") {
        v @ Value::Object(_) => v.clone(),
        _ => json!({}),
    };
    update(&mut deployment, json!({"status": "unverified", "completed_at": now}));
    update(
        &mut current,
        json!({"deployments": deployments, "deployment": deployment}),
    );
    work.put(RUN, &current);
    work.event(
        "deploy.unverified",
        json!({"job_id": g(job, "id"), "environment": name, "head": g(&record, "head")}),
        Some(run_id),
    );
    let text = format!(
        "The {name} deploy command finished, but its health could not be checked: {reason}. Check the environment before deploying again."
    );
    message(work, run_id, &text, json!({"status": "blocked"}));
    Ok(())
}

fn finished_in(work: &mut Work<'_, '_>, seams: &Seams, run: &Run, step: &Step) -> Result<(), Rejection> {
    let run_id = run.id().to_string();
    let job = work.step(step.id()).unwrap_or_else(|| step.to_v1());
    let name = gs(&job, "environment").unwrap_or_default().to_string();
    let health = g(g(g(&job, "result"), "data"), "health").clone();
    let (project, values) = match work
        .project(run.project())
        .and_then(|project| settings(&project, Some(&name)).map(|values| (project, values)))
    {
        Ok(found) => found,
        Err(error) => return unreadable(work, &run_id, &job, &name, &error),
    };
    let ok = is_true(g(&health, "ok"))
        && g(&health, "url") == g(&values, "health_url")
        && g(&health, "revision") == g(&job, "deploy_head");
    let status = if ok { "healthy" } else { "unverified" };
    let mut kept = Map::new();
    for key in ["ok", "url", "revision", "status"] {
        if has(&health, key) {
            kept.insert(key.into(), g(&health, key).clone());
        }
    }
    let now = work.now_text();
    let record = json!({"environment": name, "head": g(&job, "deploy_head"), "job_id": g(&job, "id"), "status": status,
                        "health": kept, "completed_at": now});
    let mut current = work.run(&run_id).ok_or(Rejection::NotFound)?;
    let mut deployments = g(&current, "deployments").as_array().cloned().unwrap_or_default();
    deployments.push(record.clone());
    let mut deployment = match g(&current, "deployment") {
        v @ Value::Object(_) => v.clone(),
        _ => json!({}),
    };
    update(&mut deployment, json!({"status": status, "completed_at": now}));
    update(
        &mut current,
        json!({"deployments": deployments, "deployment": deployment}),
    );
    work.put(RUN, &current);
    work.event(
        &format!("deploy.{status}"),
        json!({"job_id": g(&job, "id"), "environment": name, "head": g(&record, "head")}),
        Some(&run_id),
    );
    if !ok {
        let text = format!(
            "The {name} deploy command finished, but the health check did not confirm revision `{}`. Check the environment before deploying again.",
            short(g(&job, "deploy_head"))
        );
        message(work, &run_id, &text, json!({"status": "blocked"}));
        return Ok(());
    }
    let text = format!(
        "**Live on {name}:** `{}` is deployed and healthy ({}).",
        short(g(&record, "head")),
        py_str(g(&values, "health_url"))
    );
    message(work, &run_id, &text, json!({}));
    let current = work.run(&run_id).ok_or(Rejection::NotFound)?;
    if auto_environment(&project).as_deref() == Some(name.as_str())
        && configured(&project).contains_key("production")
        && block_reason_in(work, &current, "production")?.is_none()
    {
        let mark = work.events.len();
        if let Err(error) = request_in(work, seams, &run_id, "production", "kordlet", false, false) {
            // The healthy deploy stays recorded; only the production request is dropped, and the owner is told.
            work.events.truncate(mark);
            let text = format!("Production was not requested: {}", rejection_text(&error));
            message(work, &run_id, &text, json!({"status": "blocked"}));
        }
    }
    Ok(())
}

/// v1 `environments.failed` (`environments.py:178-186`): a deploy step failed, or its lease was lost. Nothing is
/// retried: an unknown outcome is reported as unknown.
///
/// Caller contract: the run and step are read from `ctx.view` first, and the arguments are only a fallback when the
/// view has no such document. The caller must therefore pass a view that already holds the step's result and the
/// run's latest state (layer its own events with `engine::on_top` before calling), or a step that has just
/// succeeded is read with its old status and empty result.
pub fn failed(ctx: &mut Ctx<'_>, run: &Run, step: &Step, lost: bool) -> Vec<NewEvent> {
    let mut work = Work::new(ctx);
    let run_id = run.id().to_string();
    let job = work.step(step.id()).unwrap_or_else(|| step.to_v1());
    let name = gs(&job, "environment").unwrap_or_default().to_string();
    let summary = if lost {
        "The worker disconnected during the deploy; its outcome is unknown.".to_string()
    } else {
        let given = g(g(&job, "result"), "summary");
        let text = if truthy(given) {
            py_str(given)
        } else {
            "Deploy failed".into()
        };
        clip(&text, 1200)
    };
    let status = if lost { "unknown" } else { "failed" };
    let now = work.now_text();
    let Some(mut current) = work.run(&run_id) else {
        return Vec::new();
    };
    let mut deployments = g(&current, "deployments").as_array().cloned().unwrap_or_default();
    deployments.push(
        json!({"environment": name, "head": g(&job, "deploy_head"), "job_id": g(&job, "id"), "status": status,
                            "summary": summary, "completed_at": now}),
    );
    let mut deployment = match g(&current, "deployment") {
        v @ Value::Object(_) => v.clone(),
        _ => json!({}),
    };
    update(&mut deployment, json!({"status": status, "completed_at": now}));
    update(
        &mut current,
        json!({"deployments": deployments, "deployment": deployment}),
    );
    work.put(RUN, &current);
    work.event(
        "deploy.failed",
        json!({"job_id": g(&job, "id"), "environment": name, "lost": lost}),
        Some(&run_id),
    );
    let text = format!(
        "**Deploy to {name} did not complete.** {summary}\nNothing is retried automatically; check {name} before asking again."
    );
    message(&mut work, &run_id, &text, json!({"status": "blocked"}));
    work.events
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::ci_recovery::testing::*;

    /// The fixture's original task, merged and Done at `D`.
    fn done() -> World {
        let mut world = World::new();
        world.patch(
            "run",
            "run-root",
            json!({"status": "completed", "completion": {"action": "merge", "head": D, "target_branch": "release"}}),
        );
        world
    }

    fn request_world(world: &mut World, name: &str, owner: bool) -> Value {
        let run = world.typed_run("run-root");
        let actor = if owner { "operator" } else { "brain:x" };
        let (events, answer) = request_with(&mut world.ctx(), &run, name, actor, owner, &FAKE).expect("requested");
        world.apply(&events);
        answer
    }

    fn deploy_step(world: &World) -> Value {
        world
            .steps("run-root")
            .into_iter()
            .rev()
            .find(|j| j["stage"] == json!("deploy"))
            .unwrap_or(Value::Null)
    }

    /// The worker reports the deploy; `None` health means the command failed.
    fn report(world: &mut World, health: Option<Value>, lost: bool) -> Vec<NewEvent> {
        let job = deploy_step(world);
        let id = job["id"].as_str().unwrap().to_string();
        let (status, result) = match &health {
            Some(health) => (
                "succeeded",
                json!({"ok": true, "summary": "Deployed", "data": {"health": health}}),
            ),
            None => ("failed", json!({"ok": false, "summary": "The deploy command exited 1"})),
        };
        world.patch("step", &id, json!({"status": status, "result": result}));
        let run = world.typed_run("run-root");
        let step = world.typed_step(&id);
        let events = if health.is_some() {
            finished_with(&mut world.ctx(), &run, &step, &FAKE)
        } else {
            failed(&mut world.ctx(), &run, &step, lost)
        };
        world.apply(&events);
        events
    }

    fn texts(world: &World) -> Vec<String> {
        world
            .messages("run-root")
            .iter()
            .filter_map(|m| m["text"].as_str().map(str::to_string))
            .collect()
    }

    #[test]
    fn intents_name_an_environment_as_v1_parses_them() {
        for (text, expected) in [
            ("deploy to staging", Some("staging")),
            ("Ship it to prod!", Some("production")),
            ("please deploy this to production now", Some("production")),
            ("promote to live", Some("production")),
            ("deploy", None),
            ("why did staging fail?", None),
            ("Please ship it to prod now.", Some("production")),
            ("roll out the fix on live", Some("production")),
            ("deploy to staging and production", None),
            ("push these changes into stg please!", Some("staging")),
            ("deploystaging", None),
            ("deploy to productionx", None),
            ("  Promote   this   production  ", Some("production")),
            ("rollout to stage", Some("staging")),
            ("deploy the  to staging", Some("staging")),
            ("ship that staging", Some("staging")),
            ("deploy to staging now please", None),
            ("deploy staging\n", Some("staging")),
            ("deploy staging\n\n", Some("staging")),
            ("deploy to staging?!", Some("staging")),
        ] {
            assert_eq!(deploy_intent(text), expected, "{text:?}");
        }
    }

    #[test]
    fn enrollment_settings_and_approval_defaults() {
        let project = project();
        assert_eq!(auto_environment(&project).as_deref(), Some("staging"));
        assert!(needs_approval(&project, "production"));
        assert!(!needs_approval(&project, "staging"));
        let mut open = project.clone();
        crate::ci_recovery::update(&mut open["environments"]["production"], json!({"approval": false}));
        crate::ci_recovery::update(&mut open["environments"]["staging"], json!({"approval": true}));
        assert!(!needs_approval(&open, "production"));
        assert!(needs_approval(&open, "staging"));
        let staging = settings(&project, Some("staging")).unwrap();
        assert_eq!(staging["health_url"], json!("https://staging.example.com/health"));
        assert_eq!(staging["auto_deploy"], json!(true));
        assert_eq!(staging["deploy_worker"], Value::Null);
        assert!(settings(&project, Some("qa")).is_err());
        let legacy = settings(
            &json!({"health_url": "https://example.com/h", "auto_deploy": false}),
            None,
        )
        .unwrap();
        assert_eq!(
            (&legacy["health_url"], &legacy["auto_deploy"]),
            (&json!("https://example.com/h"), &json!(false))
        );
        assert_eq!(
            auto_environment(&json!({"environments": {"qa": {"auto": true}, "dev": {"auto": "yes"}}})).as_deref(),
            Some("qa")
        );
        assert_eq!(auto_environment(&json!({})), None);
    }

    #[test]
    fn the_owner_deploys_staging_and_production_then_waits_for_approval() {
        let mut world = done();
        let answer = request_world(&mut world, "staging", true);
        assert!(
            answer["message"]["text"]
                .as_str()
                .unwrap()
                .starts_with("Deploying `dddddddddddd` to **staging**")
        );
        let job = deploy_step(&world);
        assert_eq!(answer["job"]["id"], job["id"]);
        assert_eq!(answer["job"]["retry"], json!({"allowed": false}));
        assert_eq!(
            (&job["environment"], &job["deploy_head"], &job["title"]),
            (&json!("staging"), &json!(D), &json!("Deploy to staging"))
        );
        assert_eq!(world.run("run-root")["deployment"]["status"], json!("queued"));
        let events = report(
            &mut world,
            Some(json!({"ok": true, "url": "https://staging.example.com/health", "revision": D, "status": 200})),
            false,
        );
        let run = world.run("run-root");
        assert_eq!(run["status"], json!("completed"));
        assert_eq!(run["deployments"][0]["status"], json!("healthy"));
        assert_eq!(
            run["deployments"][0]["health"],
            json!({"ok": true, "url": "https://staging.example.com/health", "revision": D, "status": 200})
        );
        let approval = run["approvals"][0].clone();
        assert_eq!(
            (&approval["environment"], &approval["status"], &approval["head"]),
            (&json!("production"), &json!("pending"), &json!(D))
        );
        assert_eq!(v1_kinds(&events), ["deploy.healthy", "approval.requested"]);
        let all = texts(&world);
        assert!(all.iter().any(|t| t.contains("Live on staging")));
        assert!(
            all.iter()
                .any(|t| t == "**Production deploy of `dddddddddddd` is waiting for your approval.**")
        );
        let approval_id = approval["id"].as_str().unwrap().to_string();
        let decided = decide_with(
            &mut world.ctx(),
            "run-root",
            &approval_id,
            &obj(json!({"decision": "approve"})),
            "operator",
            &FAKE,
        )
        .unwrap();
        world.apply(&decided.events);
        let Reply::V1(reply) = &decided.reply else {
            panic!("a v1 reply")
        };
        assert_eq!(reply["approval"]["status"], json!("approved"));
        assert_eq!(reply["approval"]["decided_by"], json!("operator"));
        assert_eq!(reply["job"]["environment"], json!("production"));
        assert_eq!(
            v1_kinds(&decided.events),
            ["job.queued", "deploy.queued", "approval.approved"]
        );
        report(
            &mut world,
            Some(json!({"ok": true, "url": "https://example.com/health", "revision": D})),
            false,
        );
        let environments: Vec<Value> = world.run("run-root")["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["environment"].clone())
            .collect();
        assert_eq!(environments, [json!("staging"), json!("production")]);
        assert_eq!(
            world.run("run-root")["approvals"].as_array().unwrap().len(),
            1,
            "production asks for nothing more"
        );
        // An approval that was decided answers as it is.
        let again = decide_with(
            &mut world.ctx(),
            "run-root",
            &approval_id,
            &obj(json!({"decision": "reject"})),
            "operator",
            &FAKE,
        )
        .unwrap();
        assert!(again.events.is_empty());
    }

    #[test]
    fn a_brain_request_for_production_needs_the_owner_approval() {
        let mut world = done();
        let answer = request_world(&mut world, "production", false);
        assert_eq!(answer["message"]["status"], json!("awaiting_approval"));
        assert_eq!(deploy_step(&world), Value::Null);
        let approval_id = answer["approval"]["id"].as_str().unwrap().to_string();
        let rejected = decide_with(
            &mut world.ctx(),
            "run-root",
            &approval_id,
            &obj(json!({"decision": "reject"})),
            "operator",
            &FAKE,
        )
        .unwrap();
        world.apply(&rejected.events);
        let Reply::V1(reply) = &rejected.reply else {
            panic!("a v1 reply")
        };
        assert_eq!(reply["approval"]["status"], json!("rejected"));
        assert_eq!(
            reply["message"]["text"],
            json!("Production deploy declined. Nothing was deployed.")
        );
        assert_eq!(deploy_step(&world), Value::Null);
        assert_eq!(v1_kinds(&rejected.events), ["approval.rejected"]);
        // A brain asking for staging, which needs no approval, deploys at once.
        let answer = request_world(&mut world, "staging", false);
        assert!(answer.get("job").is_some());
    }

    #[test]
    fn a_participants_deploy_always_waits_for_the_owner_and_is_asked_once() {
        let mut world = done();
        let ask = |world: &mut World| {
            let run = world.typed_run("run-root");
            let (events, answer) =
                request_approval_with(&mut world.ctx(), &run, "staging", "participant:p1", &FAKE).expect("asked");
            world.apply(&events);
            (events, answer)
        };
        // Staging needs no approval for the owner or a brain, but a participant's request still waits.
        let (events, answer) = ask(&mut world);
        assert_eq!(deploy_step(&world), Value::Null);
        assert_eq!(v1_kinds(&events), ["approval.requested"]);
        let approval = answer["approval"].clone();
        assert_eq!(
            (
                &approval["environment"],
                &approval["status"],
                &approval["head"],
                &approval["requested_by"]
            ),
            (
                &json!("staging"),
                &json!("pending"),
                &json!(D),
                &json!("participant:p1")
            )
        );
        // Asking again answers the same approval and records nothing.
        let (again, answer) = ask(&mut world);
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(answer["approval"]["id"], approval["id"]);
        assert_eq!(world.run("run-root")["approvals"].as_array().map(Vec::len), Some(1));
        // The owner's approval deploys exactly the head asked for.
        let decided = decide_with(
            &mut world.ctx(),
            "run-root",
            approval["id"].as_str().unwrap(),
            &obj(json!({"decision": "approve"})),
            "operator",
            &FAKE,
        )
        .unwrap();
        world.apply(&decided.events);
        let job = deploy_step(&world);
        assert_eq!(
            (&job["environment"], &job["deploy_head"]),
            (&json!("staging"), &json!(D))
        );
        // A run that cannot deploy says why and asks nothing.
        let run = world.typed_run("run-root");
        let (_, blocked) = request_approval_with(&mut world.ctx(), &run, "qa", "participant:p1", &FAKE).unwrap();
        assert!(blocked.get("approval").is_none());
        assert!(
            blocked["message"]["text"]
                .as_str()
                .unwrap()
                .starts_with("Can't deploy to qa: No qa environment")
        );
    }

    #[test]
    fn an_approval_for_one_head_cannot_deploy_another() {
        let mut world = done();
        world.patch(
            "run",
            "run-root",
            json!({"approvals": [{"id": "approval-x", "environment": "production", "head": E, "status": "pending"}]}),
        );
        let refused = decide_with(
            &mut world.ctx(),
            "run-root",
            "approval-x",
            &obj(json!({"decision": "approve"})),
            "operator",
            &FAKE,
        );
        assert_eq!(
            refused,
            Err(Rejection::Conflict(
                "The verified source changed since this approval was requested".into()
            ))
        );
        let bad = decide_with(
            &mut world.ctx(),
            "run-root",
            "approval-x",
            &obj(json!({"decision": "yes"})),
            "operator",
            &FAKE,
        );
        assert_eq!(
            bad,
            Err(Rejection::BadRequest("decision must be approve or reject".into()))
        );
        let unknown = decide_with(
            &mut world.ctx(),
            "run-root",
            "approval-y",
            &obj(json!({"decision": "approve"})),
            "operator",
            &FAKE,
        );
        assert_eq!(unknown, Err(Rejection::NotFound));
        let no_run = decide_with(
            &mut world.ctx(),
            "run-gone",
            "approval-x",
            &obj(json!({"decision": "approve"})),
            "operator",
            &FAKE,
        );
        assert_eq!(no_run, Err(Rejection::NotFound));
        // An approval whose environment can no longer deploy is refused with the reason.
        world.patch(
            "run",
            "run-root",
            json!({"approvals": [{"id": "approval-x", "environment": "qa", "head": D, "status": "pending"}]}),
        );
        let blocked = decide_with(
            &mut world.ctx(),
            "run-root",
            "approval-x",
            &obj(json!({"decision": "approve"})),
            "operator",
            &FAKE,
        );
        assert!(matches!(blocked, Err(Rejection::Conflict(text)) if text.starts_with("No qa environment is enrolled")));
    }

    #[test]
    fn failed_and_unverified_deploys_are_reported_and_never_replayed() {
        let mut world = done();
        request_world(&mut world, "staging", true);
        let events = report(&mut world, None, false);
        let run = world.run("run-root");
        assert_eq!(
            (&run["status"], &run["deployments"][0]["status"]),
            (&json!("completed"), &json!("failed"))
        );
        assert_eq!(run["deployments"][0]["summary"], json!("The deploy command exited 1"));
        assert_eq!(run["deployment"]["status"], json!("failed"));
        assert_eq!(run.get("approvals"), None);
        assert_eq!(v1_data(&events, "deploy.failed")["lost"], json!(false));
        assert!(texts(&world).iter().any(|t| t.starts_with(
            "**Deploy to staging did not complete.** The deploy command exited 1\nNothing is retried automatically"
        )));
        assert_eq!(
            world
                .steps("run-root")
                .iter()
                .filter(|j| j["stage"] == json!("deploy"))
                .count(),
            1,
            "nothing replays"
        );
        // The owner may ask again explicitly.
        let again = request_world(&mut world, "production", true);
        assert!(again["message"]["text"].as_str().unwrap().contains("Deploying"));
        // A lost worker leaves the outcome unknown.
        let events = report(&mut world, None, true);
        let run = world.run("run-root");
        assert_eq!(run["deployments"][1]["status"], json!("unknown"));
        assert_eq!(
            run["deployments"][1]["summary"],
            json!("The worker disconnected during the deploy; its outcome is unknown.")
        );
        assert_eq!(v1_data(&events, "deploy.failed")["lost"], json!(true));
        // A health check for another revision or URL is unverified, not healthy.
        let mut world = done();
        request_world(&mut world, "staging", true);
        let events = report(
            &mut world,
            Some(json!({"ok": true, "url": "https://staging.example.com/health", "revision": E})),
            false,
        );
        assert_eq!(world.run("run-root")["deployments"][0]["status"], json!("unverified"));
        assert_eq!(v1_kinds(&events), ["deploy.unverified"]);
        assert!(
            texts(&world)
                .iter()
                .any(|t| t.contains("did not confirm revision `dddddddddddd`"))
        );
        assert_eq!(
            world.run("run-root").get("approvals"),
            None,
            "production is not requested after an unverified deploy"
        );
        let mut world = done();
        request_world(&mut world, "staging", true);
        report(
            &mut world,
            Some(json!({"ok": true, "url": "https://other.example.com/health", "revision": D})),
            false,
        );
        assert_eq!(world.run("run-root")["deployments"][0]["status"], json!("unverified"));
    }

    #[test]
    fn blocked_reasons_say_why_nothing_deploys() {
        let mut world = done();
        let answer = request_world(&mut world, "staging", true);
        assert!(answer["job"]["id"].is_string());
        let second = request_world(&mut world, "production", true);
        assert_eq!(
            second["message"]["text"],
            json!("Can't deploy to production: A deployment for this task is already in progress.")
        );
        assert_eq!(second["message"]["status"], json!("blocked"));
        let run = world.typed_run("run-root");
        assert_eq!(
            block_reason(&mut world.ctx(), &run, "qa").unwrap().as_deref(),
            Some("No qa environment is enrolled for this project (enrolled: production, staging).")
        );
        let mut world = done();
        world
            .config
            .projects
            .insert("demo".into(), json!({"github_repo": "owner/repo"}));
        let run = world.typed_run("run-root");
        assert_eq!(
            block_reason(&mut world.ctx(), &run, "production").unwrap().as_deref(),
            Some(
                "No production environment is enrolled for this project; add `environments` to the project enrollment."
            )
        );
        let mut world = done();
        world.config.projects.clear();
        let run = world.typed_run("run-root");
        assert_eq!(
            block_reason(&mut world.ctx(), &run, "staging").unwrap().as_deref(),
            Some("This task's project is no longer enrolled")
        );
        let mut world = World::new();
        let run = world.typed_run("run-root");
        assert_eq!(
            block_reason(&mut world.ctx(), &run, "production").unwrap().as_deref(),
            Some("Production deploys require the verified change to be merged first.")
        );
        assert_eq!(block_reason(&mut world.ctx(), &run, "staging").unwrap(), None);
        world.patch("run", "run-root", json!({"verified_commit": ""}));
        let run = world.typed_run("run-root");
        assert_eq!(
            block_reason(&mut world.ctx(), &run, "staging").unwrap().as_deref(),
            Some("Only work that passed trusted tests and independent review can be deployed.")
        );
        let mut world = done();
        let mut project = project();
        crate::ci_recovery::update(
            &mut project["environments"]["staging"],
            json!({"health_commit_field": ""}),
        );
        world.config.projects.insert("demo".into(), project);
        let run = world.typed_run("run-root");
        assert_eq!(
            block_reason(&mut world.ctx(), &run, "staging").unwrap().as_deref(),
            Some("The staging environment needs enrolled deploy commands and a revision-bound health check.")
        );
    }

    #[test]
    fn with_r1_a_verification_only_done_never_deploys_an_unmerged_head() {
        let verify_only = |flag: bool| {
            let mut world = World::new();
            world.flags.set(kordlet_types::Flag::R1DeployNeedsLandedProof, flag);
            world.patch(
                "run",
                "run-root",
                json!({"status": "completed", "completion": {"action": "verify", "head": D}}),
            );
            let run = world.typed_run("run-root");
            after_completion_with(&mut world.ctx(), &run, &FAKE)
        };
        assert!(verify_only(true).is_empty(), "with the flag, nothing deploys");
        assert!(
            !verify_only(false).is_empty(),
            "v1 deploys the verified head even though it merged nothing"
        );
        // A merged Done still deploys with the flag on.
        let mut world = done();
        world.flags.set(kordlet_types::Flag::R1DeployNeedsLandedProof, true);
        let run = world.typed_run("run-root");
        assert!(!after_completion_with(&mut world.ctx(), &run, &FAKE).is_empty());
    }

    #[test]
    fn a_done_task_deploys_to_the_automatic_environment() {
        let mut world = done();
        let run = world.typed_run("run-root");
        let events = after_completion_with(&mut world.ctx(), &run, &FAKE);
        world.apply(&events);
        let job = deploy_step(&world);
        assert_eq!(job["environment"], json!("staging"));
        assert_eq!(world.run("run-root")["deployment"]["requested_by"], json!("kordlet"));
        assert!(
            texts(&world)
                .iter()
                .any(|t| t == "Task done. Deploying `dddddddddddd` to **staging** automatically.")
        );
        assert_eq!(v1_data(&events, "deploy.queued")["actor"], json!("kordlet"));
        // Nothing deploys twice, and a project without an automatic environment deploys nothing.
        let run = world.typed_run("run-root");
        assert!(after_completion_with(&mut world.ctx(), &run, &FAKE).is_empty());
        let mut world = done();
        let mut project = project();
        crate::ci_recovery::update(&mut project["environments"]["staging"], json!({"auto": false}));
        world.config.projects.insert("demo".into(), project);
        let run = world.typed_run("run-root");
        assert!(after_completion_with(&mut world.ctx(), &run, &FAKE).is_empty());
    }

    #[test]
    fn a_deploy_whose_environment_left_enrollment_is_reported_unverified() {
        let healthy = json!({"ok": true, "url": "https://staging.example.com/health", "revision": D});
        // The environment was removed after the deploy was queued.
        let mut world = done();
        request_world(&mut world, "staging", true);
        let mut changed = project();
        changed["environments"].as_object_mut().unwrap().remove("staging");
        world.config.projects.insert("demo".into(), changed);
        let events = report(&mut world, Some(healthy.clone()), false);
        let run = world.run("run-root");
        assert_eq!(run["deployments"][0]["status"], json!("unverified"));
        assert_eq!(run["deployments"][0]["head"], json!(D));
        assert_eq!(run["deployment"]["status"], json!("unverified"));
        assert_eq!(v1_kinds(&events), ["deploy.unverified"]);
        assert!(
            texts(&world).iter().any(
                |t| t.contains("health could not be checked: Environment staging is not enrolled for this project")
            )
        );
        assert_eq!(run.get("approvals"), None, "production is not requested");
        // The project was archived (left the configuration) after the deploy was queued.
        let mut world = done();
        request_world(&mut world, "staging", true);
        world.config.projects.clear();
        let events = report(&mut world, Some(healthy), false);
        assert_eq!(world.run("run-root")["deployment"]["status"], json!("unverified"));
        assert_eq!(v1_kinds(&events), ["deploy.unverified"]);
        assert!(
            texts(&world)
                .iter()
                .any(|t| t.contains("health could not be checked: Project is not enrolled"))
        );
    }

    #[test]
    fn several_automatic_environments_without_staging_pick_the_first_by_name() {
        let mut project = project();
        let envs = project["environments"].as_object_mut().unwrap();
        envs.remove("staging");
        envs.insert("qa".into(), json!({"auto": true}));
        envs.insert("beta".into(), json!({"auto": true}));
        assert_eq!(auto_environment(&project).as_deref(), Some("beta"));
        project["environments"]["staging"] = json!({"auto": true});
        assert_eq!(auto_environment(&project).as_deref(), Some("staging"));
    }

    #[test]
    fn start_queues_the_exact_verified_commit() {
        let mut world = done();
        let run = world.typed_run("run-root");
        let events = start_with(&mut world.ctx(), &run, "production", "operator", &FAKE).unwrap();
        world.apply(&events);
        let job = deploy_step(&world);
        assert_eq!(job["deploy_head"], json!(D));
        assert_eq!(
            job["prompt"],
            json!(
                "Deploy the exact verified source to production using only enrolled commands, then verify the deployed revision and health."
            )
        );
        let deployment = world.run("run-root")["deployment"].clone();
        assert_eq!(
            (&deployment["environment"], &deployment["job_id"], &deployment["head"]),
            (&json!("production"), &job["id"], &json!(D))
        );
        assert_eq!(
            v1_data(&events, "deploy.queued"),
            json!({"job_id": job["id"], "environment": "production", "head": D, "actor": "operator"})
        );
    }
}
