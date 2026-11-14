//! What mission control sees of a hub-v1 tree (`BUILD_PLAN` P9-02, stage H0): participants derived from the
//! registrations, tasks, locks with holder and age, recent messages, and the owner's report of stale locks,
//! leftover lock folders and old registrations. Read from the share, never written to it.

use serde::{Deserialize, Serialize};

/// A session as the hub knows it, derived from its registration (the registration is never edited).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Participant {
    pub id: String,
    pub machine: String,
    /// `codex`, `claude`, `gemini`, `kordlet` or `other`, from the free-text tool name.
    pub tool: String,
    /// The tool name as registered.
    pub tool_raw: String,
    pub project: String,
    pub thread: String,
    /// The registration's own `status` literal.
    pub status: String,
    pub heartbeat_at: Option<String>,
    pub heartbeat_age_s: Option<i64>,
    /// The 600 s rule: a heartbeat under ten minutes old and a status other than `offline`.
    pub present: bool,
    /// The account behind the session, when the registration names one.
    pub account: Option<String>,
}

/// A hub task, as a read-only card would show it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubTask {
    pub id: String,
    pub title: String,
    pub project: String,
    pub status: String,
    pub owner: Option<String>,
    pub created_by: Option<String>,
    pub assigned_to: Option<String>,
    /// The `Stage: plan|implement|test|review` first line of the note.
    pub stage: Option<String>,
    /// Created or owned by Kordlet: excluded from intake so it never loops back.
    pub kordlet_origin: bool,
    pub updated_at: Option<String>,
}

/// A lock in the tree: a resource lock, a live task claim, or a `.mutation` folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubLock {
    /// `resource`, `claim` or `mutation`.
    pub kind: String,
    /// The resource name, or the task id.
    pub name: String,
    pub holder: Option<String>,
    pub since: Option<String>,
    pub age_s: Option<i64>,
    /// Old and held by a session that is not present (a leftover folder: old): shown to the owner, never released
    /// by Kordlet.
    pub stale: bool,
}

/// A message's metadata; `text` only for the owner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubMessage {
    pub id: String,
    pub at: Option<String>,
    pub sender: String,
    pub recipient: String,
    pub topic: String,
    pub task: Option<String>,
    pub text: Option<String>,
}

/// A registration that has not been heard from for long.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OldRegistration {
    pub id: String,
    pub status: String,
    pub age_s: i64,
}

/// The owner's one report item: everything stale, with ages. Nothing in it is released or removed by Kordlet.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct StaleReport {
    pub stale_locks: Vec<HubLock>,
    pub leftover_mutations: Vec<HubLock>,
    pub old_registrations: Vec<OldRegistration>,
}

/// One read-only pass over the tree.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HubSnapshot {
    pub scanned_at_us: i64,
    pub agents: Vec<Participant>,
    pub tasks: Vec<HubTask>,
    pub locks: Vec<HubLock>,
    /// The most recent messages (bounded).
    pub messages: Vec<HubMessage>,
    pub report: StaleReport,
    /// Records that could not be read (left as they are).
    pub unreadable: u32,
}

/// The indexer's state as the API serves it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HubStatus {
    pub snapshot: Option<HubSnapshot>,
    pub available: bool,
    pub failures: u32,
    pub next_attempt_us: Option<i64>,
    pub last_error: Option<String>,
}

/// The shared state of the hub service, read by the API.
#[derive(Debug, Default)]
pub struct HubView(pub std::sync::RwLock<HubStatus>);

impl HubView {
    /// The current status (a clone).
    pub fn status(&self) -> HubStatus {
        self.0.read().map(|s| s.clone()).unwrap_or_default()
    }
}

// The hub-v1 records the controller holds once it is the authority (stage H4), as the mirror writes them and
// reverse sync reads them. Field order is the order hub-v1 writes each file.

/// `registry/<id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubRegistration {
    pub id: String,
    pub machine: String,
    pub host: String,
    pub channel_writer_host: String,
    pub tool: String,
    pub project: String,
    pub thread: String,
    pub capabilities: Vec<String>,
    pub started_at: String,
    pub heartbeat_at: String,
    pub status: String,
}

/// `tasks/<id>/claim/owner.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubClaim {
    pub agent: String,
    pub machine: String,
    pub claimed_at: String,
    pub heartbeat_at: String,
}

/// `tasks/<id>/events/<id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubTaskEvent {
    pub id: String,
    pub at: String,
    pub agent: String,
    pub machine: String,
    pub kind: String,
    pub text: String,
}

/// A hub task: `task.json`, `state.json`, its claim and its events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubTaskRecord {
    pub id: String,
    pub title: String,
    pub description: String,
    pub project: String,
    pub created_by: String,
    pub created_at: String,
    pub capabilities: Vec<String>,
    pub assigned_to: Option<String>,
    pub authorization: String,
    pub status: String,
    pub owner: Option<String>,
    pub updated_at: String,
    /// Absent until an owner's change writes one.
    pub note: Option<String>,
    pub claim: Option<HubClaim>,
    pub events: Vec<HubTaskEvent>,
}

