//! Harness fallback and rehoming: when a queued step's harness changes, and when it never does.
//!
//! - [`fallback_unavailable_harness`], v1 `_fallback_unavailable_harness` (`controller.py:551-589`): under the
//!   claim, a queued step whose requested harness no matching worker offers at all moves to a failover harness one
//!   does offer. Busy is not absent: capacity is not counted. RETRY-DISPLAY-01: so does a step that has not run yet
//!   whose harness the matching workers offer only through routes that just failed their sign-in or the context-only
//!   safety check (`sched::route::caution`), onto a failover harness one of them offers through a route that did not.
//! - [`take_free_harness`], v1 `_take_free_harness` (`controller.py:1006-1024`): under the claim, an `Auto`
//!   implementation step whose planned harness has no free machine goes to the caller's other allowed harness.
//! - [`rehome_unserved`], v1 `_rehome_unserved_harness` (`controller.py:1026-1059`): every tick, a queued step whose
//!   harness no online worker offers for 600 s moves to an offered failover harness.
//!
//! The owner's provider rule (`ARCHITECTURE.md` 4.3) holds in all three: a harness the owner chose on a card
//! ([`owner_chose_harness`]) is never switched. v1 checks it in the claim paths only; `rehome_unserved` checks it
//! too, so a pinned step waits for its harness instead of moving after ten minutes.

use kordlet_types::{NewEvent, TsUs, rfc3339};
use serde_json::{Map, Value, json};

use crate::config::{Config, effective_projects};
use crate::engine::Ctx;
use crate::entities::run::{Run, V1Entity, is_terminal_text, truthy};
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::sched::eligible::py::{field, is_false, is_true, map_of, py_str, strs};
use crate::sched::eligible::{eligible_docs, is_identifier, last_seen};
use crate::view::{View, put, v1_event};

/// v1's `_rehome_unserved_harness(wait_s=600)`: how long no online worker may offer a step's harness before it moves.
pub const REHOME_WAIT_S: f64 = 600.0;
/// The harnesses the fallback may move a step between (v1's two at `controller.py:563, 579`, then omp, Paseo and the
/// API loop). A step only ever moves to a harness its project allows, and a project allows omp, Paseo or the API loop
/// only when the owner chose them, so a Codex and Claude project falls back exactly as v1 does.
pub const FALLBACK_HARNESSES: [&str; 5] = crate::worker_reg::HARNESSES;
/// v1's default `allowed_harnesses`; omp and Paseo are never allowed by default.
pub const DEFAULT_ALLOWED_HARNESSES: [&str; 2] = ["codex", "claude"];
/// The reason `_fallback_unavailable_harness` records.
pub const UNAVAILABLE_REASON: &str = "requested_harness_unavailable_on_matching_fleet";
/// RETRY-DISPLAY-01: the reason a step that has not run yet moves off an agent whose every route on the matching
/// machines just failed its sign-in or the context-only safety check (`sched::route::caution`).
pub const CAUTIONED_REASON: &str = "requested_harness_cautioned_on_matching_fleet";

/// A harness change made under the claim: the step as v1 holds it in memory afterwards, and the events v1 writes.
#[derive(Debug, Clone, PartialEq)]
pub struct HarnessChange {
    pub step: Step,
    pub events: Vec<NewEvent>,
}

/// v1's `store.now()`: `datetime.now(timezone.utc).isoformat()`, which leaves out a zero fraction.
pub fn v1_now(now: TsUs) -> String {
    let text = rfc3339(now);
    let text = text.strip_suffix('Z').unwrap_or(&text);
    let text = text.strip_suffix(".000000").unwrap_or(text);
    format!("{text}+00:00")
}

fn seconds(now: TsUs) -> f64 {
    now.0 as f64 / 1e6
}

fn allowed_of(project: &Value) -> Value {
    project
        .get("allowed_harnesses")
        .cloned()
        .unwrap_or_else(|| json!(DEFAULT_ALLOWED_HARNESSES))
}

fn has(list: &Value, item: &str) -> bool {
    strs(list).contains(&item)
}

/// Whether a step may move onto `harness`: never onto omp or Paseo, which run with their worker's own settings,
/// when it failed on a sandbox or ran under a stricter mode than full access
/// ([`crate::exec_settings::keeps_owner_limits`]).
fn may_move_onto(job: &Value, harness: &str) -> bool {
    !(crate::exec_settings::UNPROFILED.contains(&harness) && crate::exec_settings::keeps_owner_limits(job))
}

/// DESKTOP-AGENTS-01: the key, on a step whose plan task needs computer use, of the machines that can take it, each
/// with its agents that can drive its desktop: `{"<machine>": ["<harness>"]}` ([`crate::plan::desktop_choice`]).
pub const STEP_DESKTOP_AGENTS: &str = "desktop_agents";

/// DESKTOP-AGENTS-01: whether `harness` may run `job` on some machine: any agent, unless the job lists the ones that can
/// ([`STEP_DESKTOP_AGENTS`]).
pub fn drives_desktop(job: &Value, harness: &str) -> bool {
    field(job, STEP_DESKTOP_AGENTS)
        .as_object()
        .is_none_or(|machines| machines.values().any(|agents| has(agents, harness)))
}

/// [`drives_desktop`] on the machine of `worker`.
pub fn drives_desktop_on(job: &Value, harness: &str, worker: &Value) -> bool {
    field(job, STEP_DESKTOP_AGENTS).as_object().is_none_or(|machines| {
        machines
            .get(field(worker, "machine").as_str().unwrap_or_default())
            .is_some_and(|agents| has(agents, harness))
    })
}

/// What a repair of a run's implementation takes over from it ([`implementation_pin`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Pin {
    /// The machines, and the capabilities if any, the implementation required.
    pub requirements: Map<String, Value>,
    /// Its [`STEP_DESKTOP_AGENTS`].
    pub desktop: Option<Value>,
    /// The agent the repair must move to, when the one meant for it has no computer use there.
    pub harness: Option<String>,
}

/// REPAIR-PIN-01, DESKTOP-AGENTS-01: where the implementation of `run_id` was pinned: the last one that needed computer
/// use, else the last one that named machines (superseded ones aside); `None` when none did. `harness` is the agent
/// meant for the repair. An agent the owner chose for the card stays, and a machine chosen there that is none of the pinned ones replaces them.
pub fn implementation_pin(view: &dyn View, run_id: &str, harness: &str) -> Option<Pin> {
    let steps: Vec<Value> = view
        .steps_of_run(run_id)
        .iter()
        .map(V1Entity::to_v1)
        .filter(|j| {
            field(j, "stage").as_str() == Some("implement") && field(j, "status").as_str() != Some("superseded")
        })
        .filter(|j| {
            field(field(j, "requirements"), "machines")
                .as_array()
                .is_some_and(|m| !m.is_empty())
        })
        .collect();
    let source = steps
        .iter()
        .rfind(|j| field(j, STEP_DESKTOP_AGENTS).is_object())
        .or(steps.last())?;
    let mut requirements = Map::new();
    for key in ["machines", "capabilities"] {
        let value = field(field(source, "requirements"), key);
        if truthy(value) {
            requirements.insert(key.to_string(), value.clone());
        }
    }
    let card = view
        .run(run_id)
        .and_then(|r| view.card(field(&r.to_v1(), "card_id").as_str().unwrap_or_default()))
        .map(|c| c.to_v1())
        .unwrap_or(Value::Null);
    let chosen = truthy(field(&card, "assignment_explicit"));
    let assigned = field(field(&card, "assignee"), "worker_id")
        .as_str()
        .and_then(|w| view.worker(w))
        .map(|w| field(&w.to_v1(), "machine").clone());
    if let Some(machine) = assigned
        && !field(field(source, "requirements"), "machines")
            .as_array()
            .is_some_and(|m| m.contains(&machine))
    {
        return None;
    }
    let desktop = Some(field(source, STEP_DESKTOP_AGENTS).clone()).filter(|d| d.is_object() && !chosen);
    let switch = desktop
        .as_ref()
        .filter(|_| !drives_desktop(source, harness))
        .and_then(|d| {
            d.as_object()?
                .values()
                .find_map(|a| a.get(0)?.as_str().map(str::to_string))
        });
    Some(Pin {
        requirements,
        desktop,
        harness: switch,
    })
}

/// COMPUTER-USE-REQUEST-01: whether `job` may move onto `harness` and still run. A step that asks for computer use moves
/// only onto an agent (never Paseo) that one of `workers` has checked at the requested level and settles the request
/// for ([`computer_use_covers`]); a move onto any other would only leave it waiting at the claim. Any other step moves
/// freely.
pub fn computer_use_somewhere(view: &dyn View, job: &Value, harness: &str, workers: &[&Value], now: TsUs) -> bool {
    if !drives_desktop(job, harness) {
        return false;
    }
    if kordlet_types::link::ComputerUseRequest::of_step(job).is_none() {
        return true;
    }
    let mut probe = job.clone();
    if let Value::Object(map) = &mut probe {
        map.insert("harness".into(), json!(harness));
    }
    workers
        .iter()
        .any(|w| computer_use_covers(view, &probe, w, now).is_ok())
}

/// The card document of a lane run, `None` for an unknown card or an id v1 refuses.
fn card_of(view: &dyn View, run: &Value) -> Option<Value> {
    let id = field(run, "card_id").as_str()?;
    if !is_identifier(id) {
        return None;
    }
    view.card(id).map(|c| c.to_v1())
}

