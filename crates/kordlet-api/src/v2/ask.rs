//! `GET /api/v2/ask?q=`: the T0 answer, a structured card read from live state (`ARCHITECTURE.md` 4.11).
//!
//! A question never waits behind a worker slot: this answer is a deterministic projection of the entity documents and
//! the time ledger, built in memory. It says what is running, what waits and why, what is next, what needs the owner,
//! how the machines are, and how long steps usually take. It ports v1's instant replies (`swarmhub/live.py:377-565`):
//! the same facts (tasks in flight, agents working, machines online, dispatch paused, what needs the owner, what
//! finished in the last day), as data first and a markdown rendering second.
//!
//! **Deeper answers.** The card's `deeper` says which tier answers what the card cannot, on which route and why
//! (`kordlet_controller::concierge::choose`): T1, the concierge's read-only tool loop on a controller-held key where
//! custody is isolated or through model calls on a worker's login; else T2, an evidence-only answer in the project's
//! workspace conversation (`POST /api/v1/ask`, v1's isolation), which `deeper.t2` names. A client that asks with
//! `Accept: text/event-stream` (or `stream=1`) gets the same card as the first event (`card`), then the T1 session
//! streamed under it (`t1.started`, `t1.tool` for each read-only call, `t1.answer` with chips the owner may tap,
//! never executed), or `t2` with the reason T1 did not answer, then `done`. The JSON answer never runs a model.
//!
//! The helpers at the top (`require_owner`, document accessors, `headline`) are shared with `stops.rs` and `time.rs`.

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::get;
use http::{HeaderMap, StatusCode};
use kordlet_controller::concierge;
use kordlet_domain::View;
use kordlet_domain::config::FRESH_SECONDS;
use kordlet_types::{IndexArg, TsUs, parse_rfc3339, rfc3339};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::auth::identity::{Identity, Role};
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// The text v1 uses where only the owner may read (`swarmhub/server.py:119`).
pub(crate) const OWNER_ONLY: &str = "Workspace owner authentication required";

/// Refuses every caller but the owner: these read surfaces show private work.
pub(crate) fn require_owner(caller: &Identity) -> Result<(), ApiError> {
    if caller.role == Role::Admin {
        Ok(())
    } else {
        Err(ApiError::Forbidden(OWNER_ONLY.to_string()))
    }
}

/// A string field, or the empty string.
pub(crate) fn text<'v>(doc: &'v Value, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A timestamp field: v1 writes ISO text for most fields and epoch seconds for a few.
pub(crate) fn when(doc: &Value, key: &str) -> Option<TsUs> {
    match doc.get(key)? {
        Value::String(s) => parse_rfc3339(s),
        Value::Number(n) => n
            .as_f64()
            .map(|seconds| TsUs((seconds * TsUs::SECOND as f64).round() as i64)),
        _ => None,
    }
}

/// v1's `_headline`: the card's title, else the run's title or idea, first line, clipped.
pub(crate) fn headline(run: &Value, card: Option<&Value>, limit: usize) -> String {
    let title = [
        card.map(|c| text(c, "title")),
        Some(text(run, "title")),
        Some(text(run, "idea")),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|t| !t.is_empty())
    .unwrap_or("Untitled task");
    let first = title.lines().next().unwrap_or("Untitled task");
    if first.chars().count() <= limit {
        first.to_string()
    } else {
        let cut: String = first.chars().take(limit.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// The card a run belongs to, as a document.
pub(crate) fn card_of(view: &dyn View, run: &Value) -> Option<Value> {
    let id = text(run, "card_id");
    if id.is_empty() {
        return None;
    }
    view.card(id).map(|c| c.to_v1())
}

/// How long ago, in whole seconds, never negative.
pub(crate) fn seconds_since(now: TsUs, then: Option<TsUs>) -> Option<i64> {
    then.map(|t| (now.since(t) / TsUs::SECOND).max(0))
}

/// What the owner asked about, which decides what the card leads with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Progress,
    Stops,
    Machines,
    Time,
}

impl Intent {
    /// The name on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Intent::Progress => "progress",
            Intent::Stops => "stops",
            Intent::Machines => "machines",
            Intent::Time => "time",
        }
    }
}

/// Reads the intent from the words of a question; anything else is a progress question, because the card is the
/// overview either way.
pub fn intent_of(question: &str) -> Intent {
    let q = question.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| q.contains(w));
    if has(&[
        "stuck",
        "blocked",
        "needs me",
        "need me",
        "needs my",
        "attention",
        "what stopped",
        "stops",
        "failed",
        "waiting on me",
    ]) {
        Intent::Stops
    } else if has(&["machine", "worker", "online", "offline", "node", "host"]) {
        Intent::Machines
    } else if has(&["how long", "eta", "when will", "duration", "estimate", "slow", "time"]) {
        Intent::Time
    } else {
        Intent::Progress
    }
}

