//! Translating v1's configuration files into `kordlet.toml` and the worker's TOML (`ARCHITECTURE.md` 11.3).
//!
//! [`translate`] reads a v1 `controller.json` that has been parsed into a JSON value and answers the document that
//! `kordlet controller --config` reads; [`translate_worker`] does the same for a v1 `worker.json`. Both are pure: they
//! never read or write a file and never edit their source. A v1 file refers to its secrets by path (`token_file`,
//! `key_file`, `github_token_file`, the TLS files), and so does the translation: the paths are carried over, the
//! files are neither read nor copied. A relative path keeps its text unless the caller gives a base directory, in
//! which case it is made absolute against it, as v1 resolves a path against the directory of its configuration file.
//!
//! Where `kordlet.toml` has no place for a v1 key, the key is kept verbatim in the `[passthrough]` table and listed in
//! [`KordletToml::passthrough`], so nothing is lost and the owner sees what the Rust controller does not read. TOML
//! has no null: a `null` member is left out (v1 reads `null` as absent) and listed in [`KordletToml::dropped_nulls`],
//! and a `null` inside an array is an error. No message of this module names a value.
//!
//! The layout this module writes is the schema of `crates/kordlet-cli/src/config.rs`; a test in that crate parses
//! every translation under the strict schema.

use std::path::Path;

use serde_json::{Map, Value};

/// The schema version of the documents this module writes.
pub const SCHEMA: i64 = 1;

/// The name of the table that keeps what the schema has no place for.
pub const PASSTHROUGH: &str = "passthrough";

/// The top-level keys of v1's `controller.json` that the deciders read, kept verbatim in `[policy]`.
pub const POLICY_KEYS: &[&str] = &[
    "app_projects",
    "app_projects_home",
    "default_project",
    "evidence_answer_workers",
    "execution_settings",
    "github_connections",
    "history_worker_projects",
    "hub_intake",
    "jev",
    "min_free_disk_gb",
    "private_history",
    "project_management",
    "release",
    "router",
    "runtime_preflight",
    "session_history",
    "usage",
];

/// The keys of a v1 project policy (`R:kordlet-core-state` section 11).
pub const PROJECT_KEYS: &[&str] = &[
    "allowed_harnesses",
    "auto_deploy",
    "auto_install_dependencies",
    "auto_merge",
    "authorization",
    "base_ref",
    "capture",
    "ci_autofix",
    "completion_action",
    "default_branch",
    "default_target_branch",
    "deploy_commands",
    "deploy_worker",
    "direct_push",
    "environments",
    "evidence_globs",
    "failover_harnesses",
    "github_cli",
    "github_cli_fallback",
    "github_repo",
    "github_token_file",
    "health_commit_field",
    "health_url",
    "history_directories",
    "history_only",
    "hub_resource",
    "implement_timeout_s",
    "managed",
    "max_attempts",
    "max_parallel",
    "max_repairs",
    "merge_branches",
    "merge_commands",
    "merge_enabled",
    "merge_policy",
    "merge_worker",
    "model",
    "name",
    "observe_commands",
    "observe_ttl_s",
    "parallel_steps",
    "permission_mode",
    "planner_harness",
    "reasoning_effort",
    "recovery",
    "repair_harness",
    "repo_url",
    "review_harness",
    "selected_workers",
    "source_sync",
    "stage_workers",
    "test_commands",
    "timeout_s",
    "workflow_effects",
];

/// The keys of v1's `worker.json` that the worker reads.
pub const WORKER_KEYS: &[&str] = &[
    "allow_insecure_http",
    "app_projects",
    "app_projects_home",
    "app_worktree_retention_hours",
    "auto_update",
    "capacity",
    "ca_file",
    "controller",
    "evidence_answers",
    "execution_settings",
    "harnesses",
    "hub",
    "id",
    "interactive_lane",
    "job_worktree_retention_hours",
    "machine",
    "min_free_disk_gb",
    "poll_s",
    "private_history",
    "projects",
    "runtime_preflight",
    "state_dir",
    "token_file",
    "usage",
    "worktree_dir",
];