/// v1 `_owner_chose_harness(run, job)` (`controller.py:996-1004`): the owner picked this card's agent, so its steps
/// other than review, answer and test never switch harness. `Auto` lets the plan's choice flex.
pub fn owner_chose_harness(view: &dyn View, run: &Run, step: &Step) -> bool {
    owner_chose(view, &run.to_v1(), &step.to_v1())
}

fn owner_chose(view: &dyn View, run: &Value, job: &Value) -> bool {
    if owner_picked_step_harness(job) {
        return true;
    }
    if field(run, "execution_mode").as_str() != Some("lane")
        || !truthy(field(run, "card_id"))
        || matches!(field(job, "stage").as_str(), Some("review" | "answer" | "test"))
    {
        return false;
    }
    card_of(view, run).is_some_and(|card| truthy(field(&card, "assignment_explicit")))
}

/// CHAT-PROPOSALS-01: the step field the owner's switch of this one step's agent sets. A step that carries it keeps
/// that agent, whatever its stage: no fallback, rehoming or caution moves it to another.
pub const OWNER_HARNESS: &str = "owner_harness";

/// Whether the owner chose this step's agent itself ([`OWNER_HARNESS`]).
pub fn owner_picked_step_harness(job: &Value) -> bool {
    truthy(field(job, OWNER_HARNESS))
}

/// The project policy v1 reads: `config["projects"].get(id, {})` for evidence steps, `self.project(id)` otherwise
/// (`None` where v1 raises, which makes v1's claim fail; here the step keeps its harness).
fn policy_of(view: &dyn View, config: &Config, run: &Value, evidence: bool) -> Option<Value> {
    let id = field(run, "project").as_str().unwrap_or_default();
    match effective_projects(view, config).remove(id) {
        Some(policy) => Some(policy),
        None if evidence => Some(Value::Object(Map::new())),
        None => None,
    }
}

fn docs<T: V1Entity>(items: &[T]) -> Vec<Value> {
    items.iter().map(V1Entity::to_v1).collect()
}

/// The step after v1 mutated its dict, and the field change that writes it.
fn changed(before: &Step, after: Value, event: Option<NewEvent>) -> Option<HarnessChange> {
    let step = Step::from_v1(&after).ok()?;
    let mut events: Vec<NewEvent> = put(Some(before), &step).into_iter().collect();
    events.extend(event);
    Some(HarnessChange { step, events })
}

/// v1 `_fallback_unavailable_harness(job, run, workers)` (`controller.py:551-589`).
///
/// `workers` is every worker, as the claim passes them. Returns `None` when the step keeps its harness.
pub fn fallback_unavailable_harness(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    step: &Step,
    run: &Run,
    workers: &[Worker],
) -> Option<HarnessChange> {
    let job = step.to_v1();
    let run_doc = run.to_v1();
    let stage = field(&job, "stage").as_str().unwrap_or_default();
    if stage == "brainstorm" {
        return None;
    }
    let requested = field(&job, "harness")
        .as_str()
        .filter(|h| FALLBACK_HARNESSES.contains(h))?;
    if field(&job, "status").as_str() != Some("queued") || owner_picked_step_harness(&job) {
        return None;
    }
    if field(&run_doc, "execution_mode").as_str() == Some("lane") && !matches!(stage, "review" | "answer") {
        // v1 reads the card with `_raw`, which raises for an unknown card; the claim then fails and nothing moves.
        let card = card_of(view, &run_doc)?;
        if truthy(field(&card, "assignment_explicit")) {
            return None;
        }
    }
    let evidence = is_true(field(&job, "evidence_only"));
    let project = policy_of(view, config, &run_doc, evidence)?;
    let allowed = allowed_of(&project);
    let failover = project
        .get("failover_harnesses")
        .cloned()
        .unwrap_or_else(|| allowed.clone());
    let failover = failover.as_array().filter(|f| !f.is_empty())?.clone();
    let mut probe = job.clone();
    if let Value::Object(map) = &mut probe {
        map.insert("harness".to_string(), Value::Null);
        map.insert("failed_workers".to_string(), json!([]));
    }
    let matching = eligible_docs(view, config, now, &probe, &run_doc, &docs(workers), &[]).ok()?;
    let available = |worker: &Value| -> Vec<String> {
        let key = if evidence { "evidence_harnesses" } else { "harnesses" };
        strs(field(worker, key)).into_iter().map(str::to_string).collect()
    };
    let offers = |worker: &Value, harness: &str| available(worker).iter().any(|h| h == harness);
    // DESKTOP-AGENTS-01: a machine where the step's agent has no computer use does not serve a step that needs it.
    let serves = |worker: &Value| offers(worker, requested) && drives_desktop_on(&job, requested, worker);
    let healthy = |worker: &Value, harness: &str| {
        crate::sched::route::caution(view, field(worker, "id").as_str().unwrap_or_default(), harness, now).is_none()
    };
    // RETRY-DISPLAY-01: a step that has not run yet, whose agent every matching machine offers only through a route
    // that just failed its sign-in or the context-only safety check, moves to an allowed agent with a route that did
    // not. A step a recovery aimed at its target keeps it.
    let cautioned = field(&job, "attempt").as_i64().unwrap_or(0) == 0
        && !truthy(field(&job, "recovery_target"))
        && matching.iter().any(serves)
        && matching.iter().filter(|w| serves(w)).all(|w| !healthy(w, requested));
    if !cautioned && matching.iter().any(serves) {
        return None;
    }
    // COMPUTER-USE-REQUEST-01: a step that asks for computer use keeps its request and moves only onto an agent whose
    // checked level covers it on a machine that offers that agent.
    let covers = |worker: &Value, harness: &str| {
        let mut moved = job.clone();
        moved["harness"] = json!(harness);
        computer_use_covers(view, &moved, worker, now).is_ok()
    };
    let selected = failover.iter().filter_map(Value::as_str).find(|harness| {
        *harness != requested
            && has(&allowed, harness)
            && FALLBACK_HARNESSES.contains(harness)
            && may_move_onto(&job, harness)
            && matching
                .iter()
                .any(|w| offers(w, harness) && covers(w, harness) && (!cautioned || healthy(w, harness)))
    })?;
    let mut after = job.clone();
    let map = after.as_object_mut()?;
    if !map.contains_key("requested_harness") {
        map.insert("requested_harness".to_string(), json!(requested));
    }
    let mut reason = json!({"previous_harness": requested, "next_harness": selected,
        "reason": UNAVAILABLE_REASON, "at": v1_now(now)});
    if cautioned {
        reason["reason"] = json!(CAUTIONED_REASON);
        // The owner's words, naming the first machine whose route was passed over.
        let held = matching.iter().find(|w| serves(w)).and_then(|w| {
            let id = field(w, "id").as_str().unwrap_or_default();
            crate::sched::route::caution(view, id, requested, now)
                .map(|held| crate::sched::route::caution_reason(view, id, requested, &held, now))
        });
        reason["caution"] = json!(held);
    }
    map.insert("harness".to_string(), json!(selected));
    map.insert("routing".to_string(), json!({}));
    map.insert("harness_fallback".to_string(), reason.clone());
    map.remove("routing_pending");
    let mut data = Map::new();
    data.insert("job_id".to_string(), field(&job, "id").clone());
    data.insert("stage".to_string(), field(&job, "stage").clone());
    data.insert("requested_harness".to_string(), map["requested_harness"].clone());
    if let Value::Object(reason) = reason {
        data.extend(reason);
    }
    let event = v1_event("job.harness_fallback", data, Some(run.id()));
    changed(step, after, event)
}

/// v1 `_take_free_harness(job, run, caller, workers, jobs)` (`controller.py:1006-1024`).
///
/// `workers` and `jobs` are every worker and job (or the running ones), as the claim passes them.
#[allow(clippy::too_many_arguments)]
pub fn take_free_harness(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    step: &Step,
    run: &Run,
    caller: &Worker,
    workers: &[Worker],
    jobs: &[Step],
) -> Option<HarnessChange> {
    let job = step.to_v1();
    let run_doc = run.to_v1();
    let caller_doc = caller.to_v1();
    let caller_harnesses = field(&caller_doc, "harnesses");
    let harness = field(&job, "harness");
    if field(&job, "stage").as_str() != Some("implement")
        || truthy(field(&job, "evidence_only"))
        || truthy(field(&job, "recovery_target"))
        || truthy(field(map_of(field(&job, "requirements")), "worker_id"))
        || !truthy(harness)
        || crate::sched::eligible::py::contains(caller_harnesses, harness)
        || owner_chose(view, &run_doc, &job)
    {
        return None;
    }
    let workers = docs(workers);
    let jobs = docs(jobs);
    if !eligible_docs(view, config, now, &job, &run_doc, &workers, &jobs)
        .ok()?
        .is_empty()
    {
        return None; // a machine with the planned harness is free; it takes the step
    }
    let project = policy_of(view, config, &run_doc, false)?;
    let allowed = allowed_of(&project);
    let failover = project
        .get("failover_harnesses")
        .cloned()
        .unwrap_or_else(|| allowed.clone());
    let previous = harness.as_str().unwrap_or_default().to_string();
    for candidate in failover.as_array().into_iter().flatten() {
        let Some(name) = candidate.as_str() else { continue };
        if !(has(&allowed, name) && name != previous && has(caller_harnesses, name) && may_move_onto(&job, name)) {
            continue;
        }
        let mut probe = job.clone();
        if let Value::Object(map) = &mut probe {
            map.insert("harness".to_string(), json!(name));
        }
        let fits = eligible_docs(view, config, now, &probe, &run_doc, &workers, &jobs)
            .ok()?
            .iter()
            .any(|w| field(w, "id").as_str() == Some(caller.id()));
        if fits {
            let mut data = Map::new();
            data.insert("job_id".to_string(), field(&job, "id").clone());
            data.insert("stage".to_string(), field(&job, "stage").clone());
            data.insert("from".to_string(), json!(previous));
            data.insert("to".to_string(), json!(name));
            data.insert(
                "reason".to_string(),
                json!(format!("no free machine offers {previous}")),
            );
            let event = v1_event("job.harness_fallback", data, Some(run.id()));
            return changed(step, probe, event);
        }
    }
    None
}

