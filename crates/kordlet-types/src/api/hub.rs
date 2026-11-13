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