fn active_steps(view: &dyn View, status: &str) -> Vec<Value> {
    match status {
        "running" => view.running_steps(),
        _ => view.queued_steps(),
    }
    .iter()
    .map(|s| s.to_v1())
    .filter(|s| text(s, "stage") != "answer")
    .collect()
}

/// Whether a worker's last contact is fresh (v1's `FRESH_SECONDS`).
fn online(view: &dyn View, id: &str, now: TsUs) -> bool {
    view.worker_seen(id)
        .is_some_and(|seen| now.since(seen) < FRESH_SECONDS * TsUs::SECOND)
}

/// A worker is usable unless its node is disabled or revoked.
fn enabled(view: &dyn View, id: &str) -> bool {
    match view.node(id).map(|n| n.to_v1()) {
        Some(n) => n.get("enabled") != Some(&Value::Bool(false)) && n.get("revoked") != Some(&Value::Bool(true)),
        None => true,
    }
}

/// Why a queued step is not running, as one code and one sentence (v1's `workspace_status_text` and
/// `_answer_dispatch` reasons, kept to what live state can tell).
fn waiting_reason(
    view: &dyn View,
    step: &Value,
    steps: &[Value],
    paused: bool,
    now: TsUs,
) -> (bool, &'static str, String) {
    let dependencies: Vec<&str> = step
        .get("depends_on")
        .and_then(Value::as_array)
        .map(|d| d.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let unmet = dependencies.iter().any(|dep| {
        view.step(dep)
            .map(|s| s.to_v1())
            .is_none_or(|s| text(&s, "status") != "succeeded")
    });
    if unmet {
        return (false, "dependencies", "Waiting on earlier steps".to_string());
    }
    if let Some(until) = when(step, "recovery_not_before").or_else(|| when(step, "publication_not_before"))
        && until > now
    {
        return (
            false,
            "backoff",
            format!(
                "Held back for {}s by a recovery or publication wait",
                until.since(now) / TsUs::SECOND
            ),
        );
    }
    if paused {
        return (true, "paused", "Dispatch is paused".to_string());
    }
    // IDEAS-01: a card's landing in its idea branch that waits says why, naming the idea branch.
    if let Some(why) = view
        .step(text(step, "id"))
        .and_then(|s| kordlet_domain::idea_finish::landing_hold(view, &s))
    {
        return (false, "idea_landing", format!("This card {why}"));
    }
    // IDEAS-01: the scheduler found no machine that may publish this merge step; its record names the repository.
    if let Some(explain) = step.get(kordlet_domain::sched::lanes::EXPLAIN_FIELD)
        && explain.get("code").and_then(Value::as_str) == Some("queued.publisher_unavailable")
    {
        let detail = explain.get("detail").and_then(Value::as_str).unwrap_or_default();
        return (true, "no_publisher", format!("Waiting for a publisher: {detail}"));
    }
    // PLAN-MACHINES-01: the step requires a machine no enrolled machine is called; its record names the machine and
    // lists the ones there are, which no worker coming online changes.
    if let Some(explain) = step.get(kordlet_domain::sched::lanes::EXPLAIN_FIELD)
        && explain.get("code").and_then(Value::as_str) == Some("queued.unknown_machine")
    {
        let detail = explain.get("detail").and_then(Value::as_str).unwrap_or_default();
        return (
            true,
            "unknown_machine",
            format!("Waiting for a machine that is not enrolled: {detail}"),
        );
    }
    let project = text(step, "project");
    let harness = text(step, "harness");
    let workers: Vec<Value> = view.workers().iter().map(|w| w.to_v1()).collect();
    let candidates: Vec<&Value> = workers
        .iter()
        .filter(|w| {
            let projects = w.get("projects").and_then(Value::as_array);
            let harnesses = w.get("harnesses").and_then(Value::as_array);
            let lists = |list: Option<&Vec<Value>>, wanted: &str| {
                wanted.is_empty() || list.is_some_and(|l| l.iter().any(|v| v.as_str() == Some(wanted)))
            };
            enabled(view, text(w, "id")) && lists(projects, project) && lists(harnesses, harness)
        })
        .collect();
    if candidates.is_empty() {
        return (
            true,
            "no_enrolled_worker",
            "No enabled worker is enrolled for this project and agent".to_string(),
        );
    }
    let fresh: Vec<&&Value> = candidates.iter().filter(|w| online(view, text(w, "id"), now)).collect();
    if fresh.is_empty() {
        return (
            true,
            "workers_offline",
            "Every worker that could take it is offline".to_string(),
        );
    }
    let free = fresh.iter().any(|w| {
        let capacity = w.get("capacity").and_then(Value::as_i64).unwrap_or(1);
        let busy = steps
            .iter()
            .filter(|s| text(s, "status") == "running" && text(s, "worker_id") == text(w, "id"))
            .count() as i64;
        busy < capacity
    });
    if free {
        (true, "ready", "Ready, waiting for the next dispatch pass".to_string())
    } else {
        (
            true,
            "workers_busy",
            "Every worker that could take it is at capacity".to_string(),
        )
    }
}

/// A number that was written as whole seconds, as an integer.
fn whole(value: &Value) -> i64 {
    value.as_f64().map_or(0, |v| v.round() as i64)
}

fn duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h {}m", seconds / 3600, seconds % 3600 / 60)
    }
}