/// v1 `_rehome_unserved_harness(wait_s=600)` (`controller.py:1026-1059`), run by every tick: a queued step whose
/// harness no online worker offers for 600 s moves to a failover harness that one offers. Busy workers that offer the
/// harness are waited for; this only ends waits nobody can serve. A step whose card's harness the owner chose is
/// never moved (module documentation).
pub fn rehome_unserved(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    rehome_unserved_after(ctx.view, ctx.config, ctx.now, REHOME_WAIT_S)
}

/// [`rehome_unserved`] with v1's `wait_s` argument.
pub fn rehome_unserved_after(view: &dyn View, config: &Config, now: TsUs, wait_s: f64) -> Vec<NewEvent> {
    let now_s = seconds(now);
    let online: Vec<Value> = view
        .workers()
        .iter()
        .map(V1Entity::to_v1)
        .filter(|w| now_s - last_seen(view, w).unwrap_or(0.0) <= config.fresh_seconds as f64)
        .filter(|w| !is_false(field(w, "enabled")))
        .collect();
    let mut events = Vec::new();
    for step in view.queued_steps() {
        let job = step.to_v1();
        if field(&job, "status").as_str() != Some("queued")
            || !matches!(field(&job, "stage").as_str(), Some("plan" | "implement" | "review"))
            || truthy(field(&job, "recovery_target"))
            || truthy(field(map_of(field(&job, "requirements")), "worker_id"))
            || truthy(field(&job, "evidence_only"))
        {
            continue;
        }
        let run = view.run(step.run_id()).map(|r| r.to_v1());
        if run.as_ref().is_some_and(|run| owner_chose(view, run, &job)) {
            // Deliberate difference from v1 (ARCHITECTURE 4.3): an owner-pinned harness is never moved, so a pinned
            // step keeps no unserved marker; one left from before the pin is cleared, as v1 clears a served one.
            if !field(&job, "harness_unserved_since").is_null() {
                let mut after = job.clone();
                if let Value::Object(map) = &mut after {
                    map.remove("harness_unserved_since");
                }
                events.extend(changed(&step, after, None).map(|c| c.events).unwrap_or_default());
            }
            continue;
        }
        let project = run.as_ref().map(|r| field(r, "project").clone()).unwrap_or(Value::Null);
        let serving: Vec<&Value> = online
            .iter()
            .filter(|w| run.is_some() && crate::sched::eligible::py::contains(field(w, "projects"), &project))
            .collect();
        let harness = field(&job, "harness");
        let served = serving
            .iter()
            .any(|w| crate::sched::eligible::py::contains(field(w, "harnesses"), harness));
        let terminal = run
            .as_ref()
            .is_none_or(|r| is_terminal_text(field(r, "status").as_str()));
        if terminal || serving.is_empty() || served {
            if !field(&job, "harness_unserved_since").is_null() {
                let mut after = job.clone();
                if let Value::Object(map) = &mut after {
                    map.remove("harness_unserved_since");
                }
                events.extend(changed(&step, after, None).map(|c| c.events).unwrap_or_default());
            }
            continue;
        }
        let mut after = job.clone();
        let since = match job.get("harness_unserved_since") {
            Some(v) => v.as_f64().unwrap_or(now_s),
            None => {
                if let Value::Object(map) = &mut after {
                    map.insert("harness_unserved_since".to_string(), json!(now_s));
                }
                now_s
            }
        };
        let Some(run) = run else { continue };
        let policy = if now_s - since < wait_s {
            None
        } else {
            policy_of(view, config, &run, false)
        };
        let Some(policy) = policy else {
            if after != job {
                events.extend(changed(&step, after, None).map(|c| c.events).unwrap_or_default());
            }
            continue;
        };
        let allowed = allowed_of(&policy);
        let failover = policy
            .get("failover_harnesses")
            .cloned()
            .unwrap_or_else(|| allowed.clone());
        let offered = failover.as_array().into_iter().flatten().find(|h| {
            h.as_str().is_some_and(|name| {
                has(&allowed, name)
                    && may_move_onto(&job, name)
                    && computer_use_somewhere(view, &job, name, &serving, now)
            }) && *h != harness
                && serving
                    .iter()
                    .any(|w| crate::sched::eligible::py::contains(field(w, "harnesses"), h))
        });
        let Some(offered) = offered.cloned() else {
            if after != job {
                events.extend(changed(&step, after, None).map(|c| c.events).unwrap_or_default());
            }
            continue;
        };
        if let Value::Object(map) = &mut after {
            map.insert("harness".to_string(), offered.clone());
            map.remove("harness_unserved_since");
        }
        let mut data = Map::new();
        data.insert("job_id".to_string(), field(&job, "id").clone());
        data.insert("stage".to_string(), field(&job, "stage").clone());
        data.insert("from".to_string(), harness.clone());
        data.insert("to".to_string(), offered);
        data.insert(
            "reason".to_string(),
            json!(format!("no online worker offers {}", py_str(harness))),
        );
        let event = v1_event("job.harness_fallback", data, field(&run, "id").as_str());
        events.extend(changed(&step, after, event).map(|c| c.events).unwrap_or_default());
    }
    events
}

/// The name the owner sees for an agent.
pub fn agent_label(harness: &str) -> &str {
    match harness {
        "codex" => "Codex",
        "claude" => "Claude",
        "omp" => "OMP",
        "paseo" => "Paseo",
        "api-loop" => "API loop",
        other => other,
    }
}

/// A queued step that waits on an agent no online machine of its project runs (see [`unserved_step`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Unserved {
    pub step_id: String,
    pub stage: String,
    pub harness: String,
    /// The owner chose the card's agent, so the step waits for it rather than moving.
    pub pinned: bool,
    pub waited_s: f64,
}

/// The first queued step of `run_id` whose agent no online machine serving its project has run for at least
/// [`REHOME_WAIT_S`]: the wait [`rehome_unserved`] could not end, because the owner pinned the agent or no machine
/// runs another agent the project allows. The same steps `rehome_unserved` considers; the wait starts at its marker,
/// or, for a pinned step (which keeps none), when the step was created or a machine last ran the agent, whichever
/// is later.
pub fn unserved_step(view: &dyn View, config: &Config, now: TsUs, run_id: &str) -> Option<Unserved> {
    let now_s = seconds(now);
    let run = view.run(run_id)?.to_v1();
    if is_terminal_text(field(&run, "status").as_str()) {
        return None;
    }
    let project = field(&run, "project").clone();
    let workers: Vec<Value> = view
        .workers()
        .iter()
        .map(V1Entity::to_v1)
        .filter(|w| crate::sched::eligible::py::contains(field(w, "projects"), &project))
        .collect();
    let online = |w: &&Value| {
        now_s - last_seen(view, w).unwrap_or(0.0) <= config.fresh_seconds as f64 && !is_false(field(w, "enabled"))
    };
    let serving: Vec<&Value> = workers.iter().filter(online).collect();
    if serving.is_empty() {
        return None;
    }
    for step in view.steps_of_run(run_id) {
        let job = step.to_v1();
        let harness = field(&job, "harness");
        if field(&job, "status").as_str() != Some("queued")
            || !matches!(field(&job, "stage").as_str(), Some("plan" | "implement" | "review"))
            || truthy(field(&job, "recovery_target"))
            || truthy(field(map_of(field(&job, "requirements")), "worker_id"))
            || truthy(field(&job, "evidence_only"))
            || !harness.as_str().is_some_and(|h| !h.is_empty())
            || serving
                .iter()
                .any(|w| crate::sched::eligible::py::contains(field(w, "harnesses"), harness))
        {
            continue;
        }
        let pinned = owner_chose(view, &run, &job);
        let since = match job.get("harness_unserved_since").and_then(Value::as_f64) {
            Some(marker) if !pinned => Some(marker),
            _ => {
                let created = field(&job, "created_at")
                    .as_str()
                    .and_then(crate::projects::support::parse_iso)
                    .map(seconds);
                let last_ran = workers
                    .iter()
                    .filter(|w| crate::sched::eligible::py::contains(field(w, "harnesses"), harness))
                    .filter_map(|w| last_seen(view, w))
                    .fold(None, |most: Option<f64>, s| Some(most.map_or(s, |m| m.max(s))));
                match (created, last_ran) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                }
            }
        };
        let Some(since) = since else { continue };
        if now_s - since >= REHOME_WAIT_S {
            return Some(Unserved {
                step_id: step.id().to_string(),
                stage: field(&job, "stage").as_str().unwrap_or_default().to_string(),
                harness: harness.as_str().unwrap_or_default().to_string(),
                pinned,
                waited_s: now_s - since,
            });
        }
    }
    None
}