/// The keys of v1's `auth` object.
const AUTH_KEYS: &[&str] = &["enabled", "origin", "rp_id", "rp_name", "session_days"];

/// A translated document and what the translation had to leave aside.
#[derive(Debug, Clone, PartialEq)]
pub struct KordletToml {
    /// The document.
    pub table: toml::Table,
    /// Dotted paths of the v1 keys that were kept verbatim under `[passthrough]`.
    pub passthrough: Vec<String>,
    /// Dotted paths of `null` members that were left out.
    pub dropped_nulls: Vec<String>,
}

impl KordletToml {
    /// The document as TOML text, with a first line that says where it came from.
    pub fn to_toml_string(&self, source: &str) -> Result<String, TranslateError> {
        let body = toml::to_string_pretty(&self.table).map_err(|e| TranslateError::Render(e.to_string()))?;
        Ok(format!(
            "# Translated from a v1 {source}. Review it before use; the source file was not changed.\n{body}"
        ))
    }
}

/// Why a v1 file could not be translated. No variant carries a value from the file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TranslateError {
    /// The document is not a JSON object.
    #[error("the v1 {0} must be a JSON object")]
    NotAnObject(&'static str),
    /// A key the target needs is missing.
    #[error("the v1 file has no {0}")]
    Missing(String),
    /// A key has a value of the wrong kind.
    #[error("{path} must be {expected}")]
    Invalid { path: String, expected: &'static str },
    /// A value TOML cannot hold.
    #[error("{0} cannot be written as TOML")]
    Unrepresentable(String),
    /// The document could not be rendered.
    #[error("the translation could not be rendered: {0}")]
    Render(String),
}

struct Cx<'a> {
    base: Option<&'a Path>,
    passthrough: Vec<String>,
    nulls: Vec<String>,
}

impl Cx<'_> {
    fn path(&self, text: &str) -> String {
        match self.base {
            Some(base) if Path::new(text).is_relative() => base.join(text).to_string_lossy().into_owned(),
            _ => text.to_string(),
        }
    }
}

fn invalid(path: &str, expected: &'static str) -> TranslateError {
    TranslateError::Invalid {
        path: path.to_string(),
        expected,
    }
}

/// `value` as TOML, or `None` for a `null` (recorded as dropped).
fn to_toml(value: &Value, path: &str, cx: &mut Cx<'_>) -> Result<Option<toml::Value>, TranslateError> {
    Ok(Some(match value {
        Value::Null => {
            cx.nulls.push(path.to_string());
            return Ok(None);
        }
        Value::Bool(b) => toml::Value::Boolean(*b),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => toml::Value::Integer(i),
            (None, Some(f)) if n.is_f64() && f.is_finite() => toml::Value::Float(f),
            _ => return Err(TranslateError::Unrepresentable(path.to_string())),
        },
        Value::String(s) => toml::Value::String(s.clone()),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                let here = format!("{path}[{i}]");
                match to_toml(item, &here, cx)? {
                    Some(v) => out.push(v),
                    None => return Err(TranslateError::Unrepresentable(here)),
                }
            }
            toml::Value::Array(out)
        }
        Value::Object(map) => toml::Value::Table(table_of(map, path, cx)?),
    }))
}

fn table_of(map: &Map<String, Value>, path: &str, cx: &mut Cx<'_>) -> Result<toml::Table, TranslateError> {
    let mut table = toml::Table::new();
    for (key, value) in map {
        let here = format!("{path}.{key}");
        if let Some(v) = to_toml(value, &here, cx)? {
            table.insert(key.clone(), v);
        }
    }
    Ok(table)
}

/// Sets `table[key]` from `value` unless it is `null`.
fn put(table: &mut toml::Table, key: &str, value: &Value, path: &str, cx: &mut Cx<'_>) -> Result<(), TranslateError> {
    if let Some(v) = to_toml(value, path, cx)? {
        table.insert(key.to_string(), v);
    }
    Ok(())
}

