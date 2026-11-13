//! Registrations: `register`, the registration refresh every agent-scoped verb makes, and `agents`
//! (R:agent-hub sections 3 and 4).
//!
//! `register` reserves `registry/<id>.registration/` with `mkdir` before it writes `registry/<id>.json`, so a
//! duplicate id is refused across machines. `agents` lists every readable registration with
//! `heartbeat_age_seconds` and `recent` (under 600 s and not offline); unreadable ones are reported on stderr and
//! left as they are.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::backend::FsBackend;
use crate::fs::layout::{
    HubError, Json, age_seconds, glob_json, hex, identifier, identifier_json, int, mkdir, now_iso, now_us, obj,
    py_round, read_json, s, stem, strs, write_json,
};

/// `recent` means a heartbeat younger than this and a status other than `offline`.
pub const RECENT_S: f64 = 600.0;

/// `socket.gethostname()`.
pub fn hostname() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        // An absolute path: never a `hostname` found through the caller's `PATH`.
        ["/bin/hostname", "/usr/bin/hostname"]
            .iter()
            .filter(|p| std::path::Path::new(p).is_file())
            .find_map(|p| {
                std::process::Command::new(p)
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
            })
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|n| !n.is_empty())
            .or_else(|| std::env::var("HOSTNAME").ok())
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .unwrap_or_else(|| "localhost".into())
    })
    .clone()
}

/// `registered(agent)`: the agent's registration exists and names it.
pub fn registered(hub: &FsBackend, agent: &str) -> Result<(String, PathBuf), HubError> {
    identifier(agent)?;
    let p = hub.path(&["registry", &format!("{agent}.json")]);
    let info = match read_json(&p) {
        Ok(v) => v,
        Err(e) if e.not_found() => return Err(HubError::value(format!("Register this agent/session first: {agent}"))),
        Err(e) => return Err(e),
    };
    let ok = match &info {
        Json::Obj(o) => o.get("id").is_some_and(|id| id.is(agent)),
        _ => false,
    };
    if !ok {
        return Err(HubError::value(format!("Invalid registration: {agent}")));
    }
    Ok((agent.to_string(), p))
}

/// `touch(agent, status)`: refreshes `heartbeat_at` (and sets `status`) of a registration of this machine.
pub fn touch(hub: &FsBackend, agent: &str, status: Option<&str>) -> Result<Json, HubError> {
    let (_, p) = registered(hub, agent)?;
    let mut info = read_json(&p)?;
    if !info.at("machine")?.is(&hub.machine) {
        return Err(HubError::value(
            "Agent ID belongs to another machine; use a distinct session ID",
        ));
    }
    let o = info
        .as_obj_mut()
        .ok_or_else(|| HubError::Type("'list' object does not support item assignment".into()))?;
    o.set("heartbeat_at", s(&now_iso()));
    if let Some(st) = status.filter(|st| !st.is_empty()) {
        o.set("status", s(st));
    }
    write_json(&p, &info)?;
    Ok(info)
}

/// `register`.
pub fn register(
    hub: &FsBackend,
    agent: Option<&str>,
    tool: &str,
    project: &str,
    thread: &str,
    capability: &[String],
) -> Result<Json, HubError> {
    let generated;
    let agent = match agent.filter(|a| !a.is_empty()) {
        Some(a) => a,
        None => {
            generated = format!("{}-{}", hub.machine, hex(6));
            &generated
        }
    };
    identifier(agent)?;
    let p = hub.path(&["registry", &format!("{agent}.json")]);
    if p.exists() {
        return Err(HubError::value(
            "Agent ID already registered; use heartbeat/resume or create a new ID",
        ));
    }
    // The reservation makes a duplicate registration explicit, across machines too.
    mkdir(&hub.path(&["registry", &format!("{agent}.registration")]))?;
    let machines = read_json(&hub.path(&["machines.json"]))?;
    let Json::Obj(machines) = machines else {
        return Err(HubError::Type(format!(
            "'{}' object has no attribute 'get'",
            machines.py_type()
        )));
    };
    let host = match machines.get(&hub.machine) {
        None => s(&hostname()),
        Some(Json::Obj(entry)) => entry.get("hostname").cloned().unwrap_or_else(|| s(&hostname())),
        Some(other) => {
            return Err(HubError::Type(format!(
                "'{}' object has no attribute 'get'",
                other.py_type()
            )));
        }
    };
    let value = obj(vec![
        ("id", s(agent)),
        ("machine", s(&hub.machine)),
        ("host", host),
        ("channel_writer_host", s(&hostname())),
        ("tool", s(tool)),
        ("project", s(project)),
        ("thread", s(thread)),
        ("capabilities", strs(capability)),
        ("started_at", s(&now_iso())),
        ("heartbeat_at", s(&now_iso())),
        ("status", s("active")),
    ]);
    write_json(&p, &value)?;
    Ok(value)
}

/// `agents`.
pub fn agents(hub: &mut FsBackend) -> Result<Json, HubError> {
    let now = now_us();
    let mut result = Vec::new();
    let mut invalid = Vec::new();
    for p in glob_json(&hub.path(&["registry"])) {
        let checked = (|| {
            let item = hub.index.read(&p)?;
            if !matches!(item, Json::Obj(_)) || !item.at("id")?.is(&stem(&p)) {
                return Err(HubError::value("Registration ID does not match its filename"));
            }
            identifier_json(item.at("machine")?)?;
            let age = age_seconds(item.at("heartbeat_at")?, now)?;
            let status = item.at("status")?.clone();
            Ok((item, age, status))
        })();
        match checked {
            Ok((mut item, age, status)) => {
                if let Some(o) = item.as_obj_mut() {
                    o.set("heartbeat_age_seconds", int(py_round(age)));
                    o.set("recent", Json::Bool(age < RECENT_S && !status.is("offline")));
                }
                result.push(item);
            }
            Err(e) => invalid.push(obj(vec![
                (
                    "file",
                    s(&p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()),
                ),
                ("error", s(&e.to_string())),
            ])),
        }
    }
    if !invalid.is_empty() {
        hub.warn(obj(vec![
            ("warning", s("Invalid registrations excluded; original files preserved")),
            ("registrations", Json::Arr(invalid)),
        ]));
    }
    Ok(Json::Arr(result))
}

/// Whether an agent's registration is recent (for lock reports; a missing or unreadable one is not).
pub fn recent(hub: &FsBackend, agent: &str) -> bool {
    if identifier(agent).is_err() {
        return false;
    }
    let Ok(info) = read_json(&hub.path(&["registry", &format!("{agent}.json")])) else {
        return false;
    };
    age_seconds(&info["heartbeat_at"], now_us()).is_ok_and(|age| age < RECENT_S) && !info["status"].is("offline")
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
