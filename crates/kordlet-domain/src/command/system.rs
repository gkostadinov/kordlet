//! Command family `system`: the controller's own clock, its start, and the journal path of the families that have
//! no domain fold.

use kordlet_types::events::system::SystemEvent;
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission, on_top};
use crate::reply::Reply as AnyReply;
use crate::view::{View, v1_event};

/// Commands of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// One pass of v1's clock thread (`swarmhub/server.py:771-775`): `Controller.tick` (`_recover`, then
    /// `_rehome_unserved_harness`), then the board tick. Hub intake and history polling are I/O services.
    ///
    /// v1 commits `Controller.tick` and the board tick in separate transactions; here they are one decision, so
    /// both commit or neither does. Nothing reads between the two in v1, so the outcome is the same.
    Tick,
    /// The controller started; `last_alive` is the previous run's last-alive time. Parity mode ignores it; with
    /// `RestartGrace` it extends the leases that were live at the shutdown (`expiry::restart_grace`).
    ///
    /// As v1's `Controller.__init__` (`swarmhub/controller.py:171-174`): the event `controller.started`
    /// `{"version": "0.1.0"}` with no run, then `projects::initialize`, which rehydrates the owner-managed project
    /// settings. v1 commits the two in separate transactions, so a refused rehydration keeps the event and answers
    /// `Reply::RejectedAfterCommit` (v1's process then fails to start).
    Started { last_alive: Option<TsUs> },
    /// Appends events of the families with no domain fold (`eval`, `memory`, `release`) unchanged.
    Record { events: Vec<NewEvent> },
    /// One parsed session from the history poller (`swarmhub/session_history.py:194-263`): the import's runs,
    /// cards, messages and settings, decided by `session_history::import`.
    ImportHistory { body: Map<String, Value> },
    /// One hub snapshot from the hub-intake poller (`swarmhub/hub_intake.py:237-306`, `HubIntake.refresh`): the
    /// tasks, agents and intake settings it read, decided by `hub_intake::import` into cards, origin rows and
    /// `card.external_imported` or `card.external_updated` events in one decision, as v1's one transaction.
    ImportHub { body: Map<String, Value> },
    /// A poller's own setting (v1 `set_setting` outside any import): its status (`hub_intake.py:173`,
    /// `session_history.py:312`) or the history cursor (`session_history.py:300`). Only [`POLLER_SETTINGS`] are
    /// accepted.
    PollerSetting { key: String, data: Value },
    /// `kordlet import archive` (P6-06): queues one `archive` step per project on the machine that hosts the private
    /// transcript reader, decided by [`queue_archive`]. `body` is `{machine?, project?, since?, budget?}`.
    QueueArchive { body: Map<String, Value> },
    /// The eval role queues a candidate replay as a `replay` step (P7-03), decided by [`queue_replay`]; it reaches the
    /// controller over the eval channel (`kordlet_controller::admin_sock`).
    QueueReplay { body: Map<String, Value> },
    /// What the controller's custody sessions spent on one attempt of a replay step (P5-04, P7-03), decided by
    /// [`record_replay_spend`]; only the actor [`CUSTODY_ACTOR`] submits it.
    RecordReplaySpend {
        step_id: String,
        attempt: i64,
        account: Value,
    },
    /// A mark on one replicate of a replay attempt (P7-03, P7-04): its session ended, its workspace was destroyed, or
    /// its oracle was given out. Decided by [`record_replay_gate`]; only the actor [`CUSTODY_ACTOR`] submits it (the
    /// controller, on its worker's report and before it answers with an oracle).
    RecordReplayGate {
        step_id: String,
        attempt: i64,
        replicate: u32,
        mark: GateMark,
    },
    /// The owner records (or, with `None`, forgets) their login uid on an enrolled worker's host, which no replay
    /// worker there may run as (`crate::sched::eligible::REPLAY_OWNER_UIDS`). Decided by [`set_replay_owner_uid`];
    /// only the actor [`OWNER_ACTOR`] submits it.
    SetReplayOwnerUid { worker_id: String, uid: Option<u32> },
}

/// The actor of the owner's own commands.
pub const OWNER_ACTOR: &str = "owner";

/// [`Cmd::SetReplayOwnerUid`]: keeps `uid` for the enrolled worker `worker_id` (a worker the controller registered:
/// its id is what its credential binds), or forgets it.
pub fn set_replay_owner_uid(ctx: &mut Ctx<'_>, worker_id: &str, uid: Option<u32>) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    let key = crate::sched::eligible::REPLAY_OWNER_UIDS;
    let mut owners = ctx
        .view
        .setting(key)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    match uid {
        Some(uid) => {
            owners.insert(worker_id.to_string(), Value::from(uid));
        }
        None => {
            owners.remove(worker_id);
        }
    }
    let mut decision = Decision::events(vec![crate::entities::settings::put(key, Value::Object(owners))]);
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "worker_id": worker_id, "uid": uid}));
    Ok(decision)
}

/// A mark on a replicate of a replay attempt ([`Cmd::RecordReplayGate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateMark {
    /// The replicate's session took its first model turn: replicates start in order, one at a time, and none once an
    /// oracle of the attempt is out.
    Started,
    /// The replicate's session ended: it takes no more model turns.
    Ended,
    /// Its workspace was destroyed (and its session ended).
    Destroyed,
    /// Its oracle was given out: only once, and only after [`GateMark::Destroyed`].
    Released,
}

/// The run kind of an archive import; its one step has stage `archive`.
pub const ARCHIVE_RUN_KIND: &str = "archive_import";
/// The most sessions one archive step may summarise.
pub const ARCHIVE_MAX_BUDGET: u64 = 500;

/// The settings `Cmd::PollerSetting` may write: v1's `hub_intake:status`, `session_history:status` and
/// `session_history:cursor`.
pub const POLLER_SETTINGS: [&str; 3] = ["hub_intake:status", "session_history:status", "session_history:cursor"];

/// v1's controller version (`controller.py:172`), written on every start.
pub const V1_CONTROLLER_VERSION: &str = "0.1.0";