/// Sets `table[key]` to a path value, made absolute against the base when there is one.
fn put_path(
    table: &mut toml::Table,
    key: &str,
    value: &Value,
    path: &str,
    cx: &mut Cx<'_>,
) -> Result<(), TranslateError> {
    match value {
        Value::Null => {
            cx.nulls.push(path.to_string());
            Ok(())
        }
        Value::String(s) if !s.is_empty() => {
            let resolved = cx.path(s);
            table.insert(key.to_string(), toml::Value::String(resolved));
            Ok(())
        }
        _ => Err(invalid(path, "a path")),
    }
}

fn sub_table<'t>(table: &'t mut toml::Table, key: &str) -> &'t mut toml::Table {
    let entry = table
        .entry(key.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    match entry {
        toml::Value::Table(t) => t,
        // The keys this module nests under are ones it created itself.
        other => {
            *other = toml::Value::Table(toml::Table::new());
            match other {
                toml::Value::Table(t) => t,
                _ => unreachable!("a table was just stored"),
            }
        }
    }
}

fn keep(
    root: &mut toml::Table,
    path: &[&str],
    key: &str,
    value: &Value,
    cx: &mut Cx<'_>,
) -> Result<(), TranslateError> {
    let mut at = sub_table(root, PASSTHROUGH);
    for part in path {
        at = sub_table(at, part);
    }
    let dotted = if path.is_empty() {
        key.to_string()
    } else {
        format!("{}.{key}", path.join("."))
    };
    if let Some(v) = to_toml(value, &dotted, cx)? {
        at.insert(key.to_string(), v);
        cx.passthrough.push(dotted);
    }
    Ok(())
}

fn object<'v>(value: &'v Value, path: &str) -> Result<&'v Map<String, Value>, TranslateError> {
    value.as_object().ok_or_else(|| invalid(path, "an object"))
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Translates a v1 `controller.json` (already parsed) into the document `kordlet controller --config` reads.
/// Relative paths keep their text.
pub fn translate(controller: &Value) -> Result<KordletToml, TranslateError> {
    translate_in(controller, None)
}

