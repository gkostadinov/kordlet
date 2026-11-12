//! Rendering of the run views v1 serves: one run with its jobs, events and messages, the snapshot, the event list,
//! the node list and the usage totals (`swarmhub/controller.py:315-383`, `store.py:154-165`,
//! `management.py:55-137, 240-290`).
//!
//! The functions are pure over a [`View`] and the lists the caller read: the view cannot list every run, step,
//! message or node, so the route hands those in from the live state. Times come in as arguments.

use std::collections::BTreeMap;

use kordlet_domain::config::Config;
use kordlet_domain::entities::{message::Message, node::Node, run::Run, run::V1Entity, step::Step};
use kordlet_domain::{Rejection, View, pipeline};
use kordlet_types::{Envelope, TsUs};
use serde_json::{Map, Value, json};

/// v1's cap on the events of one run view and of one event page (`store.py:154`, `controller.py:358`).
pub const EVENT_LIMIT: usize = 500;
/// The setting that holds the session-history importer's status (`session_history.py:18`).
pub const HISTORY_STATUS_KEY: &str = "session_history:status";

/// An event as v1 lists it: `{id, run_id, kind, data, created_at}` with the v1 cursor as `id`.
pub fn event_json(e: &Envelope) -> Value {
    let run_id = e.payload.get("run_id").cloned().unwrap_or(Value::Null);
    let data = e.payload.get("data").cloned().unwrap_or_else(|| json!({}));
    json!({"id": e.v1_cursor.unwrap_or(0), "run_id": run_id, "kind": e.kind, "data": data,
        "created_at": pipeline::v1_now(e.ts)})
}

/// The whole of `GET /api/v1/runs/<id>`: the public run, its jobs, the last [`EVENT_LIMIT`] events (oldest first,
/// `events_truncated` when there were more), its messages and the artifacts its jobs reported.
pub fn run_view(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    run_id: &str,
    events: &[Envelope],
    total_events: usize,
) -> Result<Value, Rejection> {
    let run = view.run(run_id).ok_or(Rejection::NotFound)?;
    let mut out = match pipeline::public_run(view, config, &run, now) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let jobs: Vec<Value> = view
        .steps_of_run(run_id)
        .iter()
        .map(|step| pipeline::public_step(view, config, step, now))
        .collect();
    let artifacts: Vec<Value> = jobs
        .iter()
        .filter_map(|job| job.get("result")?.get("artifacts")?.as_array())
        .flatten()
        .cloned()
        .collect();
    out.insert("jobs".into(), Value::Array(jobs));
    out.insert("events".into(), Value::Array(events.iter().map(event_json).collect()));
    out.insert("events_truncated".into(), Value::Bool(total_events > EVENT_LIMIT));
    let messages: Vec<Value> = view.messages_of_run(run_id).iter().map(V1Entity::to_v1).collect();
    out.insert("messages".into(), Value::Array(messages));
    out.insert("artifacts".into(), Value::Array(artifacts));
    Ok(Value::Object(out))
}