/// Replies of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Tick => {
            let mut events = crate::expiry::recover(ctx);
            let rehomed = on_top(ctx, &events, crate::sched::fallback::rehome_unserved);
            events.extend(rehomed);
            let board = on_top(ctx, &events, crate::board::tick::tick);
            let mut decision = Decision::events(events);
            decision.merge(board);
            // `WorkflowTemplates`: a template run whose phase approval was decided without its reaction resumes here.
            let resumed = on_top(ctx, &decision.events, crate::workflow::engine::sweep);
            decision.events.extend(resumed);
            Ok(decision)
        }
        Cmd::Started { last_alive } => {
            let mut decision = started_with(ctx, crate::projects::initialize);
            // `RestartGrace`: leases live at the shutdown are extended by the downtime, capped.
            if ctx.flags.on(kordlet_types::Flag::RestartGrace)
                && let Some(alive) = last_alive
            {
                decision
                    .leases
                    .extend(crate::expiry::restart_grace(ctx.view, ctx.config, ctx.now, alive));
            }
            Ok(decision)
        }
        Cmd::Record { events } => {
            if let Some(other) = events
                .iter()
                .find(|e| !matches!(e.event, Event::Eval(_) | Event::Memory(_) | Event::Release(_)))
            {
                return Err(Rejection::BadRequest(format!(
                    "Record accepts eval, memory and release events only, not {}",
                    other.event.kind_name()
                )));
            }
            Ok(Decision::events(events))
        }
        Cmd::ImportHistory { body } => crate::session_history::import(ctx, &body),
        Cmd::ImportHub { body } => crate::hub_intake::import(ctx, &body),
        Cmd::PollerSetting { key, data } => {
            // `github:<project>` is the branch list the controller's own forge read stored, in the shape of a
            // worker's observation (`board::card::branches` checks it again before it uses it).
            if !POLLER_SETTINGS.contains(&key.as_str()) && !key.starts_with("github:") {
                return Err(Rejection::BadRequest(format!("{key} is not a poller setting")));
            }
            let mut events = vec![crate::entities::settings::put(&key, data.clone())];
            if key == "hub_intake:status" {
                // v1 `HubIntake._record_status` records `hub_intake.<availability>` when the status changes
                // (`swarmhub/hub_intake.py:174-175`).
                let seen = |status: &Value, field: &str| status.get(field).cloned().unwrap_or(Value::Null);
                let previous = ctx.view.setting(&key).unwrap_or(Value::Null);
                if (seen(&data, "availability"), seen(&data, "reason"))
                    != (seen(&previous, "availability"), seen(&previous, "reason"))
                    && let Some(availability) = data.get("availability").and_then(Value::as_str)
                {
                    let mut fields = Map::new();
                    fields.insert("reason".to_string(), seen(&data, "reason"));
                    events.extend(v1_event(&format!("hub_intake.{availability}"), fields, None));
                }
            }
            Ok(Decision::events(events))
        }
        Cmd::QueueArchive { body } => queue_archive(ctx, &body),
        Cmd::QueueReplay { body } => queue_replay(ctx, &body),
        Cmd::RecordReplaySpend {
            step_id,
            attempt,
            account,
        } => record_replay_spend(ctx, &step_id, attempt, &account),
        Cmd::RecordReplayGate {
            step_id,
            attempt,
            replicate,
            mark,
        } => record_replay_gate(ctx, &step_id, attempt, replicate, mark),
        Cmd::SetReplayOwnerUid { worker_id, uid } => set_replay_owner_uid(ctx, &worker_id, uid),
    }
}

fn bad(text: &str) -> Rejection {
    Rejection::BadRequest(text.to_string())
}

/// The providers that may summarise a project's archived sessions, and whether the owner set them: the project's
/// `archive_privacy` list when it names one (exactly that list: an empty one allows no provider, and an entry that
/// is not a provider name refuses the import rather than being skipped), otherwise the providers that ran its work
/// (the harnesses of its open runs' steps and its configured harness), never more than the harnesses it allows.
pub fn archive_privacy(view: &dyn View, project_id: &str, policy: &Value) -> Result<(Vec<String>, bool), Rejection> {
    if let Some(list) = policy.get("archive_privacy") {
        let names: Option<Vec<String>> = list.as_array().and_then(|l| {
            l.iter()
                .map(|v| v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string))
                .collect()
        });
        return names
            .map(|n| (n, true))
            .ok_or_else(|| bad("The project's archive_privacy must be a list of provider names"));
    }
    let allowed = crate::plan::allowed_harnesses(policy);
    let mut ran: Vec<String> = Vec::new();
    let mut add = |h: &str| {
        if !h.is_empty() && allowed.iter().any(|a| a == h) && !ran.iter().any(|r| r == h) {
            ran.push(h.to_string());
        }
    };
    for key in ["harness", "brain_harness"] {
        add(policy.get(key).and_then(Value::as_str).unwrap_or_default());
    }
    for run in view.nonterminal_runs() {
        let doc = crate::entities::run::V1Entity::to_v1(&run);
        if doc.get("project").and_then(Value::as_str) != Some(project_id) {
            continue;
        }
        for step in view.steps_of_run(doc.get("id").and_then(Value::as_str).unwrap_or_default()) {
            let s = crate::entities::run::V1Entity::to_v1(&step);
            add(s.get("harness").and_then(Value::as_str).unwrap_or_default());
        }
    }
    Ok((ran, false))
}