/// [`translate`], with relative paths made absolute against `base` (the directory of the v1 file).
pub fn translate_in(controller: &Value, base: Option<&Path>) -> Result<KordletToml, TranslateError> {
    let root = controller
        .as_object()
        .ok_or(TranslateError::NotAnObject("controller.json"))?;
    let mut cx = Cx {
        base,
        passthrough: Vec::new(),
        nulls: Vec::new(),
    };
    let mut doc = toml::Table::new();
    doc.insert("schema".into(), toml::Value::Integer(SCHEMA));

    let mut server = toml::Table::new();
    if let Some(host) = root.get("host").filter(|v| !v.is_null()) {
        let host = host.as_str().ok_or_else(|| invalid("host", "a string"))?;
        server.insert("host".into(), toml::Value::String(host.to_string()));
        if !loopback(host) {
            // v1 served any address in plain text; the new default refuses it until the owner says so.
            server.insert("listen_beyond_loopback".into(), toml::Value::Boolean(true));
        }
    }
    if let Some(port) = root.get("port").filter(|v| !v.is_null()) {
        put(&mut server, "port", port, "port", &mut cx)?;
    }
    if let Some(dir) = root.get("data_dir") {
        put_path(&mut server, "data_dir", dir, "data_dir", &mut cx)?;
    }
    if let Some(listener) = root.get("worker_listener").filter(|v| !v.is_null()) {
        let map = object(listener, "worker_listener")?;
        let mut out = toml::Table::new();
        for key in ["host", "port", "cert_file", "key_file"] {
            let here = format!("worker_listener.{key}");
            let value = map.get(key).ok_or_else(|| TranslateError::Missing(here.clone()))?;
            if key.ends_with("_file") {
                put_path(&mut out, key, value, &here, &mut cx)?;
            } else {
                put(&mut out, key, value, &here, &mut cx)?;
            }
        }
        for (key, value) in map {
            if !["host", "port", "cert_file", "key_file"].contains(&key.as_str()) {
                keep(&mut doc, &["worker_listener"], key, value, &mut cx)?;
            }
        }
        server.insert("worker_listener".into(), toml::Value::Table(out));
    }
    if !server.is_empty() {
        doc.insert("server".into(), toml::Value::Table(server));
    }

    let token = root
        .get("token_file")
        .filter(|v| !v.is_null())
        .ok_or_else(|| TranslateError::Missing("token_file".to_string()))?;
    let secrets = sub_table(&mut doc, "secrets");
    put_path(secrets, "admin_token_file", token, "token_file", &mut cx)?;

    if let Some(tokens) = root.get("worker_tokens").filter(|v| !v.is_null()) {
        for (id, path) in object(tokens, "worker_tokens")? {
            let here = format!("worker_tokens.{id}");
            let entry = sub_table(sub_table(&mut doc, "workers"), id);
            put_path(entry, "token_file", path, &here, &mut cx)?;
        }
    }
    if let Some(allowed) = root.get("worker_projects").filter(|v| !v.is_null()) {
        for (id, projects) in object(allowed, "worker_projects")? {
            let here = format!("worker_projects.{id}");
            if projects.is_null() {
                cx.nulls.push(here);
                continue;
            }
            let entry = sub_table(sub_table(&mut doc, "workers"), id);
            put(entry, "projects", projects, &here, &mut cx)?;
        }
    }
    if let Some(brains) = root.get("brain_tokens").filter(|v| !v.is_null()) {
        for (name, settings) in object(brains, "brain_tokens")? {
            let here = format!("brain_tokens.{name}");
            let map = object(settings, &here)?;
            let entry = sub_table(sub_table(&mut doc, "brains"), name);
            let file = map
                .get("token_file")
                .ok_or_else(|| TranslateError::Missing(format!("{here}.token_file")))?;
            put_path(entry, "token_file", file, &format!("{here}.token_file"), &mut cx)?;
            for key in ["scopes", "projects"] {
                if let Some(v) = map.get(key) {
                    put(entry, key, v, &format!("{here}.{key}"), &mut cx)?;
                }
            }
            for (key, value) in map {
                if !["token_file", "scopes", "projects"].contains(&key.as_str()) {
                    keep(&mut doc, &["brains", name], key, value, &mut cx)?;
                }
            }
        }
    }
    if let Some(auth) = root.get("auth").filter(|v| !v.is_null()) {
        let map = object(auth, "auth")?;
        let mut out = toml::Table::new();
        for (key, value) in map {
            if AUTH_KEYS.contains(&key.as_str()) {
                put(&mut out, key, value, &format!("auth.{key}"), &mut cx)?;
            } else {
                keep(&mut doc, &["auth"], key, value, &mut cx)?;
            }
        }
        doc.insert("auth".into(), toml::Value::Table(out));
    }
    if let Some(projects) = root.get("projects").filter(|v| !v.is_null()) {
        let mut out = toml::Table::new();
        for (id, policy) in object(projects, "projects")? {
            let here = format!("projects.{id}");
            let map = object(policy, &here)?;
            let mut entry = toml::Table::new();
            for (key, value) in map {
                let at = format!("{here}.{key}");
                if key == "github_token_file" {
                    put_path(&mut entry, key, value, &at, &mut cx)?;
                } else if PROJECT_KEYS.contains(&key.as_str()) {
                    put(&mut entry, key, value, &at, &mut cx)?;
                } else {
                    keep(&mut doc, &["projects", id], key, value, &mut cx)?;
                }
            }
            out.insert(id.clone(), toml::Value::Table(entry));
        }
        doc.insert("projects".into(), toml::Value::Table(out));
    }
    for (key, value) in root {
        match key.as_str() {
            "host" | "port" | "data_dir" | "worker_listener" | "token_file" | "worker_tokens" | "worker_projects"
            | "brain_tokens" | "auth" | "projects" => {}
            k if POLICY_KEYS.contains(&k) => {
                let value = if matches!(k, "router" | "jev") {
                    with_key_paths(value, &cx)
                } else {
                    value.clone()
                };
                if let Some(v) = to_toml(&value, k, &mut cx)? {
                    sub_table(&mut doc, "policy").insert(k.to_string(), v);
                }
            }
            _ => keep(&mut doc, &[], key, value, &mut cx)?,
        }
    }
    if doc
        .get(PASSTHROUGH)
        .is_some_and(|v| v.as_table().is_some_and(toml::Table::is_empty))
    {
        doc.remove(PASSTHROUGH);
    }
    Ok(KordletToml {
        table: doc,
        passthrough: cx.passthrough,
        dropped_nulls: cx.nulls,
    })
}

