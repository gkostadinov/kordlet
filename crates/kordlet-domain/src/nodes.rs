//! Node enrollment, draining and revocation, the machines' own reports (account limits, GitHub branches) and the
//! node listing.
//!
//! The credential never enters the domain. v1 mints the token inside `enroll_node` and writes it to a private file;
//! here the facade mints it, writes the file and hands the decider only the sha256 of the token under
//! [`CREDENTIAL_HASH_KEY`] ([`enroll_body`] puts it there, replacing anything a client sent). The decider answers v1's
//! body without `credential_path`, which the facade adds. The listing needs every node row, which a `View` cannot
//! enumerate, so [`list`] takes them from the caller.

use std::collections::BTreeSet;

use kordlet_types::{NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::config::{self, Config};
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::node::Node;
use crate::entities::run::truthy;
use crate::projects::support::{Draft, Init, casefold, identifier, invalid, parse_iso, py_str, strings, v1_timestamp};
use crate::projects::{branch_name, normalize_repo, worker_token_ids};
use crate::reply::Reply;
use crate::view::View;

/// The body key under which the facade passes the sha256 (lower hex) of the credential it minted.
pub const CREDENTIAL_HASH_KEY: &str = "credential_hash";

/// The body of `Cmd::Enroll` with the credential's hash in the reserved slot. Any value a client put there is
/// replaced.
pub fn enroll_body(mut body: Map<String, Value>, credential_sha256: &str) -> Map<String, Value> {
    body.insert(
        CREDENTIAL_HASH_KEY.to_string(),
        Value::String(credential_sha256.to_string()),
    );
    body
}

const INSTRUCTIONS: &str = "Transfer this credential file privately to the node. Use its own token_file, controller URL, enrolled project roots and existing harness authentication. Start the worker; it will register automatically. No credential contents are returned by this API.";

/// `management.publication_scopes`: a worker's public authorization metadata, validated and normalised. Private
/// commands never cross this boundary.
pub fn publication_scopes(value: &Value) -> Result<Vec<Value>, Rejection> {
    let Value::Array(items) = value else {
        return Err(invalid("Invalid publication scopes"));
    };
    if items.len() > 32 {
        return Err(invalid("Invalid publication scopes"));
    }
    let mut clean = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for item in items {
        let Some(map) = item
            .as_object()
            .filter(|m| m.len() == 3 && ["repo", "branches", "policy"].iter().all(|k| m.contains_key(*k)))
        else {
            return Err(invalid(
                "Publication scopes accept only repository, branches and policy",
            ));
        };
        let repo = &map["repo"];
        let name = repo.as_str().filter(|r| r.chars().count() <= 201);
        let valid = match name {
            Some(text) => normalize_repo(repo)? == text,
            None => false,
        };
        if !valid {
            return Err(invalid("Invalid publication repository"));
        }
        let repo = casefold(name.unwrap_or_default());
        let policy = map["policy"]
            .as_str()
            .filter(|p| matches!(*p, "pull_request" | "protected_pr"));
        let branches = map["branches"].as_array().filter(|b| (1..=100).contains(&b.len()));
        let (Some(policy), Some(branches), false) = (policy, branches, seen.contains(&repo)) else {
            return Err(invalid("Invalid publication scope"));
        };
        let mut names: Vec<String> = Vec::new();
        for branch in branches {
            let name = branch_name(branch)?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        clean.push(json!({"repo": repo, "branches": names, "policy": policy}));
        seen.insert(repo);
    }
    Ok(clean)
}

/// `management.publication_scope`: the exact repository's private enrollment, never a global capability. `None`
/// unless the worker advertises the merge capability and holds a valid scope for the repository (and policy).
pub fn publication_scope(worker: &Map<String, Value>, repo: Option<&str>, policy: Option<&str>) -> Option<Value> {
    let capable = worker
        .get("capabilities")
        .is_some_and(|c| strings(c).iter().any(|x| x == "github-pr-merge-v1"));
    if !capable {
        return None;
    }
    let scopes = publication_scopes(worker.get("publication_scopes").unwrap_or(&json!([]))).ok()?;
    let wanted = casefold(repo.unwrap_or("None"));
    scopes.into_iter().find(|scope| {
        scope["repo"].as_str() == Some(wanted.as_str()) && policy.is_none_or(|p| scope["policy"].as_str() == Some(p))
    })
}

/// A hex sha256: exactly 64 lower-case hex digits.
fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `Management.enroll_node` (`POST /api/v1/nodes`).
pub fn enroll(ctx: &mut Ctx<'_>, body: &Map<String, Value>, actor: &str) -> Result<Decision, Rejection> {
    let node_id = identifier(body.get("id"), "node id")?;
    let machine = identifier(body.get("machine"), "machine")?;
    let enrolled = config::effective_projects(ctx.view, ctx.config);
    let projects = match body.get("projects") {
        None => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err(invalid("Select enrolled projects for the node")),
    };
    let known = !projects.is_empty()
        && projects
            .iter()
            .all(|p| p.as_str().is_some_and(|id| enrolled.contains_key(id)));
    if !known {
        return Err(invalid("Select enrolled projects for the node"));
    }
    if ctx.view.node(&node_id).is_some() || worker_token_ids(ctx.config).contains(&node_id) {
        return Err(Rejection::Conflict(
            "Node already exists; use a new id for a new enrollment".to_string(),
        ));
    }
    let Some(credential_hash) = body
        .get(CREDENTIAL_HASH_KEY)
        .and_then(Value::as_str)
        .filter(|h| is_sha256_hex(h))
    else {
        return Err(invalid("Node enrollment needs the hash of a minted credential"));
    };
    let mut d = Draft::new(ctx, Init::File);
    let sorted: BTreeSet<String> = projects.iter().filter_map(Value::as_str).map(str::to_string).collect();
    let actor_text: String = actor.chars().take(100).collect();
    let mut node = Map::new();
    node.insert("id".to_string(), json!(node_id));
    node.insert("machine".to_string(), json!(machine));
    node.insert("projects".to_string(), json!(sorted));
    node.insert("enabled".to_string(), json!(true));
    node.insert("revoked".to_string(), json!(false));
    node.insert("credential_hash".to_string(), json!(credential_hash));
    node.insert("created_at".to_string(), json!(v1_timestamp(ctx.now)));
    node.insert("created_by".to_string(), json!(actor_text));
    d.put_node(node.clone());
    d.event(
        "node.enrolled",
        json!({"node_id": node_id, "machine": machine, "projects": projects, "actor": actor})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        None,
    );
    node.remove("credential_hash");
    Ok(done(d, json!({"node": node, "instructions": INSTRUCTIONS})))
}

fn done(draft: Draft<'_>, value: Value) -> Decision {
    Decision {
        events: draft.into_events(),
        reply: Reply::V1(value),
        ..Decision::empty()
    }
}

/// The node row v1 would work on: the stored one, or a fresh one for a worker that only has a configured token.
fn node_or_token(draft: &Draft<'_>, node_id: &str, fresh: Value) -> Option<Map<String, Value>> {
    match draft.node_map(node_id) {
        Some(node) => Some(node),
        None if worker_token_ids(draft.config).contains(node_id) => fresh.as_object().cloned(),
        None => None,
    }
}

/// `Management.set_node` (`POST /api/v1/nodes/<id>`): enable, or drain by disabling. A drained node finishes what it
/// runs and claims nothing new; a revoked node needs a fresh enrollment id.
pub fn set(ctx: &mut Ctx<'_>, node_id: &str, body: &Map<String, Value>, actor: &str) -> Result<Decision, Rejection> {
    identifier(Some(&json!(node_id)), "node id")?;
    if body.contains_key("max_jobs") {
        if body.contains_key("enabled") {
            return Err(invalid("Set enabled and max_jobs in separate requests"));
        }
        return set_max_jobs(ctx, node_id, body.get("max_jobs").unwrap_or(&Value::Null));
    }
    if let Some(agents) = body.get(DESKTOP_AGENTS_KEY) {
        if body.len() != 1 {
            return Err(invalid("Set desktop_agents in a request of its own"));
        }
        return set_desktop_agents(ctx, node_id, agents);
    }
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return Err(invalid("enabled must be boolean"));
    };
    let mut d = Draft::new(ctx, Init::File);
    let stamp = v1_timestamp(ctx.now);
    let Some(mut node) = node_or_token(
        &d,
        node_id,
        json!({"id": node_id, "created_at": stamp, "revoked": false}),
    ) else {
        return Err(Rejection::NotFound);
    };
    if node.get("revoked").is_some_and(truthy) {
        return Err(invalid("Revoked nodes require a fresh enrollment id"));
    }
    node.insert("enabled".to_string(), json!(enabled));
    d.put_node(node);
    let kind = if enabled { "node.enabled" } else { "node.draining" };
    d.event(
        kind,
        json!({"node_id": node_id, "actor": actor})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        None,
    );
    Ok(done(d, json!({"ok": true, "enabled": enabled})))
}

/// The most jobs the owner lets a machine run at once (`max_jobs`, 1 to 8), or null for as many as its worker
/// offers. The scheduler takes the smaller of this and the worker's registered capacity, so a lower number holds
/// back new claims at once and running jobs finish; more than the worker offers needs more slots on the worker.
pub const MAX_JOBS_LIMIT: i64 = 8;

/// `POST /api/v1/nodes/<id>` with `{"max_jobs": n | null}` (v2): sets or clears the machine's limit.
/// The owner's jobs-at-once limit of a machine (`max_jobs` on its node, 1 to 8), if any.
pub fn machine_limit(view: &dyn crate::view::View, worker_id: &str) -> Option<i64> {
    view.node(worker_id)
        .and_then(|n| n.to_v1().get("max_jobs").and_then(Value::as_i64))
        .filter(|n| (1..=MAX_JOBS_LIMIT).contains(n))
}

/// A worker document with its `capacity` lowered to its machine's limit: what every check of "is this worker at
/// capacity" reads (the scheduler, the board, recovery). The limit never raises a capacity.
pub fn with_machine_limit(view: &dyn crate::view::View, mut worker: Value) -> Value {
    let id = worker.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    if let (Some(limit), Some(doc)) = (machine_limit(view, &id), worker.as_object_mut()) {
        let registered = doc.get("capacity").and_then(Value::as_i64);
        if registered.is_some_and(|c| c > limit) {
            doc.insert("capacity".to_string(), json!(limit));
        }
    }
    worker
}

/// The node's own field write is the record: v1 has no event kind for it, and an unknown kind is never emitted.
fn set_max_jobs(ctx: &mut Ctx<'_>, node_id: &str, value: &Value) -> Result<Decision, Rejection> {
    let limit = match value {
        Value::Null => None,
        Value::Number(n) => match n.as_i64().filter(|n| (1..=MAX_JOBS_LIMIT).contains(n)) {
            Some(n) => Some(n),
            None => return Err(invalid("max_jobs must be a whole number from 1 to 8, or null")),
        },
        _ => return Err(invalid("max_jobs must be a whole number from 1 to 8, or null")),
    };
    let mut d = Draft::new(ctx, Init::File);
    let stamp = v1_timestamp(ctx.now);
    let Some(mut node) = node_or_token(
        &d,
        node_id,
        json!({"id": node_id, "created_at": stamp, "revoked": false}),
    ) else {
        return Err(Rejection::NotFound);
    };
    if node.get("revoked").is_some_and(truthy) {
        return Err(invalid("Revoked nodes require a fresh enrollment id"));
    }
    match limit {
        Some(n) => node.insert("max_jobs".to_string(), json!(n)),
        None => node.remove("max_jobs"),
    };
    d.put_node(node);
    Ok(done(d, json!({"ok": true, "max_jobs": limit})))
}

/// `Management.deregister_node` (`DELETE /api/v1/nodes/<id>`): revokes the node, once it runs nothing.
pub fn deregister(ctx: &mut Ctx<'_>, node_id: &str, actor: &str) -> Result<Decision, Rejection> {
    identifier(Some(&json!(node_id)), "node id")?;
    let mut d = Draft::new(ctx, Init::File);
    let stamp = v1_timestamp(ctx.now);
    let Some(mut node) = node_or_token(&d, node_id, json!({"id": node_id, "created_at": stamp})) else {
        return Err(Rejection::NotFound);
    };
    if d.view()
        .running_steps()
        .iter()
        .any(|s| s.worker_id.as_deref() == Some(node_id))
    {
        return Err(Rejection::Conflict(
            "Stop new work and wait for active jobs before deregistering".to_string(),
        ));
    }
    node.insert("enabled".to_string(), json!(false));
    node.insert("revoked".to_string(), json!(true));
    node.insert("revoked_at".to_string(), json!(stamp));
    d.put_node(node);
    d.event(
        "node.revoked",
        json!({"node_id": node_id, "actor": actor})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        None,
    );
    Ok(done(d, json!({"ok": true, "revoked": true})))
}

fn finite_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// `Management.save_accounts` (on heartbeat): validates a worker's quota observations and merges them into the
/// stored ones, so an unavailable poll never erases or refreshes a genuine earlier reading. Returns the events.
pub fn save_accounts(ctx: &mut Ctx<'_>, worker_id: &str, observations: &Value) -> Result<Vec<NewEvent>, Rejection> {
    let Value::Array(items) = observations else {
        return Err(invalid("Invalid account observations"));
    };
    if items.len() > 8 {
        return Err(invalid("Invalid account observations"));
    }
    let now_us = ctx.now.0;
    let stamp = v1_timestamp(ctx.now);
    let seconds_between = |later: TsUs, earlier: TsUs| (later.0 - earlier.0) as f64 / 1_000_000.0;
    let mut clean: Vec<Value> = Vec::new();
    for item in items {
        let provider = item
            .get("provider")
            .and_then(Value::as_str)
            .filter(|p| matches!(*p, "codex" | "claude"));
        let availability = item
            .get("availability")
            .and_then(Value::as_str)
            .filter(|a| matches!(*a, "available" | "unavailable"));
        let (Some(provider), Some(availability)) = (provider, availability) else {
            return Err(invalid("Invalid provider observation"));
        };
        let observed = match item.get("observed_at") {
            None => json!(stamp),
            Some(value) => value.clone(),
        };
        let observed_text = observed
            .as_str()
            .filter(|s| s.chars().count() <= 50)
            .ok_or_else(|| invalid("Invalid observation time"))?
            .to_string();
        let observed_at = parse_iso(&observed_text);
        let observed_at = match observed_at {
            Some(at) if (-60.0..=3600.0).contains(&seconds_between(ctx.now, at)) => at,
            _ => return Err(invalid("Invalid or stale observation time")),
        };
        let reason = crate::hub_intake::config_redact(&clip(&item.get("reason").map(py_str).unwrap_or_default(), 300));
        let mut entry = Map::new();
        entry.insert("provider".to_string(), json!(provider));
        entry.insert("worker_id".to_string(), json!(worker_id));
        entry.insert("availability".to_string(), json!(availability));
        entry.insert("observed_at".to_string(), json!(observed_text));
        entry.insert("reason".to_string(), json!(reason));
        let source = match item.get("source") {
            None => "supported_reader",
            Some(Value::String(s))
                if matches!(s.as_str(), "harness_stream" | "supported_reader" | "configured_reader") =>
            {
                s
            }
            Some(_) => return Err(invalid("Invalid observation source")),
        };
        entry.insert("source".to_string(), json!(source));
        for field in ["fresh_until", "last_observed_at"] {
            let Some(value) = item.get(field) else {
                continue;
            };
            let bad = || invalid("Invalid account freshness");
            let text = value.as_str().filter(|s| s.chars().count() <= 50).ok_or_else(bad)?;
            let at = parse_iso(text).ok_or_else(bad)?;
            let delta = seconds_between(at, observed_at);
            let ok = if field == "fresh_until" {
                (0.0..=900.0).contains(&delta)
            } else {
                delta <= 0.0
            };
            if !ok {
                return Err(bad());
            }
            entry.insert(field.to_string(), json!(text));
        }
        let limits = match item.get("limits") {
            None => Vec::new(),
            Some(Value::Array(limits)) if limits.len() <= 12 => limits.clone(),
            Some(_) => return Err(invalid("Invalid quota windows")),
        };
        if availability == "available" && limits.is_empty() {
            return Err(invalid("Invalid quota windows"));
        }
        let mut shown = Vec::new();
        for limit in &limits {
            let Some(limit) = limit.as_object() else {
                return Err(invalid("Invalid limit observation"));
            };
            let used = limit
                .get("used_percent")
                .filter(|v| !v.is_boolean())
                .and_then(finite_number);
            let Some(used) = used.filter(|u| (0.0..=100.0).contains(u)) else {
                return Err(invalid("Invalid used percentage"));
            };
            let _ = used;
            let bounded = |key: &str, low: f64, high: f64| -> Result<Value, Rejection> {
                match limit.get(key) {
                    None | Some(Value::Null) => Ok(Value::Null),
                    Some(value) => match finite_number(value).filter(|n| (low..=high).contains(n)) {
                        Some(_) => Ok(value.clone()),
                        None => Err(invalid("Invalid quota window")),
                    },
                }
            };
            let reset = bounded("reset_at", 0.0, 1e12)?;
            let minutes = bounded("window_minutes", 1.0, 1e8)?;
            shown.push(json!({"name": crate::hub_intake::config_redact(&clip(&limit.get("name").map_or_else(|| "window".to_string(), py_str), 100)),
                "used_percent": limit["used_percent"], "reset_at": reset, "window_minutes": minutes}));
        }
        entry.insert("limits".to_string(), Value::Array(shown));
        if item.get("account_ref").is_some_and(truthy) {
            let valid = item["account_ref"].as_str().is_some_and(|r| {
                r.starts_with("acct-")
                    && r.chars().count() == 21
                    && r[5..].chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
            });
            if !valid {
                return Err(invalid("Account reference must be a pseudonym"));
            }
            entry.insert("account_ref".to_string(), item["account_ref"].clone());
        }
        clean.push(Value::Object(entry));
    }
    let _ = now_us;
    let mut d = Draft::new(ctx, Init::File);
    let key = format!("accounts:{worker_id}");
    let previous = d.setting(&key).unwrap_or_else(|| json!([]));
    let merged = crate::usage::merge_account_observations(&previous, &Value::Array(clean), ctx.now);
    let stored: Vec<Value> = merged
        .into_iter()
        .map(|mut item| {
            if let Value::Object(map) = &mut item {
                map.insert("worker_id".to_string(), json!(worker_id));
            }
            item
        })
        .collect();
    d.set_setting(&key, Value::Array(stored));
    Ok(d.into_events())
}

/// `Management.save_github` (on heartbeat): a worker's own read of its projects' branches, kept for the branch
/// pickers. A worker may report only on projects it is enrolled in, for the repository the project names.
pub fn save_github(ctx: &mut Ctx<'_>, worker_id: &str, observations: &Value) -> Result<Vec<NewEvent>, Rejection> {
    let invalid_all = || invalid("Invalid GitHub observations");
    let Some(worker) = ctx.view.worker(worker_id) else {
        return Err(invalid_all());
    };
    let Some(observations) = observations.as_object().filter(|o| o.len() <= 8) else {
        return Err(invalid_all());
    };
    let advertised = worker.to_v1().get("projects").map(strings).unwrap_or_default();
    let mut d = Draft::new(ctx, Init::Derived);
    for (project_id, item) in observations {
        let policy = d.projects.get(project_id).cloned();
        let outside = || Rejection::Forbidden("GitHub observation is outside worker project scope".to_string());
        if !advertised.contains(project_id) || !item.is_object() {
            return Err(outside());
        }
        let Some(policy) = policy else {
            return Err(invalid("Project is not enrolled"));
        };
        // Python's `dict.get` answers `None` for a missing key and for `null` alike.
        let null = Value::Null;
        if item.get("repo").unwrap_or(&null) != policy.get("github_repo").unwrap_or(&null) {
            return Err(outside());
        }
        let bad_branches = || invalid("Invalid GitHub branch metadata");
        let default = item
            .get("default_branch")
            .and_then(Value::as_str)
            .filter(|d| (1..=240).contains(&d.chars().count()))
            .ok_or_else(bad_branches)?;
        let branches = item
            .get("branches")
            .and_then(Value::as_array)
            .filter(|b| b.len() <= 500)
            .ok_or_else(bad_branches)?;
        let observed = item.get("observed_at");
        let observed_at = observed.and_then(Value::as_str).and_then(parse_iso);
        let timely =
            observed_at.is_some_and(|at| (-60.0..=3600.0).contains(&((ctx.now.0 - at.0) as f64 / 1_000_000.0)));
        if !timely {
            return Err(invalid("Invalid GitHub observation time"));
        }
        let mut clean = Vec::new();
        for branch in branches {
            let name = branch
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| (1..=240).contains(&n.chars().count()) && !n.chars().any(|c| (c as u32) < 32));
            let protected = branch.get("protected").and_then(Value::as_bool);
            let (Some(name), Some(protected)) = (name, protected) else {
                return Err(invalid("Invalid branch"));
            };
            clean.push(json!({"name": name, "protected": protected}));
        }
        // v1 reads `item["repo"]` here, so a report without the key (for a project that names no repository either)
        // raises a `KeyError`, which its server answers as 404.
        let Some(repo) = item.get("repo") else {
            return Err(Rejection::NotFound);
        };
        d.set_setting(
            &format!("github:{project_id}"),
            json!({"repo": repo, "default_branch": default, "branches": clean,
                "observed_at": observed, "worker_id": worker_id, "source": "worker_github_api",
                "truncated": item.get("truncated").is_some_and(truthy)}),
        );
    }
    Ok(d.into_events())
}