/// [`Cmd::QueueArchive`]: one run of kind [`ARCHIVE_RUN_KIND`] with one queued `archive` step per project, pinned to
/// the machine (`requirements.machines`) in the `background` lane, carrying `archive: {since, budget, privacy}`. The
/// machine defaults to the one machine whose worker reports the private reader; the projects to those a worker on
/// that machine is enrolled for. A project that already has an archive step queued or running there is left alone.
/// Nothing of the archive is read here: the step is only the schedule.
pub fn queue_archive(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    use crate::entities::run::V1Entity;
    if body
        .keys()
        // `known` is set by the API route from memory (the sessions already imported), never by the caller.
        .any(|k| !matches!(k.as_str(), "machine" | "project" | "since" | "budget" | "known"))
    {
        return Err(bad("An archive import takes machine, project, since and budget only"));
    }
    let workers: Vec<Value> = ctx.view.workers().iter().map(V1Entity::to_v1).collect();
    let field = |w: &Value, k: &str| w.get(k).cloned().unwrap_or(Value::Null);
    let machine = match body.get("machine") {
        Some(Value::String(m)) if crate::session_history::is_node(m) => m.clone(),
        Some(Value::Null) | None => {
            let mut hosts: Vec<String> = workers
                .iter()
                .filter(|w| field(w, "private_history") == Value::Bool(true))
                .filter_map(|w| w.get("machine").and_then(Value::as_str).map(str::to_string))
                .collect();
            hosts.sort();
            hosts.dedup();
            match hosts.as_slice() {
                [one] => one.clone(),
                [] => {
                    return Err(bad(
                        "No registered worker reports the private archive reader; name its machine with --machine",
                    ));
                }
                _ => {
                    return Err(bad(
                        "Several machines host a private archive reader; name one with --machine",
                    ));
                }
            }
        }
        Some(_) => return Err(bad("Invalid machine")),
    };
    let since = match body.get("since") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(t))
            if (10..=40).contains(&t.len())
                && t.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                && t.as_bytes()[4] == b'-'
                && !t.chars().any(char::is_control) =>
        {
            json_str(t)
        }
        Some(_) => return Err(bad("since must be a date such as 2026-11-01")),
    };
    let budget = match body.get("budget") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => match v.as_u64().filter(|b| (1..=ARCHIVE_MAX_BUDGET).contains(b)) {
            Some(b) => Value::from(b),
            None => return Err(bad("budget must be a number of sessions from 1 to 500")),
        },
    };
    let on_machine: Vec<&Value> = workers
        .iter()
        .filter(|w| w.get("machine").and_then(Value::as_str) == Some(machine.as_str()))
        .collect();
    let enrolled = |p: &str| {
        on_machine.iter().any(|w| {
            w.get("projects")
                .and_then(Value::as_array)
                .is_some_and(|ps| ps.iter().any(|x| x.as_str() == Some(p)))
        })
    };
    let projects: Vec<String> = match body.get("project") {
        Some(Value::String(p)) => {
            crate::pipeline::project_policy(ctx.view, ctx.config, p)?;
            vec![p.clone()]
        }
        None | Some(Value::Null) => {
            let mut all: Vec<String> = on_machine
                .iter()
                .flat_map(|w| w.get("projects").and_then(Value::as_array).cloned().unwrap_or_default())
                .filter_map(|p| p.as_str().map(str::to_string))
                .filter(|p| crate::pipeline::project_policy(ctx.view, ctx.config, p).is_ok())
                .collect();
            all.sort();
            all.dedup();
            all
        }
        Some(_) => return Err(bad("Invalid project")),
    };
    if projects.is_empty() {
        return Err(bad("No worker on that machine is enrolled for a configured project"));
    }
    let busy = |p: &str| {
        ctx.view
            .queued_steps()
            .into_iter()
            .chain(ctx.view.running_steps())
            .map(|s| s.to_v1())
            .any(|s| {
                s.get("stage").and_then(Value::as_str) == Some("archive")
                    && s.get("project").and_then(Value::as_str) == Some(p)
                    && s.pointer("/requirements/machines/0").and_then(Value::as_str) == Some(machine.as_str())
            })
    };
    let now = crate::lease::v1_now(ctx.now);
    let mut events = Vec::new();
    let mut queued = Vec::new();
    let mut skipped = Vec::new();
    for project in projects {
        if busy(&project) {
            skipped.push(Value::String(project));
            continue;
        }
        if !enrolled(&project) {
            return Err(bad("No worker on that machine is enrolled for that project"));
        }
        let policy = crate::pipeline::project_policy(ctx.view, ctx.config, &project)?;
        let (privacy, privacy_explicit) = archive_privacy(ctx.view, &project, &policy)?;
        let run_id = crate::pipeline::uid(ctx, "run");
        let job_id = crate::pipeline::uid(ctx, "job");
        let summary = format!("Archive import queued on {machine}");
        let run = serde_json::json!({"id": run_id, "project": project, "kind": ARCHIVE_RUN_KIND,
            "execution_mode": ARCHIVE_RUN_KIND, "status": "running", "idea": "Import archived conversations",
            "cycle": 0, "base_commit": null, "terminal_permissions": {"merge": false, "deploy": false},
            "completion_action": "verify", "summary": summary, "created_at": now, "updated_at": now});
        let step = serde_json::json!({"id": job_id, "run_id": run_id, "project": project, "stage": "archive",
            "title": "Import archived conversations", "prompt": "Import archived conversations",
            "harness": null, "requested_harness": null, "status": "queued", "depends_on": [], "result": {},
            "attempt": 0, "max_attempts": 1, "worker_id": null, "lease_token": null, "lease_until": null,
            "created_at": now, "cycle": 0, "limits": {"timeout_s": 3600},
            "requirements": {"machines": [machine], "lane": "background"},
            "archive": {"machine": machine, "since": since, "budget": budget, "privacy": privacy,
                "privacy_explicit": privacy_explicit, "known": known_sessions(body, &project)}});
        events.push(crate::view::fields_set(
            crate::entities::run::KIND,
            &run_id,
            run.as_object().cloned().unwrap_or_default(),
            vec![],
        ));
        events.push(crate::view::fields_set(
            crate::entities::step::KIND,
            &job_id,
            step.as_object().cloned().unwrap_or_default(),
            vec![],
        ));
        let mut data = Map::new();
        data.insert("job_id".into(), Value::String(job_id.clone()));
        data.insert("stage".into(), Value::from("archive"));
        data.insert("title".into(), Value::from("Import archived conversations"));
        events.extend(v1_event("job.queued", data, Some(&run_id)));
        queued.push(serde_json::json!({"project": project, "run_id": run_id, "job_id": job_id}));
    }
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "machine": machine, "queued": queued,
        "already_queued": skipped}));
    Ok(decision)
}

/// The run kind of a candidate replay (P7-03, P7-04); its one step has stage
/// [`crate::entities::step::REPLAY_STAGE`].
pub const REPLAY_RUN_KIND: &str = "candidate_replay";
/// The most replicates one replay step runs.
pub const REPLAY_MAX_REPLICATES: u64 = 5;
/// The longest a replay step may take, in seconds: its replicates' sessions and the verifier lane's checks.
pub const REPLAY_TIMEOUT_S: u64 = 4 * 3_600;

fn text_field(v: &Value, key: &str, max: usize) -> Result<String, Rejection> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control))
        .map(str::to_string)
        .ok_or_else(|| Rejection::BadRequest(format!("The replay's {key} is missing or not text")))
}

/// The actor the eval role's commands are journaled under; only it may queue a replay (`crate::engine` refuses
/// [`Cmd::QueueReplay`] from any other actor).
pub const EVAL_ACTOR: &str = "eval";
/// The actor the controller's custody sessions journal their spending under; only it may record a replay's spend
/// (`crate::engine` refuses [`Cmd::RecordReplaySpend`] from any other actor).
pub const CUSTODY_ACTOR: &str = "custody";
/// The most replay steps queued or running at once for one project.
pub const REPLAY_MAX_PER_PROJECT: usize = 16;
/// The most replay steps queued or running at once in all.
pub const REPLAY_MAX_TOTAL: usize = 64;
/// The field of a replay step that holds what its custody sessions spent, per attempt
/// ([`Cmd::RecordReplaySpend`]).
pub const CUSTODY_SPEND_FIELD: &str = "custody_spend";
/// The largest spend account one record carries, in bytes.
pub const CUSTODY_SPEND_MAX: usize = 4096;

/// A replay's hidden case, as the eval role sends it and the controller keeps it apart from the step (with the
/// oracle): `{case_id, card_id, base_commit, accepted_commit, brief, base_time_us}`, each checked, nothing else kept.
pub fn replay_case(case: &Value) -> Result<Value, Rejection> {
    if !case.is_object() {
        return Err(bad("A replay carries its case"));
    }
    Ok(serde_json::json!({
        "case_id": text_field(case, "case_id", 200)?,
        "card_id": text_field(case, "card_id", 200)?,
        "base_commit": text_field(case, "base_commit", 64)?,
        "accepted_commit": text_field(case, "accepted_commit", 64)?,
        "brief": case.get("brief").and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 64 * 1024 && !s.contains('\0'))
            .ok_or_else(|| bad("The replay's brief is missing or not text"))?,
        "base_time_us": case.get("base_time_us").and_then(Value::as_i64)
            .ok_or_else(|| bad("The case's base_time_us is missing"))?,
    }))
}