/// COMPUTER-USE-REQUEST-01: whether `worker` may take `job` as far as its computer-use request goes; `Err` says why
/// not. A step that asks for none (`ComputerUseRequest::of_step`) passes, and so does a step that names no agent (it
/// runs the project's trusted commands, no agent session). Otherwise the agent must not be Paseo; the worker must not
/// be on the step's `computer_use_refused` list; it must report how it settles
/// requests for that agent (`computer_use_settle`; a worker without it is older and never takes one), be able to
/// approve listed apps and sites ahead of time when the request lists any, and its checked level for that agent,
/// read now (a stale, missing or malformed report reads as none), must cover the request's level.
pub fn computer_use_covers(view: &dyn View, job: &Value, worker: &Value, now: TsUs) -> Result<(), String> {
    use kordlet_types::link::{COMPUTER_USE_SETTLE_KEY, ComputerUseLevel, ComputerUseRequest};
    let _ = view;
    if let Some(harness) = field(job, "harness").as_str().filter(|h| !h.is_empty())
        && !drives_desktop_on(job, harness, worker)
    {
        return Err(format!(
            "the step needs computer use, which {} does not have here",
            agent_label(harness)
        ));
    }
    let Some(request) = ComputerUseRequest::of_step(job) else {
        return Ok(());
    };
    let Some(harness) = field(job, "harness").as_str().filter(|h| !h.is_empty()) else {
        // A step without an agent (a test or another trusted-command stage; the claim routes it as
        // `trusted_command_stage`) runs the project's commands, never an agent session: there is no agent level to
        // check, and the screen guard still holds its screen lease. It still needs a new worker that understands
        // request settlement; an older worker would ignore the request's scope.
        return if field(worker, COMPUTER_USE_SETTLE_KEY).is_object() {
            Ok(())
        } else {
            Err("the worker does not settle computer-use requests (an older worker)".into())
        };
    };
    if harness == "paseo" {
        return Err("Paseo cannot run a step that asks for computer use".to_string());
    }
    let agent = agent_label(harness);
    let id = field(worker, "id").as_str().unwrap_or_default();
    let refused = field(job, crate::failure_routing::COMPUTER_USE_REFUSED)
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e.get("worker_id").and_then(Value::as_str) == Some(id));
    if let Some(entry) = refused {
        return Err(match entry.get("reason").and_then(Value::as_str) {
            Some("app_declined") => "the owner declined an app this step lists on this machine".to_string(),
            _ => format!("{agent} on this machine cannot approve what this step lists ahead of time"),
        });
    }
    let Some(settle) = field(worker, COMPUTER_USE_SETTLE_KEY)
        .get(harness)
        .and_then(Value::as_object)
    else {
        return Err(format!(
            "the worker does not settle computer-use requests for {agent} (an older worker, or {agent} cannot)"
        ));
    };
    let can = |k: &str| settle.get(k) == Some(&Value::Bool(true));
    if !request.apps.is_empty() && !can("apps") {
        return Err(format!("{agent} on this machine cannot approve apps ahead of time"));
    }
    if !request.sites.is_empty() && !can("sites") {
        return Err(format!("{agent} on this machine cannot approve sites ahead of time"));
    }
    let checked = crate::worker_reg::computer_use_view(worker, now.0.div_euclid(1_000_000));
    let level = checked
        .get(harness)
        .and_then(|e| e.get("level"))
        .and_then(Value::as_str)
        .and_then(ComputerUseLevel::parse)
        .unwrap_or(ComputerUseLevel::None);
    if !request.covered_by(level) {
        return Err(format!(
            "{agent} has no checked {} level on this machine",
            crate::board::card::level_label(request.level)
        ));
    }
    Ok(())
}

/// One online machine that does not cover a computer-use step, and why ([`computer_use_covers`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ComputerUseMissing {
    pub worker_id: String,
    pub machine: String,
    pub reason: String,
}

/// A queued step whose computer-use request no online machine of its project covers (see [`computer_use_unserved`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ComputerUseUnserved {
    pub step_id: String,
    pub stage: String,
    pub harness: String,
    pub level: kordlet_types::link::ComputerUseLevel,
    /// Each online machine of the project and why it does not cover the step.
    pub missing: Vec<ComputerUseMissing>,
}

