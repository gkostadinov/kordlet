//! Profile `kordlet` (`ARCHITECTURE.md` 9.5, BUILD_PLAN P10-07): the native tools a participant uses, answered in
//! the controller under the participant's own scope.
//!
//! Built: `participant_register`, `memory_search`, `memory_get`, `memory_note`, `atlas_lookup`, `cards_list`,
//! `card_get`, `card_create`, `card_steer`, `card_computer_use`, `run_get`, `campaign_brief`, `approvals_request` and
//! `approvals_wait`. `card_computer_use` (and `card_create`'s `computer_use`) only asks: the request waits for the
//! owner's approval and grants nothing until then (COMPUTER-USE-REQUEST-01).
//! `hub_view` reads what the agent-hub indexer sees (agents, tasks, locks, messages), as a non-owner reads it: no
//! message bodies, no session threads, projects or accounts.
//! `effect_request` asks for one of Kordlet's own effects: a deploy of a run's verified head to an enrolled
//! environment. It is always a pending approval, whatever the environment's own setting, and only the owner's
//! decision deploys, with the enrolled commands and exactly the head the approval was asked for.
//! Not yet: the writing hub verbs (they need hub authority, stage H4).
//!
//! `approvals_request` asks the owner a typed, payload-bound question, at no tier below the effect's floor and never
//! tier 4; `approvals_wait` answers its decision. Neither executes anything. The participant's identity is part of
//! the payload, so its hash never equals one Kordlet's own executor submits, and an answer to a session can never
//! authorize one of Kordlet's effects. Names use `_`, not
//! `.`, because model APIs accept only `[A-Za-z0-9_-]` in a tool name.
//!
//! Every schema is closed and validated with v1's validator before anything runs. Every tool checks the project of
//! what it touches against the participant's projects. There is no tool that approves, publishes, merges, deletes or
//! changes a node, and a card a participant creates may not merge or deploy without the owner. `memory_note` keeps a
//! note, never a fact: a fact needs evidence and goes through consolidation.

use serde_json::{Map, Value, json};

use super::participants::{self, Participant, Registration};
use crate::auth::identity::{Identity, Role};
use crate::errors::{ApiError, V2Error};
use crate::state::AppState;
use kordlet_domain::View;

const ID: &str = "^[A-Za-z0-9][A-Za-z0-9_.-]*$";

fn id_schema(description: &str) -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": 96, "pattern": ID, "description": description})
}

fn text_schema(min: i64, max: i64, description: &str) -> Value {
    json!({"type": "string", "minLength": min, "maxLength": max, "description": description})
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name": name, "description": description, "inputSchema": {"type": "object", "properties": properties,
        "required": required, "additionalProperties": false}})
}