/// The lists a snapshot is built from, as the live state holds them.
#[derive(Debug, Default)]
pub struct Lists {
    pub runs: Vec<Run>,
    pub steps: Vec<Step>,
    pub messages: Vec<Message>,
    pub nodes: Vec<Node>,
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn queue(steps: &[Value]) -> Value {
    let count = |status: &str| steps.iter().filter(|s| text(s, "status") == status).count();
    json!({"queued": count("queued"), "running": count("running"), "blocked": count("blocked")})
}

/// `Controller.snapshot()` with the route's additions (`server.py:641-664`): the project list, and for the owner
/// the session-history status.
pub fn snapshot(view: &dyn View, config: &Config, now: TsUs, lists: &Lists, owner: bool) -> Value {
    let steps: Vec<Value> = lists.steps.iter().map(V1Entity::to_v1).collect();
    let mut activity: BTreeMap<String, String> = BTreeMap::new();
    for message in &lists.messages {
        let doc = message.to_v1();
        let slot = activity.entry(text(&doc, "run_id")).or_default();
        let created = text(&doc, "created_at");
        if created > *slot {
            *slot = created;
        }
    }
    let nodes: BTreeMap<String, Value> = lists.nodes.iter().map(|n| (n.id().to_string(), n.to_v1())).collect();
    let now_s = now.0 as f64 / 1_000_000.0;
    let workers: Vec<Value> = view
        .workers()
        .iter()
        .map(|worker| {
            let mut doc = match worker.to_v1() {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            let id = worker.id().to_string();
            let node = nodes.get(&id).cloned().unwrap_or_else(|| json!({}));
            let revoked = node.get("revoked").is_some_and(crate::dto::owner::truthy);
            let enabled = node.get("enabled").is_none_or(crate::dto::owner::truthy) && !revoked;
            let last_seen = match view.worker_seen(&id) {
                Some(at) => at.0 as f64 / 1_000_000.0,
                None => doc.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0),
            };
            doc.insert("last_seen".into(), json!(last_seen));
            doc.insert("enabled".into(), Value::Bool(enabled));
            let status = if revoked {
                "revoked"
            } else if !enabled {
                "disabled"
            } else {
                "enabled"
            };
            doc.insert("status".into(), json!(status));
            doc.insert(
                "online".into(),
                Value::Bool(now_s - last_seen < config.fresh_seconds as f64),
            );
            let active = steps
                .iter()
                .filter(|j| text(j, "status") == "running" && text(j, "worker_id") == id)
                .count();
            doc.insert("active_jobs".into(), json!(active));
            Value::Object(doc)
        })
        .collect();
    let mut runs: Vec<(String, Value)> = lists
        .runs
        .iter()
        .map(V1Entity::to_v1)
        .filter(|r| {
            let kind = text(r, "kind");
            kind != "workspace" && (kind != "session_history" || activity.contains_key(&text(r, "id")))
        })
        .map(|r| {
            let key = activity
                .get(&text(&r, "id"))
                .cloned()
                .unwrap_or_else(|| text(&r, "created_at"));
            (key, r)
        })
        .collect();
    runs.sort_by(|a, b| b.0.cmp(&a.0));
    runs.truncate(100);
    let projects = kordlet_domain::projects::list(view, config, now, false)
        .get("projects")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut out = json!({"runs": runs.into_iter().map(|(_, r)| r).collect::<Vec<_>>(), "queue": queue(&steps),
        "workers": workers, "projects": projects,
        "paused": view.setting("paused").unwrap_or(Value::Bool(false))});
    if owner && let Value::Object(map) = &mut out {
        let history = view
            .setting(HISTORY_STATUS_KEY)
            .unwrap_or_else(|| json!({"availability": "disabled"}));
        map.insert("history".into(), history);
    }
    out
}

/// The snapshot as a brain sees it: only its projects, the workers that serve them, the queue of their jobs and
/// the publication scopes that name their repositories (`server.py:645-662`).
pub fn scope_snapshot(config: &Config, steps: &[Step], snapshot: &mut Value, allowed: &[String]) {
    let Value::Object(map) = snapshot else {
        return;
    };
    let in_scope = |project: &str| allowed.iter().any(|p| p == project);
    if let Some(Value::Array(runs)) = map.get_mut("runs") {
        runs.retain(|r| in_scope(&text(r, "project")));
    }
    if let Some(Value::Array(projects)) = map.get_mut("projects") {
        projects.retain(|p| in_scope(&text(p, "id")));
    }
    let visible: Vec<Value> = steps
        .iter()
        .map(V1Entity::to_v1)
        .filter(|j| in_scope(&text(j, "project")))
        .collect();
    let repositories: Vec<String> = allowed
        .iter()
        .map(|p| {
            config
                .project(p)
                .and_then(|policy| policy.get("github_repo"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_lowercase()
        })
        .collect();
    if let Some(Value::Array(workers)) = map.get_mut("workers") {
        let mut kept = Vec::new();
        for worker in workers.drain(..) {
            let projects: Vec<String> = worker
                .get("projects")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(|p| p.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            if !projects.iter().any(|p| in_scope(p)) {
                continue;
            }
            let Value::Object(mut item) = worker else {
                continue;
            };
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            item.insert(
                "projects".into(),
                json!(projects.iter().filter(|p| in_scope(p)).collect::<Vec<_>>()),
            );
            let active = visible
                .iter()
                .filter(|j| text(j, "status") == "running" && text(j, "worker_id") == id)
                .count();
            item.insert("active_jobs".into(), json!(active));
            let scopes: Vec<Value> = item
                .get("publication_scopes")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter(|s| {
                            let repo = s.get("repo").and_then(Value::as_str);
                            repo.is_some_and(|r| repositories.iter().any(|x| x == r))
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            item.insert("publication_scopes".into(), Value::Array(scopes));
            kept.push(Value::Object(item));
        }
        *workers = kept;
    }
    map.insert("queue".into(), queue(&visible));
}

/// The `data` of every `job.succeeded` and `job.failed` event, oldest first (what `usage` totals).
pub const COMPLETION_KINDS: [&str; 2] = ["job.succeeded", "job.failed"];

/// The data objects of completion events read from their stored payloads.
pub fn completions(payloads: &[String]) -> Vec<Map<String, Value>> {
    payloads
        .iter()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter_map(|v| v.get("data").and_then(Value::as_object).cloned())
        .collect()
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_domain::view::MemView;

    use super::*;

    fn step(id: &str, status: &str, worker: Option<&str>, project: &str) -> Step {
        Step::from_v1(
            &json!({"id": id, "run_id": "run-1", "project": project, "status": status, "stage": "implement",
            "worker_id": worker}),
        )
        .unwrap()
    }

    #[test]
    fn events_are_listed_under_their_v1_cursor() {
        let envelope = Envelope {
            seq: 9,
            v1_cursor: Some(4),
            id: "evt-1".into(),
            ts: TsUs(1_800_000_000_000_000),
            stream: "run:run-1".into(),
            stream_rev: 1,
            kind: "job.succeeded".into(),
            ver: 1,
            actor: "system".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"data": {"id": "job-1"}, "run_id": "run-1"}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        };
        let shown = event_json(&envelope);
        assert_eq!(shown["id"], 4);
        assert_eq!(shown["run_id"], "run-1");
        assert_eq!(shown["kind"], "job.succeeded");
        assert_eq!(shown["data"], json!({"id": "job-1"}));
        assert_eq!(shown["created_at"], "2027-01-15T08:00:00+00:00");
    }

    #[test]
    fn the_snapshot_counts_the_queue_and_hides_workspace_runs() {
        let view = MemView::new();
        let lists = Lists {
            runs: vec![
                Run::from_v1(
                    &json!({"id": "run-1", "project": "demo", "status": "implementing", "created_at": "2027-01-01"}),
                )
                .unwrap(),
                Run::from_v1(
                    &json!({"id": "run-2", "project": "demo", "status": "done", "kind": "workspace",
                    "created_at": "2027-01-02"}),
                )
                .unwrap(),
                Run::from_v1(&json!({"id": "run-3", "project": "other", "status": "done", "created_at": "2027-01-03"}))
                    .unwrap(),
            ],
            steps: vec![
                step("a", "queued", None, "demo"),
                step("b", "running", Some("w"), "demo"),
                step("c", "blocked", None, "other"),
            ],
            ..Lists::default()
        };
        let mut shown = snapshot(&view, &Config::default(), TsUs(0), &lists, true);
        let ids: Vec<&str> = shown["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["run-3", "run-1"], "newest first, workspace runs hidden");
        assert_eq!(shown["queue"], json!({"queued": 1, "running": 1, "blocked": 1}));
        assert_eq!(shown["history"], json!({"availability": "disabled"}));
        assert_eq!(shown["paused"], false);
        scope_snapshot(&Config::default(), &lists.steps, &mut shown, &["demo".to_string()]);
        assert_eq!(shown["queue"], json!({"queued": 1, "running": 1, "blocked": 0}));
        assert_eq!(shown["runs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn completion_payloads_yield_their_data() {
        let rows = vec![
            r#"{"data": {"id": "job-1"}, "run_id": "r"}"#.to_string(),
            "not json".to_string(),
        ];
        assert_eq!(completions(&rows).len(), 1);
    }
}