/// COMPUTER-USE-REQUEST-01: the first queued step of `run_id` that asks for computer use, is not held for app
/// approvals (`failure_routing::COMPUTER_USE_WAIT`), and that no online machine of its project covers
/// ([`computer_use_covers`]). Nothing is claimed while it waits, so the wait spends no attempt.
pub fn computer_use_unserved(view: &dyn View, config: &Config, now: TsUs, run_id: &str) -> Option<ComputerUseUnserved> {
    use kordlet_types::link::ComputerUseRequest;
    let now_s = seconds(now);
    let run = view.run(run_id)?.to_v1();
    if is_terminal_text(field(&run, "status").as_str()) {
        return None;
    }
    let project = field(&run, "project").clone();
    let online: Vec<Value> = view
        .workers()
        .iter()
        .map(V1Entity::to_v1)
        .filter(|w| crate::sched::eligible::py::contains(field(w, "projects"), &project))
        .filter(|w| {
            crate::sched::eligible::node_allows(
                view,
                config,
                field(w, "id").as_str().unwrap_or_default(),
                project.as_str(),
            )
        })
        .filter(|w| {
            now_s - last_seen(view, w).unwrap_or(0.0) <= config.fresh_seconds as f64 && !is_false(field(w, "enabled"))
        })
        .collect();
    for step in view.steps_of_run(run_id) {
        let job = step.to_v1();
        if field(&job, "status").as_str() != Some("queued")
            || crate::failure_routing::own_computer_use_hold(&job).is_some()
            || field(&job, "harness").as_str().is_none_or(str::is_empty)
        {
            continue;
        }
        let Some(request) = ComputerUseRequest::of_step(&job) else {
            continue;
        };
        let mut missing = Vec::new();
        let mut covered = false;
        for w in &online {
            match computer_use_covers(view, &job, w, now) {
                Ok(()) => {
                    covered = true;
                    break;
                }
                Err(reason) => {
                    let id = field(w, "id").as_str().unwrap_or_default().to_string();
                    let machine = field(w, "machine")
                        .as_str()
                        .filter(|m| !m.is_empty())
                        .unwrap_or(&id)
                        .to_string();
                    missing.push(ComputerUseMissing {
                        worker_id: id,
                        machine,
                        reason,
                    });
                }
            }
        }
        if !covered {
            return Some(ComputerUseUnserved {
                step_id: step.id().to_string(),
                stage: field(&job, "stage").as_str().unwrap_or_default().to_string(),
                harness: field(&job, "harness").as_str().unwrap_or_default().to_string(),
                level: request.level,
                missing,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Event, TsUs};
    use proptest::prelude::*;
    use serde_json::{Value, json};

    use super::*;
    use crate::sched::eligible::eligible_workers;
    use crate::sched::eligible::fixture::{self, NOW, job, run, worker};
    use crate::view::MemView;

    fn project() -> Value {
        json!({"demo": {"allowed_harnesses": ["codex", "claude"], "planner_harness": "claude", "max_parallel": 2},
            "other": {}})
    }

    fn v1_events(events: &[NewEvent]) -> Vec<(String, Map<String, Value>)> {
        events
            .iter()
            .filter_map(|e| match &e.event {
                Event::V1(v1) => Some((v1.kind().to_string(), v1.data().clone())),
                _ => None,
            })
            .collect()
    }

    fn fallback(view: &MemView, config: &Config, job_id: &str) -> Option<HarnessChange> {
        let step = view.step(job_id).unwrap();
        let run = view.run(step.run_id()).unwrap();
        fallback_unavailable_harness(view, config, fixture::now(), &step, &run, &view.workers())
    }

    fn harness(change: &HarnessChange) -> Value {
        change.step.to_v1()["harness"].clone()
    }

    #[test]
    fn an_unavailable_harness_falls_back_with_the_original_request_and_reason() {
        let s = json!({"runs": [run()], "jobs": [job("job-1", "plan", Some("claude"))],
            "workers": [worker("codex-node", &["codex"])]});
        let view = fixture::view(&s);
        let change = fallback(&view, &fixture::config(project()), "job-1").unwrap();
        let doc = change.step.to_v1();
        assert_eq!(doc["harness"], json!("codex"));
        // `_job` already wrote `requested_harness`; a step without it gets the original request.
        assert!(doc.get("requested_harness").is_none() || doc["requested_harness"] == json!("claude"));
        assert_eq!(doc["routing"], json!({}));
        assert_eq!(doc["harness_fallback"]["reason"], json!(UNAVAILABLE_REASON));
        assert_eq!(doc["harness_fallback"]["at"], json!("2027-01-15T08:00:00+00:00"));
        let events = v1_events(&change.events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "job.harness_fallback");
        assert_eq!(events[0].1["requested_harness"], json!("claude"));
        assert_eq!(events[0].1["previous_harness"], json!("claude"));
        assert_eq!(events[0].1["next_harness"], json!("codex"));
        assert_eq!(events[0].1["reason"], json!(UNAVAILABLE_REASON));
        // The original request survives when the step already recorded one.
        let mut requested = job("job-1", "plan", Some("claude"));
        requested["requested_harness"] = json!("claude");
        requested["routing_pending"] = json!({"id": "t", "until": NOW + 60});
        let s = json!({"runs": [run()], "jobs": [requested], "workers": [worker("codex-node", &["codex"])]});
        let change = fallback(&fixture::view(&s), &fixture::config(project()), "job-1").unwrap();
        assert_eq!(change.step.to_v1()["requested_harness"], json!("claude"));
        assert!(change.step.to_v1().get("routing_pending").is_none());
    }

    /// Cautions `harness` on `worker` as a failed sign-in there would (`sched::route::route_outcome`).
    fn caution(view: &mut MemView, worker: &str, harness: &str) {
        let mut failed = job("job-0", "answer", Some(harness));
        failed["worker_id"] = json!(worker);
        let result = json!({"ok": false, "summary": "x", "data": {"failure": {"category": "authentication"}}});
        let events = crate::sched::route::route_outcome(
            view,
            &fixture::step(&failed),
            result.as_object().unwrap(),
            fixture::now(),
        );
        view.apply_events(&events);
    }

    // RETRY-DISPLAY-01: a step that has not run yet moves off an agent the matching machines offer only through
    // cautioned routes, onto an allowed agent with a route that is not. It keeps its agent when a matching machine
    // still offers it through a sound route, once it has run, when a recovery aimed it, and when every route of the
    // other agents is cautioned too: the claim then runs it on the cautioned route rather than not at all.
    #[test]
    fn a_fresh_step_moves_off_an_agent_whose_only_routes_are_cautioned() {
        let config = fixture::config(project());
        let state = |jobs: Vec<Value>, workers: Vec<Value>| json!({"runs": [run()], "jobs": jobs, "workers": workers});
        let fleet = || vec![worker("win", &["codex", "claude"]), worker("mac", &["claude"])];
        let mut view = fixture::view(&state(vec![job("job-1", "plan", Some("codex"))], fleet()));
        assert!(fallback(&view, &config, "job-1").is_none(), "nothing is cautioned yet");
        caution(&mut view, "win", "codex");
        let change = fallback(&view, &config, "job-1").expect("moves");
        assert_eq!(harness(&change), json!("claude"));
        let moved = &change.step.to_v1()["harness_fallback"];
        assert_eq!(moved["reason"], json!(CAUTIONED_REASON));
        assert!(
            moved["caution"]
                .as_str()
                .unwrap()
                .starts_with("Codex on win-host failed to sign in recently"),
            "{moved}"
        );
        assert_eq!(v1_events(&change.events)[0].1["reason"], json!(CAUTIONED_REASON));
        // A sound Codex route elsewhere keeps the agent: the claim prefers that machine instead.
        let mut sound = fixture::view(&state(
            vec![job("job-1", "plan", Some("codex"))],
            vec![
                worker("win", &["codex"]),
                worker("lin", &["codex"]),
                worker("mac", &["claude"]),
            ],
        ));
        caution(&mut sound, "win", "codex");
        assert!(fallback(&sound, &config, "job-1").is_none());
        // A step that ran already, or one a recovery aimed at its target, keeps its agent.
        for (key, value) in [
            ("attempt", json!(1)),
            ("recovery_target", json!({"worker_id": "win", "harness": "codex"})),
        ] {
            let mut step = job("job-1", "plan", Some("codex"));
            step[key] = value;
            let mut aimed = fixture::view(&state(vec![step], fleet()));
            caution(&mut aimed, "win", "codex");
            assert!(fallback(&aimed, &config, "job-1").is_none(), "{key}");
        }
        // With every Claude route cautioned too, nothing is better: the step keeps Codex.
        caution(&mut view, "win", "claude");
        caution(&mut view, "mac", "claude");
        assert!(fallback(&view, &config, "job-1").is_none());
    }

    // A Paseo step falls back to an allowed agent the fleet offers, and a step moves to Paseo only when the project
    // allows it: the default list never does.
    #[test]
    fn omp_and_paseo_fall_back_only_within_the_projects_allowed_agents() {
        let mut config = project();
        config["demo"]["allowed_harnesses"] = json!(["paseo", "codex"]);
        let s = json!({"runs": [run()], "jobs": [job("job-1", "plan", Some("paseo"))],
            "workers": [worker("codex-node", &["codex"])]});
        let change = fallback(&fixture::view(&s), &fixture::config(config.clone()), "job-1").unwrap();
        assert_eq!(harness(&change), json!("codex"));
        let s = json!({"runs": [run()], "jobs": [job("job-1", "plan", Some("codex"))],
            "workers": [worker("paseo-node", &["paseo"])]});
        let change = fallback(&fixture::view(&s), &fixture::config(config), "job-1").unwrap();
        assert_eq!(harness(&change), json!("paseo"));
        assert!(fallback(&fixture::view(&s), &fixture::config(project()), "job-1").is_none());
        let s = json!({"runs": [run()], "jobs": [job("job-1", "plan", Some("claude"))],
            "workers": [worker("omp-node", &["omp"])]});
        assert!(fallback(&fixture::view(&s), &fixture::config(project()), "job-1").is_none());
    }

    #[test]
    fn a_busy_requested_harness_keeps_its_queue_assignment() {
        let busy = json!({"id": "job-0", "run_id": "run-1", "stage": "plan", "status": "running", "harness": "claude",
            "worker_id": "claude-node", "depends_on": []});
        let s = json!({"runs": [run()], "jobs": [busy, job("job-1", "plan", Some("claude"))],
            "workers": [worker("claude-node", &["claude"]), worker("codex-node", &["codex"])]});
        assert!(fallback(&fixture::view(&s), &fixture::config(project()), "job-1").is_none());
    }

    #[test]
    fn a_fallback_keeps_worker_machine_capability_and_stage_constraints() {
        let mut pinned = worker("pinned", &["codex"]);
        pinned["machine"] = json!("gpu-host");
        pinned["capabilities"] = json!(["gpu"]);
        let mut elsewhere = worker("elsewhere", &["claude"]);
        elsewhere["machine"] = json!("other-host");
        let mut j = job("job-1", "plan", Some("claude"));
        j["requirements"] = json!({"worker_id": "pinned", "machines": ["gpu-host"], "capabilities": ["gpu"]});
        let mut config = project();
        config["demo"]["stage_workers"] = json!({"plan": "pinned"});
        let s = json!({"runs": [run()], "jobs": [j.clone()], "workers": [pinned, elsewhere]});
        let change = fallback(&fixture::view(&s), &fixture::config(config), "job-1").unwrap();
        assert_eq!(harness(&change), json!("codex"));
        assert_eq!(change.step.to_v1()["requirements"], j["requirements"]);
    }

    #[test]
    fn a_global_alternative_cannot_relax_missing_pinned_node_requirements() {
        let mut elsewhere = worker("elsewhere", &["codex"]);
        elsewhere["machine"] = json!("other-host");
        for requirements in [
            json!({"worker_id": "missing"}),
            json!({"machines": ["missing-host"]}),
            json!({"capabilities": ["gpu"]}),
        ] {
            let mut j = job("job-1", "plan", Some("claude"));
            j["requirements"] = requirements;
            let s = json!({"runs": [run()], "jobs": [j], "workers": [elsewhere.clone()]});
            assert!(fallback(&fixture::view(&s), &fixture::config(project()), "job-1").is_none());
        }
        let mut config = project();
        config["demo"]["stage_workers"] = json!({"plan": "missing"});
        let s = json!({"runs": [run()], "jobs": [job("job-1", "plan", Some("claude"))], "workers": [elsewhere]});
        assert!(fallback(&fixture::view(&s), &fixture::config(config), "job-1").is_none());
    }

    #[test]
    fn an_explicit_failover_list_can_opt_out_or_exclude_the_alternative() {
        for failover in [json!([]), json!(["claude"])] {
            let mut config = project();
            config["demo"]["failover_harnesses"] = failover;
            let s = json!({"runs": [run()], "jobs": [job("job-1", "plan", Some("claude"))],
                "workers": [worker("codex-node", &["codex"])]});
            assert!(fallback(&fixture::view(&s), &fixture::config(config), "job-1").is_none());
        }
    }

    #[test]
    fn stale_disabled_and_wrong_project_workers_do_not_block_the_fallback() {
        let mut stale = worker("stale", &["claude"]);
        stale["last_seen"] = json!(0);
        let mut other = worker("other-project", &["claude"]);
        other["projects"] = json!(["other"]);
        let s = json!({"runs": [run()], "jobs": [job("job-1", "plan", Some("claude"))],
            "workers": [worker("codex-node", &["codex"]), stale, worker("disabled", &["claude"]), other],
            "nodes": [{"id": "disabled", "enabled": false, "projects": ["demo"]}]});
        let change = fallback(&fixture::view(&s), &fixture::config(project()), "job-1").unwrap();
        assert_eq!(harness(&change), json!("codex"));
    }

    fn lane(explicit: bool) -> Value {
        json!({"runs": [{"id": "run-1", "project": "demo", "status": "implementing", "execution_mode": "lane", "card_id": "card-1"}],
            "cards": [{"id": "card-1", "assignment_explicit": explicit, "assignee": {"harness": "claude"}}]})
    }

    #[test]
    fn a_harness_the_owner_chose_on_the_card_never_falls_back() {
        for (explicit, moves) in [(true, false), (false, true)] {
            let mut s = lane(explicit);
            s["jobs"] = json!([job("job-1", "implement", Some("claude"))]);
            s["workers"] = json!([worker("codex-node", &["codex"])]);
            let view = fixture::view(&s);
            assert_eq!(fallback(&view, &fixture::config(project()), "job-1").is_some(), moves);
            let step = view.step("job-1").unwrap();
            assert_eq!(owner_chose_harness(&view, &view.run("run-1").unwrap(), &step), explicit);
        }
        // Review, answer and test steps are not the owner's choice.
        let mut s = lane(true);
        s["jobs"] = json!([job("job-1", "review", Some("claude"))]);
        let view = fixture::view(&s);
        let step = view.step("job-1").unwrap();
        assert!(!owner_chose_harness(&view, &view.run("run-1").unwrap(), &step));
    }

    // CHAT-PROPOSALS-01: a step whose agent the owner switched keeps it, whatever its stage and whatever the card says.
    #[test]
    fn a_step_whose_agent_the_owner_switched_never_falls_back() {
        for stage in ["implement", "review"] {
            let mut s = lane(false);
            let mut step = job("job-1", stage, Some("claude"));
            step["owner_harness"] = json!(true);
            s["jobs"] = json!([step]);
            s["workers"] = json!([worker("codex-node", &["codex"])]);
            let view = fixture::view(&s);
            assert!(
                fallback(&view, &fixture::config(project()), "job-1").is_none(),
                "{stage}"
            );
            assert!(
                take(&view, &fixture::config(project()), "codex-node").is_none(),
                "{stage}"
            );
            let step = view.step("job-1").unwrap();
            assert!(
                owner_chose_harness(&view, &view.run("run-1").unwrap(), &step),
                "{stage}"
            );
        }
    }

    fn take(view: &MemView, config: &Config, caller: &str) -> Option<HarnessChange> {
        let step = view.step("job-1").unwrap();
        let run = view.run("run-1").unwrap();
        let caller = view.worker(caller).unwrap();
        take_free_harness(
            view,
            config,
            fixture::now(),
            &step,
            &run,
            &caller,
            &view.workers(),
            &view.running_steps(),
        )
    }

    #[test]
    fn an_auto_step_takes_the_callers_free_harness_when_its_own_has_no_free_machine() {
        let busy = json!({"id": "job-0", "run_id": "run-2", "stage": "implement", "status": "running", "harness": "codex",
            "worker_id": "codex-node", "depends_on": []});
        let s = json!({"runs": [run()], "jobs": [busy, job("job-1", "implement", Some("codex"))],
            "workers": [worker("codex-node", &["codex"]), worker("claude-node", &["claude"])]});
        let view = fixture::view(&s);
        let change = take(&view, &fixture::config(project()), "claude-node").unwrap();
        assert_eq!(harness(&change), json!("claude"));
        let events = v1_events(&change.events);
        assert_eq!(events[0].1["from"], json!("codex"));
        assert_eq!(events[0].1["to"], json!("claude"));
        assert_eq!(events[0].1["reason"], json!("no free machine offers codex"));
        // A free machine with the planned harness takes the step instead.
        let s = json!({"runs": [run()], "jobs": [job("job-1", "implement", Some("codex"))],
            "workers": [worker("codex-node", &["codex"]), worker("claude-node", &["claude"])]});
        assert!(take(&fixture::view(&s), &fixture::config(project()), "claude-node").is_none());
        // Only implementation steps, and never a step the owner pinned or a step bound to a worker.
        let mut pinned = lane(true);
        pinned["jobs"] = json!([job("job-1", "implement", Some("codex"))]);
        pinned["workers"] = json!([worker("claude-node", &["claude"])]);
        assert!(take(&fixture::view(&pinned), &fixture::config(project()), "claude-node").is_none());
        let mut bound = job("job-1", "implement", Some("codex"));
        bound["requirements"] = json!({"worker_id": "codex-node"});
        let s = json!({"runs": [run()], "jobs": [bound], "workers": [worker("claude-node", &["claude"])]});
        assert!(take(&fixture::view(&s), &fixture::config(project()), "claude-node").is_none());
        let s = json!({"runs": [run()], "jobs": [job("job-1", "review", Some("codex"))],
            "workers": [worker("claude-node", &["claude"])]});
        assert!(take(&fixture::view(&s), &fixture::config(project()), "claude-node").is_none());
    }

    fn tick(view: &mut MemView, config: &Config, at: i64) -> Vec<NewEvent> {
        let events = rehome_unserved_after(view, config, TsUs::from_secs(at), REHOME_WAIT_S);
        view.apply_events(&events);
        events
    }

    #[test]
    fn an_unserved_harness_moves_after_ten_minutes_and_a_served_one_waits() {
        let config = fixture::config(project());
        let mut codex = worker("codex-node", &["codex"]);
        let s =
            json!({"runs": [run()], "jobs": [job("job-1", "implement", Some("claude"))], "workers": [codex.clone()]});
        let mut view = fixture::view(&s);
        assert!(v1_events(&tick(&mut view, &config, NOW)).is_empty());
        assert_eq!(
            view.step("job-1").unwrap().to_v1()["harness_unserved_since"],
            json!(NOW as f64)
        );
        codex["last_seen"] = json!(NOW + 599);
        view.put(&Worker::from_v1(&codex).unwrap());
        assert!(tick(&mut view, &config, NOW + 599).is_empty());
        codex["last_seen"] = json!(NOW + 600);
        view.put(&Worker::from_v1(&codex).unwrap());
        let events = v1_events(&tick(&mut view, &config, NOW + 600));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1["from"], json!("claude"));
        assert_eq!(events[0].1["to"], json!("codex"));
        assert_eq!(events[0].1["reason"], json!("no online worker offers claude"));
        let doc = view.step("job-1").unwrap().to_v1();
        assert_eq!(doc["harness"], json!("codex"));
        assert!(doc.get("harness_unserved_since").is_none());
    }

    #[test]
    fn a_harness_that_comes_back_clears_the_wait_and_a_pinned_step_never_moves() {
        let config = fixture::config(project());
        let s = json!({"runs": [run()], "jobs": [job("job-1", "implement", Some("claude"))],
            "workers": [worker("codex-node", &["codex"])]});
        let mut view = fixture::view(&s);
        tick(&mut view, &config, NOW);
        view.put(&Worker::from_v1(&worker("claude-node", &["claude"])).unwrap());
        tick(&mut view, &config, NOW);
        assert!(
            view.step("job-1")
                .unwrap()
                .to_v1()
                .get("harness_unserved_since")
                .is_none()
        );
        // With nobody serving the project at all, there is nothing to wait for and nothing moves.
        let s = json!({"runs": [run()], "jobs": [job("job-1", "implement", Some("claude"))], "workers": []});
        let mut view = fixture::view(&s);
        assert!(tick(&mut view, &config, NOW).is_empty());
        // The owner's pin: the step waits for its harness however long it takes.
        let mut s = lane(true);
        s["jobs"] = json!([job("job-1", "implement", Some("claude"))]);
        let mut codex = worker("codex-node", &["codex"]);
        s["workers"] = json!([codex.clone()]);
        let mut view = fixture::view(&s);
        for at in [NOW, NOW + 600, NOW + 7200] {
            codex["last_seen"] = json!(at);
            view.put(&Worker::from_v1(&codex).unwrap());
            assert!(tick(&mut view, &config, at).is_empty());
        }
        assert_eq!(view.step("job-1").unwrap().to_v1()["harness"], json!("claude"));
        // A marker left from before the pin is cleared rather than kept forever.
        let mut marked = job("job-1", "implement", Some("claude"));
        marked["harness_unserved_since"] = json!(NOW as f64);
        s["jobs"] = json!([marked]);
        let mut view = fixture::view(&s);
        assert_eq!(tick(&mut view, &config, NOW + 7200).len(), 1);
        let doc = view.step("job-1").unwrap().to_v1();
        assert!(doc.get("harness_unserved_since").is_none());
        assert_eq!(doc["harness"], json!("claude"));
    }

    // A step whose agent no online machine of its project runs is reported once it has waited the rehome window and
    // could not move: a Paseo-only project with a Codex machine, and a card pinned to an agent whose machine left.
    #[test]
    fn a_step_left_waiting_for_an_agent_nobody_runs_is_reported_after_the_rehome_window() {
        let mut config = project();
        config["demo"]["allowed_harnesses"] = json!(["paseo"]);
        let config = fixture::config(config);
        let mut planned = job("job-1", "plan", Some("paseo"));
        planned["created_at"] = json!(v1_now(TsUs::from_secs(NOW)));
        let mut codex = worker("codex-node", &["codex"]);
        let s = json!({"runs": [run()], "jobs": [planned], "workers": [codex.clone()]});
        let mut view = fixture::view(&s);
        tick(&mut view, &config, NOW);
        assert_eq!(unserved_step(&view, &config, TsUs::from_secs(NOW + 599), "run-1"), None);
        codex["last_seen"] = json!(NOW + 600);
        view.put(&Worker::from_v1(&codex).unwrap());
        assert!(
            v1_events(&tick(&mut view, &config, NOW + 600)).is_empty(),
            "nothing to move to"
        );
        let waiting = unserved_step(&view, &config, TsUs::from_secs(NOW + 600), "run-1").expect("reported");
        assert_eq!(
            (waiting.step_id.as_str(), waiting.harness.as_str(), waiting.pinned),
            ("job-1", "paseo", false)
        );
        let mut paseo = worker("paseo-node", &["paseo"]);
        paseo["last_seen"] = json!(NOW + 600);
        view.put(&Worker::from_v1(&paseo).unwrap());
        assert_eq!(unserved_step(&view, &config, TsUs::from_secs(NOW + 600), "run-1"), None);
        // Pinned: no marker, so the wait starts when a machine last ran the agent (or the step was created).
        let mut s = lane(true);
        let mut pinned = job("job-1", "implement", Some("claude"));
        pinned["created_at"] = json!(v1_now(TsUs::from_secs(NOW - 3600)));
        s["jobs"] = json!([pinned]);
        let mut codex = worker("codex-node", &["codex"]);
        codex["last_seen"] = json!(NOW + 600);
        s["workers"] = json!([codex, worker("claude-node", &["claude"])]);
        let view = fixture::view(&s);
        let config = fixture::config(project());
        assert_eq!(unserved_step(&view, &config, TsUs::from_secs(NOW + 599), "run-1"), None);
        let waiting = unserved_step(&view, &config, TsUs::from_secs(NOW + 600), "run-1").expect("reported");
        assert!(waiting.pinned && waiting.harness == "claude");
        assert_eq!(agent_label("paseo"), "Paseo");
    }

    // A step that failed on a sandbox, or ran in a stricter mode than full access, never falls back onto omp or
    // Paseo, which run with their worker's own settings; Codex and Claude still take it.
    #[test]
    fn a_sandboxed_or_stricter_step_never_falls_back_onto_omp_or_paseo() {
        let mut config = project();
        config["demo"]["allowed_harnesses"] = json!(["codex", "paseo", "claude"]);
        let config = fixture::config(config);
        let mut step = job("job-1", "plan", Some("codex"));
        step["harness_profile"] = json!({"permission_mode": "read_only"});
        let s = json!({"runs": [run()], "jobs": [step.clone()], "workers": [worker("paseo-node", &["paseo"])]});
        assert!(fallback(&fixture::view(&s), &config, "job-1").is_none());
        step["harness_profile"] = json!({"permission_mode": "full_access"});
        let s = json!({"runs": [run()], "jobs": [step.clone()], "workers": [worker("paseo-node", &["paseo"])]});
        assert_eq!(
            harness(&fallback(&fixture::view(&s), &config, "job-1").unwrap()),
            json!("paseo")
        );
        step["result"] = json!({"ok": false, "data": {"failure": {"category": "sandbox", "reason": "denied"}}});
        let s = json!({"runs": [run()], "jobs": [step.clone()],
            "workers": [worker("paseo-node", &["paseo"]), worker("claude-node", &["claude"])]});
        assert_eq!(
            harness(&fallback(&fixture::view(&s), &config, "job-1").unwrap()),
            json!("claude")
        );
    }

    #[test]
    fn v1_timestamps_leave_out_a_zero_fraction() {
        assert_eq!(v1_now(TsUs::from_secs(NOW)), "2027-01-15T08:00:00+00:00");
        assert_eq!(v1_now(TsUs(NOW * 1_000_000 + 1500)), "2027-01-15T08:00:00.001500+00:00");
    }

    #[derive(Debug, Clone)]
    enum Action {
        Arrive { harnesses: u8, capacity: u8 },
        Leave(u8),
        Fail(u8),
        Busy(u8),
        Advance(u16),
        Tick,
        Claim(u8),
    }

    fn action() -> impl Strategy<Value = Action> {
        prop_oneof![
            (0u8..4, 1u8..3).prop_map(|(harnesses, capacity)| Action::Arrive { harnesses, capacity }),
            any::<u8>().prop_map(Action::Leave),
            any::<u8>().prop_map(Action::Fail),
            any::<u8>().prop_map(Action::Busy),
            (1u16..900).prop_map(Action::Advance),
            Just(Action::Tick),
            any::<u8>().prop_map(Action::Claim),
        ]
    }

    proptest! {
        /// A step whose card has an owner-pinned provider is never assigned another provider, whatever workers
        /// arrive, leave, fill up or fail and however much time passes (`ARCHITECTURE.md` 4.3).
        #[test]
        fn an_owner_pinned_provider_is_never_switched(actions in prop::collection::vec(action(), 1..40)) {
            let config = fixture::config(project());
            let mut s = lane(true);
            s["jobs"] = json!([job("job-1", "implement", Some("claude")), job("job-2", "plan", Some("claude"))]);
            let mut view = fixture::view(&s);
            let mut now = NOW;
            let mut workers: Vec<Value> = Vec::new();
            for action in actions {
                match action {
                    Action::Arrive { harnesses, capacity } => {
                        let offered: Vec<&str> = match harnesses { 0 => vec!["codex"], 1 => vec!["claude"], 2 => vec!["codex", "claude"], _ => vec![] };
                        let mut w = worker(&format!("worker-{}", workers.len()), &offered);
                        w["capacity"] = json!(capacity);
                        w["last_seen"] = json!(now);
                        view.put(&Worker::from_v1(&w).unwrap());
                        workers.push(w);
                    }
                    Action::Leave(i) if !workers.is_empty() => {
                        let n = workers.len();
                        let w = &mut workers[i as usize % n];
                        w["last_seen"] = json!(0);
                        view.put(&Worker::from_v1(w).unwrap());
                    }
                    Action::Fail(i) if !workers.is_empty() => {
                        let id = workers[i as usize % workers.len()]["id"].clone();
                        for job_id in ["job-1", "job-2"] {
                            let mut doc = view.step(job_id).unwrap().to_v1();
                            doc["failed_workers"] = json!([id]);
                            view.put(&Step::from_v1(&doc).unwrap());
                        }
                    }
                    Action::Busy(i) if !workers.is_empty() => {
                        let id = workers[i as usize % workers.len()]["id"].clone();
                        let busy = json!({"id": format!("busy-{now}-{i}"), "run_id": "run-2", "stage": "implement",
                            "status": "running", "harness": "codex", "worker_id": id, "depends_on": []});
                        view.put(&Step::from_v1(&busy).unwrap());
                    }
                    Action::Advance(seconds) => {
                        now += i64::from(seconds);
                        for w in &mut workers {
                            if w["last_seen"] != json!(0) {
                                w["last_seen"] = json!(now);
                                view.put(&Worker::from_v1(w).unwrap());
                            }
                        }
                    }
                    Action::Tick => {
                        let events = rehome_unserved_after(&view, &config, TsUs::from_secs(now), REHOME_WAIT_S);
                        view.apply_events(&events);
                    }
                    Action::Claim(i) if !workers.is_empty() => {
                        let at = TsUs::from_secs(now);
                        let caller = view.worker(workers[i as usize % workers.len()]["id"].as_str().unwrap()).unwrap();
                        let run = view.run("run-1").unwrap();
                        for job_id in ["job-1", "job-2"] {
                            let step = view.step(job_id).unwrap();
                            if let Some(change) = fallback_unavailable_harness(&view, &config, at, &step, &run, &view.workers()) {
                                view.apply_events(&change.events);
                            }
                            let step = view.step(job_id).unwrap();
                            if let Some(change) = take_free_harness(&view, &config, at, &step, &run, &caller,
                                &view.workers(), &view.running_steps()) {
                                view.apply_events(&change.events);
                            }
                            let step = view.step(job_id).unwrap();
                            for w in eligible_workers(&view, &step, &config, at).unwrap() {
                                prop_assert!(w.to_v1()["harnesses"].as_array().unwrap().contains(&json!("claude")));
                            }
                        }
                    }
                    _ => {}
                }
                for job_id in ["job-1", "job-2"] {
                    prop_assert_eq!(view.step(job_id).unwrap().to_v1()["harness"].clone(), json!("claude"));
                }
            }
        }
    }

    // --- COMPUTER-USE-REQUEST-01 --------------------------------------------------------------------------------------

    /// `id` on `demo` with `harnesses`, a passed check at `level` for each of `checked` a minute ago, and `settle` as
    /// its report of how it settles computer-use requests (`null`: an older worker that says nothing).
    fn checked(id: &str, harnesses: &[&str], checked: &[&str], level: &str, settle: Value) -> Value {
        let mut w = worker(id, harnesses);
        let entry = json!({"level": level, "verified_at": NOW - 60, "checked_at": NOW - 60, "reason": null});
        w["computer_use"] = Value::Object(checked.iter().map(|h| (h.to_string(), entry.clone())).collect());
        if !settle.is_null() {
            w["computer_use_settle"] = settle;
        }
        w
    }

    fn asking(harness: Option<&str>, request: Value) -> Value {
        let mut j = job("job-1", "implement", harness);
        j["computer_use_request"] = request;
        j["computer_use"] = json!(true);
        j
    }

    fn covers(job: &Value, worker: &Value) -> Result<(), String> {
        computer_use_covers(&MemView::new(), job, worker, fixture::now())
    }

    // DESKTOP-AGENTS-01
    #[test]
    fn a_step_that_needs_computer_use_moves_only_onto_an_agent_that_has_it() {
        let view = MemView::new();
        let worker = json!({"id": "w", "machine": "win", "harnesses": ["codex", "claude"]});
        let step = |harness: &str| json!({"harness": harness, "desktop_agents": {"win": ["codex"], "mac": ["claude"]}});
        assert!(covers(&step("codex"), &worker).is_ok());
        assert!(
            covers(&step("claude"), &worker).is_err(),
            "Claude can on the other machine, not here"
        );
        assert!(covers(&json!({"harness": "claude"}), &worker).is_ok());
        let alone = json!({"harness": "codex", "desktop_agents": {"win": ["codex"]}});
        let somewhere = |harness: &str| computer_use_somewhere(&view, &alone, harness, &[&worker], fixture::now());
        assert!(somewhere("codex") && !somewhere("claude"));
    }

    // DESKTOP-AGENTS-01: a repair stays where the work was pinned, unless the owner chose another machine or agent.
    #[test]
    fn a_repair_is_pinned_like_the_work_unless_the_owner_chose_otherwise() {
        let mut view = MemView::new();
        view.put(&Worker::from_v1(&json!({"id": "w-mac", "machine": "mac", "harnesses": ["claude"]})).unwrap());
        view.put(&Worker::from_v1(&json!({"id": "w-win", "machine": "win", "harnesses": ["codex"]})).unwrap());
        view.put(&Run::from_v1(&json!({"id": "run-1", "card_id": "card-1", "status": "running"})).unwrap());
        let step = |id: &str, status: &str, machine: &str, agent: &str| {
            let mut desktop = json!({});
            desktop[machine] = json!([agent]);
            Step::from_v1(
                &json!({"id": id, "run_id": "run-1", "stage": "implement", "status": status, "harness": agent,
                "requirements": {"machines": [machine]}, "desktop_agents": desktop}),
            )
            .unwrap()
        };
        view.put(&step("job-1", "succeeded", "win", "codex"));
        view.put(&step("job-2", "superseded", "mac", "claude"));
        let pin = implementation_pin(&view, "run-1", "claude").expect("pinned");
        assert_eq!(pin.requirements["machines"], json!(["win"]));
        assert_eq!(pin.harness.as_deref(), Some("codex"));
        let mut chosen = |assignee: Value| {
            view.put(
                &crate::entities::card::Card::from_v1(
                    &json!({"id": "card-1", "assignment_explicit": true, "assignee": assignee}),
                )
                .unwrap(),
            );
            implementation_pin(&view, "run-1", "claude")
        };
        let agent = chosen(json!({"harness": "claude"})).expect("still on the machine");
        assert_eq!((agent.desktop, agent.harness), (None, None));
        assert_eq!(chosen(json!({"harness": "claude", "worker_id": "w-mac"})), None);
    }

    // A step goes only to a machine whose checked level for the step's own agent covers the request, read now: a
    // stale, missing or malformed report never covers; Paseo never; a worker that does not report how it settles
    // requests never; apps and sites only where the agent approves them ahead of time; never a machine the step was
    // refused on. A step without a request, and one without an agent (a trusted command), always passes.
    #[test]
    fn only_a_checked_level_of_the_steps_agent_covers_a_computer_use_request() {
        let both = json!({"codex": {"apps": true, "sites": true}, "claude": {"apps": true, "sites": true}});
        let none = json!({"codex": {"apps": false, "sites": false}});
        let desktop = asking(Some("codex"), json!({"level": "desktop", "apps": [], "sites": []}));
        let browser = asking(Some("codex"), json!({"level": "browser", "apps": [], "sites": []}));
        let full = checked("w", &["codex", "claude"], &["codex"], "desktop", none.clone());
        assert_eq!(covers(&desktop, &full), Ok(()));
        assert_eq!(covers(&browser, &full), Ok(()), "desktop covers browser");
        let only_browser = checked("w", &["codex"], &["codex"], "browser", none.clone());
        assert_eq!(covers(&browser, &only_browser), Ok(()));
        assert_eq!(
            covers(&desktop, &only_browser),
            Err("Codex has no checked Desktop level on this machine".to_string())
        );
        let claude_only = checked("w", &["codex", "claude"], &["claude"], "desktop", both.clone());
        assert!(
            covers(&desktop, &claude_only).is_err(),
            "another agent's check is not the step's"
        );
        let mut stale = full.clone();
        stale["computer_use"]["codex"]["verified_at"] = json!(NOW - kordlet_types::link::COMPUTER_USE_STALE_S - 1);
        assert!(covers(&desktop, &stale).is_err(), "stale");
        let mut malformed = full.clone();
        malformed["computer_use"]["codex"] = json!({"level": "root", "verified_at": NOW});
        assert!(covers(&desktop, &malformed).is_err(), "malformed");
        let mut missing = full.clone();
        missing["computer_use"] = json!({});
        assert!(covers(&desktop, &missing).is_err(), "missing");
        let older = checked("w", &["codex"], &["codex"], "desktop", Value::Null);
        assert!(
            covers(&desktop, &older).unwrap_err().contains("does not settle"),
            "an older worker never takes a computer-use step"
        );
        let paseo = asking(Some("paseo"), json!({"level": "browser", "apps": [], "sites": []}));
        let paseo_node = checked("w", &["paseo"], &["paseo"], "desktop", json!({"paseo": {"apps": true}}));
        assert_eq!(
            covers(&paseo, &paseo_node),
            Err("Paseo cannot run a step that asks for computer use".to_string())
        );

        // Lists: the agent must approve them ahead of time.
        let apps = asking(
            Some("codex"),
            json!({"level": "desktop", "apps": ["Safari"], "sites": []}),
        );
        let sites = asking(
            Some("codex"),
            json!({"level": "browser", "apps": [], "sites": ["example.com"]}),
        );
        assert_eq!(
            covers(&apps, &full),
            Err("Codex on this machine cannot approve apps ahead of time".to_string())
        );
        assert_eq!(
            covers(&sites, &full),
            Err("Codex on this machine cannot approve sites ahead of time".to_string())
        );
        let settles = checked("w", &["codex", "claude"], &["codex"], "desktop", both.clone());
        assert_eq!(covers(&apps, &settles), Ok(()));
        assert_eq!(covers(&sites, &settles), Ok(()));
        let mut refused = apps.clone();
        refused["computer_use_refused"] = json!([{"worker_id": "w", "reason": "app_declined", "names": ["Safari"]}]);
        assert_eq!(
            covers(&refused, &settles),
            Err("the owner declined an app this step lists on this machine".to_string())
        );
        refused["computer_use_refused"][0]["worker_id"] = json!("other");
        assert_eq!(covers(&refused, &settles), Ok(()), "refused elsewhere only");

        // The older grant reads as desktop with no lists; no request and no agent pass.
        let mut legacy = job("job-1", "implement", Some("codex"));
        legacy["computer_use"] = json!(true);
        assert!(covers(&legacy, &only_browser).is_err());
        assert_eq!(covers(&legacy, &full), Ok(()));
        let bare = worker("w", &["codex"]);
        assert_eq!(covers(&job("job-1", "implement", Some("codex")), &bare), Ok(()));
        assert!(covers(&asking(None, json!({"level": "desktop"})), &bare).is_err());
        let mut current = bare;
        current["computer_use_settle"] = json!({});
        assert_eq!(covers(&asking(None, json!({"level": "desktop"})), &current), Ok(()));
    }

    // The claim's pool keeps only the machines that cover a step's request, the unserved reading names each online
    // machine that does not and why, and the unavailable-agent fallback keeps the request: it moves the step only onto
    // an agent a machine covers it with.
    #[test]
    fn the_claim_pool_the_unserved_reading_and_the_fallback_keep_the_computer_use_request() {
        let request = json!({"level": "desktop", "apps": [], "sites": []});
        let settle = json!({"codex": {"apps": false, "sites": false}, "claude": {"apps": false, "sites": false}});
        let covering = checked("covering", &["codex"], &["codex"], "desktop", settle.clone());
        let browser = checked("browser", &["codex"], &["codex"], "browser", settle.clone());
        let s = json!({"runs": [run()], "jobs": [asking(Some("codex"), request.clone())],
            "workers": [covering, browser.clone()]});
        let view = fixture::view(&s);
        let config = fixture::config(project());
        let step = view.step("job-1").unwrap();
        let ids: Vec<String> = eligible_workers(&view, &step, &config, fixture::now())
            .unwrap()
            .iter()
            .map(|w| w.id().to_string())
            .collect();
        assert_eq!(ids, ["covering"]);
        assert_eq!(computer_use_unserved(&view, &config, fixture::now(), "run-1"), None);

        let mut disabled = s.clone();
        disabled["nodes"] = json!([{"id": "covering", "revoked": true}, {"id": "browser", "enabled": false}]);
        let unavailable = computer_use_unserved(&fixture::view(&disabled), &config, fixture::now(), "run-1").unwrap();
        assert!(
            unavailable.missing.is_empty(),
            "revoked and disabled nodes are not online coverage"
        );

        let s = json!({"runs": [run()], "jobs": [asking(Some("codex"), request.clone())], "workers": [browser]});
        let view = fixture::view(&s);
        let unserved = computer_use_unserved(&view, &config, fixture::now(), "run-1").unwrap();
        assert_eq!(
            (unserved.step_id.as_str(), unserved.harness.as_str(), unserved.level),
            ("job-1", "codex", kordlet_types::link::ComputerUseLevel::Desktop)
        );
        assert_eq!(
            unserved.missing,
            [ComputerUseMissing {
                worker_id: "browser".into(),
                machine: "browser-host".into(),
                reason: "Codex has no checked Desktop level on this machine".into(),
            }]
        );
        let mut held = asking(Some("codex"), request.clone());
        held["recovery_not_before"] = json!((NOW + 60) as f64);
        held["computer_use_wait"] = json!({"until": (NOW + 60) as f64, "worker_id": "browser"});
        let s = json!({"runs": [run()], "jobs": [held], "workers": [worker("browser", &["codex"])]});
        assert_eq!(
            computer_use_unserved(&fixture::view(&s), &config, fixture::now(), "run-1"),
            None,
            "a step held for app approvals waits for the owner, not for a machine"
        );

        // No Claude machine: the fallback moves the step to Codex only on a machine that covers it with Codex.
        let unchecked = checked("codex-node", &["codex"], &[], "desktop", settle.clone());
        let s = json!({"runs": [run()], "jobs": [asking(Some("claude"), request.clone())], "workers": [unchecked]});
        assert!(fallback(&fixture::view(&s), &config, "job-1").is_none());
        let codex = checked("codex-node", &["codex"], &["codex"], "desktop", settle);
        let s = json!({"runs": [run()], "jobs": [asking(Some("claude"), request.clone())], "workers": [codex]});
        let change = fallback(&fixture::view(&s), &config, "job-1").unwrap();
        let doc = change.step.to_v1();
        assert_eq!(
            (&doc["harness"], &doc["computer_use_request"], &doc["computer_use"]),
            (&json!("codex"), &request, &json!(true))
        );
    }
}