/// The tool table of the profile.
pub fn tools() -> &'static Value {
    static TOOLS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    TOOLS.get_or_init(|| {
        let project = id_schema("Project id; needed when the participant holds more than one project");
        let key = text_schema(8, 128, "Idempotency key: the same key retried never acts twice");
        Value::Array(vec![
            tool(
                "participant_register",
                "Say who this session is: a label, and optionally fewer projects or the card it works on. Without it the session registers with defaults on its first tool call.",
                json!({"label": text_schema(1, 80, "What this session calls itself"),
                    "projects": {"type": "array", "minItems": 1, "maxItems": 20, "items": id_schema("Project id")},
                    "card_id": id_schema("The card this session works on"),
                    "machine": id_schema("The machine this session runs on (a worker registrar's own id wins)")}),
                &["label"],
            ),
            tool(
                "memory_search",
                "Search Kordlet's memory for facts relevant to a question, within this participant's scope.",
                json!({"question": text_schema(1, 500, "The question"), "project": project,
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20}}),
                &["question"],
            ),
            tool(
                "memory_get",
                "Read one fact by id, if it is within this participant's scope.",
                json!({"fact_id": id_schema("Fact id")}),
                &["fact_id"],
            ),
            tool(
                "memory_note",
                "Ask memory to remember something. It is kept as a note for consolidation, never as a fact.",
                json!({"subject": text_schema(1, 200, "What the note is about"),
                    "text": text_schema(1, 4000, "What to remember, with where it was seen"),
                    "project": project.clone(),
                    "scope": {"type": "string", "enum": ["project", "machine", "task"],
                        "description": "Where the note belongs (default project; task needs the session's card)"}}),
                &["subject", "text"],
            ),
            tool(
                "atlas_lookup",
                "The summary of a subtree of a project, only if it was made for the given Git tree hash.",
                json!({"project": project.clone(), "path": text_schema(1, 500, "Path of the subtree, relative to the repository root"),
                    "base_tree": {"type": "string", "pattern": "^[0-9a-fA-F]{40,64}$", "description": "The tree hash of that path at the session's base"}}),
                &["path", "base_tree"],
            ),
            tool(
                "cards_list",
                "The cards of a project, most recently changed first, paged.",
                json!({"project": project.clone(), "lane": id_schema("Only cards in this lane"),
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50},
                    "cursor": text_schema(1, 200, "The next value of the previous page")}),
                &[],
            ),
            tool(
                "card_get",
                "One card with its current run and step.",
                json!({"card_id": id_schema("Card id")}),
                &["card_id"],
            ),
            tool(
                "card_create",
                "Hand work to the swarm: create a card. It may not merge or deploy without the owner.",
                json!({"project": project.clone(),
                    "title": text_schema(1, 200, "Title; left out, the card gets one from its description and its plan names it"),
                    "description": text_schema(1, 20000, "What the card asks for"),
                    "lane": {"type": "string", "enum": ["plan", "backlog"], "description": "plan starts at once (default); backlog waits"},
                    "computer_use": {"type": "object", "additionalProperties": false, "required": ["level"],
                        "description": "What the card may use of a machine's screen; it waits for the owner's approval",
                        "properties": computer_use_properties()},
                    "idempotency_key": key.clone()}),
                &["description", "idempotency_key"],
            ),
            tool(
                "card_computer_use",
                "Ask for a card's computer use: none, browser or desktop, with the apps (desktop only) and sites its sessions may use. The owner approves it before anything changes; it never grants computer use by itself.",
                {
                    let mut properties = computer_use_properties();
                    properties["card_id"] = id_schema("Card id");
                    properties["idempotency_key"] = key.clone();
                    properties
                },
                &["card_id", "level", "idempotency_key"],
            ),
            tool(
                "card_steer",
                "Give guidance to the running step of a card.",
                json!({"card_id": id_schema("Card id"), "text": text_schema(1, 8000, "The guidance"),
                    "mode": {"type": "string", "enum": ["queue", "interrupt", "redirect"]},
                    "idempotency_key": key}),
                &["card_id", "text", "mode", "idempotency_key"],
            ),
            tool(
                "run_get",
                "One run with its steps.",
                json!({"run_id": id_schema("Run id")}),
                &["run_id"],
            ),
            tool(
                "approvals_request",
                "Ask the owner to decide on an action this session wants to take itself. The owner sees the action, its targets and your note. Nothing is executed by Kordlet; wait for the decision with approvals_wait.",
                json!({"project": id_schema("Project id; needed when the participant holds more than one project"),
                    "effect_type": {"type": "string", "minLength": 1, "maxLength": 96, "pattern": ID, "description": "The kind of action, such as deploy.run or git.push"},
                    "targets": {"type": "array", "minItems": 1, "maxItems": 10, "items": text_schema(1, 200, "What it acts on")},
                    "subject": text_schema(1, 200, "One line the owner reads first"),
                    "note": text_schema(0, 500, "Why, in your words; shown to the owner as yours"),
                    "ttl_s": {"type": "integer", "minimum": 600, "maximum": 86400}}),
                &["effect_type", "targets", "subject"],
            ),
            tool(
                "effect_request",
                "Ask the owner to deploy a run's verified work to one of its project's enrolled environments. Nothing deploys until the owner approves; the approval deploys exactly the verified commit the run has now, with the project's enrolled commands. Follow it with run_get.",
                json!({"run_id": id_schema("Run id"),
                    "environment": {"type": "string", "minLength": 1, "maxLength": 64, "pattern": ID, "description": "An enrolled environment, such as staging or production"}}),
                &["run_id", "environment"],
            ),
            tool(
                "approvals_wait",
                "Wait up to timeout_s seconds for the owner's decision on an approval this session requested.",
                json!({"approval_id": id_schema("Approval id"), "timeout_s": {"type": "integer", "minimum": 0, "maximum": 60}}),
                &["approval_id"],
            ),
            tool(
                "hub_view",
                "What the agent hub shows: which agents are present, the open tasks, the locks with their holders, or the recent messages (without their text).",
                json!({"which": {"type": "string", "enum": ["agents", "tasks", "locks", "messages"]}}),
                &["which"],
            ),
            tool(
                "campaign_brief",
                "What a session of a campaign is told at its start. Only for participants the owner registered with every project.",
                json!({"campaign_id": id_schema("Campaign id")}),
                &["campaign_id"],
            ),
        ])
    })
}