/// What the card needs beyond the entity documents.
pub struct Inputs<'a> {
    pub question: &'a str,
    pub project: Option<&'a str>,
    pub now: TsUs,
    /// Typical step durations from the time ledger.
    pub estimates: &'a std::collections::BTreeMap<String, kordlet_domain::ledger::StageEstimate>,
}

fn kind_hidden(run: &Value) -> bool {
    matches!(text(run, "kind"), "session_history" | "brainstorm" | "workspace")
}

/// Builds the T0 card from live state. Pure: the same documents and clock give the same card.
pub fn answer(view: &dyn View, input: &Inputs<'_>) -> Value {
    let now = input.now;
    let intent = intent_of(input.question);
    let paused = view.setting("paused") == Some(Value::Bool(true));
    let in_project = |v: &Value| input.project.is_none_or(|p| text(v, "project") == p);
    let runs: Vec<Value> = view
        .nonterminal_runs()
        .iter()
        .map(|r| r.to_v1())
        .filter(|r| !kind_hidden(r) && in_project(r))
        .collect();
    let running = active_steps(view, "running");
    let queued = active_steps(view, "queued");
    let all_steps: Vec<Value> = running.clone();
    let day = 86_400 * TsUs::SECOND;

    let titled = |run_id: &str| -> (String, Value) {
        let run = view.run(run_id).map(|r| r.to_v1()).unwrap_or(Value::Null);
        let card = card_of(view, &run);
        (headline(&run, card.as_ref(), 80), run)
    };

    // The concierge's duration model, fitted on live state alone (no key, no model): each running step's estimate.
    let model = if running.is_empty() {
        concierge::DurationModel::default()
    } else {
        concierge::DurationModel::fit(&concierge::samples(view))
    };
    let running_rows: Vec<Value> = running
        .iter()
        .filter(|s| in_project(s))
        .map(|s| {
            let (task, run) = titled(text(s, "run_id"));
            let elapsed = seconds_since(now, when(s, "started_at"));
            let kind = concierge::work_type(Some(&run).filter(|r| !r.is_null()));
            let estimate = concierge::step_estimate(&model, s, &kind, elapsed).unwrap_or(Value::Null);
            json!({"run_id": text(s, "run_id"), "card_id": text(&run, "card_id"), "task": task, "project": text(s, "project"),
                "stage": text(s, "stage"), "job_id": text(s, "id"), "title": text(s, "title"),
                "harness": text(s, "harness"), "machine": text(s, "machine"),
                "elapsed_s": elapsed, "estimate": estimate})
        })
        .collect();

    let waiting_rows: Vec<Value> = queued
        .iter()
        .filter(|s| in_project(s))
        .map(|s| {
            let (task, run) = titled(text(s, "run_id"));
            let (ready, code, why) = waiting_reason(view, s, &all_steps, paused, now);
            json!({"run_id": text(s, "run_id"), "card_id": text(&run, "card_id"), "task": task, "project": text(s, "project"),
                "stage": text(s, "stage"), "job_id": text(s, "id"), "ready": ready,
                "reason": {"code": code, "text": why},
                "queued_s": seconds_since(now, when(s, "created_at"))})
        })
        .collect();
    let next_rows: Vec<Value> = waiting_rows
        .iter()
        .filter(|w| w["ready"] == Value::Bool(true))
        .take(3)
        .cloned()
        .collect();

    let mut attention: Vec<Value> = ["blocked", "failed"]
        .iter()
        .flat_map(|status| view.query("run_status", &[IndexArg::from(*status)]))
        .map(|doc| doc.doc)
        .filter(|r| !kind_hidden(r) && in_project(r))
        .filter(|r| when(r, "updated_at").is_some_and(|t| now.since(t) <= day))
        .collect();
    attention.sort_by_key(|r| std::cmp::Reverse(when(r, "updated_at")));
    let needs_you: Vec<Value> = attention
        .iter()
        .take(6)
        .map(|r| {
            let card = card_of(view, r);
            let summary: String = text(r, "summary").chars().take(240).collect();
            json!({"run_id": text(r, "id"), "task": headline(r, card.as_ref(), 80), "status": text(r, "status"),
                "summary": summary, "since": when(r, "updated_at").map(rfc3339)})
        })
        .collect();
    let finished = view
        .query("run_status", &[IndexArg::from("completed")])
        .iter()
        .filter(|d| !kind_hidden(&d.doc) && in_project(&d.doc))
        .filter(|d| when(&d.doc, "updated_at").is_some_and(|t| now.since(t) <= day))
        .count();

    let workers: Vec<Value> = view.workers().iter().map(|w| w.to_v1()).collect();
    let machine_rows: Vec<Value> = workers
        .iter()
        .map(|w| {
            let id = text(w, "id");
            let seen = view.worker_seen(id);
            let busy = running.iter().filter(|s| text(s, "worker_id") == id).count();
            json!({"id": id, "machine": text(w, "machine"), "online": online(view, id, now), "enabled": enabled(view, id),
                "last_seen_s_ago": seconds_since(now, seen), "capacity": w.get("capacity").and_then(Value::as_i64).unwrap_or(1),
                "active_jobs": busy, "harnesses": w.get("harnesses").cloned().unwrap_or_else(|| json!([]))})
        })
        .collect();
    let online_count = machine_rows.iter().filter(|m| m["online"] == Value::Bool(true)).count();

    let estimates: Map<String, Value> = input
        .estimates
        .iter()
        .map(|(stage, e)| {
            (
                stage.clone(),
                json!({"count": e.count, "median_s": e.median_s.round(), "p90_s": e.p90_s.round()}),
            )
        })
        .collect();

    let summary = json!({"tasks_in_flight": runs.len(), "agents_working": running_rows.len(), "steps_waiting": waiting_rows.len(),
        "machines_online": online_count, "machines_total": machine_rows.len(), "paused": paused,
        "needs_you": needs_you.len(), "finished_24h": finished});
    let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let headline_text = format!(
        "{} in flight, {} working, {} of {} machines online{}",
        plural(runs.len(), "task"),
        plural(running_rows.len(), "agent"),
        online_count,
        machine_rows.len(),
        if paused { ", dispatch paused" } else { "" }
    );

    let mut card = json!({
        "tier": "T0", "source": "live_state", "question": input.question, "intent": intent.as_str(),
        "generated_at": rfc3339(now), "headline": headline_text, "summary": summary,
        "running": running_rows, "waiting": waiting_rows, "next": next_rows, "needs_you": needs_you,
        "machines": machine_rows, "estimates": Value::Object(estimates),
        "quota": Value::Null,
        "deeper": {"available": false, "reason": "This answer comes from live state alone; no concierge or worker session is attached."},
    });
    let text_block = render(&card, intent);
    card["text"] = Value::String(text_block);
    card
}

