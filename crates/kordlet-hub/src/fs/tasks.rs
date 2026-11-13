//! Tasks: `tasks`, `task-show`, `task-create`, `claim`, the owner's `task-update`/`complete`/`release`, and the
//! task side of `heartbeat` (R:agent-hub sections 3 to 5).
//!
//! The reference's order and checks, under the task's `.mutation` lock, with two fixes invisible to the contract:
//!
//! * `heartbeat` finds the caller's tasks through the read index (each state checked against its file) and takes
//!   the lock only of tasks whose state names the caller as owner and is `active` or `blocked`: a terminal task,
//!   or a leftover `.mutation` folder on one, costs nothing and is not reported. Nothing is deleted.
//! * `release` keeps the reference's order (event, state `queued` with no owner, then `claim/owner.json` and
//!   `claim/` removed). A crash in between used to leave a `queued` task whose `claim/` made every later `claim`
//!   fail; here `claim`, under the lock, only when the state says `queued` with no owner and the leftover claim names
//!   no session that is present (heartbeat under 600 s), moves it aside to `.claim-interrupted-<id>` (kept for
//!   inspection) and claims the task. A claim that stays in place answers the reference's error plus its holder.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::backend::{FsBackend, change_name};
use crate::fs::layout::{
    HubError, Json, event_id, glob_json, identifier, mkdir, now_iso, obj, opt, read_json, s, strs, write_json,
};
use crate::fs::locks::{MUTATION_WAIT, Mutation};
use crate::verbs::Change;

/// The reference's wait for a task lock during a heartbeat.
pub const HEARTBEAT_WAIT: Duration = Duration::from_millis(200);

/// `task_path(task)`.
pub fn task_path(hub: &FsBackend, task: &str) -> Result<PathBuf, HubError> {
    let p = hub.path(&["tasks", identifier(task)?]);
    if !p.join("task.json").is_file() {
        return Err(HubError::value("Unknown task"));
    }
    Ok(p)
}

fn no_update(v: &Json) -> HubError {
    HubError::Type(format!("'{}' object has no attribute 'update'", v.py_type()))
}

/// `summary(path)`: the task definition, updated with its state, and its claim when there is one.
fn summary(read: &mut dyn FnMut(&Path) -> Result<Json, HubError>, p: &Path) -> Result<Json, HubError> {
    let mut task = read(&p.join("task.json"))?;
    let state = read(&p.join("state.json"))?;
    let Json::Obj(state) = state else {
        return Err(HubError::Type(
            "dictionary update sequence element #0 has length 1; 2 is required".into(),
        ));
    };
    let Json::Obj(o) = &mut task else {
        return Err(no_update(&task));
    };
    o.update(&state);
    let claim = p.join("claim").join("owner.json");
    if claim.is_file() {
        o.set("claim", read(&claim)?);
    }
    Ok(task)
}

fn fresh(p: &Path) -> Result<Json, HubError> {
    summary(&mut |f: &Path| read_json(f), p)
}

/// The task folders: every entry of `tasks/` that is a directory with a `task.json`, sorted.
fn task_dirs(hub: &FsBackend, require_file: bool) -> Result<Vec<PathBuf>, HubError> {
    let dir = hub.path(&["tasks"]);
    let mut out: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| HubError::io(&e, &dir))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir() && {
                let t = p.join("task.json");
                if require_file { t.is_file() } else { t.exists() }
            }
        })
        .collect();
    out.sort();
    Ok(out)
}

/// `tasks [--status]`.
pub fn tasks(hub: &mut FsBackend, status: Option<&str>) -> Result<Json, HubError> {
    let mut out = Vec::new();
    for p in task_dirs(hub, false)? {
        let index = &mut hub.index;
        out.push(summary(&mut |f: &Path| index.read(f), &p)?);
    }
    match status.filter(|st| !st.is_empty()) {
        None => Ok(Json::Arr(out)),
        Some(st) => {
            let mut kept = Vec::new();
            for t in out {
                if t.at("status")?.is(st) {
                    kept.push(t);
                }
            }
            Ok(Json::Arr(kept))
        }
    }
}