/// COMPUTER-USE-REQUEST-01: the fields of a computer-use request (`level`, `apps`, `sites`).
fn computer_use_properties() -> Value {
    use kordlet_types::link::{MAX_APP_CHARS, MAX_REQUEST_APPS, MAX_REQUEST_SITES, MAX_SITE_CHARS};
    json!({"level": {"type": "string", "enum": ["none", "browser", "desktop"]},
        "apps": {"type": "array", "maxItems": MAX_REQUEST_APPS,
            "items": text_schema(1, MAX_APP_CHARS as i64, "A macOS app name or bundle id (desktop only)")},
        "sites": {"type": "array", "maxItems": MAX_REQUEST_SITES,
            "items": text_schema(1, MAX_SITE_CHARS as i64, "An origin or host pattern, such as https://example.com or *.example.com")}})
}

/// A computer-use request from a tool's arguments, validated as the controller validates it; `None` when absent.
fn computer_use_of(value: Option<&Value>) -> Result<Option<kordlet_types::api::cards::CardComputerUse>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let request = kordlet_types::link::ComputerUseRequest::parse(value)?;
    Ok(Some(kordlet_types::api::cards::CardComputerUse {
        level: request.level.as_str().to_string(),
        apps: request.apps,
        sites: request.sites,
    }))
}

/// The input schema of a tool.
pub fn schema(name: &str) -> Option<&'static Value> {
    tools()
        .as_array()?
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|t| t.get("inputSchema"))
}

/// Who a session acts as: a participant, or a registrar whose session has not registered yet.
#[derive(Debug, Clone)]
pub enum Actor {
    Participant(Participant),
    Registrar(Identity),
}

/// What a tool call does: `Err` is a JSON-RPC `-32602` (the arguments), `Ok(Err)` a refusal the model sees.
pub type Outcome = Result<Result<Value, String>, String>;

fn s<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn refusal(e: V2Error) -> String {
    let code = e.code();
    format!("{} ({code})", e.cause.message())
}

/// The project a call is about: the one asked for, which must be the participant's, or its only one.
fn project_of(p: &Participant, args: &Map<String, Value>) -> Result<Result<String, String>, String> {
    match s(args, "project") {
        Some(project) if p.may(project) => Ok(Ok(project.to_string())),
        Some(project) => Ok(Err(format!("Project {project} is outside this participant's projects"))),
        None if p.projects.len() == 1 => Ok(Ok(p.projects[0].clone())),
        None => Err("project is required: this participant holds more than one".into()),
    }
}

fn principal(p: &Participant, project: &str) -> kordlet_memory::acl::Principal {
    kordlet_memory::acl::Principal::Session {
        project: project.to_string(),
        machine: p.machine.clone(),
        target: String::new(),
        task: p.card_id.clone().unwrap_or_default(),
        grants: Vec::new(),
    }
}

fn card_project(state: &AppState, card_id: &str) -> Option<String> {
    let card = state.controller.live().card(card_id)?.to_v1();
    card.get("project").and_then(Value::as_str).map(str::to_string)
}

/// Runs one tool for a session that acts as `actor`. A registrar's session is registered first (with defaults, unless
/// the call is `participant_register`), and `actor` then holds the participant.
pub async fn call(state: &AppState, actor: &mut Actor, name: &str, args: &Value) -> Outcome {
    let schema = schema(name).ok_or_else(|| "Unknown tool".to_string())?;
    super::tools_v1::validate(args, schema)?;
    let args = args.as_object().cloned().unwrap_or_default();
    if name == "participant_register" {
        return Ok(register(state, actor, &args).await);
    }
    if let Actor::Registrar(_) = actor {
        let label = json!({"label": "MCP session"});
        if let Err(text) = register(state, actor, label.as_object().unwrap_or(&Map::new())).await {
            return Ok(Err(text));
        }
    }
    let Actor::Participant(p) = actor else {
        return Ok(Err("This session is not registered".into()));
    };
    let p = p.clone();
    run(state, &p, name, &args).await
}

async fn register(state: &AppState, actor: &mut Actor, args: &Map<String, Value>) -> Result<Value, String> {
    let Actor::Registrar(registrar) = actor else {
        return Err("This session already acts as a registered participant".into());
    };
    let registration = Registration {
        label: s(args, "label").unwrap_or_default().to_string(),
        machine: s(args, "machine").map(str::to_string),
        projects: args
            .get("projects")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()),
        card_id: s(args, "card_id").map(str::to_string),
        ttl_s: None,
        job_id: None,
    };
    let registrar = registrar.clone();
    // The owner names no machine of its own: a session it registers runs where the owner's client runs.
    let registration = if registrar.role == Role::Admin && registration.machine.is_none() {
        Registration {
            machine: Some("owner-client".into()),
            ..registration
        }
    } else {
        registration
    };
    let (participant, _token) = participants::register(state, &registrar, registration)
        .await
        .map_err(refusal)?;
    let view = participant.view();
    *actor = Actor::Participant(participant);
    Ok(view)
}