/// `Management.nodes()`: every enrolled, registered or token-configured node, as the owner sees it. `enrolled` is every
/// node row (a `View` cannot list them).
pub fn list(view: &dyn View, config: &Config, now: TsUs, enrolled: &[Node]) -> Result<Value, Rejection> {
    let mut ids: BTreeSet<String> = enrolled.iter().map(|n| n.id().to_string()).collect();
    ids.extend(view.workers().iter().map(|w| w.id().to_string()));
    ids.extend(worker_token_ids(config));
    let running = view.running_steps();
    let allowlists = crate::projects::effective_worker_projects(view, config, now);
    let mut nodes = Vec::new();
    for node_id in ids {
        let node = enrolled
            .iter()
            .find(|n| n.id() == node_id)
            .map(|n| n.to_v1())
            .unwrap_or_else(|| json!({}));
        let worker = view.worker(&node_id).map(|w| w.to_v1());
        let w = worker.clone().unwrap_or_else(|| json!({}));
        let revoked = node.get("revoked").is_some_and(truthy);
        let node_enabled = node.get("enabled").is_none_or(truthy);
        let status = if revoked {
            "revoked"
        } else if node.get("enabled") == Some(&Value::Bool(false)) {
            "disabled"
        } else if worker.as_ref().is_some_and(truthy) {
            "enabled"
        } else {
            "pending"
        };
        let seen = view.worker_seen(&node_id);
        let last_seen = match seen {
            Some(at) => json!(at.0 as f64 / 1_000_000.0),
            None => w.get("last_seen").cloned().unwrap_or(Value::Null),
        };
        let projects = w
            .get("projects")
            .or_else(|| node.get("projects"))
            .cloned()
            .unwrap_or_else(|| {
                crate::projects::support::string_array(allowlists.get(&node_id).cloned().unwrap_or_default())
            });
        let active = running
            .iter()
            .filter(|s| s.worker_id.as_deref() == Some(node_id.as_str()))
            .count();
        let scopes = publication_scopes(w.get("publication_scopes").unwrap_or(&json!([])))?;
        nodes.push(json!({"id": node_id,
            "machine": w.get("machine").or_else(|| node.get("machine")).cloned().unwrap_or_else(|| json!(node_id)),
            "status": status, "enabled": node_enabled && !revoked,
            "online": crate::projects::is_fresh(view, config, now, &node_id),
            "publication_scopes": scopes, "last_seen": last_seen,
            "harnesses": w.get("harnesses").cloned().unwrap_or_else(|| json!([])),
            "projects": projects, "active_jobs": active,
            "created_at": node.get("created_at").or_else(|| w.get("registered_at")).cloned().unwrap_or(Value::Null)}));
    }
    Ok(json!({"nodes": nodes}))
}

