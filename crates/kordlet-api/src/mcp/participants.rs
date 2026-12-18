//! Participants (`ARCHITECTURE.md` 9.5, BUILD_PLAN P10-07): a Claude Code or Codex app session the owner pointed at
//! Kordlet, acting under a token scoped to some projects and bound to the machine it runs on.
//!
//! **Who registers.** A registrar, never a participant: the owner (any configured project, the machine named), an
//! enrolled or configured worker (the projects that worker may serve, the machine is the worker itself), or a brain
//! token with the `participants:register` scope (its own projects, the machine named). A participant can never widen
//! what its registrar has.
//!
//! **The token.** `kpt.<id>.<secret>`: only its SHA-256 is kept, in the journal's volatile store, so the record is
//! found by id and the secret compared in constant time. It expires (12 hours unless asked otherwise, at most 7 days),
//! and it dies with its worker when that node is revoked. The token is shown once, to the registrar; it is accepted
//! only by the MCP endpoint, never by `/api/v1` or the rest of `/api/v2`, so a participant can do exactly what the
//! `kordlet` profile's tools let it do and nothing else: it cannot approve, publish, delete or change nodes.
//!
//! **What it is bound to.** A worker's participant runs on that worker; an owner's names its machine; a brain is no
//! machine, so its participants get the brain's own pseudo-machine (`brain-<name>`) and never another machine's
//! memory. Every use checks the registrar again: a removed or narrowed brain, a revoked or removed worker, or a
//! project the registrar no longer has ends or narrows its participants at once.
//!
//! **A card's agent** (AGENT-KORDLET-01). A worker registers a participant for the session of a step it runs
//! (`job_id`): only a card's running plan, implementation or review whose project gives its agents Kordlet access. It
//! is bound to that step, its card and its project, gets only the card agent's tools (`super::card_agent`), and lives
//! only while the step runs on that worker with the project's access still on: every use checks both again.
//!
//! **Bounds.** At most 4096 live participants; an index record lists them with their registrars, and each
//! registration deletes the records of those that expired. No one registrar can take the pool: a worker or brain holds
//! at most 128 live participants, and all of them together at most 3072, so the owner always has room for its 1024.

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::post;
use http::{HeaderMap, StatusCode};
use kordlet_domain::View;
use kordlet_types::EntityKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::identity::{Identity, Role, token_hash, token_urlsafe};
use crate::auth::webauthn::ct_eq;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::AppState;

/// The volatile kind of participant records.
pub const KIND: EntityKind = EntityKind::new("participant");
const RECORD: &str = "record";
/// Every participant token starts with this.
pub const PREFIX: &str = "kpt.";
/// How long a participant lives unless asked otherwise.
pub const DEFAULT_TTL_S: i64 = 12 * 3600;
/// The longest a participant lives.
pub const MAX_TTL_S: i64 = 7 * 86_400;
/// The scope a brain token needs to register participants.
pub const BRAIN_SCOPE: &str = "participants:register";
/// The most projects one participant holds.
pub const MAX_PROJECTS: usize = 20;
/// The most live participants; a registration beyond it is refused until some expire.
pub const MAX_LIVE: usize = 4096;
/// The most live participants of one worker or brain registrar.
pub const MAX_PER_REGISTRAR: usize = 128;
/// The most live participants of the owner; the pool keeps this much room for it.
pub const MAX_OWNER: usize = 1024;
/// The volatile key, beside a participant's record, of the runs it asked to deploy (`tools_v2`).
const DEPLOYS: &str = "deploys";
/// The volatile id of the index of live participants (never a participant id, which is 16 hex digits).
const INDEX: &str = "index";
const INDEX_KEY: &str = "ids";

/// A registered participant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Participant {
    pub id: String,
    pub label: String,
    pub machine: String,
    pub projects: Vec<String>,
    /// The registrar: `owner`, `worker:<id>` or `brain:<name>`.
    pub registered_by: String,
    /// The card the session works on, when it said.
    pub card_id: Option<String>,
    pub created_us: i64,
    pub expires_us: i64,
    /// AGENT-KORDLET-01: the card agent session it is, when a worker registered it for a running step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Box<AgentBinding>>,
    token_sha256: String,
}

/// AGENT-KORDLET-01: what a card agent's participant is bound to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentBinding {
    /// The running step whose session it serves.
    pub job_id: String,
    pub card_id: String,
    pub project: String,
    /// `read` or `read_message`: the step's, narrowed by the project's current access on every use.
    pub access: String,
}

impl Participant {
    /// The actor name of its journal writes.
    pub fn actor(&self) -> String {
        format!("participant:{}", self.id)
    }