async fn run(state: &AppState, p: &Participant, name: &str, args: &Map<String, Value>) -> Outcome {
    let now = state.auth.now().0;
    Ok(match name {
        "memory_search" => {
            let project = match project_of(p, args)? {
                Ok(project) => project,
                Err(text) => return Ok(Err(text)),
            };
            let question = s(args, "question").unwrap_or_default().to_string();
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
            let store = crate::v2::memory::store(state).map_err(refusal);
            match store {
                Err(text) => Err(text),
                Ok(store) => {
                    let who = principal(p, &project);
                    let hits = store
                        .with(move |m| {
                            kordlet_memory::retrieve::search(
                                m,
                                &who,
                                &question,
                                kordlet_memory::asof::AsOf::now(now),
                                limit,
                            )
                        })
                        .await
                        .map_err(|e| e.message())?;
                    Ok(
                        json!({"items": hits.iter().map(|h| json!({"id": h.fact.id, "scope": h.fact.scope.key(),
                        "subject": h.fact.subject, "statement": h.fact.statement, "trust": h.fact.trust.as_str()}))
                        .collect::<Vec<_>>()}),
                    )
                }
            }
        }
        "memory_get" => {
            let id = s(args, "fact_id").unwrap_or_default().to_string();
            let store = match crate::v2::memory::store(state) {
                Ok(store) => store,
                Err(e) => return Ok(Err(refusal(e))),
            };
            let readers: Vec<_> = p.projects.iter().map(|project| principal(p, project)).collect();
            let fact = store
                .with(move |m| {
                    m.get(&id)
                        .filter(|f| readers.iter().any(|r| kordlet_memory::retrieve::may_read(r, f)))
                })
                .await
                .map_err(|e| e.message())?;
            fact.map(|f| crate::v2::memory::fact_json(&f))
                .ok_or_else(|| "No such fact within this participant's scope".to_string())
        }
        "memory_note" => {
            let project = match project_of(p, args)? {
                Ok(project) => project,
                Err(text) => return Ok(Err(text)),
            };
            use kordlet_memory::acl::Scope;
            let scope = match s(args, "scope").unwrap_or("project") {
                "machine" => Scope::Machine(p.machine.clone()),
                "task" => match &p.card_id {
                    Some(card) => Scope::Task(card.clone()),
                    None => {
                        return Ok(Err(
                            "A task note needs the session's card (participant_register card_id)".into(),
                        ));
                    }
                },
                _ => Scope::Project(project.clone()),
            };
            let store = match crate::v2::memory::store(state) {
                Ok(store) => store,
                Err(e) => return Ok(Err(refusal(e))),
            };
            let (who, author) = (principal(p, &project), p.actor());
            let (subject, text) = (
                s(args, "subject").unwrap_or_default().to_string(),
                s(args, "text").unwrap_or_default().to_string(),
            );
            let noted = store
                .with(move |m| m.note(&who, &scope, &subject, &text, &author, now))
                .await
                .map_err(|e| e.message())?;
            noted
                .map(|id| json!({"note_id": id, "kept_as": "note", "fact": false}))
                .map_err(|e| e.to_string())
        }
        "atlas_lookup" => {
            let project = match project_of(p, args)? {
                Ok(project) => project,
                Err(text) => return Ok(Err(text)),
            };
            let path = s(args, "path").unwrap_or_default().to_string();
            if path.starts_with('/') || path.split('/').any(|seg| seg == "..") || path.chars().any(char::is_control) {
                return Err("path must be relative, inside the repository, without control characters".into());
            }
            let base = s(args, "base_tree").unwrap_or_default().to_ascii_lowercase();
            let store = match crate::v2::memory::store(state) {
                Ok(store) => store,
                Err(e) => return Ok(Err(refusal(e))),
            };
            let summary = store
                .with(move |m| kordlet_memory::atlas::lookup(m.conn(), &project, &path, &base))
                .await
                .map_err(|e| e.message())?;
            Ok(json!({"summary": summary}))
        }
        "cards_list" => {
            let project = match project_of(p, args)? {
                Ok(project) => project,
                Err(text) => return Ok(Err(text)),
            };
            let q = crate::v2::cards::ListQuery {
                project: Some(project),
                lane: s(args, "lane").map(str::to_string),
                limit: args.get("limit").and_then(Value::as_u64).map(|n| n as usize),
                cursor: s(args, "cursor").map(str::to_string),
            };
            let (live, config) = (state.controller.live(), state.controller.config());
            let now = state.auth.now();
            let page = tokio::task::spawn_blocking(move || crate::v2::cards::list(&*live, &config.domain, now, &q))
                .await
                .map_err(|_| ApiError::Internal.message())?;
            page.map(|page| serde_json::to_value(page).unwrap_or(Value::Null))
                .map_err(refusal)
        }
        "card_get" => {
            let id = s(args, "card_id").unwrap_or_default();
            match card_project(state, id) {
                Some(project) if p.may(&project) => {
                    let live = state.controller.live();
                    let card = live.card(id).map(|c| c.to_v1()).unwrap_or(Value::Null);
                    let config = state.controller.config();
                    let shown = crate::v2::cards::card_view_at(&*live, &config.domain, state.auth.now(), &card);
                    Ok(serde_json::to_value(shown).unwrap_or(Value::Null))
                }
                _ => Err("No such card within this participant's projects".into()),
            }
        }
        "card_create" => {
            let project = match project_of(p, args)? {
                Ok(project) => project,
                Err(text) => return Ok(Err(text)),
            };
            let key = s(args, "idempotency_key").unwrap_or_default();
            if !kordlet_types::api::common::valid_idempotency_key(key) {
                return Err("idempotency_key must be 8–128 plain characters".into());
            }
            let create = kordlet_types::api::cards::CardCreate {
                project,
                title: s(args, "title").unwrap_or_default().to_string(),
                description: s(args, "description").unwrap_or_default().to_string(),
                lane: s(args, "lane").map(str::to_string),
                target_branch: None,
                template: None,
                computer_use: match computer_use_of(args.get("computer_use")) {
                    Ok(request) => request,
                    Err(text) => return Ok(Err(text)),
                },
            };
            let mut permissions = Map::new();
            permissions.insert("merge".into(), Value::Bool(false));
            permissions.insert("deploy".into(), Value::Bool(false));
            let key = format!("{}:{key}", p.actor());
            crate::v2::cards::create_card(state, &p.actor(), create, &key, permissions)
                .await
                .map(|card| serde_json::to_value(card).unwrap_or(Value::Null))
                .map_err(refusal)
        }
        "card_computer_use" => {
            let id = s(args, "card_id").unwrap_or_default().to_string();
            if !card_project(state, &id).is_some_and(|project| p.may(&project)) {
                return Ok(Err("No such card within this participant's projects".into()));
            }
            let key = s(args, "idempotency_key").unwrap_or_default();
            if !kordlet_types::api::common::valid_idempotency_key(key) {
                return Err("idempotency_key must be 8–128 plain characters".into());
            }
            let mut body = Map::new();
            for k in ["level", "apps", "sites"] {
                if let Some(v) = args.get(k) {
                    body.insert(k.into(), v.clone());
                }
            }
            let request = match computer_use_of(Some(&Value::Object(body))) {
                Ok(Some(request)) => request,
                Ok(None) => return Ok(Err("level is required".into())),
                Err(text) => return Ok(Err(text)),
            };
            let by = p.actor();
            let submitted = state
                .controller
                .submit(kordlet_domain::Submission::new(
                    kordlet_domain::Command::Card(kordlet_domain::command::card::Cmd::SetComputerUse {
                        card_id: id.clone(),
                        request: json!(request),
                        by: by.clone(),
                    }),
                    kordlet_domain::Actor::new(&by),
                ))
                .await;
            match submitted {
                Ok(_) => {
                    let live = state.controller.live();
                    let card = live.card(&id).map(|c| c.to_v1()).unwrap_or(Value::Null);
                    let config = state.controller.config();
                    let shown = crate::v2::cards::card_view_at(&*live, &config.domain, state.auth.now(), &card);
                    Ok(serde_json::to_value(shown).unwrap_or(Value::Null))
                }
                Err(e) => Err(refusal(V2Error::from(ApiError::from(e)))),
            }
        }
        "card_steer" => {
            let id = s(args, "card_id").unwrap_or_default().to_string();
            if !card_project(state, &id).is_some_and(|project| p.may(&project)) {
                return Ok(Err("No such card within this participant's projects".into()));
            }
            let key = s(args, "idempotency_key").unwrap_or_default();
            if !kordlet_types::api::common::valid_idempotency_key(key) {
                return Err("idempotency_key must be 8–128 plain characters".into());
            }
            let mode = match s(args, "mode") {
                Some("interrupt") => kordlet_types::api::cards::SteerMode::Interrupt,
                Some("redirect") => kordlet_types::api::cards::SteerMode::Redirect,
                _ => kordlet_types::api::cards::SteerMode::Queue,
            };
            let request = kordlet_types::api::cards::SteerRequest {
                text: s(args, "text").unwrap_or_default().to_string(),
                mode,
                attachments: vec![],
            };
            let key = format!("{}:{key}", p.actor());
            crate::v2::cards::steer_card(state, &p.actor(), id, request, &key)
                .await
                .map(|steer| serde_json::to_value(steer).unwrap_or(Value::Null))
                .map_err(refusal)
        }
        "run_get" => {
            let id = s(args, "run_id").unwrap_or_default();
            let live = state.controller.live();
            match crate::v2::cards::run_view(&*live, id) {
                Some(run) if p.may(&run.project) => Ok(serde_json::to_value(run).unwrap_or(Value::Null)),
                _ => Err("No such run within this participant's projects".into()),
            }
        }
        "approvals_request" => {
            let project = match project_of(p, args)? {
                Ok(project) => project,
                Err(text) => return Ok(Err(text)),
            };
            return Ok(request_approval(state, p, &project, args).await);
        }
        "effect_request" => return Ok(request_deploy(state, p, args).await),
        "approvals_wait" => {
            let id = s(args, "approval_id").unwrap_or_default().to_string();
            let timeout = args.get("timeout_s").and_then(Value::as_u64).unwrap_or(30);
            return Ok(wait_approval(state, p, &id, timeout).await);
        }
        "hub_view" => {
            let which = s(args, "which").unwrap_or_default();
            return Ok(match crate::v2::hub::view(state) {
                Err(_) => Err("This controller does not index an agent hub".into()),
                Ok(view) => crate::v2::hub::listing(&view.status(), which, false)
                    .ok_or_else(|| "Unknown hub listing".to_string()),
            });
        }
        "campaign_brief" => {
            // A campaign belongs to no one project, so its brief is for an owner's session that holds them all.
            let live = state.controller.live();
            let config = state.controller.config();
            let all = kordlet_domain::config::effective_projects(&*live, &config.domain);
            if p.registered_by != "owner" || !all.keys().all(|project| p.may(project)) {
                return Ok(Err(
                    "Campaign briefs are for participants the owner registered with every project".into(),
                ));
            }
            let id = s(args, "campaign_id").unwrap_or_default();
            kordlet_domain::campaign::brief(&*live, id)
                .map(|b| crate::v2::campaigns::brief_json(&b))
                .ok_or_else(|| "No such campaign".to_string())
        }
        _ => return Err("Unknown tool".into()),
    })
}