/// Whether a replay of `project` may be queued now: custody is isolated, the project is enrolled, and fewer than
/// [`REPLAY_MAX_PER_PROJECT`] replays of it and [`REPLAY_MAX_TOTAL`] in all are queued or running. The controller asks
/// this before it stores a replay's hidden material, and [`queue_replay`] asks it again in the writer.
pub fn replay_admits(view: &dyn View, config: &Config, project: &str) -> Result<(), Rejection> {
    if !crate::sched::eligible::custody_isolated(view) {
        return Err(Rejection::Forbidden(
            "Replays are queued only while custody is isolated".into(),
        ));
    }
    crate::pipeline::project_policy(view, config, project)?;
    let replays: Vec<Value> = view
        .queued_steps()
        .into_iter()
        .chain(view.running_steps())
        .filter(|s| s.stage() == crate::entities::step::REPLAY_STAGE)
        .map(|s| crate::entities::run::V1Entity::to_v1(&s))
        .collect();
    let of_project = replays
        .iter()
        .filter(|s| s.get("project").and_then(Value::as_str) == Some(project))
        .count();
    if replays.len() >= REPLAY_MAX_TOTAL || of_project >= REPLAY_MAX_PER_PROJECT {
        return Err(Rejection::Conflict(
            "As many replays are queued as may be; wait for some to finish".into(),
        ));
    }
    Ok(())
}

/// [`Cmd::QueueReplay`]: the eval role queues one candidate replay (`kordlet_eval::replay::runner::replay` run on a
/// worker) as a run of kind [`REPLAY_RUN_KIND`] with one queued step of stage `replay` in the `background` lane, one
/// attempt, on `project`. `body` is:
///
/// - `hidden_sha256`: the controller's content-store blob of the replay's hidden material (the case of
///   [`replay_case`] and the oracle), which the controller keeps apart from the step and gives only to the worker that
///   holds the attempt's lease (`kordlet_controller::admin_sock`). The step names the blob, never its content: no case
///   id, card, brief or accepted commit reaches the step, the board, the timeline or the v1 mirror;
/// - `kit_hash`, `replicates` (1 to [`REPLAY_MAX_REPLICATES`]);
/// - `model`: `{wire: "anthropic" | "openai", model, max_tokens, turn_timeout_s}`, what the session asks for;
/// - `terms`: `{provider, models, spend_cap_usd}`, the lease the controller opens the attempt's custody session with
///   (`replay_terms`, read by `kordlet_controller::fx_sessions`).
///
/// Only while custody is isolated (`crate::sched::eligible::custody_isolated`), and at most
/// [`REPLAY_MAX_PER_PROJECT`] replays of a project and [`REPLAY_MAX_TOTAL`] in all queued or running. The step carries
/// `replay_job` (the kit, the replicates, the model, the blob) and `replay_terms`; it is offered only as
/// `crate::sched::eligible::replay_allows` says. Nothing is run here: the step is only the schedule. Answers
/// `{"ok": true, "run_id", "job_id"}`.
pub fn queue_replay(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    if body.keys().any(|k| {
        !matches!(
            k.as_str(),
            "project" | "hidden_sha256" | "kit_hash" | "replicates" | "model" | "terms"
        )
    }) {
        return Err(bad(
            "A replay takes project, hidden_sha256, kit_hash, replicates, model and terms only",
        ));
    }
    let project = body
        .get("project")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("A replay names its project"))?
        .to_string();
    replay_admits(ctx.view, ctx.config, &project)?;
    let hidden = body
        .get("hidden_sha256")
        .and_then(Value::as_str)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .ok_or_else(|| bad("A replay names its hidden material's blob"))?
        .to_string();
    let kit_hash = text_field(&Value::Object(body.clone()), "kit_hash", 128)?;
    let replicates = body
        .get("replicates")
        .and_then(Value::as_u64)
        .filter(|r| (1..=REPLAY_MAX_REPLICATES).contains(r))
        .ok_or_else(|| bad("replicates must be a number from 1 to 5"))?;
    let model = body
        .get("model")
        .filter(|m| m.is_object())
        .ok_or_else(|| bad("A replay names its model"))?;
    let wire = text_field(model, "wire", 16)?;
    if !matches!(wire.as_str(), "anthropic" | "openai") {
        return Err(bad("The model's wire is anthropic or openai"));
    }
    let model = serde_json::json!({
        "wire": wire,
        "model": text_field(model, "model", 200)?,
        "max_tokens": model.get("max_tokens").and_then(Value::as_u64).filter(|n| (1..=65_536).contains(n))
            .ok_or_else(|| bad("The model's max_tokens is 1 to 65536"))?,
        "turn_timeout_s": model.get("turn_timeout_s").and_then(Value::as_u64).filter(|n| (10..=3_600).contains(n))
            .ok_or_else(|| bad("The model's turn_timeout_s is 10 to 3600"))?,
    });
    let terms = body
        .get("terms")
        .filter(|t| t.is_object())
        .ok_or_else(|| bad("A replay carries its lease terms"))?;
    let models: Vec<String> = terms
        .get("models")
        .and_then(Value::as_array)
        .and_then(|m| {
            m.iter()
                .map(|x| x.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .filter(|m| !m.is_empty() && m.len() <= 16)
        .ok_or_else(|| bad("The terms' models are a list of model names"))?;
    let cap = terms
        .get("spend_cap_usd")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0 && *c <= 1_000.0)
        .ok_or_else(|| bad("The terms' spend_cap_usd is 0 to 1000 dollars"))?;
    let terms = serde_json::json!({"provider": text_field(terms, "provider", 64)?, "models": models,
        "spend_cap_usd": cap});
    let now = crate::lease::v1_now(ctx.now);
    let run_id = crate::pipeline::uid(ctx, "run");
    let job_id = crate::pipeline::uid(ctx, "job");
    // The title names the step, never the case: case ids and task text are the eval plane's hidden data.
    let title = format!("Candidate replay {job_id}");
    let run = serde_json::json!({"id": run_id, "project": project, "kind": REPLAY_RUN_KIND,
        "execution_mode": REPLAY_RUN_KIND, "status": "running", "idea": title, "cycle": 0, "base_commit": null,
        "terminal_permissions": {"merge": false, "deploy": false}, "completion_action": "verify",
        "summary": "Replay queued", "created_at": now, "updated_at": now});
    let step = serde_json::json!({"id": job_id, "run_id": run_id, "project": project,
        "stage": crate::entities::step::REPLAY_STAGE, "title": title, "prompt": title, "harness": null,
        "requested_harness": null, "status": "queued", "depends_on": [], "result": {}, "attempt": 0,
        "max_attempts": 1, "worker_id": null, "lease_token": null, "lease_until": null, "created_at": now,
        "cycle": 0, "limits": {"timeout_s": REPLAY_TIMEOUT_S}, "requirements": {"lane": "background"},
        "replay_job": {"hidden_sha256": hidden, "kit_hash": kit_hash, "replicates": replicates, "model": model},
        "replay_terms": terms});
    let mut events = vec![
        crate::view::fields_set(
            crate::entities::run::KIND,
            &run_id,
            run.as_object().cloned().unwrap_or_default(),
            vec![],
        ),
        crate::view::fields_set(
            crate::entities::step::KIND,
            &job_id,
            step.as_object().cloned().unwrap_or_default(),
            vec![],
        ),
    ];
    let mut data = Map::new();
    data.insert("job_id".into(), Value::String(job_id.clone()));
    data.insert("stage".into(), Value::from(crate::entities::step::REPLAY_STAGE));
    data.insert("title".into(), Value::from(title));
    events.extend(v1_event("job.queued", data, Some(&run_id)));
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "run_id": run_id, "job_id": job_id}));
    Ok(decision)
}