/// `task-show --task`.
pub fn task_show(hub: &mut FsBackend, task: &str) -> Result<Json, HubError> {
    let p = task_path(hub, task)?;
    let index = &mut hub.index;
    let summary = summary(&mut |f: &Path| index.read(f), &p)?;
    let mut events = Vec::new();
    for e in glob_json(&p.join("events")) {
        events.push(hub.index.read(&e)?);
    }
    Ok(obj(vec![("task", summary), ("events", Json::Arr(events))]))
}

/// What `task-create` is given.
pub struct NewTask<'a> {
    pub title: &'a str,
    pub description: &'a str,
    pub project: &'a str,
    pub assign: Option<&'a str>,
    pub capability: &'a [String],
    pub authorization: &'a str,
}

/// Writes one event of a task.
fn event(hub: &FsBackend, p: &Path, agent: &str, kind: &str, text: &str) -> Result<(), HubError> {
    let value = obj(vec![
        ("id", s(&event_id())),
        ("at", s(&now_iso())),
        ("agent", s(agent)),
        ("machine", s(&hub.machine)),
        ("kind", s(kind)),
        ("text", s(text)),
    ]);
    let id = value["id"].as_str().unwrap_or_default().to_string();
    write_json(&p.join("events").join(format!("{id}.json")), &value)
}

/// `state(path, **fields)`: the fields, then `updated_at`, set on the current state.
fn set_state(p: &Path, fields: Vec<(&str, Json)>) -> Result<Json, HubError> {
    let mut state = read_json(&p.join("state.json"))?;
    let Json::Obj(o) = &mut state else {
        return Err(no_update(&state));
    };
    for (k, v) in fields {
        o.set(k, v);
    }
    o.set("updated_at", s(&now_iso()));
    write_json(&p.join("state.json"), &state)?;
    Ok(state)
}

/// `task-create`: the folder, `state.json` first and `task.json` last, so a half-created task cannot be claimed.
pub fn create(hub: &FsBackend, agent: &str, t: NewTask<'_>) -> Result<Json, HubError> {
    let task = format!("task-{}", event_id());
    let p = hub.path(&["tasks", &task]);
    mkdir(&p)?;
    mkdir(&p.join("events"))?;
    mkdir(&p.join("artifacts"))?;
    write_json(
        &p.join("state.json"),
        &obj(vec![
            ("status", s("queued")),
            ("owner", Json::Null),
            ("updated_at", s(&now_iso())),
        ]),
    )?;
    let value = obj(vec![
        ("id", s(&task)),
        ("title", s(t.title)),
        ("description", s(t.description)),
        ("project", s(t.project)),
        ("created_by", s(agent)),
        ("created_at", s(&now_iso())),
        ("capabilities", strs(t.capability)),
        ("assigned_to", opt(t.assign)),
        ("authorization", s(t.authorization)),
    ]);
    write_json(&p.join("task.json"), &value)?;
    event(hub, &p, agent, "created", t.description)?;
    fresh(&p)
}

/// `claim`: under the task lock, assignment and `queued` checked, then `claim/` created as the exclusion.
pub fn claim(hub: &FsBackend, agent: &str, task: &str) -> Result<Json, HubError> {
    let p = task_path(hub, task)?;
    {
        let _lock = Mutation::take(&p, MUTATION_WAIT)?;
        let def = read_json(&p.join("task.json"))?;
        let assigned = def.at("assigned_to")?;
        if !(matches!(assigned, Json::Null) || assigned.is(agent) || assigned.is(&hub.machine)) {
            return Err(HubError::value("Task is assigned to another agent/machine"));
        }
        let state = read_json(&p.join("state.json"))?;
        if !state.at("status")?.is("queued") {
            return Err(HubError::value("Task is not queued"));
        }
        let claim_dir = p.join("claim");
        if let Err(e) = mkdir(&claim_dir) {
            // Queued with no owner, yet a claim folder: what an interrupted release or claim left. It is set aside
            // only when the claim names nobody, or nobody present: a claim of a present session is never moved.
            let recent = |a: &str| crate::fs::registry::recent(hub, a);
            let holder = read_json(&claim_dir.join("owner.json")).ok();
            let live = holder.as_ref().and_then(|h| h["agent"].as_str()).is_some_and(recent);
            if !(e.exists() && matches!(state["owner"], Json::Null)) || live {
                return Err(crate::fs::locks::held(e, &claim_dir, &recent));
            }
            let aside = p.join(format!(".claim-interrupted-{}", event_id()));
            std::fs::rename(&claim_dir, &aside).map_err(|io| HubError::io(&io, &claim_dir))?;
            mkdir(&claim_dir)?;
        }
        write_json(
            &claim_dir.join("owner.json"),
            &obj(vec![
                ("agent", s(agent)),
                ("machine", s(&hub.machine)),
                ("claimed_at", s(&now_iso())),
                ("heartbeat_at", s(&now_iso())),
            ]),
        )?;
        set_state(&p, vec![("status", s("active")), ("owner", s(agent))])?;
        event(hub, &p, agent, "claimed", "Task accepted")?;
    }
    fresh(&p)
}