    /// Whether it may touch `project`.
    pub fn may(&self, project: &str) -> bool {
        self.projects.iter().any(|p| p == project)
    }

    /// The view a registrar or the owner is shown (never the token's hash).
    pub fn view(&self) -> Value {
        let mut view = json!({"id": self.id, "label": self.label, "machine": self.machine, "projects": self.projects,
            "registered_by": self.registered_by, "card_id": self.card_id,
            "created_us": self.created_us, "expires_us": self.expires_us});
        if let Some(agent) = &self.agent {
            view["agent"] = json!({"job_id": agent.job_id, "card_id": agent.card_id, "project": agent.project,
                "access": agent.access});
        }
        view
    }
}

/// What a registrar asks for.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    /// What the session calls itself, 1 to 80 printable characters.
    pub label: String,
    /// The machine it runs on; a worker registrar's own id is used whatever is given.
    #[serde(default)]
    pub machine: Option<String>,
    /// The projects, a subset of the registrar's; all of them when absent.
    #[serde(default)]
    pub projects: Option<Vec<String>>,
    #[serde(default)]
    pub card_id: Option<String>,
    #[serde(default)]
    pub ttl_s: Option<i64>,
    /// AGENT-KORDLET-01: the running step whose card agent session this is (a worker registrar only).
    #[serde(default)]
    pub job_id: Option<String>,
}

/// One entry of the index: a participant's id, when it expires and its registrar.
type Entry = (String, i64, String);