/// [`Cmd::RecordReplaySpend`]: what the controller's custody sessions spent on one attempt of a replay step, written
/// before a lease is opened (the new session counted at its whole cap) and when a session settles, so a restarted
/// controller neither leases an attempt its whole cap again nor loses its settled cost. `account` is an object of at
/// most [`CUSTODY_SPEND_MAX`] bytes; it replaces the attempt's entry in the step's [`CUSTODY_SPEND_FIELD`].
pub fn record_replay_spend(
    ctx: &mut Ctx<'_>,
    step_id: &str,
    attempt: i64,
    account: &Value,
) -> Result<Decision, Rejection> {
    let step = ctx.view.step(step_id).ok_or(Rejection::NotFound)?;
    if step.stage() != crate::entities::step::REPLAY_STAGE {
        return Err(bad("Only a replay step records custody spending"));
    }
    if !account.is_object() || account.to_string().len() > CUSTODY_SPEND_MAX || !(1..=1_000).contains(&attempt) {
        return Err(bad("A spend record is an object for an attempt of the step"));
    }
    let mut spend = step
        .to_v1()
        .get(CUSTODY_SPEND_FIELD)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    spend.insert(attempt.to_string(), account.clone());
    let mut set = Map::new();
    set.insert(CUSTODY_SPEND_FIELD.into(), Value::Object(spend));
    Ok(Decision::events(vec![crate::view::fields_set(
        crate::entities::step::KIND,
        step_id,
        set,
        vec![],
    )]))
}

/// The field of a replay step that holds its replicates' marks per attempt ([`Cmd::RecordReplayGate`]):
/// `{"<attempt>": {"started": [r...], "ended": [r...], "destroyed": [r...], "released": [r...]}}`.
pub const REPLAY_GATES_FIELD: &str = "replay_gates";

/// The marks of one replay attempt's replicates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateMarks {
    pub started: std::collections::BTreeSet<u32>,
    pub ended: std::collections::BTreeSet<u32>,
    pub destroyed: std::collections::BTreeSet<u32>,
    pub released: std::collections::BTreeSet<u32>,
}

impl GateMarks {
    /// The marks of `attempt` on the replay step `doc` (its v1 document).
    pub fn of(doc: &Value, attempt: i64) -> GateMarks {
        let entry = doc.get(REPLAY_GATES_FIELD).and_then(|g| g.get(attempt.to_string()));
        let set = |k: &str| {
            entry
                .and_then(|e| e.get(k))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|r| u32::try_from(r).ok())
                        .collect()
                })
                .unwrap_or_default()
        };
        GateMarks {
            started: set("started"),
            ended: set("ended"),
            destroyed: set("destroyed"),
            released: set("released"),
        }
    }

    /// Whether a model turn of `replicate` may be relayed: the replay has it, no oracle of the attempt is out, it has
    /// not ended, and, when it has not started yet, it may start now ([`GateMarks::may_start`]).
    pub fn turn_allowed(&self, replicate: u32, replicates: u32) -> Result<(), Rejection> {
        if replicate >= replicates {
            return Err(bad("The replicate is not one of the replay's"));
        }
        if !self.released.is_empty() {
            return Err(Rejection::Conflict(
                "An oracle of the attempt is out: its sessions take no more turns".into(),
            ));
        }
        if self.ended.contains(&replicate) {
            return Err(Rejection::Conflict("The replicate's session has ended".into()));
        }
        if self.started.contains(&replicate) {
            return Ok(());
        }
        self.may_start(replicate)
    }

    /// Whether `replicate` may start: replicates start in order (a later one than every started), one at a time
    /// (every started one has ended), and none once an oracle of the attempt is out.
    fn may_start(&self, replicate: u32) -> Result<(), Rejection> {
        if !self.released.is_empty() {
            return Err(Rejection::Conflict(
                "An oracle of the attempt is out: no replicate starts any more".into(),
            ));
        }
        if self.started.iter().any(|s| *s >= replicate) {
            return Err(Rejection::Conflict("Replicates start in order".into()));
        }
        if self.started.iter().any(|s| !self.ended.contains(s)) {
            return Err(Rejection::Conflict("Another replicate's session is running".into()));
        }
        Ok(())
    }

    /// Whether `replicate`'s oracle may go out now: its workspace was reported destroyed, no session of the attempt
    /// runs, and it was not given out before.
    pub fn may_release(&self, replicate: u32) -> Result<(), Rejection> {
        if !self.destroyed.contains(&replicate) {
            return Err(Rejection::Conflict(
                "The replicate's workspace has not been reported destroyed".into(),
            ));
        }
        if self.started.iter().any(|s| !self.ended.contains(s)) {
            return Err(Rejection::Conflict("A session of the attempt is still running".into()));
        }
        if self.released.contains(&replicate) {
            return Err(Rejection::Conflict(
                "The replicate's oracle was given out already".into(),
            ));
        }
        Ok(())
    }

    fn to_json(&self) -> Value {
        serde_json::json!({"started": self.started, "ended": self.ended, "destroyed": self.destroyed,
            "released": self.released})
    }
}

/// The replicates of a replay step (its v1 document): `replay_job.replicates`, 0 when it names none.
pub fn replicates_of(doc: &Value) -> u32 {
    doc.get("replay_job")
        .and_then(|j| j.get("replicates"))
        .and_then(Value::as_u64)
        .and_then(|r| u32::try_from(r).ok())
        .unwrap_or(0)
}