/// The most approvals one participant may have waiting at once.
pub const MAX_PENDING_PER_PARTICIPANT: usize = 5;
/// The most approvals one participant may ask for in an hour, whatever became of them.
pub const MAX_REQUESTS_PER_HOUR: usize = 20;

const HOUR_US: i64 = 3600 * 1_000_000;
/// Once the request log holds this many participants, it is swept of those that asked nothing in the last hour, and
/// then, if still that full, of those that are no longer live: it never holds much more than the live participants.
const LOG_SWEEP_AT: usize = 1024;

/// One participant's recent request times, behind its own lock: the lock makes a request's checks and its
/// submission one step, so its parallel calls cannot get past the caps, and never holds up another participant.
type Requests = std::sync::Arc<tokio::sync::Mutex<std::collections::VecDeque<i64>>>;

/// The request times of each participant that asked recently (this process).
fn request_log() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Requests>> {
    static LOG: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Requests>>> =
        std::sync::OnceLock::new();
    LOG.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether an entry of the request log must stay: a call holds it, or its participant asked in the last hour.
fn wanted(requests: &Requests, now: i64) -> bool {
    std::sync::Arc::strong_count(requests) > 1
        || requests
            .try_lock()
            .map_or(true, |times| times.back().is_some_and(|t| now - *t <= HOUR_US))
}

/// The request times of `p`, swept of idle and departed participants' when the log is full.
async fn requests_of(state: &AppState, p: &Participant) -> Requests {
    let now = state.auth.now().0;
    let crowded = {
        let mut log = request_log();
        if log.len() >= LOG_SWEEP_AT {
            log.retain(|id, requests| *id == p.id || wanted(requests, now));
        }
        log.len() >= LOG_SWEEP_AT
    };
    if crowded && let Ok(live) = participants::live_ids(state).await {
        request_log()
            .retain(|id, requests| *id == p.id || std::sync::Arc::strong_count(requests) > 1 || live.contains(id));
    }
    request_log().entry(p.id.clone()).or_default().clone()
}

/// Locks the request times of `p` and answers them, or the refusal when it asked too often in the last hour.
async fn within_hourly_cap(
    state: &AppState,
    p: &Participant,
) -> Result<tokio::sync::OwnedMutexGuard<std::collections::VecDeque<i64>>, String> {
    let mut recent = requests_of(state, p).await.lock_owned().await;
    let now = state.auth.now().0;
    while recent.front().is_some_and(|t| now - *t > HOUR_US) {
        recent.pop_front();
    }
    if recent.len() >= MAX_REQUESTS_PER_HOUR {
        return Err(format!(
            "This session asked {MAX_REQUESTS_PER_HOUR} times in the last hour; wait before asking again"
        ));
    }
    Ok(recent)
}

fn requested_by(p: &Participant) -> String {
    p.actor()
}

/// The approvals of `p`, by status.
fn own_approvals(state: &AppState, p: &Participant, status: &str) -> Vec<String> {
    use kordlet_domain::entities::approval::STATUS_INDEX;
    let live = state.controller.live();
    let me = requested_by(p);
    live.query(STATUS_INDEX, &[kordlet_types::IndexArg::from(status)])
        .into_iter()
        .filter(|d| d.doc.get("requested_by").and_then(Value::as_str) == Some(me.as_str()))
        .map(|d| d.id)
        .collect()
}

async fn request_approval(
    state: &AppState,
    p: &Participant,
    project: &str,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    use kordlet_domain::command::approval::{
        Cmd, PARTICIPANT_REQUEST, Reply as ApprovalReply, RequestArgs, tier_floor,
    };
    let mut recent = within_hourly_cap(state, p).await?;
    let now = state.auth.now().0;
    if own_approvals(state, p, "pending").len() >= MAX_PENDING_PER_PARTICIPANT {
        return Err(format!(
            "This session already has {MAX_PENDING_PER_PARTICIPANT} approvals waiting; wait for a decision first"
        ));
    }
    let effect = s(args, "effect_type").unwrap_or_default().to_string();
    // The kind is the session's own claim: whatever it names, the owner taps at least once (tier 2), and an
    // undeclared kind is tier 3.
    let tier = tier_floor(&effect).max(kordlet_domain::tier::Tier::T2);
    if tier == kordlet_domain::tier::Tier::T4 {
        return Err("That action is a human action: ask the owner to do it".into());
    }
    let targets: Vec<String> = args
        .get("targets")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    // The participant's identity and project are part of the payload: its hash can never equal a payload Kordlet's
    // own executor submits, so the owner's answer here never authorizes one of Kordlet's effects.
    let payload = json!({"effect_type": effect, "targets": targets,
        "params": {"requested_by": requested_by(p), "project": project}});
    // The subject names the session, so a request can supersede only the same session's own earlier one with the
    // same subject: never the system's approvals, never another session's.
    let subject = format!("{}: {}", requested_by(p), s(args, "subject").unwrap_or_default());
    let request = RequestArgs {
        kind: PARTICIPANT_REQUEST.into(),
        tier,
        subject,
        payload,
        preview: s(args, "note").unwrap_or_default().to_string(),
        targets,
        blast_radius: "project".into(),
        requested_by: requested_by(p),
        ttl_s: args.get("ttl_s").and_then(Value::as_i64).unwrap_or(3600),
    };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::Approval(Cmd::Request(Box::new(request))),
            kordlet_domain::Actor::new(&requested_by(p)),
        ))
        .await
        .map_err(|e| refusal(V2Error::from(ApiError::from(e))))?;
    recent.push_back(now);
    match reply {
        kordlet_domain::Reply::Approval(ApprovalReply::Requested { id, .. }) => {
            Ok(json!({"approval_id": id, "tier": tier.as_str(), "status": "pending"}))
        }
        _ => Err(ApiError::Internal.message()),
    }
}