/// The index of live participants. An entry written before the index named registrars takes its record's.
fn read_index(tx: &kordlet_journal::Tx<'_>) -> Result<Vec<Entry>, kordlet_journal::TxError> {
    let raw: Vec<Value> = tx
        .volatile(KIND, INDEX, INDEX_KEY)?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut entries = Vec::with_capacity(raw.len());
    for e in raw {
        let (Some(id), Some(until)) = (e.get(0).and_then(Value::as_str), e.get(1).and_then(Value::as_i64)) else {
            continue;
        };
        let by = match e.get(2).and_then(Value::as_str) {
            Some(by) => by.to_string(),
            None => tx
                .volatile(KIND, id, RECORD)?
                .and_then(|r| r.get("registered_by").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default(),
        };
        entries.push((id.to_string(), until, by));
    }
    Ok(entries)
}

/// Deletes everything kept for participant `id`.
fn forget(tx: &mut kordlet_journal::Tx<'_>, id: &str) -> Result<(), kordlet_journal::TxError> {
    tx.volatile_put(KIND, id, RECORD, None)?;
    tx.volatile_put(KIND, id, DEPLOYS, None)
}

/// Why a registration finds no room, if it does not.
fn no_room(live: &[Entry], by: &str) -> Option<String> {
    let mine = live.iter().filter(|(_, _, b)| b == by).count();
    if by == "owner" {
        return (mine >= MAX_OWNER || live.len() >= MAX_LIVE)
            .then(|| format!("The owner already has {MAX_OWNER} live participants; retry when some expire"));
    }
    if mine >= MAX_PER_REGISTRAR {
        return Some(format!(
            "This registrar already has {MAX_PER_REGISTRAR} live participants; retry when some expire"
        ));
    }
    let registrars = live.iter().filter(|(_, _, b)| b != "owner").count();
    (registrars >= MAX_LIVE - MAX_OWNER).then(|| "Too many live participants; retry when some expire".to_string())
}

fn bad(text: &str) -> V2Error {
    V2Error::coded(ApiError::BadRequest(text.into()), "invalid_registration")
}

/// The registrar's name, the projects it may hand out and the machine it fixes, if any.
fn grantable(state: &AppState, registrar: &Identity) -> Result<(String, Vec<String>, Option<String>), V2Error> {
    let live = state.controller.live();
    let config = state.controller.config();
    let configured: Vec<String> = kordlet_domain::config::effective_projects(&*live, &config.domain)
        .into_keys()
        .collect();
    let name = registrar.name.clone().unwrap_or_default();
    match registrar.role {
        Role::Admin => Ok(("owner".into(), configured, None)),
        Role::Worker => {
            let now = state.auth.now();
            let mut projects = kordlet_domain::projects::effective_worker_projects(&*live, &config.domain, now)
                .remove(&name)
                .unwrap_or_default();
            if let Some(node) = live.node(&name) {
                projects.extend(node.projects.clone().into_option().unwrap_or_default());
            }
            projects.retain(|p| configured.contains(p));
            projects.sort();
            projects.dedup();
            Ok((format!("worker:{name}"), projects, Some(name)))
        }
        Role::Brain => {
            let (scopes, projects) = state
                .auth
                .brain(&name)
                .ok_or(ApiError::Forbidden("Unknown brain".into()))?;
            if !scopes.iter().any(|s| s == BRAIN_SCOPE) {
                return Err(ApiError::Forbidden(format!("Brain token lacks {BRAIN_SCOPE}")).into());
            }
            let projects = projects.iter().filter(|p| configured.contains(p)).cloned().collect();
            Ok((format!("brain:{name}"), projects, Some(format!("brain-{name}"))))
        }
    }
}

/// Registers a participant for `registrar`; answers it with its token, which is never shown again.
pub async fn register(
    state: &AppState,
    registrar: &Identity,
    r: Registration,
) -> Result<(Participant, String), V2Error> {
    let (by, allowed, fixed_machine) = grantable(state, registrar)?;
    // AGENT-KORDLET-01: a card agent's participant holds the step's project and card alone.
    let agent = match &r.job_id {
        None => None,
        Some(job_id) => Some(Box::new(agent_binding(state, registrar, job_id, &allowed)?)),
    };
    let r = match &agent {
        Some(binding) => {
            if r.card_id.as_ref().is_some_and(|c| *c != binding.card_id) {
                return Err(bad("card_id must be the card of the step"));
            }
            Registration {
                projects: Some(vec![binding.project.clone()]),
                card_id: Some(binding.card_id.clone()),
                ..r
            }
        }
        None => r,
    };
    let label = r.label.trim().to_string();
    if !(1..=80).contains(&label.chars().count()) || !crate::mcp::tools_v1::printable(&label) {
        return Err(bad("label must be 1–80 printable characters"));
    }
    let id_ok = |s: &str| s.len() <= 96 && kordlet_domain::projects::support::is_identifier(s);
    let machine = match (fixed_machine, r.machine) {
        (Some(own), _) => own,
        (None, Some(m)) if id_ok(&m) => m,
        _ => return Err(bad("machine must name the machine the session runs on")),
    };
    let projects = match r.projects {
        None => allowed.clone(),
        Some(asked) => {
            if let Some(p) = asked.iter().find(|p| !allowed.contains(p)) {
                return Err(ApiError::Forbidden(format!("Project {p} is outside the registrar's scope")).into());
            }
            let mut asked = asked;
            asked.sort();
            asked.dedup();
            asked
        }
    };
    if projects.is_empty() || projects.len() > MAX_PROJECTS {
        return Err(bad("a participant needs 1–20 projects within the registrar's scope"));
    }
    if let Some(card) = &r.card_id {
        let project = state
            .controller
            .live()
            .card(card)
            .map(|c| c.to_v1())
            .and_then(|c| c.get("project").and_then(Value::as_str).map(str::to_string));
        if !project.is_some_and(|p| projects.contains(&p)) {
            return Err(bad("card_id must name a card of the participant's projects"));
        }
    }
    let ttl = r.ttl_s.unwrap_or(DEFAULT_TTL_S);
    if !(60..=MAX_TTL_S).contains(&ttl) {
        return Err(bad("ttl_s must be 60 to 604800 seconds"));
    }
    let id = hex::encode(crate::auth::identity::random_bytes(8)?);
    let token = format!("{PREFIX}{id}.{}", token_urlsafe(32)?);
    let now = state.auth.now().0;
    let participant = Participant {
        id: id.clone(),
        label,
        machine,
        projects,
        registered_by: by,
        card_id: r.card_id,
        created_us: now,
        expires_us: now + ttl * 1_000_000,
        agent,
        token_sha256: token_hash(&token),
    };
    let value = serde_json::to_value(&participant).map_err(|_| ApiError::Internal)?;
    let expires = participant.expires_us;
    let by = participant.registered_by.clone();
    // AGENT-KORDLET-01: a worker registering a card agent first gives back the room of its card agents whose step
    // ended, which can no longer be used, so its sessions never run out of room before their tokens expire.
    let prune = match (&participant.agent, by.strip_prefix("worker:")) {
        (Some(_), Some(worker)) => Some((state.controller.live(), state.controller.config(), worker.to_string())),
        _ => None,
    };
    let stored = state
        .journal
        .writer()
        .submit(move |tx| {
            let (mut live, dead): (Vec<_>, Vec<_>) =
                read_index(tx)?.into_iter().partition(|(_, until, _)| *until > now);
            for (gone, _, _) in dead {
                forget(tx, &gone)?;
            }
            if let Some((view, config, worker)) = &prune {
                let mut kept = Vec::with_capacity(live.len());
                for entry in live {
                    let job = match entry.2 == by {
                        true => tx
                            .volatile(KIND, &entry.0, RECORD)?
                            .and_then(|r| r.pointer("/agent/job_id").and_then(Value::as_str).map(str::to_string)),
                        false => None,
                    };
                    let ended = job.is_some_and(|job| {
                        kordlet_domain::agent_messages::sender(&**view, &config.domain, &job, Some(worker)).is_err()
                    });
                    if ended {
                        forget(tx, &entry.0)?;
                    } else {
                        kept.push(entry);
                    }
                }
                live = kept;
            }
            let refused = no_room(&live, &by);
            if refused.is_none() {
                tx.volatile_put(KIND, &id, RECORD, Some(&value))?;
                live.push((id, expires, by));
            }
            tx.volatile_put(KIND, INDEX, INDEX_KEY, Some(&json!(live)))?;
            Ok(refused)
        })
        .await
        .map_err(ApiError::from)?;
    if let Some(text) = stored.value {
        return Err(V2Error::coded(ApiError::RateLimited(text), "too_many_participants"));
    }
    Ok((participant, token))
}

/// AGENT-KORDLET-01: the binding of a card agent's participant for step `job_id`, which `registrar` (a worker) runs
/// now: a card's plan, implementation or review queued with Kordlet access that the project still gives.
fn agent_binding(
    state: &AppState,
    registrar: &Identity,
    job_id: &str,
    allowed: &[String],
) -> Result<AgentBinding, V2Error> {
    let worker = match (&registrar.role, registrar.name.as_deref()) {
        (Role::Worker, Some(name)) => name,
        _ => {
            return Err(ApiError::Forbidden("Only the worker running a step registers its card agent".into()).into());
        }
    };
    let live = state.controller.live();
    let config = state.controller.config();
    let sender = kordlet_domain::agent_messages::sender(&*live, &config.domain, job_id, Some(worker))
        .map_err(|e| V2Error::coded(ApiError::from(e), "agent_access_refused"))?;
    if !allowed.contains(&sender.project) {
        return Err(ApiError::Forbidden(format!("Project {} is outside the registrar's scope", sender.project)).into());
    }
    Ok(AgentBinding {
        job_id: job_id.to_string(),
        card_id: sender.card_id,
        project: sender.project,
        access: sender.access.to_string(),
    })
}

/// AGENT-KORDLET-01: a card agent's binding as it holds now (its step still running on its worker, the project's
/// access still on, narrowed to it), or `None` when the session may no longer use Kordlet's tools.
fn agent_now(state: &AppState, p: &Participant, binding: &AgentBinding) -> Option<AgentBinding> {
    let worker = p.registered_by.strip_prefix("worker:")?;
    let live = state.controller.live();
    let config = state.controller.config();
    let sender = kordlet_domain::agent_messages::sender(&*live, &config.domain, &binding.job_id, Some(worker)).ok()?;
    if sender.card_id != binding.card_id || sender.project != binding.project {
        return None;
    }
    Some(AgentBinding {
        access: kordlet_domain::agent_messages::narrower(&binding.access, sender.access).to_string(),
        ..binding.clone()
    })
}

/// Deletes participant `id` (a session that ends takes its own participant with it).
pub async fn remove(state: &AppState, id: &str) -> Result<(), ApiError> {
    let id = id.to_string();
    state
        .journal
        .writer()
        .submit(move |tx| {
            forget(tx, &id)?;
            let mut index = read_index(tx)?;
            index.retain(|(other, _, _)| *other != id);
            tx.volatile_put(KIND, INDEX, INDEX_KEY, Some(&json!(index)))
        })
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

/// The ids of the participants the index lists as live.
pub async fn live_ids(state: &AppState) -> Result<std::collections::HashSet<String>, ApiError> {
    let pool = state.journal.readers();
    let now = state.auth.now().0;
    let value = tokio::task::spawn_blocking(move || pool.volatile(KIND, INDEX, INDEX_KEY))
        .await
        .map_err(|_| ApiError::Internal)??;
    let raw: Vec<Value> = value.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    Ok(raw
        .iter()
        .filter(|e| e.get(1).and_then(Value::as_i64).is_some_and(|until| until > now))
        .filter_map(|e| e.get(0).and_then(Value::as_str).map(str::to_string))
        .collect())
}

/// The runs participant `id` asked to deploy that may still hold one of its waiting deploy approvals. Kept beside its
/// record, so a restart remembers them, and deleted with it.
pub async fn deploy_runs(state: &AppState, id: &str) -> Result<Vec<String>, ApiError> {
    let pool = state.journal.readers();
    let key = id.to_string();
    let value = tokio::task::spawn_blocking(move || pool.volatile(KIND, &key, DEPLOYS))
        .await
        .map_err(|_| ApiError::Internal)??;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default())
}

/// Replaces the runs participant `id` asked to deploy; nothing is kept for a participant that is gone.
pub async fn set_deploy_runs(state: &AppState, id: &str, runs: Vec<String>) -> Result<(), ApiError> {
    let id = id.to_string();
    state
        .journal
        .writer()
        .submit(move |tx| {
            if tx.volatile(KIND, &id, RECORD)?.is_none() {
                return Ok(());
            }
            tx.volatile_put(KIND, &id, DEPLOYS, Some(&json!(runs)))
        })
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

/// The registrar of a stored participant, as an identity, for checking it again.
fn registrar_of(p: &Participant) -> Option<Identity> {
    let (role, name) = match p.registered_by.split_once(':') {
        None if p.registered_by == "owner" => return Some(Identity::admin()),
        Some(("worker", name)) => (Role::Worker, name),
        Some(("brain", name)) => (Role::Brain, name),
        _ => return None,
    };
    Some(Identity {
        role,
        name: Some(name.to_string()),
    })
}

/// The live participant `id`: unexpired, its registrar still there and still holding at least one of its projects
/// (the participant keeps only those), and its worker not revoked. An expired record is deleted.
pub async fn load(state: &AppState, id: &str) -> Result<Option<Participant>, ApiError> {
    if id.len() != 16 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let pool = state.journal.readers();
    let key = id.to_string();
    let value = tokio::task::spawn_blocking(move || pool.volatile(KIND, &key, RECORD))
        .await
        .map_err(|_| ApiError::Internal)??;
    let Some(p) = value.and_then(|v| serde_json::from_value::<Participant>(v).ok()) else {
        return Ok(None);
    };
    if p.expires_us <= state.auth.now().0 {
        remove(state, &p.id).await?;
        return Ok(None);
    }
    if let Some(worker) = p.registered_by.strip_prefix("worker:")
        && state
            .controller
            .live()
            .node(worker)
            .is_some_and(|n| n.revoked.clone().into_option() == Some(true))
    {
        return Ok(None);
    }
    let Some(registrar) = registrar_of(&p) else {
        return Ok(None);
    };
    let Ok((_, allowed, _)) = grantable(state, &registrar) else {
        return Ok(None);
    };
    let mut p = p;
    p.projects.retain(|project| allowed.contains(project));
    if p.projects.is_empty() {
        return Ok(None);
    }
    if let Some(binding) = p.agent.clone() {
        match agent_now(state, &p, &binding) {
            Some(now) if now.access != "off" => p.agent = Some(Box::new(now)),
            _ => return Ok(None),
        }
    }
    Ok(Some(p))
}

/// The participant a bearer token belongs to, if it is a live participant token.
pub async fn resolve(state: &AppState, token: &str) -> Result<Option<Participant>, ApiError> {
    let Some(rest) = token.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    let Some((id, _)) = rest.split_once('.') else {
        return Ok(None);
    };
    let Some(p) = load(state, id).await? else {
        return Ok(None);
    };
    Ok(ct_eq(token_hash(token).as_bytes(), p.token_sha256.as_bytes()).then_some(p))
}

/// `POST /api/v2/participants`: a registrar (by bearer token only, so a browser can never be made to do it) registers
/// a participant and receives its token once.
async fn post_participant(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, V2Error> {
    if !headers.contains_key(http::header::AUTHORIZATION) {
        return Err(ApiError::Forbidden("A registrar's bearer token is required".into()).into());
    }
    if headers.contains_key(http::header::ORIGIN) {
        state.auth.require_exact_origin(&headers)?;
    }
    let registrar = state.auth.identify(&headers).await?;
    let registration: Registration =
        serde_json::from_slice(&body).map_err(|_| bad("The body does not match the request schema"))?;
    let (participant, token) = register(&state, &registrar, registration).await?;
    let mut answer = json!({"participant": participant.view(), "token": token});
    // AGENT-KORDLET-01: a card agent's session starts knowing how many messages wait for its card.
    if let Some(agent) = &participant.agent {
        answer["unread"] = json!(super::card_agent::unread_count(&state, &agent.card_id).await?);
    }
    Ok(json_reply(StatusCode::CREATED, &answer))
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
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new().route("/api/v2/participants", post(post_participant))
}