/// The markdown rendering of a card, leading with what the intent asks about.
pub fn render(card: &Value, intent: Intent) -> String {
    let rows = |key: &str| card[key].as_array().cloned().unwrap_or_default();
    let mut out = vec![format!("**{}**", text(card, "headline"))];
    let running = |out: &mut Vec<String>| {
        let list = rows("running");
        if !list.is_empty() {
            out.push(String::new());
            out.push("Working right now:".to_string());
            for r in list {
                let who = if text(&r, "harness").is_empty() {
                    "trusted checks"
                } else {
                    text(&r, "harness")
                };
                let mut elapsed = r["elapsed_s"].as_i64().map(duration).unwrap_or_default();
                if let Some(left) = r["estimate"]["remaining_s"].as_f64() {
                    elapsed.push_str(&format!(
                        ", about {} left ({} typical, {} for the slowest tenth)",
                        duration(left.round() as i64),
                        duration(whole(&r["estimate"]["median_s"])),
                        duration(whole(&r["estimate"]["p90_s"]))
                    ));
                }
                out.push(format!(
                    "- **{}** · {} on {}, {}",
                    text(&r, "task"),
                    text(&r, "stage"),
                    if text(&r, "machine").is_empty() {
                        who.to_string()
                    } else {
                        format!("{who} at {}", text(&r, "machine"))
                    },
                    elapsed
                ));
            }
        }
    };
    let waiting = |out: &mut Vec<String>| {
        let list = rows("waiting");
        if !list.is_empty() {
            out.push(String::new());
            out.push("Waiting:".to_string());
            for r in list.iter().take(8) {
                out.push(format!(
                    "- **{}** · {}: {}",
                    text(r, "task"),
                    text(r, "stage"),
                    text(&r["reason"], "text")
                ));
            }
            if list.len() > 8 {
                out.push(format!("- and {} more", list.len() - 8));
            }
        }
    };
    let stops = |out: &mut Vec<String>| {
        let list = rows("needs_you");
        if !list.is_empty() {
            out.push(String::new());
            out.push("Needs you:".to_string());
            for r in list {
                out.push(format!(
                    "- **{}** ({}): {}",
                    text(&r, "task"),
                    text(&r, "status"),
                    text(&r, "summary")
                ));
            }
        }
    };
    let machines = |out: &mut Vec<String>| {
        let list = rows("machines");
        if !list.is_empty() {
            out.push(String::new());
            out.push("Machines:".to_string());
            for m in list {
                let state = if m["online"] == Value::Bool(true) {
                    "online"
                } else {
                    "offline"
                };
                out.push(format!(
                    "- {} ({}): {}, {} of {} slots busy",
                    text(&m, "machine"),
                    text(&m, "id"),
                    state,
                    m["active_jobs"],
                    m["capacity"]
                ));
            }
        }
    };
    let time = |out: &mut Vec<String>| {
        if let Some(estimates) = card["estimates"].as_object()
            && !estimates.is_empty()
        {
            out.push(String::new());
            out.push("Typical step times:".to_string());
            for (stage, e) in estimates {
                out.push(format!(
                    "- {stage}: {} median, {} for the slowest tenth ({} steps)",
                    duration(whole(&e["median_s"])),
                    duration(whole(&e["p90_s"])),
                    e["count"]
                ));
            }
        }
    };
    match intent {
        Intent::Progress => {
            running(&mut out);
            waiting(&mut out);
            stops(&mut out);
        }
        Intent::Stops => {
            stops(&mut out);
            running(&mut out);
            waiting(&mut out);
        }
        Intent::Machines => {
            machines(&mut out);
            running(&mut out);
        }
        Intent::Time => {
            time(&mut out);
            running(&mut out);
            waiting(&mut out);
        }
    }
    let finished = card["summary"]["finished_24h"].as_i64().unwrap_or(0);
    if finished > 0 {
        out.push(String::new());
        out.push(format!("Finished in the last 24h: {finished}."));
    }
    out.join("\n")
}