/// [`Cmd::RecordReplayGate`]: marks `replicate` of the replay step's current `attempt`, decided here in the one writer
/// so neither a race nor a restart gets around it:
///
/// - `Started` (the replicate's first model turn): only as [`GateMarks::turn_allowed`] says: in order, one at a time,
///   and none once an oracle of the attempt is out;
/// - `Ended` and `Destroyed` (`Destroyed` marks the session ended too): only for a replicate that started (the
///   controller saw its turns); kept however often they are reported;
/// - `Released` (its oracle given out): only once, after its workspace was reported destroyed, and only while no
///   session of the attempt runs. From then on no session of the attempt takes a turn: every session ran before any
///   oracle went out.
///
/// A replicate the replay does not have, or an attempt that is not the step's current one, is refused.
pub fn record_replay_gate(
    ctx: &mut Ctx<'_>,
    step_id: &str,
    attempt: i64,
    replicate: u32,
    mark: GateMark,
) -> Result<Decision, Rejection> {
    let step = ctx.view.step(step_id).ok_or(Rejection::NotFound)?;
    if step.stage() != crate::entities::step::REPLAY_STAGE {
        return Err(bad("Only a replay step records a replicate's marks"));
    }
    if step.attempt() != attempt {
        return Err(Rejection::Conflict("The attempt is not the step's current one".into()));
    }
    let doc = step.to_v1();
    let replicates = replicates_of(&doc);
    if replicate >= replicates {
        return Err(bad("The replicate is not one of the replay's"));
    }
    let before = GateMarks::of(&doc, attempt);
    let mut marks = before.clone();
    let not_started = || Rejection::Conflict("The controller saw no turn of that replicate's session".into());
    match mark {
        GateMark::Started => {
            marks.turn_allowed(replicate, replicates)?;
            marks.started.insert(replicate);
        }
        GateMark::Ended => {
            if !marks.started.contains(&replicate) {
                return Err(not_started());
            }
            marks.ended.insert(replicate);
        }
        GateMark::Destroyed => {
            if !marks.started.contains(&replicate) {
                return Err(not_started());
            }
            marks.ended.insert(replicate);
            marks.destroyed.insert(replicate);
        }
        GateMark::Released => {
            marks.may_release(replicate)?;
            marks.released.insert(replicate);
        }
    }
    if marks == before {
        return Ok(Decision::empty());
    }
    let mut gates = doc
        .get(REPLAY_GATES_FIELD)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    gates.insert(attempt.to_string(), marks.to_json());
    let mut set = Map::new();
    set.insert(REPLAY_GATES_FIELD.into(), Value::Object(gates));
    Ok(Decision::events(vec![crate::view::fields_set(
        crate::entities::step::KIND,
        step_id,
        set,
        vec![],
    )]))
}

/// The most imported session keys one archive step carries.
pub const ARCHIVE_MAX_KNOWN: usize = 5_000;

