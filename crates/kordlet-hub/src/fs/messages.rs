//! Messages: `send`, `inbox` and `ack` (R:agent-hub sections 3 to 5).
//!
//! A message is an immutable `messages/<id>.json`, written under the `messages/` lock together with the
//! publication hint `messages/_published.index` (version 1, the last 2,048 ids), which covers a directory listing
//! that lags on SMB. `inbox` merges the listing with the hint, reports unreadable messages on stderr and leaves
//! them as they are, and returns the unacknowledged messages for the caller or `all` that it did not send, newest
//! `--limit` last (Python's `[-limit:]`, so `0` returns all of them). Acknowledgements are per agent:
//! `acks/<agent>/<message>.json`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::backend::FsBackend;
use crate::fs::layout::{
    HubError, Json, event_id, glob_json, identifier, identifier_json, int, now_iso, obj, opt, read_json, s, stem,
    write_json,
};
use crate::fs::locks::{MUTATION_WAIT, Mutation};

/// The ids the publication hint keeps.
pub const HINT_IDS: usize = 2048;

/// Python's `value == 1` (which `1.0` and `true` also satisfy).
fn is_one(v: &Json) -> bool {
    match v {
        Json::Int(n) => n == "1",
        Json::Float(f) => *f == 1.0,
        Json::Bool(b) => *b,
        _ => false,
    }
}

/// Walks a publication hint's ids: `Err` with the reference's text when its shape is wrong, and the first invalid
/// id ends the walk with its error (the ids before it were seen, as in the reference).
fn walk_hint(hint: &Json, seen: &mut dyn FnMut(&str)) -> Result<(), HubError> {
    let (true, true, Json::Arr(ids)) = (matches!(hint, Json::Obj(_)), is_one(&hint["version"]), &hint["ids"]) else {
        return Err(HubError::value("Invalid publication index"));
    };
    for id in ids {
        seen(identifier_json(id)?);
    }
    Ok(())
}

/// `send`.
pub fn send(
    hub: &FsBackend,
    agent: &str,
    to: &str,
    topic: &str,
    task: Option<&str>,
    text: &str,
) -> Result<Json, HubError> {
    if to != "all" {
        crate::fs::registry::registered(hub, to)?;
    }
    let value = obj(vec![
        ("id", s(&event_id())),
        ("at", s(&now_iso())),
        ("sender", s(agent)),
        ("machine", s(&hub.machine)),
        ("recipient", s(to)),
        ("topic", s(topic)),
        ("task", opt(task)),
        ("text", s(text)),
    ]);
    let id = value["id"].as_str().unwrap_or_default().to_string();
    let folder = hub.path(&["messages"]);
    let _lock = Mutation::take(&folder, MUTATION_WAIT)?;
    let index = folder.join("_published.index");
    let mut ids = match read_json(&index) {
        Ok(hint) => {
            let mut ids = Vec::new();
            walk_hint(&hint, &mut |id| ids.push(id.to_string()))?;
            ids
        }
        Err(e) if e.not_found() => glob_json(&folder).iter().map(|p| stem(p)).collect(),
        Err(e) => return Err(e),
    };
    write_json(&folder.join(format!("{id}.json")), &value)?;
    ids.push(id);
    let keep = ids.split_off(ids.len().saturating_sub(HINT_IDS));
    write_json(
        &index,
        &obj(vec![
            ("version", int(1)),
            ("ids", Json::Arr(keep.iter().map(|i| s(i)).collect())),
            ("updated_at", s(&now_iso())),
        ]),
    )?;
    Ok(value)
}

/// Every readable message: the listing merged with the publication hint, invalid ones reported.
fn message_records(hub: &mut FsBackend) -> Vec<Json> {
    let folder = hub.path(&["messages"]);
    let mut paths: BTreeMap<String, PathBuf> = glob_json(&folder).into_iter().map(|p| (stem(&p), p)).collect();
    let problem = match read_json(&folder.join("_published.index")) {
        Ok(hint) => walk_hint(&hint, &mut |id| {
            paths
                .entry(id.to_string())
                .or_insert_with(|| folder.join(format!("{id}.json")));
        })
        .err(),
        Err(e) if e.not_found() => None,
        Err(e) => Some(e),
    };
    if let Some(e) = problem {
        hub.warn(obj(vec![
            ("warning", s("Publication hint unavailable; using message files")),
            ("error", s(&e.to_string())),
        ]));
    }
    let mut records = Vec::new();
    let mut invalid = Vec::new();
    for (message, path) in paths {
        let checked = (|| {
            let record = hub.index.read(&path)?;
            if !matches!(record, Json::Obj(_)) || !record["id"].is(&message) {
                return Err(HubError::value("Message ID does not match its filename"));
            }
            for field in ["recipient", "sender", "topic", "text"] {
                if !matches!(record[field], Json::Str(_)) {
                    return Err(HubError::value(format!("Invalid message field: {field}")));
                }
            }
            Ok(record)
        })();
        match checked {
            Ok(r) => records.push(r),
            Err(e) => invalid.push(obj(vec![
                (
                    "file",
                    s(&path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()),
                ),
                ("error", s(&e.to_string())),
            ])),
        }
    }
    if !invalid.is_empty() {
        hub.warn(obj(vec![
            ("warning", s("Unreadable messages excluded; original files preserved")),
            ("messages", Json::Arr(invalid)),
        ]));
    }
    records
}

/// Python's `items[-limit:]`.
fn tail(items: Vec<Json>, limit: i64) -> Vec<Json> {
    let n = items.len();
    let start = match limit {
        0 => 0,
        l if l > 0 => n.saturating_sub(usize::try_from(l).unwrap_or(usize::MAX)),
        l => usize::try_from(l.unsigned_abs()).unwrap_or(usize::MAX).min(n),
    };
    items.into_iter().skip(start).collect()
}

/// `inbox`.
pub fn inbox(hub: &mut FsBackend, agent: &str, all: bool, limit: i64) -> Result<Json, HubError> {
    let ack = hub.path(&["acks", agent]);
    let rows: Vec<Json> = message_records(hub)
        .into_iter()
        .filter(|r| {
            (r["recipient"].is(agent) || r["recipient"].is("all"))
                && !r["sender"].is(agent)
                && (all
                    || !ack
                        .join(format!("{}.json", r["id"].as_str().unwrap_or_default()))
                        .exists())
        })
        .collect();
    Ok(Json::Arr(tail(rows, limit)))
}

/// `ack`.
pub fn ack(hub: &FsBackend, agent: &str, message: &str) -> Result<Json, HubError> {
    let msg = read_json(&hub.path(&["messages", &format!("{}.json", identifier(message)?)]))?;
    let to = msg.at("recipient")?;
    if !(to.is(agent) || to.is("all")) {
        return Err(HubError::value("Message is not addressed to this agent"));
    }
    write_json(
        &hub.path(&["acks", agent, &format!("{message}.json")]),
        &obj(vec![("agent", s(agent)), ("at", s(&now_iso()))]),
    )?;
    Ok(obj(vec![("acknowledged", s(message))]))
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
    use super::*;

    #[test]
    fn the_limit_slices_as_python_does() {
        let items = || (0..5).map(int).collect::<Vec<_>>();
        assert_eq!(tail(items(), 2), vec![int(3), int(4)]);
        assert_eq!(tail(items(), 0).len(), 5, "[-0:] is everything");
        assert_eq!(tail(items(), -2), vec![int(2), int(3), int(4)], "[2:]");
        assert_eq!(tail(items(), 50).len(), 5);
        assert!(tail(items(), -9).is_empty());
    }
}