/// The deploy approvals of `p` that wait for the owner, as `(run, environment, head)`, read from the documents of
/// `runs` (the runs it asked to deploy, which `participants` keeps beside its record).
fn own_pending_deploys(state: &AppState, p: &Participant, runs: &[String]) -> Vec<(String, String, Value)> {
    let me = requested_by(p);
    let live = state.controller.live();
    let mut pending = Vec::new();
    for run_id in runs {
        let Some(run) = live.run(run_id) else { continue };
        let doc = run.to_v1();
        for a in doc.get("approvals").and_then(Value::as_array).into_iter().flatten() {
            if a.get("status").and_then(Value::as_str) == Some("pending")
                && a.get("requested_by").and_then(Value::as_str) == Some(me.as_str())
            {
                let env = a
                    .get("environment")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                pending.push((run_id.clone(), env, a.get("head").cloned().unwrap_or(Value::Null)));
            }
        }
    }
    pending
}

/// `effect_request`: a deploy of a run's verified head, as a pending approval only the owner decides.
async fn request_deploy(state: &AppState, p: &Participant, args: &Map<String, Value>) -> Result<Value, String> {
    let run_id = s(args, "run_id").unwrap_or_default().to_string();
    let project = state
        .controller
        .live()
        .run(&run_id)
        .map(|run| run.project().to_string());
    if !project.as_deref().is_some_and(|project| p.may(project)) {
        return Err("No such run within this participant's projects".into());
    }
    let asked = s(args, "environment").unwrap_or_default().to_ascii_lowercase();
    let environment = kordlet_domain::environments::ALIASES
        .iter()
        .find(|(alias, _)| *alias == asked)
        .map_or(asked.clone(), |(_, name)| (*name).to_string());
    let mut recent = within_hourly_cap(state, p).await?;
    let now = state.auth.now().0;
    // At most five deploys wait for the owner per session; asking again for one that waits is not a new one. The
    // runs it asked for are kept beside its record, so the count survives a restart; the run documents say which of
    // their approvals still wait.
    let asked_runs = participants::deploy_runs(state, &p.id)
        .await
        .map_err(|e| refusal(e.into()))?;
    let pending = own_pending_deploys(state, p, &asked_runs);
    let head = state
        .controller
        .live()
        .run(&run_id)
        .and_then(|run| run.to_v1().get("verified_commit").cloned())
        .unwrap_or(Value::Null);
    let waiting = pending
        .iter()
        .any(|(run, env, h)| *run == run_id && *env == environment && *h == head);
    if !waiting && pending.len() >= MAX_PENDING_PER_PARTICIPANT {
        return Err(format!(
            "This session already has {MAX_PENDING_PER_PARTICIPANT} deploys waiting; wait for a decision first"
        ));
    }
    // Recorded before the request, so no approval it makes goes uncounted; a run whose approvals were all decided
    // is dropped, so the record holds at most the waiting runs and this one.
    let mut keep: std::collections::BTreeSet<String> = pending.iter().map(|(r, _, _)| r.clone()).collect();
    keep.insert(run_id.clone());
    participants::set_deploy_runs(state, &p.id, keep.into_iter().collect())
        .await
        .map_err(|e| refusal(e.into()))?;
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::Run(kordlet_domain::command::run::Cmd::RequestDeploy {
                run_id: run_id.clone(),
                environment: environment.clone(),
                actor: requested_by(p),
            }),
            kordlet_domain::Actor::new(&requested_by(p)),
        ))
        .await
        .map_err(|e| refusal(V2Error::from(ApiError::from(e))))?;
    recent.push_back(now);
    let kordlet_domain::Reply::V1(answer) = reply else {
        return Err(ApiError::Internal.message());
    };
    match answer.get("approval") {
        Some(approval) => Ok(json!({
            "run_id": run_id,
            "approval_id": approval.get("id"),
            "environment": environment,
            "head": approval.get("head"),
            "status": approval.get("status"),
            "note": "The owner decides; nothing deploys until then. Follow the run with run_get.",
        })),
        // The run cannot deploy there now; the reason is the run's own message.
        None => Err(answer
            .pointer("/message/text")
            .and_then(Value::as_str)
            .unwrap_or("This run cannot deploy there now")
            .to_string()),
    }
}

async fn wait_approval(state: &AppState, p: &Participant, id: &str, timeout_s: u64) -> Result<Value, String> {
    use kordlet_domain::entities::approval::KIND;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_s);
    loop {
        let doc = state.controller.live().entity(KIND, id);
        let Some(doc) = doc.filter(|d| d.get("requested_by").and_then(Value::as_str) == Some(requested_by(p).as_str()))
        else {
            return Err("No such approval requested by this session".into());
        };
        let status = doc
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if status != "pending" || tokio::time::Instant::now() >= deadline {
            return Ok(json!({"approval_id": id, "status": status, "decided": status != "pending"}));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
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
    axum::Router::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_log_keeps_only_held_or_recent_entries() {
        let now = 10 * HOUR_US;
        let idle: Requests = Default::default();
        assert!(!wanted(&idle, now), "no requests at all");
        idle.try_lock().unwrap().push_back(now - HOUR_US - 1);
        assert!(!wanted(&idle, now), "nothing in the last hour");
        let held = idle.clone();
        assert!(wanted(&idle, now), "a call holds it");
        drop(held);
        idle.try_lock().unwrap().push_back(now - 5);
        assert!(wanted(&idle, now), "asked in the last hour");
    }
}