/// DESKTOP-AGENTS-01: the key of a node's agents with computer use on its desktop, as the owner names them.
pub const DESKTOP_AGENTS_KEY: &str = "desktop_agents";

/// DESKTOP-AGENTS-01: the agents that can see and drive `worker`'s desktop: those its own check reports at the desktop
/// level now, and those the owner named for the machine ([`DESKTOP_AGENTS_KEY`]; an older worker reports none). Only
/// agents the worker offers count.
pub fn desktop_agents(view: &dyn View, worker: &Value, now: TsUs) -> Vec<String> {
    let id = worker.get("id").and_then(Value::as_str).unwrap_or_default();
    let named = view
        .node(id)
        .map(|n| strings(n.to_v1().get(DESKTOP_AGENTS_KEY).unwrap_or(&Value::Null)))
        .unwrap_or_default();
    let checked = crate::worker_reg::computer_use_view(worker, now.0.div_euclid(1_000_000));
    strings(worker.get("harnesses").unwrap_or(&Value::Null))
        .into_iter()
        .filter(|h| named.contains(h) || checked.get(h).and_then(|e| e.get("level")) == Some(&json!("desktop")))
        .collect()
}

/// DESKTOP-AGENTS-01: `POST /api/v1/nodes/<id>` with `{"desktop_agents": ["codex"] | null}`. It only steers which agent
/// a task that needs the desktop goes to; it gives no agent a permission.
fn set_desktop_agents(ctx: &mut Ctx<'_>, node_id: &str, value: &Value) -> Result<Decision, Rejection> {
    let agents = match value {
        Value::Null => Vec::new(),
        Value::Array(items)
            if items.len() <= 2 && items.iter().all(|a| matches!(a.as_str(), Some("codex" | "claude"))) =>
        {
            strings(value)
        }
        _ => return Err(invalid("desktop_agents must be a list of codex and claude, or null")),
    };
    let mut d = Draft::new(ctx, Init::File);
    let stamp = v1_timestamp(ctx.now);
    let Some(mut node) = node_or_token(
        &d,
        node_id,
        json!({"id": node_id, "created_at": stamp, "revoked": false}),
    ) else {
        return Err(Rejection::NotFound);
    };
    if node.get("revoked").is_some_and(truthy) {
        return Err(invalid("Revoked nodes require a fresh enrollment id"));
    }
    if agents.is_empty() {
        node.remove(DESKTOP_AGENTS_KEY);
    } else {
        node.insert(DESKTOP_AGENTS_KEY.to_string(), json!(agents));
    }
    d.put_node(node);
    Ok(done(d, json!({"ok": true, "desktop_agents": agents})))
}