/// The query of `GET /api/v2/ask`.
#[derive(Debug, Deserialize)]
pub struct AskQuery {
    pub q: Option<String>,
    pub project: Option<String>,
    /// `1` or `true`: stream the answer as server-sent events, as `Accept: text/event-stream` does.
    pub stream: Option<String>,
}

/// Whether the caller asked for the streamed answer.
fn wants_stream(headers: &HeaderMap, query: &AskQuery) -> bool {
    let accepts = headers
        .get_all(http::header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("text/event-stream"));
    accepts || matches!(query.stream.as_deref(), Some("1" | "true"))
}

/// Where a question that needs more than T0 and T1 goes: an evidence-only answer in the project's workspace
/// conversation, with v1's isolation (an empty directory, no repository, no tools).
pub fn t2_route(question: &str, project: Option<&str>) -> Value {
    let mut body = json!({"text": question});
    if let Some(p) = project {
        body["project"] = json!(p);
    }
    json!({"tier": "T2", "method": "POST", "path": "/api/v1/ask", "body": body,
        "isolation": "evidence-only: an empty directory, no repository, no tools"})
}

/// The card's `deeper`: the concierge's choice, how to stream it, and the T2 route.
pub fn deeper(choice: &concierge::Choice, question: &str, project: Option<&str>) -> Value {
    let mut out = choice.to_json();
    out["stream"] = json!("GET /api/v2/ask with Accept: text/event-stream");
    out["t2"] = t2_route(question, project);
    out
}