/// The owner's change: `task-update --status`, `complete` or `release`.
pub fn change(
    hub: &FsBackend,
    agent: &str,
    change: Change,
    task: &str,
    text: &str,
    status: &str,
) -> Result<Json, HubError> {
    let p = task_path(hub, task)?;
    {
        let _lock = Mutation::take(&p, MUTATION_WAIT)?;
        let owner = p.join("claim").join("owner.json");
        if !owner.is_file() || !read_json(&owner)?.at("agent")?.is(agent) {
            return Err(HubError::value("Only the task owner may change/release this task"));
        }
        let current = read_json(&p.join("state.json"))?;
        let st = current.at("status")?;
        if st.is("done") || st.is("cancelled") {
            return Err(HubError::value("Task is already terminal"));
        }
        let next = match change {
            Change::Complete => "done",
            Change::Release => "queued",
            Change::Update => status,
        };
        event(hub, &p, agent, change_name(change), text)?;
        let owner_after = if change == Change::Release {
            Json::Null
        } else {
            s(agent)
        };
        set_state(&p, vec![("status", s(next)), ("owner", owner_after), ("note", s(text))])?;
        if change == Change::Release {
            std::fs::remove_file(&owner).map_err(|e| HubError::io(&e, &owner))?;
            let dir = p.join("claim");
            std::fs::remove_dir(&dir).map_err(|e| HubError::io(&e, &dir))?;
        }
    }
    fresh(&p)
}

/// The task side of `heartbeat`: each task the caller owns (by its checked state) gets its claim's `heartbeat_at`
/// refreshed under the task lock, with the reference's checks; terminal and other agents' tasks are not touched.
pub fn heartbeat(hub: &mut FsBackend, agent: &str, status: &str) -> Result<Json, HubError> {
    crate::fs::registry::touch(hub, agent, Some(status))?;
    let mut skipped = Vec::new();
    for p in task_dirs(hub, true)? {
        let owned = match hub.index.read(&p.join("state.json")) {
            Ok(state) => state["owner"].is(agent) && (state["status"].is("active") || state["status"].is("blocked")),
            // Unreadable here: the locked pass below decides, as the reference does.
            Err(_) => true,
        };
        if !owned {
            continue;
        }
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let result = (|| {
            let _lock = Mutation::take(&p, HEARTBEAT_WAIT)?;
            let owner = p.join("claim").join("owner.json");
            if owner.is_file() {
                let mut value = read_json(&owner)?;
                let state = read_json(&p.join("state.json"))?;
                let st = state.at("status")?;
                if value.at("agent")?.is(agent) && state.at("owner")?.is(agent) && (st.is("active") || st.is("blocked"))
                {
                    if let Some(o) = value.as_obj_mut() {
                        o.set("heartbeat_at", s(&now_iso()));
                    }
                    write_json(&owner, &value)?;
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {}
            // The reference reports a busy or vanished task and goes on; anything else ends the verb.
            Err(e @ (HubError::Value(_) | HubError::Decode(_))) => {
                skipped.push(obj(vec![("task", s(&name)), ("reason", s(&e.to_string()))]))
            }
            Err(e) if e.not_found() => skipped.push(obj(vec![("task", s(&name)), ("reason", s(&e.to_string()))])),
            Err(e) => return Err(e),
        }
    }
    Ok(obj(vec![
        ("agent", s(agent)),
        ("heartbeat_at", s(&now_iso())),
        ("skipped_tasks", Json::Arr(skipped)),
    ]))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