/// The session keys of `project` the controller already holds an episode of, as the API route looked them up
/// (`known: {project: [keys]}`), at most [`ARCHIVE_MAX_KNOWN`].
fn known_sessions(body: &Map<String, Value>, project: &str) -> Value {
    let keys: Vec<Value> = body
        .get("known")
        .and_then(|k| k.get(project))
        .and_then(Value::as_array)
        .map(|k| {
            k.iter()
                .filter(|v| v.is_string())
                .take(ARCHIVE_MAX_KNOWN)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Value::Array(keys)
}

fn json_str(t: &str) -> Value {
    Value::String(t.to_string())
}

/// `Started` with its rehydration part passed in (see [`Cmd::Started`]).
fn started_with(
    ctx: &mut Ctx<'_>,
    rehydrate: impl FnOnce(&mut Ctx<'_>) -> Result<Vec<NewEvent>, Rejection>,
) -> Decision {
    let mut data = Map::new();
    data.insert("version".to_string(), Value::from(V1_CONTROLLER_VERSION));
    let mut decision = Decision::events(v1_event("controller.started", data, None).into_iter().collect());
    match on_top(ctx, &decision.events, rehydrate) {
        Ok(events) => decision.events.extend(events),
        Err(rejection) => decision.reply = AnyReply::RejectedAfterCommit(rejection),
    }
    decision
}

/// Registration point: folds one event of the `SystemEvent` family into an entity document. System events change
/// no entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SystemEvent) {
    let _ = doc;
    let _ = event;
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags};
    use serde_json::json;

    use super::*;

    #[test]
    fn an_owner_set_archive_privacy_list_is_kept_exactly_and_a_malformed_one_is_refused() {
        let view = crate::view::MemView::new();
        let explicit =
            |list: serde_json::Value| archive_privacy(&view, "demo", &serde_json::json!({"archive_privacy": list}));
        assert_eq!(
            explicit(serde_json::json!([])),
            Ok((Vec::new(), true)),
            "an empty list allows nothing"
        );
        assert_eq!(
            explicit(serde_json::json!(["claude"])),
            Ok((vec!["claude".to_string()], true))
        );
        assert!(explicit(serde_json::json!(["claude", 3])).is_err());
        assert!(explicit(serde_json::json!("claude")).is_err());
        let (derived, set) = archive_privacy(&view, "demo", &serde_json::json!({})).unwrap();
        assert!(
            !set && derived.is_empty(),
            "without a list it is derived from who ran the work"
        );
    }
    use crate::entities::settings;
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Zero;

    impl Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    fn started(rehydrate: Result<(), Rejection>) -> Decision {
        let view = MemView::new();
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(0),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        started_with(&mut ctx, |ctx| {
            // Rehydration runs after the event, in v1's order.
            assert!(ctx.view.setting("managed_projects").is_none());
            rehydrate.map(|()| vec![settings::put("managed_projects", json!({}))])
        })
    }

    #[test]
    fn started_writes_v1s_controller_started_then_rehydrates() {
        let decision = started(Ok(()));
        assert_eq!(decision.events.len(), 2);
        let first = &decision.events[0];
        assert_eq!(first.stream, "system");
        assert_eq!(first.event.kind_name(), "controller.started");
        assert_eq!(first.event.payload()["data"], json!({"version": "0.1.0"}));
        assert_eq!(
            first.event.payload().get("run_id").cloned().unwrap_or(Value::Null),
            Value::Null
        );
        assert_eq!(decision.reply, AnyReply::Empty);
    }

    #[test]
    fn a_refused_rehydration_keeps_the_started_event() {
        let refused = Rejection::BadRequest("Managed project ID conflicts with operator configuration".into());
        let decision = started(Err(refused.clone()));
        assert_eq!(decision.events.len(), 1);
        assert_eq!(decision.events[0].event.kind_name(), "controller.started");
        assert_eq!(decision.reply, AnyReply::RejectedAfterCommit(refused));
    }

    // P6-06: `kordlet import archive` queues one background step pinned to the reader's machine; the worker there
    // claims it, and its completion ends the run with the counts.
    #[test]
    fn an_archive_import_is_one_pinned_background_step_that_ends_its_run() {
        use crate::entities::worker::Worker;
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        w.put_worker("worker-1");
        let none = queue_archive(&mut w.ctx(), &body(json!({})));
        assert!(matches!(none, Err(Rejection::BadRequest(t)) if t.contains("--machine")));
        assert!(queue_archive(&mut w.ctx(), &body(json!({"body": "x"}))).is_err());
        assert!(queue_archive(&mut w.ctx(), &body(json!({"machine": "host-a", "budget": 0}))).is_err());
        assert!(queue_archive(&mut w.ctx(), &body(json!({"machine": "host-a", "since": "yesterday"}))).is_err());
        // The reader's machine is found from the worker that reports it; the project's work ran on Codex.
        let mut doc = w.view.worker("worker-1").unwrap().to_v1();
        doc["private_history"] = json!(true);
        w.view.put(&Worker::from_v1(&doc).unwrap());
        w.run_1();
        w.put_step(
            json!({"id": "job-0", "run_id": "run-1", "project": "demo", "stage": "implement",
            "status": "succeeded", "harness": "codex", "depends_on": [], "result": {}}),
        );
        let d = queue_archive(&mut w.ctx(), &body(json!({"since": "2026-11-01", "budget": 5}))).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else {
            panic!("{:?}", d.reply)
        };
        assert_eq!(reply["machine"], "host-a");
        let job_id = reply["queued"][0]["job_id"].as_str().unwrap().to_string();
        let step = w.view.step(&job_id).unwrap().to_v1();
        assert_eq!(step["stage"], "archive");
        assert_eq!(
            step["requirements"],
            json!({"machines": ["host-a"], "lane": "background"})
        );
        assert_eq!(
            step["archive"],
            json!({"machine": "host-a", "since": "2026-11-01", "budget": 5, "privacy": ["codex"],
                "privacy_explicit": false, "known": []})
        );
        // Once queued, the same import again queues nothing.
        let again = queue_archive(&mut w.ctx(), &body(json!({}))).unwrap();
        let AnyReply::V1(again) = &again.reply else { panic!() };
        assert_eq!(again["already_queued"], json!(["demo"]));
        assert_eq!(again["queued"], json!([]));
        // The worker on that machine claims it and completes it; the run ends with the counts.
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        w.commit(&claimed);
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        assert_eq!(job["stage"], "archive");
        let token = job["lease_token"].as_str().unwrap();
        let run_id = job["run_id"].as_str().unwrap().to_string();
        let done = crate::complete::complete(
            &mut w.ctx(),
            "worker-1",
            &body(json!({"job_id": job_id, "lease_token": token,
                "result": {"ok": true, "summary": "Archive import on host-a: 3 summarised"}})),
        )
        .unwrap();
        w.commit(&done);
        let run = w.view.run(&run_id).unwrap().to_v1();
        assert_eq!(run["status"], "completed", "{run}");
        assert_eq!(run["summary"], "Archive import on host-a: 3 summarised");
    }

    /// A replay request: the blob of its hidden material, the kit, the model and the lease terms.
    fn replay_body() -> Value {
        json!({"project": "demo", "kit_hash": "k1", "replicates": 2, "hidden_sha256": "c".repeat(64),
            "model": {"wire": "openai", "model": "small", "max_tokens": 4096, "turn_timeout_s": 300},
            "terms": {"provider": "p", "models": ["small"], "spend_cap_usd": 2.5}})
    }

    /// Records the controller's custody fact as isolated, as its check does.
    fn isolated(w: &mut crate::lease::testing::World) {
        use crate::sched::eligible::{CUSTODY_FACT, CUSTODY_ID, CUSTODY_KIND};
        w.view.volatile.insert(
            (CUSTODY_KIND.as_str().into(), CUSTODY_ID.into(), CUSTODY_FACT.into()),
            json!({"isolation": "isolated"}),
        );
    }

    // The eval role queues a candidate replay: one background `replay` step with its job and lease terms, offered only
    // to a worker that attests a replay's needs on isolated custody; its completion ends the run with the records, and
    // its failure fails the run without a retry. A malformed request is refused. The step names the blob of the hidden
    // case, never the case: no case id, brief or accepted commit is in it.
    #[test]
    fn a_replay_is_one_gated_step_that_ends_its_run_and_is_never_retried() {
        use crate::entities::worker::Worker;
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        w.put_worker("worker-1");
        isolated(&mut w);
        for bad in [
            json!({"project": "demo"}),
            {
                let mut b = replay_body();
                b["replicates"] = json!(9);
                b
            },
            {
                let mut b = replay_body();
                b["model"]["wire"] = json!("grpc");
                b
            },
            {
                let mut b = replay_body();
                b["terms"]["spend_cap_usd"] = json!(-1);
                b
            },
            {
                let mut b = replay_body();
                b["extra"] = json!(1);
                b
            },
            {
                let mut b = replay_body();
                b["hidden_sha256"] = json!("not-a-digest");
                b
            },
            {
                let mut b = replay_body();
                b["case"] = json!({"case_id": "case-1", "brief": "Fix the parser"});
                b
            },
        ] {
            assert!(queue_replay(&mut w.ctx(), &body(bad.clone())).is_err(), "{bad}");
        }
        let d = queue_replay(&mut w.ctx(), &body(replay_body())).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else {
            panic!("{:?}", d.reply)
        };
        let job_id = reply["job_id"].as_str().unwrap().to_string();
        let run_id = reply["run_id"].as_str().unwrap().to_string();
        let step = w.view.step(&job_id).unwrap().to_v1();
        assert_eq!(step["stage"], crate::entities::step::REPLAY_STAGE);
        assert_eq!(step["requirements"], json!({"lane": "background"}));
        assert_eq!(step["max_attempts"], 1);
        assert_eq!(
            step["replay_terms"],
            json!({"provider": "p", "models": ["small"], "spend_cap_usd": 2.5})
        );
        assert_eq!(step["replay_job"]["hidden_sha256"], "c".repeat(64));
        assert_eq!(step["replay_job"]["replicates"], 2);
        assert!(step["replay_job"].get("case").is_none());
        // Nothing attested yet: no claim.
        let none = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        assert!(matches!(&none.reply, AnyReply::Claim { job: None }), "{:?}", none.reply);
        // An attested worker on isolated custody takes it.
        let mut doc = w.view.worker("worker-1").unwrap().to_v1();
        doc["capabilities"] = json!(["os:linux"]);
        w.view.put(&Worker::from_v1(&doc).unwrap());
        w.view.volatile.insert(
            (
                "link".into(),
                "worker-1".into(),
                crate::command::link::REPLAY_ATTESTED.into(),
            ),
            json!({"os": "linux", "egress_enforced": true, "canary_at_us": w.now.0 - 1, "dedicated_user": true,
                "uid": 501, "at": w.now.0}),
        );
        w.view
            .put_setting(crate::sched::eligible::REPLAY_OWNER_UIDS, json!({"worker-1": 502}));
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        w.commit(&claimed);
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        assert_eq!(job["id"], job_id.as_str());
        let text = job.to_string();
        assert!(!text.contains("case-1") && !text.contains("Fix the parser"), "{text}");
        let token = job["lease_token"].as_str().unwrap().to_string();
        let done = crate::complete::complete(
            &mut w.ctx(),
            "worker-1",
            &body(json!({"job_id": job_id, "lease_token": token,
                "result": {"ok": true, "summary": "2 replicates", "data": {"records": []}}})),
        )
        .unwrap();
        w.commit(&done);
        let run = w.view.run(&run_id).unwrap().to_v1();
        assert_eq!(
            (run["status"].as_str(), run["summary"].as_str()),
            (Some("completed"), Some("2 replicates"))
        );
        // A failed replay fails its run: no retry, no recovery.
        let d = queue_replay(&mut w.ctx(), &body(replay_body())).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        let (job_id, run_id) = (
            reply["job_id"].as_str().unwrap().to_string(),
            reply["run_id"].as_str().unwrap().to_string(),
        );
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        w.commit(&claimed);
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        let token = job["lease_token"].as_str().unwrap().to_string();
        let failed = crate::complete::complete(
            &mut w.ctx(),
            "worker-1",
            &body(json!({"job_id": job_id, "lease_token": token,
                "result": {"ok": false, "summary": "the session is not confined",
                    "data": {"failure": {"category": "sandbox", "reason": "sandbox_unavailable"}}}})),
        )
        .unwrap();
        w.commit(&failed);
        let run = w.view.run(&run_id).unwrap().to_v1();
        assert_eq!(run["status"], "failed", "{run}");
        assert_eq!(w.view.step(&job_id).unwrap().to_v1()["attempt"], 1, "not retried");
    }

    // Through the domain's one entry point, only the actor `eval` queues a replay and only `custody` records its
    // spending, whatever channel a submission came through; no other decision writes a spend record; a replay is
    // refused while custody is not isolated, and once as many are queued as a project or the controller may hold.
    #[test]
    fn only_the_eval_role_queues_a_replay_on_isolated_custody_within_the_caps() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        let queue = |w: &mut World, actor: &str| {
            let cmd = Cmd::QueueReplay {
                body: body(replay_body()),
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        assert!(
            matches!(queue(&mut w, EVAL_ACTOR), Err(Rejection::Forbidden(_))),
            "not isolated"
        );
        isolated(&mut w);
        for actor in ["owner", "system", "node:worker-1", "brain:a", CUSTODY_ACTOR] {
            assert!(matches!(queue(&mut w, actor), Err(Rejection::Forbidden(_))), "{actor}");
        }
        let d = queue(&mut w, EVAL_ACTOR).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        let job_id = reply["job_id"].as_str().unwrap().to_string();
        let spend = |w: &mut World, actor: &str, account: Value| {
            let cmd = Cmd::RecordReplaySpend {
                step_id: job_id.clone(),
                attempt: 1,
                account,
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        assert!(matches!(
            spend(&mut w, EVAL_ACTOR, json!({"spent_usd": 0.0})),
            Err(Rejection::Forbidden(_))
        ));
        assert!(spend(&mut w, CUSTODY_ACTOR, json!("text")).is_err());
        let d = spend(&mut w, CUSTODY_ACTOR, json!({"spent_usd": 0.25, "open_cap_usd": 1.0})).unwrap();
        w.commit(&d);
        let d = spend(&mut w, CUSTODY_ACTOR, json!({"spent_usd": 0.5})).unwrap();
        w.commit(&d);
        let step = w.view.step(&job_id).unwrap().to_v1();
        assert_eq!(step[CUSTODY_SPEND_FIELD], json!({"1": {"spent_usd": 0.5}}));
        // Every replay queued or running counts against the project's cap and the controller's.
        for _ in 1..REPLAY_MAX_PER_PROJECT {
            let d = queue(&mut w, EVAL_ACTOR).unwrap();
            w.commit(&d);
        }
        assert!(matches!(queue(&mut w, EVAL_ACTOR), Err(Rejection::Conflict(_))));
    }

    // A replicate's marks are journaled on its step by the controller only: replicates start in order and one at a
    // time, end only once their turns were seen, and an oracle is released once, only after the workspace was reported
    // destroyed and while no session runs; from then on no session takes a turn. A second release is refused whatever
    // reads the step afterwards (a restarted controller reads the same document). Reports sent again change nothing.
    #[test]
    fn a_replicates_oracle_is_released_once_after_its_workspace_is_destroyed_through_the_journal() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        isolated(&mut w);
        let d = decide(
            &mut w.ctx(),
            Submission::new(
                Command::System(Cmd::QueueReplay {
                    body: body(replay_body()),
                }),
                Actor::new(EVAL_ACTOR),
            ),
        )
        .unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        let job_id = reply["job_id"].as_str().unwrap().to_string();
        let gate = |w: &mut World, actor: &str, replicate: u32, mark: GateMark| {
            let cmd = Cmd::RecordReplayGate {
                step_id: job_id.clone(),
                attempt: 0,
                replicate,
                mark,
            };
            let d = decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))?;
            w.commit(&d);
            Ok::<usize, Rejection>(d.events.len())
        };
        let conflict = |r: Result<usize, Rejection>| matches!(r, Err(Rejection::Conflict(_)));
        assert!(matches!(
            gate(&mut w, "node:worker-1", 0, GateMark::Started),
            Err(Rejection::Forbidden(_))
        ));
        assert!(conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)));
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Ended)),
            "no turn of it was seen"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Started), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Started), Ok(0), "nothing new");
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 1, GateMark::Started)),
            "one session at a time"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Ended), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Ended), Ok(0), "nothing new");
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)),
            "not destroyed"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Destroyed), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 1, GateMark::Started), Ok(1));
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)),
            "a session of the attempt still runs"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 1, GateMark::Destroyed), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released), Ok(1));
        assert!(conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)), "once");
        assert!(matches!(
            gate(&mut w, CUSTODY_ACTOR, 2, GateMark::Ended),
            Err(Rejection::BadRequest(_))
        ));
        let step = w.view.step(&job_id).unwrap().to_v1();
        let marks = GateMarks::of(&step, 0);
        assert_eq!(
            (
                marks.started.len(),
                marks.ended.len(),
                marks.destroyed.len(),
                marks.released.len()
            ),
            (2, 2, 2, 1)
        );
        // Once an oracle is out, no session of the attempt takes a turn, not even a replicate never started.
        assert!(matches!(marks.turn_allowed(1, 2), Err(Rejection::Conflict(_))));
        let fresh = GateMarks {
            released: [0].into(),
            ..GateMarks::default()
        };
        assert!(matches!(fresh.turn_allowed(1, 2), Err(Rejection::Conflict(_))));
        // The spend record writes no mark.
        let d = decide(
            &mut w.ctx(),
            Submission::new(
                Command::System(Cmd::RecordReplaySpend {
                    step_id: job_id.clone(),
                    attempt: 0,
                    account: json!({"spent_usd": 0.1}),
                }),
                Actor::new(CUSTODY_ACTOR),
            ),
        );
        assert!(d.is_err(), "attempt 0 is not a spend attempt");
    }

    // Only the owner records their login uid for an enrolled worker, keyed by its id; a worker the controller never
    // registered is refused, and the record can be forgotten.
    #[test]
    fn the_owner_records_their_login_uid_per_enrolled_worker() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.put_worker("worker-1");
        let set = |w: &mut World, actor: &str, worker: &str, uid: Option<u32>| {
            let cmd = Cmd::SetReplayOwnerUid {
                worker_id: worker.into(),
                uid,
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        for actor in ["node:worker-1", "eval", CUSTODY_ACTOR, "brain:a"] {
            assert!(
                matches!(set(&mut w, actor, "worker-1", Some(501)), Err(Rejection::Forbidden(_))),
                "{actor}"
            );
        }
        assert_eq!(
            set(&mut w, OWNER_ACTOR, "worker-9", Some(501)).unwrap_err(),
            Rejection::NotFound
        );
        let d = set(&mut w, OWNER_ACTOR, "worker-1", Some(501)).unwrap();
        w.commit(&d);
        let key = crate::sched::eligible::REPLAY_OWNER_UIDS;
        assert_eq!(w.view.setting(key), Some(json!({"worker-1": 501})));
        let d = set(&mut w, OWNER_ACTOR, "worker-1", None).unwrap();
        w.commit(&d);
        assert_eq!(w.view.setting(key), Some(json!({})));
    }
}