/// One server-sent event.
pub fn sse(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// The concierge service, when the controller runs it.
fn concierge_of(state: &AppState) -> Option<std::sync::Arc<concierge::Concierge>> {
    state
        .controller
        .service_state(concierge::SERVICE)
        .and_then(|s| s.downcast::<concierge::Concierge>().ok())
}

/// How long a stream stays quiet before it sends a keep-alive comment.
const KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(15);

async fn get_ask(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Query(query): Query<AskQuery>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let stream = wants_stream(&headers, &query);
    let question = query.q.unwrap_or_default();
    let length = question.trim().chars().count();
    if !(1..=4000).contains(&length) {
        return Err(ApiError::BadRequest(
            "Question must contain 1–4000 characters".to_string(),
        ));
    }
    let now = state.auth.now();
    let live = state.controller.live();
    let journal = state.journal.clone();
    let project = query.project;
    let concierge = concierge_of(&state);
    let (card, choice) = {
        let (question, project, concierge) = (question.clone(), project.clone(), concierge.clone());
        tokio::task::spawn_blocking(move || {
            let estimates = crate::v2::time::with_index(&journal, |index| index.estimates()).unwrap_or_default();
            let mut card = answer(
                &*live,
                &Inputs {
                    question: &question,
                    project: project.as_deref(),
                    now,
                    estimates: &estimates,
                },
            );
            let choice = concierge.as_ref().map_or_else(
                || concierge::Choice::t2("The concierge service is not running, so T1 is skipped."),
                |c| c.choice(),
            );
            card["deeper"] = deeper(&choice, &question, project.as_deref());
            (card, choice)
        })
        .await
        .map_err(|_| ApiError::Internal)?
    };
    if !stream {
        return Ok(json_reply(StatusCode::OK, &card));
    }
    // The card first, at once; then the T1 session under it, or the T2 route with the reason T1 did not answer.
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let _ = tx.send(sse("card", &card));
    let to_t2 = move |tx: &tokio::sync::mpsc::UnboundedSender<String>, reason: &str| {
        let mut route = t2_route(&question, project.as_deref());
        route["reason"] = json!(reason);
        let _ = tx.send(sse("t2", &route));
    };
    match concierge.filter(|_| choice.route.is_some()) {
        Some(c) => {
            let asked = card["question"].as_str().unwrap_or_default().to_string();
            let about = card
                .pointer("/deeper/t2/body/project")
                .and_then(Value::as_str)
                .map(str::to_string);
            tokio::task::spawn_blocking(move || {
                let mut emit = |frame: concierge::Frame| tx.send(sse(frame.event(), &frame.data())).is_ok();
                if let Err(why) = c.run(&choice, &asked, about.as_deref(), &mut emit) {
                    let _ = tx.send(sse("t1.failed", &json!({"reason": why})));
                    to_t2(&tx, &why);
                }
                let _ = tx.send(sse("done", &json!({})));
            });
        }
        None => {
            to_t2(&tx, &choice.reason);
            let _ = tx.send(sse("done", &json!({})));
        }
    }
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        match tokio::time::timeout(KEEP_ALIVE, rx.recv()).await {
            Err(_) => Some((Ok::<_, std::io::Error>(": keep-alive\n\n".to_string()), rx)),
            Ok(Some(text)) => Some((Ok(text), rx)),
            Ok(None) => None,
        }
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new().route("/api/v2/ask", get(get_ask))
}

#[cfg(test)]
mod tests {
    use kordlet_domain::entities::run::Run;
    use kordlet_domain::entities::step::Step;
    use kordlet_domain::entities::worker::Worker;
    use kordlet_domain::view::MemView;

    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn at(seconds_ago: i64) -> String {
        rfc3339(TsUs((NOW - seconds_ago) * TsUs::SECOND))
    }

    fn now() -> TsUs {
        TsUs(NOW * TsUs::SECOND)
    }

    fn view() -> MemView {
        let mut v = MemView::new();
        let run = |id: &str, status: &str, idea: &str, updated: i64| {
            Run::from_v1(
                &json!({"id": id, "project": "demo", "idea": idea, "status": status, "created_at": at(7200),
                "updated_at": at(updated), "summary": format!("{idea} summary")}),
            )
            .unwrap()
        };
        v.put(&run("run-1", "implementing", "Add CSV export", 10));
        v.put(&run("run-2", "blocked", "Fix the login page", 600));
        v.put(&run("run-3", "completed", "Update docs", 3000));
        let step = |v: &Value| Step::from_v1(v).unwrap();
        v.put(&step(
            &json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement", "title": "Do it",
            "harness": "claude", "status": "running", "worker_id": "worker-1", "machine": "host-a",
            "started_at": at(125), "created_at": at(300)}),
        ));
        v.put(&step(
            &json!({"id": "job-2", "run_id": "run-1", "project": "demo", "stage": "test", "status": "queued",
            "depends_on": ["job-1"], "created_at": at(200)}),
        ));
        v.put(&step(
            &json!({"id": "job-3", "run_id": "run-2", "project": "demo", "stage": "implement", "status": "queued",
            "harness": "codex", "created_at": at(100)}),
        ));
        let worker = |id: &str, projects: &[&str]| {
            Worker::from_v1(
                &json!({"id": id, "machine": format!("host-{id}"), "harnesses": ["claude", "codex"],
                "projects": projects, "capacity": 1}),
            )
            .unwrap()
        };
        v.put(&worker("worker-1", &["demo"]));
        v.put(&worker("worker-2", &["other"]));
        v.seen.insert("worker-1".into(), TsUs((NOW - 5) * TsUs::SECOND));
        v.seen.insert("worker-2".into(), TsUs((NOW - 900) * TsUs::SECOND));
        v
    }

    fn card(question: &str, v: &MemView) -> Value {
        answer(
            v,
            &Inputs {
                question,
                project: None,
                now: now(),
                estimates: &Default::default(),
            },
        )
    }

    #[test]
    fn the_card_says_what_runs_what_waits_and_why() {
        let card = card("how is it going?", &view());
        assert_eq!(card["tier"], "T0");
        assert_eq!(card["intent"], "progress");
        assert_eq!(card["summary"]["tasks_in_flight"], 1);
        assert_eq!(card["summary"]["agents_working"], 1);
        assert_eq!(card["summary"]["machines_online"], 1);
        assert_eq!(card["summary"]["machines_total"], 2);
        let running = &card["running"][0];
        assert_eq!(running["task"], "Add CSV export");
        assert_eq!(running["machine"], "host-a");
        assert_eq!(running["elapsed_s"], 125);
        let reasons: Vec<(&str, &str)> = card["waiting"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| (text(w, "job_id"), text(&w["reason"], "code")))
            .collect();
        // worker-1 is the only one enrolled for the project and its one slot is taken by job-1.
        assert_eq!(reasons, [("job-2", "dependencies"), ("job-3", "workers_busy")]);
        assert_eq!(card["next"][0]["job_id"], "job-3");
        assert_eq!(card["needs_you"][0]["run_id"], "run-2");
        assert_eq!(card["summary"]["finished_24h"], 1);
        assert!(card["text"].as_str().unwrap().contains("Working right now:"));
        assert!(card["quota"].is_null());
        assert_eq!(card["deeper"]["available"], false);
    }

    #[test]
    fn a_paused_controller_and_missing_workers_explain_the_wait() {
        let mut v = view();
        v.put_setting("paused", json!(true));
        let card = card("status", &v);
        assert_eq!(card["waiting"][1]["reason"]["code"], "paused");
        assert!(card["headline"].as_str().unwrap().ends_with("dispatch paused"));
        let mut offline = view();
        offline.seen.clear();
        let card = self::card("status", &offline);
        assert_eq!(card["waiting"][1]["reason"]["code"], "workers_offline");
        let empty = MemView::new();
        let card = self::card("status", &empty);
        assert_eq!(card["summary"]["machines_total"], 0);
        assert_eq!(card["running"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn a_busy_worker_is_said_to_be_busy() {
        let mut v = MemView::new();
        v.put(
            &Run::from_v1(
                &json!({"id": "run-1", "project": "demo", "idea": "x", "status": "implementing",
            "updated_at": at(1)}),
            )
            .unwrap(),
        );
        v.put(
            &Step::from_v1(
                &json!({"id": "a", "run_id": "run-1", "project": "demo", "stage": "implement",
            "harness": "claude", "status": "running", "worker_id": "worker-1", "created_at": at(5)}),
            )
            .unwrap(),
        );
        v.put(
            &Step::from_v1(
                &json!({"id": "b", "run_id": "run-1", "project": "demo", "stage": "implement",
            "harness": "claude", "status": "queued", "created_at": at(4)}),
            )
            .unwrap(),
        );
        v.put(
            &Worker::from_v1(&json!({"id": "worker-1", "machine": "m", "harnesses": ["claude"],
            "projects": ["demo"], "capacity": 1}))
            .unwrap(),
        );
        v.seen.insert("worker-1".into(), now());
        let card = self::card("status", &v);
        assert_eq!(card["waiting"][0]["reason"]["code"], "workers_busy");
    }

    // IDEAS-01: a merge step no machine may publish names the missing publisher.
    #[test]
    fn a_merge_no_machine_may_publish_names_the_missing_publisher() {
        let mut v = MemView::new();
        v.put(
            &Run::from_v1(
                &json!({"id": "run-1", "project": "demo", "idea": "x", "status": "merging",
                "updated_at": at(1)}),
            )
            .unwrap(),
        );
        v.put(
            &Step::from_v1(&json!({"id": "m", "run_id": "run-1", "project": "demo", "stage": "merge",
                "status": "queued", "created_at": at(4), "queued_explain": {"code": "queued.publisher_unavailable",
                "detail": "no online machine can publish it to acme/demo: it needs one whose GitHub login can push there"}}))
            .unwrap(),
        );
        let card = self::card("status", &v);
        assert_eq!(card["waiting"][0]["reason"]["code"], "no_publisher");
        assert!(text(&card["waiting"][0]["reason"], "text").contains("acme/demo"));
    }

    // PLAN-MACHINES-01: a step that requires a machine no enrolled machine is called says so, not that it is ready.
    #[test]
    fn a_step_for_a_machine_no_one_enrolled_names_the_missing_machine() {
        let mut v = MemView::new();
        v.put(
            &Run::from_v1(
                &json!({"id": "run-1", "project": "demo", "idea": "x", "status": "running", "updated_at": at(1)}),
            )
            .unwrap(),
        );
        v.put(
            &Step::from_v1(&json!({"id": "s", "run_id": "run-1", "project": "demo", "stage": "implement",
                "status": "queued", "harness": "codex", "created_at": at(4),
                "requirements": {"machines": ["windows"]}, "queued_explain": {"code": "queued.unknown_machine",
                "detail": "it needs machine 'windows', and no enrolled machine has that name (machines: win-box (windows))"}}))
            .unwrap(),
        );
        v.put(
            &Worker::from_v1(
                &json!({"id": "w", "machine": "win-box", "harnesses": ["codex"], "projects": ["demo"],
                "capacity": 1}),
            )
            .unwrap(),
        );
        v.seen.insert("w".into(), now());
        let card = self::card("status", &v);
        assert_eq!(card["waiting"][0]["reason"]["code"], "unknown_machine");
        assert!(text(&card["waiting"][0]["reason"], "text").contains("it needs machine 'windows'"));
    }

    #[test]
    fn the_intent_follows_the_words_and_leads_the_text() {
        assert_eq!(intent_of("What is stuck?"), Intent::Stops);
        assert_eq!(intent_of("which machines are online"), Intent::Machines);
        assert_eq!(intent_of("how long will this take"), Intent::Time);
        assert_eq!(intent_of("any updates?"), Intent::Progress);
        let v = view();
        let text_of = |q: &str| card(q, &v)["text"].as_str().unwrap().to_string();
        let stops = text_of("what needs me?");
        assert!(stops.find("Needs you:").unwrap() < stops.find("Working right now:").unwrap());
        assert!(text_of("which machines are online?").contains("Machines:"));
    }

    #[test]
    fn a_project_filter_leaves_other_projects_out() {
        let v = view();
        let card = answer(
            &v,
            &Inputs {
                question: "status",
                project: Some("other"),
                now: now(),
                estimates: &Default::default(),
            },
        );
        assert_eq!(card["summary"]["tasks_in_flight"], 0);
        assert!(card["running"].as_array().unwrap().is_empty());
    }

    #[test]
    fn estimates_are_rendered_for_a_time_question() {
        let mut estimates = std::collections::BTreeMap::new();
        estimates.insert(
            "implement".to_string(),
            kordlet_domain::ledger::StageEstimate {
                count: 12,
                median_s: 600.0,
                p90_s: 1800.0,
            },
        );
        let v = view();
        let card = answer(
            &v,
            &Inputs {
                question: "how long do steps take?",
                project: None,
                now: now(),
                estimates: &estimates,
            },
        );
        assert_eq!(card["estimates"]["implement"]["median_s"], 600.0);
        assert!(card["text"].as_str().unwrap().contains("implement: 10m median"));
    }

    #[test]
    fn a_running_step_gets_the_concierge_estimate_from_finished_steps() {
        let mut v = view();
        assert!(
            card("how long?", &v)["running"][0]["estimate"].is_null(),
            "no samples yet"
        );
        for n in 0..5 {
            v.put(
                &Step::from_v1(&json!({"id": format!("done-{n}"), "run_id": "run-3", "project": "demo",
                    "stage": "implement", "harness": "claude", "status": "succeeded", "created_at": at(9000),
                    "started_at": at(8000), "updated_at": at(8000 - 600)}))
                .unwrap(),
            );
        }
        let card = card("how long will it take?", &v);
        let estimate = &card["running"][0]["estimate"];
        assert_eq!(estimate["median_s"], 600.0);
        assert_eq!(estimate["remaining_s"], 475.0, "job-1 started 125 s ago");
        assert!(card["text"].as_str().unwrap().contains("about 7m left"));
    }

    #[test]
    fn a_stream_is_asked_for_by_the_accept_header_or_the_query_and_deeper_names_the_t2_route() {
        let query = |stream: Option<&str>| AskQuery {
            q: Some("x".into()),
            project: None,
            stream: stream.map(str::to_string),
        };
        let mut sse_accept = HeaderMap::new();
        sse_accept.insert(http::header::ACCEPT, "text/event-stream".parse().unwrap());
        assert!(wants_stream(&sse_accept, &query(None)));
        assert!(wants_stream(&HeaderMap::new(), &query(Some("1"))));
        assert!(!wants_stream(&HeaderMap::new(), &query(Some("no"))));
        assert!(!wants_stream(&HeaderMap::new(), &query(None)));
        let d = deeper(&concierge::Choice::t2("because"), "why?", None);
        assert_eq!(
            (d["tier"].as_str(), d["reason"].as_str()),
            (Some("T2"), Some("because"))
        );
        assert_eq!(d["t2"]["body"], json!({"text": "why?"}));
        assert_eq!(sse("done", &json!({})), "event: done\ndata: {}\n\n");
    }

    #[test]
    fn headlines_take_the_first_line_and_clip() {
        let run = json!({"idea": "First line\nsecond"});
        assert_eq!(headline(&run, None, 80), "First line");
        assert_eq!(headline(&run, Some(&json!({"title": "Card title"})), 80), "Card title");
        assert_eq!(headline(&json!({"idea": "abcdefghij"}), None, 5), "abcd…");
        assert_eq!(headline(&json!({}), None, 80), "Untitled task");
    }

    #[test]
    fn times_read_text_and_epoch_seconds() {
        let doc = json!({"a": "2026-01-01T00:00:00+00:00", "b": 1_767_225_600.5});
        assert_eq!(when(&doc, "a"), Some(TsUs(1_767_225_600_000_000)));
        assert_eq!(when(&doc, "b"), Some(TsUs(1_767_225_600_500_000)));
        assert_eq!(when(&doc, "c"), None);
    }
}