/// DESKTOP-AGENTS-01: [`project_machines`] with each machine's agents that can drive its desktop now
/// ([`desktop_agents`]), for the planner's brief and for giving a plan's tasks their agents.
pub fn planning_machines(view: &dyn View, config: &Config, project: &str, now: TsUs) -> Vec<crate::plan::Machine> {
    let mut machines = project_machines(view, config, project);
    for machine in &mut machines {
        if let Some(worker) = view.worker(&machine.worker_id) {
            machine.desktop = desktop_agents(view, &worker.to_v1(), now);
        }
    }
    machines
}

/// PLAN-MACHINES-01: the machines that can take `project`'s work, by machine name then worker id: every registered
/// worker that lists the project and whose node is enabled, not revoked and enrolled for it
/// (`sched::eligible::node_allows`), online or not (an offline machine takes the work once it is back). Its system is
/// the one its `os:<system>` capability names (`std::env::consts::OS` of the worker: `windows`, `macos`, `linux`).
pub fn project_machines(view: &dyn View, config: &Config, project: &str) -> Vec<crate::plan::Machine> {
    let mut machines: Vec<crate::plan::Machine> = view
        .workers()
        .iter()
        .filter_map(|worker| {
            let doc = worker.to_v1();
            let id = worker.id();
            let listed = strings(doc.get("projects").unwrap_or(&Value::Null))
                .iter()
                .any(|p| p == project);
            if id.is_empty() || !listed || !crate::sched::eligible::node_allows(view, config, id, Some(project)) {
                return None;
            }
            let name = doc.get("machine").and_then(Value::as_str).filter(|m| !m.is_empty())?;
            let os = strings(doc.get("capabilities").unwrap_or(&Value::Null))
                .iter()
                .find_map(|c| c.strip_prefix("os:").map(str::to_string))
                .filter(|os| (1..=16).contains(&os.len()) && os.chars().all(|c| c.is_ascii_alphanumeric()));
            Some(crate::plan::Machine {
                name: name.to_string(),
                worker_id: id.to_string(),
                os,
                harnesses: strings(doc.get("harnesses").unwrap_or(&Value::Null)),
                desktop: Vec::new(),
            })
        })
        .collect();
    machines.sort_by(|a, b| (&a.name, &a.worker_id).cmp(&(&b.name, &b.worker_id)));
    machines
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::command::node::Cmd;
    use crate::engine::Command;
    use crate::entities::step::Step;
    use crate::projects::support::sha256_str;
    use crate::projects::testing::{World, obj};

    fn world() -> World {
        let mut world = World::new(
            json!({"projects": {"alpha": {"authorization": "Local test fixture only"},
            "beta": {"authorization": "Local test fixture only"}},
            "worker_tokens": {"static": "p"}, "worker_projects": {"static": ["alpha"]}}),
        );
        world.worker("static", &["alpha"], &["codex"]);
        world
    }

    fn hash() -> String {
        sha256_str("a minted credential")
    }

    fn enroll(world: &mut World, id: &str, projects: Value) -> Result<Value, Rejection> {
        let body = enroll_body(
            obj(json!({"id": id, "machine": "host-a", "projects": projects})),
            &hash(),
        );
        world.answer(Command::Node(Cmd::Enroll {
            body,
            actor: "operator".into(),
        }))
    }

    fn kinds(decision: &Decision) -> Vec<String> {
        decision
            .events
            .iter()
            .map(|e| e.event.kind_name().into_owned())
            .filter(|kind| !kind.ends_with(".fields_set"))
            .collect()
    }

    #[test]
    fn enrolling_a_node_stores_only_the_credential_hash_and_answers_without_it() {
        let mut world = world();
        let response = enroll(&mut world, "dynamic", json!(["beta", "alpha", "alpha"])).expect("enrolled");
        assert_eq!(response["node"]["id"], json!("dynamic"));
        assert_eq!(response["node"]["projects"], json!(["alpha", "beta"]));
        assert_eq!(response["node"]["enabled"], json!(true));
        assert_eq!(response["node"]["revoked"], json!(false));
        assert_eq!(response["node"]["created_by"], json!("operator"));
        assert!(response["node"].get("credential_hash").is_none());
        assert!(
            response["instructions"]
                .as_str()
                .unwrap_or_default()
                .contains("No credential contents")
        );
        assert!(!response.to_string().contains(&hash()));
        let stored = world.view.node("dynamic").expect("a node").to_v1();
        assert_eq!(stored["credential_hash"], json!(hash()));
        assert_eq!(world.node_projects("dynamic"), ["alpha", "beta"]);
        // The event keeps the order the owner gave, as v1 does.
        let body = enroll_body(
            obj(json!({"id": "second", "machine": "host-a", "projects": ["beta", "alpha"]})),
            &hash(),
        );
        let decision = world
            .run(Command::Node(Cmd::Enroll {
                body,
                actor: "brain:b1".into(),
            }))
            .expect("enrolled");
        let event = decision
            .events
            .iter()
            .find(|e| e.event.kind_name() == "node.enrolled")
            .expect("an event");
        assert_eq!(event.event.payload()["data"]["projects"], json!(["beta", "alpha"]));
        assert_eq!(event.event.payload()["data"]["actor"], json!("brain:b1"));
    }

    #[test]
    fn an_enrollment_is_refused_for_a_clash_unknown_projects_or_a_missing_credential() {
        let mut world = world();
        enroll(&mut world, "dynamic", json!(["alpha"])).expect("enrolled");
        let clash = Rejection::Conflict("Node already exists; use a new id for a new enrollment".to_string());
        assert_eq!(enroll(&mut world, "dynamic", json!(["alpha"])), Err(clash.clone()));
        assert_eq!(enroll(&mut world, "static", json!(["alpha"])), Err(clash));
        let select = Rejection::BadRequest("Select enrolled projects for the node".to_string());
        for projects in [json!(["nope"]), json!([]), json!("alpha"), json!([1])] {
            assert_eq!(
                enroll(&mut world, "fresh", projects.clone()),
                Err(select.clone()),
                "{projects}"
            );
        }
        assert!(enroll(&mut world, "bad id!", json!(["alpha"])).is_err());
        for body in [
            obj(json!({"id": "fresh", "machine": "host-a", "projects": ["alpha"]})),
            enroll_body(
                obj(json!({"id": "fresh", "machine": "host-a", "projects": ["alpha"]})),
                "not-a-hash",
            ),
            enroll_body(
                obj(json!({"id": "fresh", "machine": "host-a", "projects": ["alpha"]})),
                &hash().to_uppercase(),
            ),
        ] {
            let result = world.answer(Command::Node(Cmd::Enroll {
                body,
                actor: "operator".into(),
            }));
            assert!(matches!(result, Err(Rejection::BadRequest(_))));
        }
        // A client's own value in the slot is replaced.
        let forged = obj(json!({"id": "x", "credential_hash": "client"}));
        assert_eq!(enroll_body(forged, "abc")["credential_hash"], json!("abc"));
        assert!(world.view.node("fresh").is_none());
    }

    #[test]
    fn a_disabled_node_drains_and_a_revoked_node_needs_a_new_enrollment() {
        let mut world = world();
        enroll(&mut world, "dynamic", json!(["alpha"])).expect("enrolled");
        let set = |world: &mut World, id: &str, body: Value| {
            world.run(Command::Node(Cmd::Set {
                node_id: id.to_string(),
                body: obj(body),
                actor: "operator".into(),
            }))
        };
        let drained = set(&mut world, "dynamic", json!({"enabled": false})).expect("drained");
        assert_eq!(kinds(&drained), ["node.draining"]);
        assert_eq!(drained.reply, Reply::V1(json!({"ok": true, "enabled": false})));
        assert_eq!(
            world.view.node("dynamic").map(|n| n.to_v1()["enabled"].clone()),
            Some(json!(false))
        );
        let enabled = set(&mut world, "dynamic", json!({"enabled": true})).expect("enabled");
        assert_eq!(kinds(&enabled), ["node.enabled"]);
        // The owner's jobs-at-once limit is set and cleared on its own, without touching `enabled`.
        let limited = set(&mut world, "dynamic", json!({"max_jobs": 2})).expect("limited");
        assert!(kinds(&limited).is_empty());
        assert_eq!(limited.reply, Reply::V1(json!({"ok": true, "max_jobs": 2})));
        let row = world.view.node("dynamic").expect("a node").to_v1();
        assert_eq!(
            (row["max_jobs"].clone(), row["enabled"].clone()),
            (json!(2), json!(true))
        );
        set(&mut world, "dynamic", json!({"max_jobs": null})).expect("cleared");
        assert!(
            world
                .view
                .node("dynamic")
                .expect("a node")
                .to_v1()
                .get("max_jobs")
                .is_none()
        );
        assert_eq!(
            set(&mut world, "dynamic", json!({"enabled": true, "max_jobs": 2})).map(|_| ()),
            Err(Rejection::BadRequest(
                "Set enabled and max_jobs in separate requests".into()
            ))
        );
        set(&mut world, "dynamic", json!({"max_jobs": 2})).expect("limited again");
        assert_eq!(machine_limit(&world.view, "dynamic"), Some(2));
        assert_eq!(machine_limit(&world.view, "static"), None);
        for (registered, shown) in [(json!(3), json!(2)), (json!(1), json!(1)), (Value::Null, Value::Null)] {
            let worker = with_machine_limit(&world.view, json!({"id": "dynamic", "capacity": registered}));
            assert_eq!(worker["capacity"], shown, "the limit only lowers");
        }
        set(&mut world, "dynamic", json!({"max_jobs": null})).expect("cleared again");
        for bad in [json!(0), json!(9), json!(1.5), json!("2"), json!(true)] {
            assert_eq!(
                set(&mut world, "dynamic", json!({"max_jobs": bad})).map(|_| ()),
                Err(Rejection::BadRequest(
                    "max_jobs must be a whole number from 1 to 8, or null".into()
                ))
            );
        }
        for body in [json!({"enabled": "yes"}), json!({})] {
            assert_eq!(
                set(&mut world, "dynamic", body).map(|_| ()),
                Err(Rejection::BadRequest("enabled must be boolean".into()))
            );
        }
        assert_eq!(
            set(&mut world, "unknown", json!({"enabled": false})).map(|_| ()),
            Err(Rejection::NotFound)
        );
        // A worker that only has a configured token gets its row on first use.
        set(&mut world, "static", json!({"enabled": false})).expect("created");
        let row = world.view.node("static").expect("a node").to_v1();
        assert_eq!(
            (row["enabled"].clone(), row["revoked"].clone()),
            (json!(false), json!(false))
        );
        assert!(row["created_at"].is_string());
        world
            .run(Command::Node(Cmd::Deregister {
                node_id: "dynamic".into(),
                actor: "operator".into(),
            }))
            .expect("revoked");
        assert_eq!(
            set(&mut world, "dynamic", json!({"enabled": true})).map(|_| ()),
            Err(Rejection::BadRequest(
                "Revoked nodes require a fresh enrollment id".into()
            ))
        );
    }

    #[test]
    fn a_node_cannot_be_revoked_while_it_runs_a_job() {
        let mut world = world();
        enroll(&mut world, "dynamic", json!(["alpha"])).expect("enrolled");
        let step = |status: &str| {
            Step::from_v1(
                &json!({"id": "job", "run_id": "run", "project": "alpha", "status": status, "worker_id": "dynamic"}),
            )
            .expect("a step")
        };
        world.view.put(&step("running"));
        let deregister = |world: &mut World, id: &str| {
            world.run(Command::Node(Cmd::Deregister {
                node_id: id.to_string(),
                actor: "operator".into(),
            }))
        };
        assert_eq!(
            deregister(&mut world, "dynamic").map(|_| ()),
            Err(Rejection::Conflict(
                "Stop new work and wait for active jobs before deregistering".into()
            ))
        );
        world.view.put(&step("succeeded"));
        let done = deregister(&mut world, "dynamic").expect("revoked");
        assert_eq!(kinds(&done), ["node.revoked"]);
        assert_eq!(done.reply, Reply::V1(json!({"ok": true, "revoked": true})));
        let row = world.view.node("dynamic").expect("a node").to_v1();
        assert_eq!(
            (row["enabled"].clone(), row["revoked"].clone()),
            (json!(false), json!(true))
        );
        assert!(row["revoked_at"].is_string());
        assert_eq!(deregister(&mut world, "nope").map(|_| ()), Err(Rejection::NotFound));
        deregister(&mut world, "static").expect("a token-only node is revoked too");
        assert_eq!(
            world.view.node("static").map(|n| n.to_v1()["revoked"].clone()),
            Some(json!(true))
        );
    }

    fn save(world: &mut World, worker: &str, observations: Value) -> Result<Vec<kordlet_types::NewEvent>, Rejection> {
        let events = {
            let mut ctx = world.ctx();
            save_accounts(&mut ctx, worker, &observations)?
        };
        world.view.apply_events(&events);
        Ok(events)
    }

    fn observation(provider: &str, observed: &str, source: &str, name: &str, used: i64) -> Value {
        json!({"provider": provider, "availability": "available", "observed_at": observed, "source": source,
            "limits": [{"name": name, "used_percent": used}]})
    }

    #[test]
    fn a_genuine_account_reading_survives_partial_completion_and_an_unavailable_poll() {
        let mut world = world();
        let observed = v1_timestamp(world.now);
        save(
            &mut world,
            "static",
            json!([observation("codex", &observed, "supported_reader", "week", 12)]),
        )
        .expect("saved");
        save(
            &mut world,
            "static",
            json!([observation("claude", &observed, "harness_stream", "five_hour", 82)]),
        )
        .expect("saved");
        let poll = json!([{"provider": "claude", "availability": "unavailable", "observed_at": v1_timestamp(world.now),
            "reason": "no_reader"}]);
        save(&mut world, "static", poll).expect("saved");
        let values = world.setting("accounts:static").expect("accounts");
        let providers: Vec<&str> = values
            .as_array()
            .map(|a| a.iter().filter_map(|v| v["provider"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(providers, ["codex", "claude"]);
        assert_eq!(values[1]["source"], json!("harness_stream"));
        assert_eq!(values[1]["availability"], json!("available"));
        assert_eq!(values[1]["observed_at"], json!(observed));
        assert!(values[1]["fresh_until"].is_string());
        assert_eq!(values[1]["worker_id"], json!("static"));
        let base = observation("claude", &observed, "harness_stream", "five_hour", 82);
        let mut far = base.clone();
        far["fresh_until"] = json!(v1_timestamp(kordlet_types::TsUs(world.now.0 + 30 * 86_400 * 1_000_000)));
        for (label, bad) in [
            ("source", {
                let mut b = base.clone();
                b["source"] = json!("private-auth-body");
                b
            }),
            ("fresh_until", far),
            ("limits object", {
                let mut b = base.clone();
                b["limits"] = json!({});
                b
            }),
            ("no limits", {
                let mut b = base.clone();
                b["limits"] = json!([]);
                b
            }),
        ] {
            assert!(
                matches!(save(&mut world, "static", json!([bad])), Err(Rejection::BadRequest(_))),
                "{label}"
            );
        }
    }

    #[test]
    fn invalid_quota_metadata_is_not_persisted() {
        let mut world = world();
        let observed = v1_timestamp(world.now);
        for (key, value) in [
            ("used_percent", json!(true)),
            ("used_percent", json!(-1)),
            ("used_percent", json!(101)),
            ("reset_at", json!({"private": "raw"})),
            ("window_minutes", json!("unbounded text")),
            ("window_minutes", json!(-10)),
            ("reset_at", json!(true)),
        ] {
            let mut limit =
                json!({"name": "week", "used_percent": 25, "reset_at": 1_800_000_000, "window_minutes": 10080});
            limit[key] = value.clone();
            let observation =
                json!({"provider": "codex", "availability": "available", "observed_at": observed, "limits": [limit]});
            let result = save(&mut world, "static", json!([observation]));
            assert!(matches!(result, Err(Rejection::BadRequest(_))), "{key} {value}");
        }
        assert_eq!(world.setting("accounts:static"), None);
        for bad in [
            json!({"provider": "other", "availability": "available"}),
            json!("text"),
            json!({"provider": "codex", "availability": "available", "observed_at": "yesterday", "limits": [{"used_percent": 1}]}),
            json!({"provider": "codex", "availability": "unavailable", "observed_at": v1_timestamp(kordlet_types::TsUs(world.now.0 - 7_200_000_000))}),
            json!({"provider": "codex", "availability": "available", "observed_at": observed, "account_ref": "email@example.com", "limits": [{"used_percent": 1}]}),
        ] {
            assert!(save(&mut world, "static", json!([bad.clone()])).is_err(), "{bad}");
        }
        assert!(save(&mut world, "static", json!(vec![json!({}); 9])).is_err());
        assert!(save(&mut world, "static", json!({})).is_err());
        // A reason is redacted and clipped; a pseudonymous account reference is kept.
        let good = json!({"provider": "claude", "availability": "unavailable", "observed_at": observed,
            "reason": format!("Bearer abcdefghijkl {}", "x".repeat(400)), "account_ref": "acct-0123456789abcdef"});
        save(&mut world, "static", json!([good])).expect("saved");
        let stored = world.setting("accounts:static").expect("accounts");
        let reason = stored[0]["reason"].as_str().unwrap_or_default();
        assert!(
            reason.starts_with("Bearer [redacted]") && reason.chars().count() <= 300,
            "{reason}"
        );
        assert_eq!(stored[0]["account_ref"], json!("acct-0123456789abcdef"));
    }

    #[test]
    fn a_worker_may_report_branches_only_for_its_own_enrolled_projects() {
        let mut world = world();
        let preview = json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
            "branches": [{"name": "main", "protected": true}]});
        let body = crate::projects::with_github_preview(
            obj(json!({"github_repo": "owner/repo", "idempotency_key": "k"})),
            preview,
        );
        let id = world
            .answer(Command::Project(crate::command::project::Cmd::Create { body }))
            .expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        world.worker("static", &["alpha", &id], &["codex"]);
        let observed = v1_timestamp(world.now);
        let report = |repo: &str, project: &str| {
            json!({ project: {"repo": repo, "default_branch": "main", "observed_at": observed,
                "branches": [{"name": "main", "protected": true}, {"name": "dev", "protected": false}], "truncated": true}})
        };
        let run = |world: &mut World, value: Value| {
            let events = {
                let mut ctx = world.ctx();
                save_github(&mut ctx, "static", &value)?
            };
            world.view.apply_events(&events);
            Ok::<_, Rejection>(events)
        };
        run(&mut world, report("owner/repo", &id)).expect("saved");
        let saved = world.setting(&format!("github:{id}")).expect("branches");
        assert_eq!(saved["source"], json!("worker_github_api"));
        assert_eq!(saved["worker_id"], json!("static"));
        assert_eq!(saved["truncated"], json!(true));
        assert_eq!(saved["branches"].as_array().map(Vec::len), Some(2));
        let outside = Rejection::Forbidden("GitHub observation is outside worker project scope".to_string());
        assert_eq!(
            run(&mut world, report("other/repo", &id)).map(|_| ()),
            Err(outside.clone())
        );
        assert_eq!(run(&mut world, report("owner/repo", "beta")).map(|_| ()), Err(outside));
        let mut stale = report("owner/repo", &id);
        stale[&id]["observed_at"] = json!(v1_timestamp(kordlet_types::TsUs(world.now.0 - 7_200_000_000)));
        assert!(run(&mut world, stale).is_err());
        let mut bad = report("owner/repo", &id);
        bad[&id]["branches"] = json!([{"name": "x", "protected": "no"}]);
        assert_eq!(
            run(&mut world, bad).map(|_| ()),
            Err(Rejection::BadRequest("Invalid branch".into()))
        );
        assert!(run(&mut world, json!([])).is_err());
    }

    #[test]
    fn a_branch_report_without_a_repository_key_is_a_missing_row_as_in_v1() {
        // `item.get("repo")` treats a missing key like `null`, so a project that names no repository accepts both;
        // v1 then reads `item["repo"]`, which raises a `KeyError` (404) when the key is absent.
        let mut world = World::new(json!({"projects": {"bare": {"authorization": "scope"}}}));
        world.worker("w1", &["bare"], &["codex"]);
        let observed = v1_timestamp(world.now);
        let mut report = json!({"bare": {"default_branch": "main", "observed_at": observed, "branches": []}});
        let mut run = |report: &Value| {
            let mut ctx = world.ctx();
            save_github(&mut ctx, "w1", report)
        };
        assert_eq!(run(&report).map(|_| ()), Err(Rejection::NotFound));
        report["bare"]["repo"] = Value::Null;
        let events = run(&report).expect("a null repository equals no repository");
        assert_eq!(events.len(), 1);
    }

    // DESKTOP-AGENTS-01
    #[test]
    fn the_owner_names_the_agents_with_computer_use_on_a_machine() {
        let mut world = world();
        let set = |world: &mut World, body: Value| {
            world.run(Command::Node(Cmd::Set {
                node_id: "static".into(),
                body: obj(body),
                actor: "operator".into(),
            }))
        };
        let agents = |world: &World| {
            planning_machines(&world.view, &world.config, "alpha", world.now)
                .iter()
                .flat_map(|m| m.desktop.clone())
                .collect::<Vec<_>>()
        };
        assert!(agents(&world).is_empty());
        set(&mut world, json!({"desktop_agents": ["codex", "claude"]})).expect("set");
        assert_eq!(agents(&world), ["codex"], "only an agent the worker offers");
        for wrong in [json!("codex"), json!(["paseo"]), json!([1])] {
            assert!(set(&mut world, json!({"desktop_agents": wrong})).is_err());
        }
        assert!(set(&mut world, json!({"desktop_agents": ["codex"], "enabled": true})).is_err());
        set(&mut world, json!({"desktop_agents": null})).expect("cleared");
        assert!(agents(&world).is_empty());
    }

    #[test]
    fn the_listing_shows_enrolled_registered_and_token_configured_nodes() {
        let mut world = world();
        enroll(&mut world, "dynamic", json!(["alpha"])).expect("enrolled");
        world
            .run(Command::Node(Cmd::Set {
                node_id: "static".into(),
                body: obj(json!({"enabled": false})),
                actor: "operator".into(),
            }))
            .expect("set");
        world
            .run(Command::Node(Cmd::Deregister {
                node_id: "dynamic".into(),
                actor: "operator".into(),
            }))
            .expect("revoked");
        world.worker("walker", &["beta"], &["codex", "claude"]);
        let enrolled: Vec<_> = ["dynamic", "static"]
            .iter()
            .filter_map(|id| world.view.node(id))
            .collect();
        let listed = list(&world.view, &world.config, world.now, &enrolled).expect("listed");
        let nodes = listed["nodes"].as_array().cloned().unwrap_or_default();
        let ids: Vec<&str> = nodes.iter().filter_map(|n| n["id"].as_str()).collect();
        assert_eq!(ids, ["dynamic", "static", "walker"]);
        assert_eq!(nodes[0]["status"], json!("revoked"));
        assert_eq!(nodes[0]["enabled"], json!(false));
        assert_eq!(nodes[0]["online"], json!(false));
        assert_eq!(nodes[1]["status"], json!("disabled"));
        assert_eq!(nodes[1]["online"], json!(true));
        assert_eq!(nodes[1]["projects"], json!(["alpha"]));
        assert_eq!(nodes[2]["status"], json!("enabled"));
        assert_eq!(nodes[2]["enabled"], json!(true));
        assert_eq!(nodes[2]["harnesses"], json!(["codex", "claude"]));
        assert!(nodes[1]["last_seen"].is_number());
        assert_eq!(nodes[2]["active_jobs"], json!(0));
    }
}