/// A copy of a `router` or `jev` object with its `key_file` paths (also those of `endpoint_options`) made absolute.
fn with_key_paths(value: &Value, cx: &Cx<'_>) -> Value {
    let Value::Object(map) = value else {
        return value.clone();
    };
    let mut out = map.clone();
    if let Some(Value::String(path)) = out.get("key_file") {
        let resolved = cx.path(path);
        out.insert("key_file".into(), Value::String(resolved));
    }
    if let Some(Value::Object(options)) = out.get_mut("endpoint_options") {
        for option in options.values_mut() {
            if let Value::Object(entry) = option
                && let Some(Value::String(path)) = entry.get("key_file")
            {
                let resolved = cx.path(path);
                entry.insert("key_file".into(), Value::String(resolved));
            }
        }
    }
    Value::Object(out)
}

/// Translates a v1 `worker.json` (already parsed) into the worker's TOML. The keys keep v1's names and nesting;
/// `token_file`, `state_dir`, `worktree_dir`, `ca_file`, project roots and harness binaries are paths and follow the
/// same rule as in [`translate_in`].
pub fn translate_worker(worker: &Value) -> Result<KordletToml, TranslateError> {
    translate_worker_in(worker, None)
}

/// [`translate_worker`], with relative paths made absolute against `base`.
pub fn translate_worker_in(worker: &Value, base: Option<&Path>) -> Result<KordletToml, TranslateError> {
    let root = worker.as_object().ok_or(TranslateError::NotAnObject("worker.json"))?;
    let mut cx = Cx {
        base,
        passthrough: Vec::new(),
        nulls: Vec::new(),
    };
    let mut doc = toml::Table::new();
    doc.insert("schema".into(), toml::Value::Integer(SCHEMA));
    for key in ["id", "controller", "token_file"] {
        if root.get(key).is_none_or(Value::is_null) {
            return Err(TranslateError::Missing(key.to_string()));
        }
    }
    for (key, value) in root {
        if !WORKER_KEYS.contains(&key.as_str()) {
            keep(&mut doc, &[], key, value, &mut cx)?;
            continue;
        }
        match key.as_str() {
            "token_file" | "state_dir" | "worktree_dir" | "ca_file" => {
                put_path(&mut doc, key, value, key, &mut cx)?;
            }
            "projects" => {
                let mut out = toml::Table::new();
                for (id, project) in object(value, "projects")? {
                    let here = format!("projects.{id}");
                    let mut entry = toml::Table::new();
                    for (k, v) in object(project, &here)? {
                        let at = format!("{here}.{k}");
                        if k == "root" {
                            put_path(&mut entry, k, v, &at, &mut cx)?;
                        } else {
                            put(&mut entry, k, v, &at, &mut cx)?;
                        }
                    }
                    out.insert(id.clone(), toml::Value::Table(entry));
                }
                doc.insert("projects".into(), toml::Value::Table(out));
            }
            "harnesses" => {
                let mut out = toml::Table::new();
                for (name, harness) in object(value, "harnesses")? {
                    let here = format!("harnesses.{name}");
                    let mut entry = toml::Table::new();
                    for (k, v) in object(harness, &here)? {
                        let at = format!("{here}.{k}");
                        if k == "binary" {
                            put_path(&mut entry, k, v, &at, &mut cx)?;
                        } else {
                            put(&mut entry, k, v, &at, &mut cx)?;
                        }
                    }
                    out.insert(name.clone(), toml::Value::Table(entry));
                }
                doc.insert("harnesses".into(), toml::Value::Table(out));
            }
            _ => put(&mut doc, key, value, key, &mut cx)?,
        }
    }
    Ok(KordletToml {
        table: doc,
        passthrough: cx.passthrough,
        dropped_nulls: cx.nulls,
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn text(doc: &KordletToml) -> String {
        doc.to_toml_string("controller.json").expect("renders")
    }

    #[test]
    fn a_controller_file_keeps_its_secrets_by_reference() {
        let source = json!({
            "host": "127.0.0.1", "port": 8787, "data_dir": "data", "token_file": "keys/controller.key",
            "worker_tokens": {"worker-1": "keys/w1.key"},
            "worker_projects": {"worker-1": ["demo"], "worker-2": []},
            "brain_tokens": {"planner": {"token_file": "keys/p.key", "scopes": ["runs:read"], "projects": ["demo"]}},
            "projects": {"demo": {"authorization": "Fixture scope", "github_token_file": "keys/gh.key"}},
        });
        let doc = translate(&source).expect("translates");
        let t = &doc.table;
        assert_eq!(t["schema"].as_integer(), Some(1));
        assert_eq!(t["server"]["data_dir"].as_str(), Some("data"));
        assert_eq!(t["secrets"]["admin_token_file"].as_str(), Some("keys/controller.key"));
        assert_eq!(t["workers"]["worker-1"]["token_file"].as_str(), Some("keys/w1.key"));
        assert_eq!(t["workers"]["worker-1"]["projects"].as_array().map(Vec::len), Some(1));
        assert!(t["workers"]["worker-2"].get("token_file").is_none());
        assert_eq!(t["brains"]["planner"]["token_file"].as_str(), Some("keys/p.key"));
        assert_eq!(t["projects"]["demo"]["github_token_file"].as_str(), Some("keys/gh.key"));
        assert!(doc.passthrough.is_empty() && doc.dropped_nulls.is_empty());
        assert!(text(&doc).starts_with("# Translated from a v1 controller.json."));
    }

    #[test]
    fn relative_paths_follow_the_base_directory_when_there_is_one() {
        let source = json!({"token_file": "keys/c.key", "data_dir": "/abs/data", "router": {"key_file": "k/r.key",
            "endpoint_options": {"https://example.com/x": {"key_file": "k/e.key"}}}});
        let doc = translate_in(&source, Some(Path::new("/etc/hub"))).expect("translates");
        let t = &doc.table;
        assert_eq!(
            Path::new(t["secrets"]["admin_token_file"].as_str().unwrap()),
            Path::new("/etc/hub").join("keys/c.key")
        );
        assert_eq!(t["server"]["data_dir"].as_str(), Some("/abs/data"));
        assert_eq!(
            Path::new(t["policy"]["router"]["key_file"].as_str().unwrap()),
            Path::new("/etc/hub").join("k/r.key")
        );
        let option = &t["policy"]["router"]["endpoint_options"]["https://example.com/x"];
        assert_eq!(
            Path::new(option["key_file"].as_str().unwrap()),
            Path::new("/etc/hub").join("k/e.key")
        );
    }

    #[test]
    fn unknown_keys_are_kept_and_reported_without_their_values() {
        let source = json!({"token_file": "k", "future_feature": {"secret_looking": "CANARY-VALUE"},
            "auth": {"enabled": true, "extra": 1},
            "projects": {"demo": {"authorization": "x", "invented": [1, 2]}},
            "brain_tokens": {"planner": {"token_file": "p", "note": "n"}}});
        let doc = translate(&source).expect("translates");
        let mut kept = doc.passthrough.clone();
        kept.sort();
        assert_eq!(
            kept,
            [
                "auth.extra",
                "brains.planner.note",
                "future_feature",
                "projects.demo.invented"
            ]
        );
        assert!(
            doc.table[PASSTHROUGH]["future_feature"]["secret_looking"]
                .as_str()
                .is_some()
        );
        assert!(doc.table["projects"]["demo"].get("invented").is_none());
        assert!(doc.table["auth"].get("extra").is_none());
    }

    #[test]
    fn nulls_are_left_out_and_a_null_in_an_array_is_refused() {
        let source = json!({"token_file": "k", "default_project": null, "projects": {"demo": {"authorization": "x",
            "health_url": null}}});
        let doc = translate(&source).expect("translates");
        assert!(doc.table.get("policy").is_none());
        assert!(doc.table["projects"]["demo"].get("health_url").is_none());
        assert!(doc.dropped_nulls.contains(&"default_project".to_string()));
        assert!(doc.dropped_nulls.contains(&"projects.demo.health_url".to_string()));
        let bad = json!({"token_file": "k", "evidence_answer_workers": ["a", null]});
        assert_eq!(
            translate(&bad),
            Err(TranslateError::Unrepresentable(
                "evidence_answer_workers[1]".to_string()
            ))
        );
    }

    #[test]
    fn an_address_beyond_loopback_is_made_explicit() {
        let doc = translate(&json!({"token_file": "k", "host": "0.0.0.0"})).expect("translates");
        assert_eq!(doc.table["server"]["listen_beyond_loopback"].as_bool(), Some(true));
        let doc = translate(&json!({"token_file": "k", "host": "127.0.0.1"})).expect("translates");
        assert!(doc.table["server"].get("listen_beyond_loopback").is_none());
    }

    #[test]
    fn a_controller_file_needs_a_token_and_an_object() {
        assert_eq!(
            translate(&json!({"host": "127.0.0.1"})),
            Err(TranslateError::Missing("token_file".to_string()))
        );
        assert_eq!(
            translate(&json!([1])),
            Err(TranslateError::NotAnObject("controller.json"))
        );
        assert!(matches!(
            translate(&json!({"token_file": "k", "worker_listener": {"host": "0.0.0.0"}})),
            Err(TranslateError::Missing(path)) if path == "worker_listener.port"
        ));
    }

    #[test]
    fn errors_never_name_a_value() {
        let err = translate(&json!({"token_file": "k", "worker_tokens": {"w": 7}})).unwrap_err();
        assert!(!err.to_string().contains('7'), "{err}");
        let err = translate(&json!({"token_file": ["CANARY-VALUE"]})).unwrap_err();
        assert!(!err.to_string().contains("CANARY"), "{err}");
    }

    #[test]
    fn a_worker_file_keeps_its_names_and_nesting() {
        let source = json!({"id": "worker-1", "machine": "host-a", "controller": "http://127.0.0.1:8787",
            "token_file": "keys/w.key", "poll_s": 3, "capacity": 1,
            "harnesses": {"codex": {"binary": "/usr/bin/codex"}},
            "projects": {"demo": {"root": "repos/demo", "test_commands": [["@python", "-m", "unittest"]]}},
            "hub": {"launcher": ["x"], "agent_id": "a"}, "unknown_key": true});
        let doc = translate_worker_in(&source, Some(Path::new("/srv/w"))).expect("translates");
        let t = &doc.table;
        assert_eq!(t["id"].as_str(), Some("worker-1"));
        assert_eq!(
            Path::new(t["token_file"].as_str().unwrap()),
            Path::new("/srv/w").join("keys/w.key")
        );
        assert_eq!(t["harnesses"]["codex"]["binary"].as_str(), Some("/usr/bin/codex"));
        assert_eq!(
            Path::new(t["projects"]["demo"]["root"].as_str().unwrap()),
            Path::new("/srv/w").join("repos/demo")
        );
        assert_eq!(t["projects"]["demo"]["test_commands"][0][0].as_str(), Some("@python"));
        assert_eq!(doc.passthrough, ["unknown_key"]);
        assert_eq!(t[PASSTHROUGH]["unknown_key"].as_bool(), Some(true));
        assert!(matches!(translate_worker(&json!({"id": "w"})), Err(TranslateError::Missing(k)) if k == "controller"));
    }

    #[test]
    fn the_translation_does_not_change_its_source() {
        let source = json!({"token_file": "k", "projects": {"demo": {"authorization": "x"}}, "extra": [1, {"a": 2}]});
        let before = source.clone();
        let _ = translate(&source).expect("translates");
        assert_eq!(source, before);
    }
}