/// `messages/<id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubMessageRecord {
    pub id: String,
    pub at: String,
    pub sender: String,
    pub machine: String,
    pub recipient: String,
    pub topic: String,
    pub task: Option<String>,
    pub text: String,
}

/// `acks/<agent>/<message>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubAckRecord {
    pub agent: String,
    pub message: String,
    pub at: String,
}

/// `resources/<sha256(resource)>/owner.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubResourceLock {
    pub resource: String,
    pub agent: String,
    pub machine: String,
    pub at: String,
    pub task: Option<String>,
}

/// Everything the controller holds of a hub, as hub-v1 records.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HubState {
    pub registrations: Vec<HubRegistration>,
    pub tasks: Vec<HubTaskRecord>,
    pub messages: Vec<HubMessageRecord>,
    pub acks: Vec<HubAckRecord>,
    pub locks: Vec<HubResourceLock>,
}

/// One change to the records the controller holds once it is the authority (stage H4): a record put whole, or a
/// lock released. A put replaces the record with the same id (for an ack, the same agent and message; for a lock,
/// the same resource name).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum HubRecordChange {
    Registration(HubRegistration),
    Task(HubTaskRecord),
    Message(HubMessageRecord),
    Ack(HubAckRecord),
    Lock(HubResourceLock),
    Unlock { resource: String },
}

impl HubRecordChange {
    /// The record's kind: `registration`, `task`, `message`, `ack` or `lock` (an unlock is a lock's).
    pub fn kind(&self) -> &'static str {
        match self {
            HubRecordChange::Registration(_) => "registration",
            HubRecordChange::Task(_) => "task",
            HubRecordChange::Message(_) => "message",
            HubRecordChange::Ack(_) => "ack",
            HubRecordChange::Lock(_) | HubRecordChange::Unlock { .. } => "lock",
        }
    }

    /// The record's key within its kind: the id; `<agent>/<message>` for an ack; the hub-v1 folder name
    /// (`sha256(name)`) for a lock.
    pub fn key(&self) -> String {
        match self {
            HubRecordChange::Registration(r) => r.id.clone(),
            HubRecordChange::Task(t) => t.id.clone(),
            HubRecordChange::Message(m) => m.id.clone(),
            HubRecordChange::Ack(a) => format!("{}/{}", a.agent, a.message),
            HubRecordChange::Lock(l) => lock_key(&l.resource),
            HubRecordChange::Unlock { resource } => lock_key(resource),
        }
    }
}

/// A lock's key: the folder hub-v1 takes for it, `sha256` of the resource name in hex.
pub fn lock_key(resource: &str) -> String {
    crate::hash::sha256_hex(resource.as_bytes())
}

fn put<T>(items: &mut Vec<T>, item: T, same: impl Fn(&T, &T) -> bool) {
    match items.iter_mut().find(|x| same(x, &item)) {
        Some(slot) => *slot = item,
        None => items.push(item),
    }
}

impl HubState {
    /// Folds one change in.
    pub fn apply(&mut self, change: &HubRecordChange) {
        match change.clone() {
            HubRecordChange::Registration(r) => put(&mut self.registrations, r, |a, b| a.id == b.id),
            HubRecordChange::Task(t) => put(&mut self.tasks, t, |a, b| a.id == b.id),
            HubRecordChange::Message(m) => put(&mut self.messages, m, |a, b| a.id == b.id),
            HubRecordChange::Ack(a) => put(&mut self.acks, a, |x, y| x.agent == y.agent && x.message == y.message),
            HubRecordChange::Lock(l) => put(&mut self.locks, l, |a, b| a.resource == b.resource),
            HubRecordChange::Unlock { resource } => self.locks.retain(|l| l.resource != resource),
        }
    }

    /// Puts every list in id order (hub-v1 lists its folders sorted).
    pub fn sort(&mut self) {
        self.registrations.sort_by(|a, b| a.id.cmp(&b.id));
        self.tasks.sort_by(|a, b| a.id.cmp(&b.id));
        self.messages.sort_by(|a, b| a.id.cmp(&b.id));
        self.acks
            .sort_by(|a, b| (&a.agent, &a.message).cmp(&(&b.agent, &b.message)));
        self.locks.sort_by_key(|l| lock_key(&l.resource));
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;

    #[test]
    fn a_change_replaces_its_record_and_an_unlock_removes_the_lock() {
        let lock = |agent: &str| HubResourceLock {
            resource: "demo:main".into(),
            agent: agent.into(),
            machine: "m1".into(),
            at: "2026-11-14T10:00:00+00:00".into(),
            task: None,
        };
        let mut state = HubState::default();
        state.apply(&HubRecordChange::Lock(lock("a")));
        state.apply(&HubRecordChange::Lock(lock("b")));
        assert_eq!(state.locks.len(), 1);
        assert_eq!(state.locks[0].agent, "b");
        let change = HubRecordChange::Unlock {
            resource: "demo:main".into(),
        };
        assert_eq!((change.kind(), change.key()), ("lock", lock_key("demo:main")));
        let text = serde_json::to_value(&change).unwrap();
        assert_eq!(text["record"], "unlock");
        assert_eq!(serde_json::from_value::<HubRecordChange>(text).unwrap(), change);
        state.apply(&change);
        assert!(state.locks.is_empty());
    }
}
