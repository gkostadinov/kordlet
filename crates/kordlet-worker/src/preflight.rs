//! Runtime preflight: selects an existing compatible Node.js and Python for a job's trusted commands.
//!
//! Nothing is installed, no profile is edited and no project code runs. Only owner settings (never job or model
//! fields) supply `node_path` / `python_path` pins or candidate `*_paths` / `*_roots`. Node and npm range checks run
//! the installed npm's own `semver` over JSON data on stdin, never over code. Python constraints are evaluated here.
//! A ready result only changes the per-job environment (`PATH`) and the argv of known tools.
//!
//! Ported from `swarmhub/runtime_preflight.py:1-673` and `_prepare_runtime` (`swarmhub/worker.py:1325-1343`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_targets::worktree::deps::{
    self, Channel, CommandExec, CommandRequest, DependencyError, ExecError, file_bytes, package_roots, resolve, which,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::execute::command_stage::{StageError, expand_command};

pub const MAX_CANDIDATES: usize = 24;
pub const MAX_RANGES: usize = 128;
const NODE_PROBE: &str = "JSON.stringify({version:process.versions.node,arch:process.arch,platform:process.platform})";
const PYTHON_PROBE: &str = "import sys,platform,json,importlib.util;print(json.dumps({\"version\":\".\".join(map(str,sys.version_info[:3])), \"arch\":platform.machine(),\"platform\":sys.platform,\"venv\":importlib.util.find_spec(\"venv\") is not None,\"ensurepip\":importlib.util.find_spec(\"ensurepip\") is not None}))";
const SEMVER: &str = r#"const fs=require('node:fs'),s=require(process.argv[1]);
const q=JSON.parse(fs.readFileSync(0,'utf8'));
function analyze(rs){
  let states=[''],limited=false;
  for(const r of rs){
    const next=new Set();
    for(const old of states)for(const clause of new s.Range(r).set){
      const joined=[...new Set((old+' '+clause.map(c=>c.value).join(' ')).trim().split(/\s+/))].sort().join(' ');
      const low=s.minVersion(joined);
      if(low && [low.version,low.version.split('-')[0]].some(v=>rs.every(x=>s.satisfies(v,x))))next.add(joined);
      else if(low && s.satisfies(low,joined))next.add(joined);
      if(next.size>128){limited=true;break;}
    }
    if(limited)return {contradictory:false,limited:true};
    states=[...next];if(!states.length)return {contradictory:true,limited:false};
  }
  // A prerelease admitted by a combined range must also satisfy every original.
  const possible=states.some(r=>{const v=s.minVersion(r);return v && [v.version,v.version.split('-')[0]].some(x=>rs.every(a=>s.satisfies(x,a)))});
  return {contradictory:!possible,limited:false};
}
try{
 const all=[...q.node,...q.npm,...(q.npm_node?[q.npm_node]:[])];
 if(all.some(r=>typeof r!=='string'||r.length>256||s.validRange(r)===null))throw Error();
 console.log(JSON.stringify({valid:true,node:analyze(q.node),npm:analyze(q.npm),
   compatible:q.node.every(r=>s.satisfies(q.node_version,r))&&(!q.npm_node||s.satisfies(q.node_version,q.npm_node)),
   npm_compatible:q.npm.every(r=>s.satisfies(q.npm_version,r))}));
}catch{console.log(JSON.stringify({valid:false}));}
"#;
/// The tools the runtime preflight selects itself, from candidate paths and pins, rather than from `PATH`.
pub const KNOWN_TOOLS: &[&str] = &["node", "npm", "npx", "corepack", "pnpm", "yarn", "python"];

/// A preflight finding: a reason code and its category (`configuration` or `runtime`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct PreflightError {
    pub reason: String,
    pub category: String,
}

fn cfg(reason: &str) -> PreflightError {
    PreflightError {
        reason: reason.into(),
        category: "configuration".into(),
    }
}

fn rt(reason: &str) -> PreflightError {
    PreflightError {
        reason: reason.into(),
        category: "runtime".into(),
    }
}

// --------------------------------------------------------------------------------------------- versions and ranges

/// Parses `v?X.Y.Z[-pre][+build]` (each number at most five digits) into its three numbers.
pub fn parse_version(value: &str) -> Option<(u32, u32, u32)> {
    let v = value.strip_prefix('v').unwrap_or(value);
    let (rest, build) = match v.find('+') {
        Some(i) => (&v[..i], Some(&v[i + 1..])),
        None => (v, None),
    };
    let (core, pre) = match rest.find('-') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let label_ok =
        |s: &str| (1..=80).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if pre.is_some_and(|p| !label_ok(p)) || build.is_some_and(|b| !label_ok(b)) {
        return None;
    }
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some((parts[0].parse().ok()?, parts[1].parse().ok()?, parts[2].parse().ok()?))
}

/// One clause of a Python constraint: operator, version, `.*` wildcard, written with two parts.
type Term = (String, (u32, u32, u32), bool, bool);

fn python_terms(expression: &str) -> Result<Vec<Term>, PreflightError> {
    let mut terms = Vec::new();
    for token in expression.split(',') {
        let t = token.trim();
        let op = [">=", "<=", "==", "!=", "~=", ">", "<"]
            .into_iter()
            .find(|op| t.starts_with(op));
        let Some(op) = op else {
            return Err(cfg("python_constraint_unsupported"));
        };
        let rest = t[op.len()..].trim_start();
        let parts: Vec<&str> = rest.split('.').collect();
        let num = |s: &str| (1..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
        if !(2..=3).contains(&parts.len()) || !num(parts[0]) || !num(parts[1]) {
            return Err(cfg("python_constraint_unsupported"));
        }
        let patch = parts.get(2).copied();
        if patch.is_some_and(|p| p != "*" && !num(p)) {
            return Err(cfg("python_constraint_unsupported"));
        }
        let wildcard = patch == Some("*");
        if wildcard && op != "==" && op != "!=" {
            return Err(cfg("python_constraint_unsupported"));
        }
        let p = patch.filter(|p| *p != "*").map(|p| p.parse().unwrap_or(0)).unwrap_or(0);
        let version = (parts[0].parse().unwrap_or(0), parts[1].parse().unwrap_or(0), p);
        terms.push((op.to_string(), version, wildcard, patch.is_none()));
    }
    Ok(terms)
}

/// Whether a Python version satisfies every constraint (v1 `python_satisfies`). An unsupported constraint is an
/// error; an unparsable version is `false`.
pub fn python_satisfies(version: &str, ranges: &[String]) -> Result<bool, PreflightError> {
    let Some(current) = parse_version(version) else {
        return Ok(false);
    };
    for expression in ranges {
        for (op, target, wildcard, two_parts) in python_terms(expression)? {
            let equal = if wildcard {
                (current.0, current.1) == (target.0, target.1)
            } else {
                current == target
            };
            let fails = match op.as_str() {
                "==" => !equal,
                "!=" => equal,
                ">=" => current < target,
                ">" => current <= target,
                "<=" => current > target,
                "<" => current >= target,
                _ => {
                    let upper = if two_parts {
                        (target.0 + 1, 0, 0)
                    } else {
                        (target.0, target.1 + 1, 0)
                    };
                    !(target <= current && current < upper)
                }
            };
            if fails {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether any version satisfies the constraints; they change truth only at discrete boundaries.
pub fn python_possible(ranges: &[String]) -> Result<bool, PreflightError> {
    let mut candidates: BTreeSet<(u32, u32, u32)> = [(0, 0, 0), (3, 10, 0)].into();
    for expression in ranges {
        for (_, (a, b, c), _, _) in python_terms(expression)? {
            candidates.extend([(a, b, c), (a, b, c + 1), (a, b + 1, 0), (a + 1, 0, 0)]);
        }
    }
    for (a, b, c) in candidates {
        if python_satisfies(&format!("{a}.{b}.{c}"), ranges)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Two different exact versions among the ranges.
pub fn exact_conflicts(ranges: &[String]) -> bool {
    let exact: BTreeSet<&str> = ranges
        .iter()
        .filter(|r| parse_version(r).is_some())
        .map(|r| {
            let r = r.strip_prefix('v').unwrap_or(r);
            r.split('+').next().unwrap_or(r)
        })
        .collect();
    exact.len() > 1
}

fn range(value: &Value) -> Result<String, PreflightError> {
    match value {
        Value::String(s) if !s.trim().is_empty() && s.chars().count() <= 256 && !s.chars().any(|c| (c as u32) < 32) => {
            Ok(s.trim().to_string())
        }
        _ => Err(cfg("project_engine_invalid")),
    }
}

fn range_text(s: &str) -> Result<String, PreflightError> {
    range(&Value::String(s.to_string()))
}

/// The tool a command names: the file name, lowercased, without `.cmd`, `.exe` or `.bat`; `python` for `@python` and
/// `pythonX[.Y]`.
pub fn tool(value: &str) -> String {
    let name = value.replace('\\', "/");
    let mut name = name.rsplit('/').next().unwrap_or_default().to_lowercase();
    for suffix in [".cmd", ".exe", ".bat"] {
        if let Some(stripped) = name.strip_suffix(suffix) {
            name = stripped.to_string();
        }
    }
    let python = name == "@python"
        || name.strip_prefix("python").is_some_and(|rest| {
            rest.is_empty()
                || rest.strip_prefix('3').is_some_and(|r| {
                    r.is_empty()
                        || r.strip_prefix('.')
                            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                })
        });
    if python { "python".into() } else { name }
}

fn json_obj(path: &Path, root: &Path) -> Result<Map<String, Value>, PreflightError> {
    let bytes = file_bytes(path, root).map_err(|_| cfg("project_manifest_invalid"))?;
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(cfg("project_manifest_invalid")),
    }
}

fn package_name_ok(name: &str) -> bool {
    let body = match name.strip_prefix('@') {
        Some(scoped) => match scoped.split_once('/') {
            Some((scope, rest))
                if !scope.is_empty() && scope.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) =>
            {
                rest
            }
            _ => return false,
        },
        None => name,
    };
    let first_ok = body
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
    first_ok
        && body.len() <= 160
        && body.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && !name.split('/').any(|p| p == "..")
}

// ---------------------------------------------------------------------------------------------------- requirements

/// What the trusted commands and the project's declarations require.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Requirements {
    pub tools: BTreeSet<String>,
    pub node_ranges: Vec<String>,
    pub npm_ranges: Vec<String>,
    pub python_ranges: Vec<String>,
    pub root: Option<PathBuf>,
    pub executables: Vec<String>,
    pub manager_pins: Vec<String>,
    pub runtime_pins: Vec<(String, String)>,
}

impl Requirements {
    pub fn fingerprint(&self) -> String {
        let value = json!([
            self.tools,
            self.node_ranges,
            self.npm_ranges,
            self.python_ranges,
            self.executables,
            self.manager_pins,
            self.runtime_pins.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>()
        ]);
        hex::encode(Sha256::digest(value.to_string().as_bytes()))
    }
}

fn dedup(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Reads bounded declarations only: no script, `.npmrc`, log or credential (v1 `read_requirements`).
pub fn read_requirements(cwd: &Path, trusted: &[Vec<String>]) -> Result<Requirements, PreflightError> {
    let root = resolve(cwd);
    if trusted.len() > 64
        || trusted
            .iter()
            .any(|a| a.is_empty() || a.len() > 100 || a.iter().any(|v| v.chars().count() > 4096 || v.contains('\0')))
    {
        return Err(cfg("trusted_commands_invalid"));
    }
    let mut tools: BTreeSet<String> = trusted
        .iter()
        .map(|a| tool(&a[0]))
        .filter(|t| {
            matches!(
                t.as_str(),
                "node" | "npm" | "npx" | "corepack" | "pnpm" | "yarn" | "python" | "pytest"
            )
        })
        .collect();
    let (mut nodes, mut npms, mut pythons, mut pins) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut packages = package_roots(&root, trusted).map_err(|_| cfg("project_package_scope_invalid"))?;
    // A root can declare engines without dependencies; runtime discovery still honours them.
    if exists(&root.join("package.json")) && !packages.contains(&root) {
        packages.insert(0, root.clone());
    }
    let mut pin_dirs: Vec<PathBuf> = vec![root.clone()];
    for p in &packages {
        if !pin_dirs.contains(p) {
            pin_dirs.push(p.clone());
        }
    }
    for package in &packages {
        let manifest = json_obj(&package.join("package.json"), &root)?;
        tools.insert("node".into());
        let empty = Value::Object(Map::new());
        let engines = manifest
            .get("engines")
            .unwrap_or(&empty)
            .as_object()
            .ok_or_else(|| cfg("project_engine_invalid"))?;
        if let Some(v) = engines.get("node") {
            nodes.push(range(v)?);
        }
        if let Some(v) = engines.get("npm") {
            npms.push(range(v)?);
            tools.insert("npm".into());
        }
        let volta = manifest
            .get("volta")
            .unwrap_or(&empty)
            .as_object()
            .ok_or_else(|| cfg("project_engine_invalid"))?;
        if let Some(v) = volta.get("node") {
            nodes.push(range(v)?);
        }
        let mut local_managers = BTreeSet::new();
        for a in trusted {
            let t = tool(&a[0]);
            if (t == "pnpm" || t == "yarn")
                && package_roots(&root, std::slice::from_ref(a))
                    .map_err(|_| cfg("project_package_scope_invalid"))?
                    .contains(package)
            {
                local_managers.insert(t);
            }
        }
        let manager = manifest.get("packageManager").filter(|v| truthy(v));
        if let Some(manager) = manager {
            let text = match manager {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let Some((name, version)) = deps::manager_pin(&text) else {
                return Err(cfg("project_package_manager_unpinned"));
            };
            pins.push(text.clone());
            if local_managers.iter().any(|m| m != name) {
                return Err(cfg("project_package_manager_conflict"));
            }
            if name == "npm" {
                npms.push(version.to_string());
                tools.insert("npm".into());
            } else {
                tools.insert(name.to_string());
            }
        } else if !local_managers.is_empty() {
            return Err(cfg("project_package_manager_unpinned"));
        } else if ["dependencies", "devDependencies", "optionalDependencies"]
            .iter()
            .any(|k| manifest.get(*k).is_some_and(truthy))
        {
            tools.insert("npm".into());
        }
        let mut direct: Vec<String> = Vec::new();
        for key in ["dependencies", "devDependencies"] {
            let entries = manifest
                .get(key)
                .unwrap_or(&empty)
                .as_object()
                .ok_or_else(|| cfg("project_dependencies_invalid"))?;
            if entries.len() > 256 {
                return Err(cfg("project_dependencies_invalid"));
            }
            direct.extend(entries.keys().cloned());
        }
        let lock = ["npm-shrinkwrap.json", "package-lock.json"]
            .iter()
            .map(|n| package.join(n))
            .find(|p| exists(p));
        let locked = match &lock {
            Some(lock) => json_obj(lock, &root)?
                .get("packages")
                .cloned()
                .unwrap_or(Value::Object(Map::new())),
            None => Value::Object(Map::new()),
        };
        let locked = locked.as_object().ok_or_else(|| cfg("project_lock_invalid"))?;
        for name in dedup(direct) {
            if !package_name_ok(&name) {
                return Err(cfg("project_dependencies_invalid"));
            }
            let mut metadata = locked.get(&format!("node_modules/{name}")).cloned();
            let installed = package.join("node_modules").join(&name).join("package.json");
            if metadata.is_none() && installed.is_file() {
                metadata = Some(Value::Object(json_obj(&installed, &root)?));
            }
            if let Some(engines) = metadata
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|m| m.get("engines"))
            {
                let engines = engines.as_object().ok_or_else(|| cfg("project_engine_invalid"))?;
                if let Some(v) = engines.get("node") {
                    nodes.push(range(v)?);
                }
            }
        }
    }
    for directory in &pin_dirs {
        for name in [".nvmrc", ".node-version"] {
            let path = directory.join(name);
            if exists(&path) {
                let bytes = file_bytes(&path, &root).map_err(|_| cfg("project_manifest_invalid"))?;
                nodes.push(range_text(String::from_utf8_lossy(&bytes).trim())?);
                tools.insert("node".into());
            }
        }
    }
    let pyproject = root.join("pyproject.toml");
    if exists(&pyproject) {
        let bytes = file_bytes(&pyproject, &root).map_err(|_| cfg("project_manifest_invalid"))?;
        if let Some(constraint) = requires_python(&String::from_utf8_lossy(&bytes))? {
            pythons.push(range_text(&constraint)?);
            tools.insert("python".into());
        }
    }
    let requirements_txt = exists(&root.join("requirements.txt"));
    if requirements_txt {
        tools.insert("python_bootstrap".into());
    }
    if tools.contains("python_bootstrap") || tools.contains("pytest") {
        tools.insert("python".into());
    }
    if tools.contains("python") {
        pythons.push(">=3.10".into());
        let pin = root.join(".python-version");
        if exists(&pin) {
            let bytes = file_bytes(&pin, &root).map_err(|_| cfg("project_manifest_invalid"))?;
            pythons.push(format!("=={}", range_text(String::from_utf8_lossy(&bytes).trim())?));
        }
    }
    if nodes.len() + npms.len() + pythons.len() > MAX_RANGES {
        return Err(cfg("project_constraint_limit"));
    }
    let mut supported: BTreeSet<&str> = KNOWN_TOOLS.iter().copied().collect();
    if requirements_txt {
        supported.insert("pytest");
    }
    let executables = dedup(
        trusted
            .iter()
            .filter(|a| !supported.contains(tool(&a[0]).as_str()))
            .map(|a| a[0].clone())
            .collect(),
    );
    if executables.iter().any(|a| a.starts_with("@adapter:")) {
        return Err(cfg("command_adapter_expansion_required"));
    }
    let mut runtime_pins: Vec<(String, String)> = Vec::new();
    for a in trusted {
        let t = tool(&a[0]);
        if KNOWN_TOOLS.contains(&t.as_str())
            && Path::new(&a[0]).is_absolute()
            && !runtime_pins.contains(&(t.clone(), a[0].clone()))
        {
            runtime_pins.push((t, a[0].clone()));
        }
    }
    Ok(Requirements {
        tools,
        node_ranges: dedup(nodes),
        npm_ranges: dedup(npms),
        python_ranges: dedup(pythons),
        root: Some(root),
        executables,
        manager_pins: dedup(pins),
        runtime_pins,
    })
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
        && v != &json!("")
        && v != &json!({})
        && v != &json!([])
        && v != &json!(0)
}

/// The `requires-python` value of the `[project]` table, read as text (no TOML evaluation of project code).
fn requires_python(text: &str) -> Result<Option<String>, PreflightError> {
    let mut in_project = false;
    let mut section = Vec::new();
    for line in text.lines() {
        if line.starts_with('[') {
            if in_project {
                break;
            }
            in_project = line.trim_end() == "[project]";
            continue;
        }
        if in_project {
            section.push(line);
        }
    }
    if !in_project || !section.iter().any(|l| l.contains("requires-python")) {
        return Ok(None);
    }
    for line in section {
        let Some(rest) = line.strip_prefix("requires-python") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            continue;
        };
        let body = &rest[1..];
        let Some(end) = body.find(quote) else { continue };
        let tail = body[end + 1..].trim_start();
        if tail.is_empty() || tail.starts_with('#') {
            return Ok(Some(body[..end].to_string()));
        }
    }
    Err(cfg("python_constraint_unsupported"))
}

// ------------------------------------------------------------------------------------------------------- result

/// The preflight's outcome; `env` holds the per-job overrides (`PATH`) of a ready runtime.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PreflightResult {
    pub ready: bool,
    pub env: Vec<(String, String)>,
    pub tools: BTreeMap<String, Vec<String>>,
    pub versions: Map<String, Value>,
    pub reason: Option<String>,
    pub category: Option<String>,
    pub requirements_sha256: Option<String>,
    pub findings: Vec<Value>,
    pub install_request: Option<Value>,
}

impl PreflightResult {
    /// The runtime's directories an implementation session's `PATH` starts with (v1 `RuntimeResult.path_prefixes`): the
    /// node and Python binaries' directories, in that order, without repeats.
    pub fn path_prefixes(&self) -> Vec<std::path::PathBuf> {
        let mut out: Vec<std::path::PathBuf> = Vec::new();
        for name in ["node", "python"] {
            if let Some(dir) = self
                .tools
                .get(name)
                .and_then(|argv| argv.first())
                .and_then(|p| std::path::Path::new(p).parent())
                && !out.iter().any(|d| d == dir)
            {
                out.push(dir.to_path_buf());
            }
        }
        out
    }

    fn failed(e: PreflightError) -> Self {
        PreflightResult {
            findings: vec![json!({"category": e.category, "reason": e.reason})],
            reason: Some(e.reason),
            category: Some(e.category),
            ..Default::default()
        }
    }

    /// The receipt the controller sees: no local path.
    pub fn public(&self) -> Value {
        let tools: Vec<&String> = self
            .tools
            .keys()
            .filter(|k| KNOWN_TOOLS.contains(&k.as_str()))
            .collect();
        json!({"ready": self.ready, "versions": self.versions, "reason": self.reason, "category": self.category,
               "repair_code": false, "requirements_sha256": self.requirements_sha256, "findings": self.findings,
               "install_request": self.install_request, "tools": tools})
    }

    /// Resolves a known tool prefix to the selected runtime; never a cmd, sh or PowerShell shim.
    pub fn command(&self, argv: &[String]) -> Result<Vec<String>, PreflightError> {
        if !self.ready || argv.is_empty() {
            return Err(rt("runtime_not_ready"));
        }
        let name = tool(&argv[0]);
        if name == "corepack"
            && argv.len() > 1
            && (argv[1] == "pnpm" || argv[1] == "yarn")
            && let Some(prefix) = self.tools.get(&argv[1])
        {
            return Ok(prefix.iter().chain(&argv[2..]).cloned().collect());
        }
        let Some(prefix) = self.tools.get(&name) else {
            return Ok(argv.to_vec());
        };
        if Path::new(&argv[0]).is_absolute() {
            assert_pin(&name, &argv[0], &self.tools)?;
        }
        Ok(prefix.iter().chain(&argv[1..]).cloned().collect())
    }

    /// The normalized failure result of a runtime that is not ready (v1 `failure_result`).
    pub fn failure_result(&self) -> Value {
        let reason = self.reason.clone().unwrap_or_else(|| "runtime_probe_failed".into());
        let category = self.category.clone().unwrap_or_else(|| "runtime".into());
        let normalized = if category == "configuration" {
            if reason.contains("conflict") || reason.contains("contradictory") || reason == "runtime_pin_incompatible" {
                "config_conflict"
            } else {
                "configuration_invalid"
            }
        } else if reason == "runtime_cancelled" {
            "cancelled"
        } else if reason == "runtime_probe_timeout" {
            "timeout"
        } else if reason.contains("missing") {
            "runtime_missing"
        } else if reason.contains("mismatch")
            || reason == "runtime_pin_incompatible"
            || reason == "runtime_command_pin_conflict"
        {
            "runtime_incompatible"
        } else {
            "runtime_probe_failed"
        };
        let mut failure = json!({"category": category, "reason": normalized, "runtime_reason": reason,
                                 "repair_code": false, "requirements_sha256": self.requirements_sha256});
        if category == "configuration" || reason == "runtime_pin_incompatible" {
            let scope = if reason.starts_with("runtime_") || reason.contains("adapter") {
                "owner_runtime_policy"
            } else {
                "project_declaration"
            };
            failure["configuration_scope"] = json!(scope);
        }
        json!({"ok": false, "error": normalized, "summary": format!("Worker runtime preflight did not complete: {reason}."),
               "data": {"runtime": self.public(), "failure": failure}})
    }
}

fn same(a: &str, b: &str, python: bool) -> bool {
    if python {
        Path::new(a) == Path::new(b)
    } else {
        resolve(Path::new(a)) == resolve(Path::new(b))
    }
}

fn assert_pin(name: &str, value: &str, tools: &BTreeMap<String, Vec<String>>) -> Result<(), PreflightError> {
    let Some(selected) = tools.get(name) else {
        return Ok(());
    };
    let mut path = PathBuf::from(value);
    let equal = match name {
        "node" | "python" => same(value, &selected[0], name == "python"),
        "npm" | "npx" | "corepack" | "pnpm" | "yarn" => {
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if ext == "cmd" || ext == "bat" {
                if name == "pnpm" || name == "yarn" {
                    return Err(cfg("runtime_command_pin_conflict"));
                }
                let relative = match name {
                    "corepack" => "corepack/dist/corepack.js",
                    "npm" => "npm/bin/npm-cli.js",
                    _ => "npm/bin/npx-cli.js",
                };
                path = path
                    .parent()
                    .unwrap_or(Path::new(""))
                    .join("node_modules")
                    .join(relative);
            }
            selected.len() > 1 && resolve(&path) == resolve(Path::new(&selected[1]))
        }
        _ => return Ok(()),
    };
    if equal {
        Ok(())
    } else {
        Err(cfg("runtime_command_pin_conflict"))
    }
}

// -------------------------------------------------------------------------------------------------------- assess

/// The host and process facts `assess` runs with; tests replace them.
pub struct AssessOpts<'a> {
    pub exec: &'a dyn CommandExec,
    /// The environment the job's commands start from (names are used to strip loader variables from probes).
    pub env: Vec<(String, String)>,
    pub home: PathBuf,
    /// `darwin`, `linux` or `win32`.
    pub platform: String,
    /// Node's architecture names: `x64`, `arm64`, ...
    pub arch: String,
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
}

/// This machine's platform name as Node and Python report it.
pub fn host_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Node's name for an architecture.
pub fn arch_name(value: &str) -> String {
    let v = value.to_lowercase();
    match v.as_str() {
        "x86_64" | "amd64" => "x64".into(),
        "aarch64" => "arm64".into(),
        "i386" | "i686" | "x86" => "ia32".into(),
        _ => v,
    }
}

/// Globs a pattern whose segments may contain `*` (matching any run of characters, hidden names excluded).
fn glob(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut current = vec![base.to_path_buf()];
    for segment in pattern.split('/') {
        let mut next = Vec::new();
        for dir in &current {
            if !segment.contains('*') {
                let p = dir.join(segment);
                if exists(&p) {
                    next.push(p);
                }
                continue;
            }
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for name in names {
                if !name.starts_with('.') && wildcard(segment, &name) {
                    next.push(dir.join(name));
                }
            }
        }
        current = next;
    }
    current
}

fn wildcard(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let Some(rest) = name.strip_prefix(parts[0]) else {
        return false;
    };
    let mut rest = rest;
    for (i, part) in parts.iter().enumerate().skip(1) {
        if i == parts.len() - 1 {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(pos) => rest = &rest[pos + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

fn str_list(value: Option<&Value>) -> Result<Vec<String>, PreflightError> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) if items.len() <= 16 => items
            .iter()
            .map(|i| {
                i.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| cfg("runtime_settings_invalid"))
            })
            .collect(),
        _ => Err(cfg("runtime_settings_invalid")),
    }
}

fn expand_home(value: &str, home: &Path) -> PathBuf {
    match value.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if value == "~" => home.to_path_buf(),
        None => PathBuf::from(value),
    }
}

/// Candidate executables of a kind, pinned, configured or found in known roots (v1 `_paths`).
fn candidates(
    settings: &Map<String, Value>,
    kind: &str,
    opts: &AssessOpts<'_>,
    excluded: Option<&Path>,
) -> Result<Vec<PathBuf>, PreflightError> {
    let pin = settings.get(&format!("{kind}_path")).filter(|v| !v.is_null());
    let mut explicit = str_list(settings.get(&format!("{kind}_paths")))?;
    let mut roots = str_list(settings.get(&format!("{kind}_roots")))?;
    if let Some(pin) = pin {
        explicit = vec![pin.as_str().ok_or_else(|| cfg("runtime_settings_invalid"))?.to_string()];
        roots.clear();
    }
    let win = opts.platform == "win32";
    let executable = if kind == "node" && win {
        "node.exe"
    } else if win {
        "python.exe"
    } else {
        kind
    };
    let mut values: Vec<PathBuf> = explicit.iter().map(|e| expand_home(e, &opts.home)).collect();
    for entry in roots {
        let root = expand_home(&entry, &opts.home);
        if !root.is_absolute() {
            return Err(cfg("runtime_settings_invalid"));
        }
        values.push(root.join(executable));
        values.push(root.join("bin").join(executable));
        for pattern in [format!("*/bin/{executable}"), format!("*/{executable}")] {
            values.extend(glob(&root, &pattern).into_iter().take(MAX_CANDIDATES));
        }
    }
    let search = match settings.get("search_known_roots") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(cfg("runtime_settings_invalid")),
    };
    if pin.is_none() && search {
        let mut patterns: Vec<&str>;
        if kind == "node" {
            patterns = vec![
                ".nvm/versions/node/*/bin/node",
                ".volta/tools/image/node/*/bin/node",
                ".local/share/mise/installs/node/*/bin/node",
                ".local/share/fnm/node-versions/*/installation/bin/node",
                ".config/kordlet/runtime/node/*/bin/node",
            ];
            if win {
                patterns.extend([
                    "AppData/Roaming/nvm/*/node.exe",
                    "AppData/Local/Volta/tools/image/node/*/node.exe",
                    "AppData/Local/mise/installs/node/*/node.exe",
                    ".config/kordlet/runtime/node/*/node.exe",
                ]);
                values.push(PathBuf::from("C:/Program Files/nodejs/node.exe"));
            } else {
                values.extend(["/usr/bin/node", "/usr/local/bin/node", "/opt/homebrew/bin/node"].map(PathBuf::from));
                for base in ["/opt/homebrew/opt", "/usr/local/opt"] {
                    values.extend(glob(Path::new(base), "node*/bin/node").into_iter().take(MAX_CANDIDATES));
                }
            }
        } else {
            patterns = vec![
                ".local/share/uv/python/*/bin/python3*",
                ".pyenv/versions/*/bin/python3*",
                ".config/kordlet/runtime/python/*/bin/python3*",
            ];
            if let Some(found) = which(
                if win { "python" } else { "python3" },
                std::env::var_os("PATH").as_deref(),
            ) {
                values.push(found);
            }
            if win {
                patterns.extend([
                    "AppData/Local/Programs/Python/Python*/python.exe",
                    "AppData/Roaming/uv/python/*/python.exe",
                    ".config/kordlet/runtime/python/*/python.exe",
                ]);
                values.extend(
                    glob(Path::new("C:/"), "Python3*/python.exe")
                        .into_iter()
                        .take(MAX_CANDIDATES),
                );
            } else {
                values.extend(
                    [
                        "/usr/bin/python3",
                        "/usr/local/bin/python3",
                        "/opt/homebrew/bin/python3",
                    ]
                    .map(PathBuf::from),
                );
                values.extend(
                    glob(Path::new("/opt/homebrew/opt"), "python@*/bin/python3.*")
                        .into_iter()
                        .take(MAX_CANDIDATES),
                );
            }
        }
        for pattern in patterns {
            let mut found: Vec<PathBuf> = glob(&opts.home, pattern).into_iter().take(MAX_CANDIDATES).collect();
            found.reverse();
            values.extend(found);
        }
    }
    let mut clean: Vec<PathBuf> = Vec::new();
    for path in values {
        if !path.is_absolute() {
            return Err(cfg("runtime_settings_invalid"));
        }
        if !path.is_file()
            || path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with("-config"))
        {
            continue;
        }
        let Ok(resolved) = std::fs::canonicalize(&path) else {
            continue;
        };
        if excluded.is_some_and(|e| resolved.starts_with(resolve(e))) {
            continue;
        }
        if clean
            .iter()
            .all(|c| std::fs::canonicalize(c).ok().as_ref() != Some(&resolved))
        {
            clean.push(path);
        }
        if clean.len() == MAX_CANDIDATES {
            break;
        }
    }
    Ok(clean)
}

/// An installed package script next to a Node binary (v1 `_script`): `(script, package root)`.
fn script(node: &Path, package: &str, relative: &str, excluded: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
    let parent = node.parent().unwrap_or(Path::new(""));
    let real = std::fs::canonicalize(node).unwrap_or_else(|_| node.to_path_buf());
    let real_parent = real.parent().unwrap_or(Path::new(""));
    let mut locations = vec![
        parent.join("node_modules").join(package),
        parent
            .parent()
            .unwrap_or(Path::new(""))
            .join("lib/node_modules")
            .join(package),
        real_parent.join("node_modules").join(package),
        real_parent
            .parent()
            .unwrap_or(Path::new(""))
            .join("lib/node_modules")
            .join(package),
    ];
    let text = node.to_string_lossy();
    if text.starts_with("/opt/homebrew/") || text.starts_with("/usr/local/") {
        locations.push(Path::new("/opt/homebrew/lib/node_modules").join(package));
        locations.push(Path::new("/usr/local/lib/node_modules").join(package));
    }
    for root in locations {
        let target = root.join(relative);
        if target.is_file() && excluded.is_none_or(|e| !resolve(&target).starts_with(resolve(e))) {
            return Some((resolve(&target), resolve(&root)));
        }
    }
    None
}

/// Runs bounded probes: one shared deadline, empty private npm configs, loader variables removed.
struct Probes<'a> {
    opts: &'a AssessOpts<'a>,
    unset: Vec<String>,
    deadline: f64,
}

fn now_s() -> f64 {
    kordlet_proc::continuous_us() as f64 / 1_000_000.0
}

/// Creates an empty file only its owner can read (0600 on POSIX; on Windows it takes the private directory's
/// protected DACL), refusing one that already exists. v1: `Path.touch(mode=0o600)` in a private temporary directory.
fn touch_private(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map(drop)
}

impl<'a> Probes<'a> {
    fn new(settings: &Map<String, Value>, opts: &'a AssessOpts<'a>) -> Result<Self, PreflightError> {
        let timeout = match settings.get("timeout_s") {
            None => 20.0,
            Some(Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite) => n.as_f64().unwrap_or(20.0),
            Some(_) => return Err(cfg("runtime_settings_invalid")),
        };
        let unset = opts
            .env
            .iter()
            .map(|(k, _)| k.clone())
            .filter(|k| {
                let u = k.to_uppercase();
                u.starts_with("NODE_")
                    || u.starts_with("NPM_CONFIG_")
                    || u.starts_with("DYLD_")
                    || ["LD_PRELOAD", "LD_AUDIT", "LD_LIBRARY_PATH"].contains(&u.as_str())
            })
            .collect();
        Ok(Probes {
            opts,
            unset,
            deadline: now_s() + timeout.clamp(1.0, 20.0),
        })
    }

    fn run(&self, argv: &[String], cwd: &Path, stdin: Option<String>) -> Result<String, PreflightError> {
        if (self.opts.cancelled)() {
            return Err(rt("runtime_cancelled"));
        }
        let remaining = self.deadline - now_s();
        if remaining <= 0.0 {
            return Err(rt("runtime_probe_timeout"));
        }
        let dir = std::env::temp_dir().join(format!(
            "kordlet-runtime-probe-{}-{}",
            std::process::id(),
            kordlet_proc::continuous_us()
        ));
        kordlet_proc::private_dir(&dir).map_err(|_| rt("runtime_probe_failed"))?;
        let mut set: Vec<(String, String)> = vec![("COREPACK_ENABLE_NETWORK".into(), "0".into())];
        for (name, variable) in [
            ("user.npmrc", "npm_config_userconfig"),
            ("global.npmrc", "npm_config_globalconfig"),
        ] {
            let path = dir.join(name);
            // An empty private file in a fresh private directory, as v1 touches it: the probe reads it and it is
            // removed right after, so it needs no flush to disk. A durable write here (six per assessment) waits
            // behind other processes' disk flushes, which on a busy machine took seconds each and ran the probes out of
            // their 20 s budget (`runtime_probe_timeout` with every probe answered at once).
            let _ = touch_private(&path);
            set.push((variable.into(), path.to_string_lossy().into_owned()));
        }
        let mut req = CommandRequest::new(argv.to_vec(), cwd, Duration::from_secs_f64(remaining.min(3.0)));
        req.set = set;
        req.unset = self.unset.clone();
        req.stdin = Some(stdin.unwrap_or_default().into_bytes());
        req.max_bytes = Some(65536);
        let mut lines: Vec<String> = Vec::new();
        let result = self.opts.exec.run(
            &req,
            &mut |channel, line| {
                if channel == Channel::Stdout {
                    lines.push(line.chars().take(16384).collect());
                }
            },
            self.opts.cancelled,
        );
        let _ = std::fs::remove_dir_all(&dir);
        let outcome = match result {
            Ok(o) => o,
            Err(ExecError::ExecFormat) => return Err(rt("runtime_architecture_mismatch")),
            Err(_) => return Err(rt("runtime_probe_failed")),
        };
        if outcome.failed() {
            return Err(rt(match outcome.error.as_deref() {
                Some("cancelled") => "runtime_cancelled",
                Some("timeout") => "runtime_probe_timeout",
                _ => "runtime_probe_failed",
            }));
        }
        Ok(lines.join("\n").trim().to_string())
    }

    fn json(&self, argv: &[String], cwd: &Path, stdin: Option<String>) -> Result<Map<String, Value>, PreflightError> {
        match serde_json::from_str(&self.run(argv, cwd, stdin)?) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err(rt("runtime_probe_invalid")),
        }
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn parent(p: &Path) -> PathBuf {
    p.parent().map(Path::to_path_buf).unwrap_or_default()
}

const INSTALLABLE: &[&str] = &[
    "node_missing",
    "npm_missing",
    "npm_semver_missing",
    "npx_missing",
    "corepack_missing",
    "python_missing",
    "python_bootstrap_missing",
    "node_engine_mismatch",
    "python_engine_mismatch",
    "runtime_architecture_mismatch",
    "runtime_executable_missing",
    "pinned_manager_missing",
    "pinned_manager_mismatch",
];

/// Selects existing compatible tools (v1 `assess`); the result's environment is per job only.
pub fn assess(requirements: &Requirements, settings: &Value, opts: &AssessOpts<'_>) -> PreflightResult {
    let mut settings_map = settings.as_object().cloned().unwrap_or_default();
    let mut result = PreflightResult {
        requirements_sha256: Some(requirements.fingerprint()),
        ..Default::default()
    };
    let outcome = if settings.is_object() || settings.is_null() {
        select(requirements, &mut settings_map, opts, &mut result)
    } else {
        Err(cfg("runtime_settings_invalid"))
    };
    match outcome {
        Ok(()) => result.ready = true,
        Err(e) => {
            let fingerprint = result.requirements_sha256.clone();
            result = PreflightResult::failed(e);
            result.requirements_sha256 = fingerprint;
            let adapter = settings.get("install_adapter").and_then(Value::as_str);
            let adapter_ok = adapter.is_some_and(|a| {
                (1..=64).contains(&a.len())
                    && a.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                    && a.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            });
            let reason = result.reason.clone().unwrap_or_default();
            if result.category.as_deref() == Some("runtime") && INSTALLABLE.contains(&reason.as_str()) && adapter_ok {
                let tools: Vec<&String> = requirements
                    .tools
                    .iter()
                    .filter(|t| KNOWN_TOOLS.contains(&t.as_str()))
                    .collect();
                result.install_request = Some(
                    json!({"adapter": adapter, "requirements_sha256": requirements.fingerprint(),
                                                     "tools": tools, "max_attempts": 1}),
                );
            }
        }
    }
    result
}

fn select(
    req: &Requirements,
    settings: &mut Map<String, Value>,
    opts: &AssessOpts<'_>,
    result: &mut PreflightResult,
) -> Result<(), PreflightError> {
    let root = req.root.as_deref();
    for t in ["node", "python"] {
        let pins: BTreeSet<String> = req
            .runtime_pins
            .iter()
            .filter(|(k, _)| k == t)
            .map(|(_, p)| {
                if t == "python" {
                    p.clone()
                } else {
                    s(&resolve(Path::new(p)))
                }
            })
            .collect();
        if pins.len() > 1 {
            return Err(cfg("runtime_command_pin_conflict"));
        }
    }
    for (t, path) in &req.runtime_pins {
        if t != "node" && t != "python" {
            continue;
        }
        if root.is_some_and(|r| resolve(Path::new(path)).starts_with(r)) {
            return Err(cfg("project_runtime_pin_forbidden"));
        }
        let key = format!("{t}_path");
        if let Some(prior) = settings.get(&key).and_then(Value::as_str).filter(|p| !p.is_empty())
            && !same(prior, path, t == "python")
        {
            return Err(rt("runtime_pin_incompatible"));
        }
        settings.insert(key, json!(path));
    }
    if exact_conflicts(&req.node_ranges) || exact_conflicts(&req.npm_ranges) {
        return Err(cfg("project_constraints_contradictory"));
    }
    if !req.python_ranges.is_empty() && !python_possible(&req.python_ranges)? {
        return Err(cfg("project_constraints_contradictory"));
    }
    let probes = Probes::new(settings, opts)?;
    let mut bins: Vec<String> = Vec::new();
    let need_node = ["node", "npm", "npx", "corepack", "pnpm", "yarn"]
        .iter()
        .any(|t| req.tools.contains(*t));
    let need_corepack = req.tools.contains("corepack");
    if need_node {
        let mut selected = None;
        let mut reason = rt("node_missing");
        for node in candidates(settings, "node", opts, root)? {
            match probe_node(&node, req, &probes, opts, need_corepack, result) {
                Ok(found) => {
                    selected = Some(found);
                    break;
                }
                Err(e) if e.category == "configuration" || e.reason == "runtime_cancelled" => return Err(e),
                Err(e) => reason = e,
            }
        }
        let Some((node, version, npm, npm_version, corepack)) = selected else {
            let pinned = settings.get("node_path").is_some_and(truthy) && reason.reason == "node_engine_mismatch";
            return Err(rt(if pinned {
                "runtime_pin_incompatible"
            } else {
                &reason.reason
            }));
        };
        result.tools.insert("node".into(), vec![s(&node)]);
        result.tools.insert("npm".into(), vec![s(&node), s(&npm)]);
        let npx = parent(&npm).join("npx-cli.js");
        if req.tools.contains("npx") && !npx.is_file() {
            return Err(rt("npx_missing"));
        }
        if npx.is_file() {
            result.tools.insert("npx".into(), vec![s(&node), s(&npx)]);
        }
        if let Some(corepack) = corepack.filter(|_| need_corepack) {
            result.tools.insert("corepack".into(), vec![s(&node), s(&corepack)]);
        }
        let registry = match settings.get("manager_paths") {
            None => Map::new(),
            Some(Value::Object(m)) if m.len() <= 16 => m.clone(),
            Some(_) => return Err(cfg("runtime_settings_invalid")),
        };
        for manager in ["pnpm", "yarn"] {
            if !req.tools.contains(manager) {
                continue;
            }
            let pins: BTreeSet<&String> = req
                .manager_pins
                .iter()
                .filter(|p| p.starts_with(&format!("{manager}@")))
                .collect();
            if pins.len() != 1 {
                return Err(cfg("project_package_manager_conflict"));
            }
            let pin = pins.into_iter().next().cloned().unwrap_or_default();
            let cli = registry.get(&pin).and_then(Value::as_str).map(PathBuf::from);
            let Some(cli) = cli.filter(|c| c.is_absolute() && c.is_file()) else {
                return Err(rt("pinned_manager_missing"));
            };
            if root.is_some_and(|r| resolve(&cli).starts_with(r)) {
                return Err(cfg("project_runtime_pin_forbidden"));
            }
            let actual = probes.run(&[s(&node), s(&cli), "--version".into()], &parent(&cli), None)?;
            let want = pin.split_once('@').map(|x| x.1).unwrap_or_default();
            if actual != want.split('+').next().unwrap_or_default() {
                return Err(rt("pinned_manager_mismatch"));
            }
            result.tools.insert(manager.into(), vec![s(&node), s(&resolve(&cli))]);
            result.versions.insert(manager.into(), json!(actual));
        }
        result.versions.insert("node".into(), json!(version));
        result.versions.insert("npm".into(), json!(npm_version));
        result.versions.insert("arch".into(), json!(opts.arch));
        bins.push(s(&parent(&node)));
    }
    if req.tools.contains("python") {
        for expression in &req.python_ranges {
            python_terms(expression)?;
        }
        let mut chosen = None;
        let mut reason = "python_missing".to_string();
        for python in candidates(settings, "python", opts, root)? {
            let attempt = (|| -> Result<Option<String>, PreflightError> {
                let meta = probes.json(
                    &[s(&python), "-I".into(), "-S".into(), "-c".into(), PYTHON_PROBE.into()],
                    &parent(&python),
                    None,
                )?;
                let version = meta
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if meta.get("platform").and_then(Value::as_str) != Some(opts.platform.as_str())
                    || arch_name(meta.get("arch").and_then(Value::as_str).unwrap_or_default()) != opts.arch
                {
                    return Err(rt("runtime_architecture_mismatch"));
                }
                if !python_satisfies(&version, &req.python_ranges)? {
                    return Err(rt("python_engine_mismatch"));
                }
                if req.tools.contains("python_bootstrap")
                    && !(meta.get("venv").is_some_and(truthy) && meta.get("ensurepip").is_some_and(truthy))
                {
                    return Err(rt("python_bootstrap_missing"));
                }
                Ok(Some(version))
            })();
            match attempt {
                Ok(Some(version)) => {
                    chosen = Some((python, version));
                    break;
                }
                Ok(None) => {}
                Err(e) if e.reason == "runtime_cancelled" => return Err(e),
                Err(e) => reason = e.reason,
            }
        }
        let Some((python, version)) = chosen else {
            let pinned = settings.get("python_path").is_some_and(truthy) && reason == "python_engine_mismatch";
            return Err(rt(if pinned { "runtime_pin_incompatible" } else { &reason }));
        };
        result.tools.insert("python".into(), vec![s(&python)]);
        result.versions.insert("python".into(), json!(version));
        bins.push(s(&parent(&python)));
    }
    let base_path = opts
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let mut path_value = base_path.clone();
    if !bins.is_empty() {
        let sep = if opts.platform == "win32" { ";" } else { ":" };
        let mut parts = dedup(bins);
        parts.push(base_path);
        path_value = parts.join(sep);
        result.env = vec![("PATH".into(), path_value.clone())];
    }
    for executable in &req.executables {
        let lower = executable.to_lowercase();
        if opts.platform == "win32" && (lower.ends_with(".cmd") || lower.ends_with(".bat")) {
            return Err(cfg("command_adapter_required"));
        }
        let resolved = if executable.contains('/') || executable.contains('\\') {
            let mut target = PathBuf::from(executable);
            if !target.is_absolute() {
                let Some(r) = root else {
                    return Err(cfg("project_command_scope_invalid"));
                };
                target = resolve(&r.join(&target));
                if !target.starts_with(r) {
                    return Err(cfg("project_command_scope_invalid"));
                }
            }
            (target.is_file() && (opts.platform == "win32" || is_executable(&target))).then_some(target)
        } else {
            which(executable, Some(std::ffi::OsStr::new(&path_value)))
        };
        let Some(resolved) = resolved else {
            return Err(rt("runtime_executable_missing"));
        };
        let absolute = if resolved.is_absolute() {
            resolved
        } else {
            std::env::current_dir().unwrap_or_default().join(resolved)
        };
        result.tools.insert(tool(executable), vec![s(&absolute)]);
    }
    for (t, pinned) in &req.runtime_pins {
        if assert_pin(t, pinned, &result.tools).is_err() {
            return Err(rt("runtime_pin_incompatible"));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    true
}

type NodeChoice = (PathBuf, String, PathBuf, String, Option<PathBuf>);

/// Probes one Node candidate; an `Err` with a runtime category moves on to the next candidate.
fn probe_node(
    node: &Path,
    req: &Requirements,
    probes: &Probes<'_>,
    opts: &AssessOpts<'_>,
    need_corepack: bool,
    result: &mut PreflightResult,
) -> Result<NodeChoice, PreflightError> {
    let root = req.root.as_deref();
    let dir = parent(node);
    let meta = probes.json(&[s(node), "-p".into(), NODE_PROBE.into()], &dir, None)?;
    let version = meta
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if parse_version(&version).is_none() {
        return Err(rt("runtime_probe_invalid"));
    }
    if meta.get("platform").and_then(Value::as_str) != Some(opts.platform.as_str())
        || arch_name(meta.get("arch").and_then(Value::as_str).unwrap_or_default()) != opts.arch
    {
        return Err(rt("runtime_architecture_mismatch"));
    }
    let Some((npm, npm_root)) = script(node, "npm", "bin/npm-cli.js", root) else {
        return Err(rt("npm_missing"));
    };
    let semver = npm_root.join("node_modules/semver/index.js");
    if !semver.is_file() || root.is_some_and(|r| resolve(&semver).starts_with(r)) {
        return Err(rt("npm_semver_missing"));
    }
    let npm_version = probes.run(&[s(node), s(&npm), "--version".into()], &dir, None)?;
    if parse_version(&npm_version).is_none() {
        return Err(rt("npm_probe_invalid"));
    }
    let manifest = npm_root.join("package.json");
    let meta_err = || rt("runtime_metadata_invalid");
    if std::fs::metadata(&manifest).map_err(|_| meta_err())?.len() > 1024 * 1024 {
        return Err(meta_err());
    }
    let own: Value =
        serde_json::from_slice(&std::fs::read(&manifest).map_err(|_| meta_err())?).map_err(|_| meta_err())?;
    let engines = match own.as_object().map(|o| o.get("engines")) {
        Some(None) => Value::Object(Map::new()),
        Some(Some(e)) if e.is_object() => e.clone(),
        _ => return Err(meta_err()),
    };
    let own_engine = match engines.get("node") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => json!(s),
        Some(_) => return Err(meta_err()),
    };
    let query = json!({"node": req.node_ranges, "npm": req.npm_ranges, "node_version": version,
                       "npm_version": npm_version, "npm_node": own_engine});
    let verdict = probes.json(
        &[s(node), "-e".into(), SEMVER.into(), s(&semver)],
        &dir,
        Some(query.to_string()),
    )?;
    if verdict.get("valid") != Some(&Value::Bool(true)) {
        return Err(cfg("project_engine_unsupported"));
    }
    if ["node", "npm"]
        .iter()
        .any(|k| verdict.get(*k).and_then(|v| v.get("contradictory")).is_some_and(truthy))
    {
        return Err(cfg("project_constraints_contradictory"));
    }
    if !verdict.get("compatible").is_some_and(truthy) || !verdict.get("npm_compatible").is_some_and(truthy) {
        return Err(rt("node_engine_mismatch"));
    }
    // An absolute npm or npx enrollment is a CLI pin too.
    for (t, pinned) in &req.runtime_pins {
        if t != "npm" && t != "npx" {
            continue;
        }
        let expected = if t == "npm" {
            npm.clone()
        } else {
            parent(&npm).join("npx-cli.js")
        };
        let pinned_path = PathBuf::from(pinned);
        let ext = pinned_path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let pinned_js = if ext == "cmd" || ext == "bat" {
            parent(&pinned_path)
                .join("node_modules/npm/bin")
                .join(expected.file_name().unwrap_or_default())
        } else {
            pinned_path
        };
        if resolve(&pinned_js) != resolve(&expected) {
            return Err(rt("runtime_command_pin_conflict"));
        }
    }
    let corepack = script(node, "corepack", "dist/corepack.js", root).map(|c| c.0);
    if need_corepack {
        let Some(corepack) = corepack.as_ref() else {
            return Err(rt("corepack_missing"));
        };
        for (t, pinned) in &req.runtime_pins {
            if t == "corepack" {
                let path = PathBuf::from(pinned);
                let ext = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                let expected = if ext == "cmd" || ext == "bat" {
                    parent(&path).join("node_modules/corepack/dist/corepack.js")
                } else {
                    path
                };
                if resolve(&expected) != resolve(corepack) {
                    return Err(rt("runtime_command_pin_conflict"));
                }
            }
        }
        let corepack_version = probes.run(&[s(node), s(corepack), "--version".into()], &dir, None)?;
        if parse_version(&corepack_version).is_none() {
            return Err(rt("corepack_probe_invalid"));
        }
        result.versions.insert("corepack".into(), json!(corepack_version));
    }
    Ok((node.to_path_buf(), version, npm, npm_version, corepack))
}

/// Reads the requirements and assesses them; an unreadable declaration is a configuration finding.
pub fn preflight(cwd: &Path, trusted: &[Vec<String>], settings: &Value, opts: &AssessOpts<'_>) -> PreflightResult {
    match read_requirements(cwd, trusted) {
        Ok(requirements) => assess(&requirements, settings, opts),
        Err(e) => PreflightResult::failed(PreflightError {
            reason: e.reason,
            category: "configuration".into(),
        }),
    }
}

/// The settings a job's preflight runs with, or `None` when it does not run (v1 `_prepare_runtime`): only the
/// implement and test stages, the worker's `runtime_preflight` overlaid with the project's, enabled by default for
/// managed projects.
pub fn settings_for(stage: &str, worker: &Value, local: &Value) -> Result<Option<Value>, StageError> {
    if stage != "implement" && stage != "test" {
        return Ok(None);
    }
    let mut settings = match worker {
        Value::Null => Map::new(),
        Value::Bool(b) => [("enabled".to_string(), json!(b))].into_iter().collect(),
        Value::Object(m) => m.clone(),
        _ => return Err(StageError::config("Invalid local runtime preflight settings")),
    };
    match local.get("runtime_preflight") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(b)) => {
            settings.insert("enabled".into(), json!(b));
        }
        Some(Value::Object(m)) => settings.extend(m.clone()),
        Some(_) => return Err(StageError::config("Invalid project runtime preflight settings")),
    }
    let managed = local.get("managed") == Some(&Value::Bool(true));
    let enabled = settings.get("enabled").cloned().unwrap_or(json!(managed));
    Ok((enabled == json!(true)).then_some(Value::Object(settings)))
}

/// The enrolled commands a stage's preflight checks: the test commands, plus the evidence commands when
/// implementing, each expanded through the local adapter registry.
pub fn enrolled_for(stage: &str, local: &Value) -> Result<Vec<Vec<String>>, StageError> {
    let mut keys = vec!["test_commands"];
    if stage == "implement" {
        keys.push("evidence_commands");
    }
    let mut out = Vec::new();
    for key in keys {
        for argv in crate::execute::command_stage::commands(local.get(key).unwrap_or(&json!([])))? {
            out.push(expand_command(&argv, local)?);
        }
    }
    Ok(out)
}

/// The dependency module's resolver over a ready runtime.
pub fn resolver(result: &PreflightResult) -> impl Fn(&[String]) -> Result<Vec<String>, DependencyError> + '_ {
    move |argv| {
        result
            .command(argv)
            .map_err(|e| DependencyError::new("dependency_tool_missing", &e.reason))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_targets::worktree::deps::CommandOutcome;
    use proptest::prelude::*;
    use std::sync::Mutex;

    /// v1's own answers (`swarmhub.runtime_preflight.python_satisfies`) for these inputs.
    const FIXTURES: &[(&str, &[&str], Option<bool>)] = &[
        ("3.12.1", &[">=3.10"], Some(true)),
        ("3.9.18", &[">=3.10"], Some(false)),
        ("3.11.0", &[">=3.10", "<3.12"], Some(true)),
        ("3.12.0", &[">=3.10", "<3.12"], Some(false)),
        ("3.11.4", &["==3.11.*"], Some(true)),
        ("3.12.0", &["==3.11.*"], Some(false)),
        ("3.11.4", &["!=3.11.*"], Some(false)),
        ("3.11.4", &["~=3.11"], Some(true)),
        ("4.0.0", &["~=3.11"], Some(false)),
        ("3.11.9", &["~=3.11.2"], Some(true)),
        ("3.12.0", &["~=3.11.2"], Some(false)),
        ("3.10.0", &[">3.10"], Some(false)),
        ("3.10.1", &[">3.10"], Some(true)),
        ("3.10.0", &["<=3.10"], Some(true)),
        ("3.10.0", &["==3.10"], Some(true)),
        ("v3.10.0", &["==3.10.0"], Some(true)),
        ("3.10", &[">=3.0"], Some(false)),
        ("3.13.0-rc1", &[">=3.13"], Some(true)),
        ("3.12.3", &[">= 3.10 , < 4"], None),
        ("3.12.3", &[], Some(true)),
        ("3.11.0", &[">=3"], None),
        ("3.11.0", &["3.10"], None),
        ("3.11.0", &[">=3.10.*"], None),
        ("3.11.0", &["=>3.10"], None),
        ("3.11.0", &[">=3.10;"], None),
    ];

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn python_constraints_agree_with_the_fixtures() {
        for (version, ranges, expected) in FIXTURES {
            let got = python_satisfies(version, &strings(ranges)).ok();
            assert_eq!(got, *expected, "{version} {ranges:?}");
        }
        assert!(!python_possible(&strings(&[">=3.12", "<3.11"])).unwrap());
        assert!(!python_possible(&strings(&["==3.11.*", "!=3.11.*"])).unwrap());
        assert!(python_possible(&strings(&[">3.10", "<=3.10.1"])).unwrap());
        assert!(!exact_conflicts(&strings(&["20.1.0", "v20.1.0+x"])));
        assert!(exact_conflicts(&strings(&["20.1.0", "18.0.0"])));
        assert!(!exact_conflicts(&strings(&[">=18", "20.1.0"])));
    }

    proptest! {
        #[test]
        fn version_and_range_parsing_never_panics(version in "\\PC{0,24}", a in "\\PC{0,24}", b in "[<>=!~]{0,2} ?[0-9]{0,5}(\\.[0-9*]{0,5}){0,3}") {
            let ranges = vec![a, b];
            let _ = parse_version(&version);
            let _ = python_satisfies(&version, &ranges);
            let _ = python_possible(&ranges);
            let _ = exact_conflicts(&ranges);
        }

        #[test]
        fn a_satisfied_constraint_set_is_possible(major in 3u32..5, minor in 0u32..20, patch in 0u32..20, lo in 0u32..20) {
            let ranges = vec![format!(">={major}.{lo}")];
            let version = format!("{major}.{minor}.{patch}");
            if python_satisfies(&version, &ranges).unwrap() {
                prop_assert!(python_possible(&ranges).unwrap());
            }
            prop_assert_eq!(python_satisfies(&version, &ranges).unwrap(), minor >= lo);
        }
    }

    type Step = (String, Result<CommandOutcome, ExecError>, String);

    struct Scripted(Mutex<Vec<Step>>);

    impl CommandExec for Scripted {
        fn run(
            &self,
            req: &CommandRequest,
            on_line: &mut dyn FnMut(Channel, &str),
            _: &(dyn Fn() -> bool + Sync),
        ) -> Result<CommandOutcome, ExecError> {
            let mut script = self.0.lock().unwrap();
            assert!(!script.is_empty(), "unexpected probe {:?}", req.argv);
            let (expect, outcome, stdout) = script.remove(0);
            assert!(
                req.argv.iter().any(|a| a.contains(&expect)),
                "{:?} lacks {expect}",
                req.argv
            );
            assert!(req.unset.contains(&"NODE_OPTIONS".to_string()));
            on_line(Channel::Stdout, &stdout);
            outcome
        }
    }

    fn ok() -> Result<CommandOutcome, ExecError> {
        Ok(CommandOutcome {
            returncode: Some(0),
            error: None,
            duration_s: 0.0,
        })
    }

    fn opts<'a>(exec: &'a dyn CommandExec, home: &Path, cancelled: &'a (dyn Fn() -> bool + Sync)) -> AssessOpts<'a> {
        AssessOpts {
            exec,
            env: vec![
                ("NODE_OPTIONS".into(), "--require /tmp/x.js".into()),
                ("PATH".into(), "/usr/bin".into()),
            ],
            home: home.to_path_buf(),
            platform: "linux".into(),
            arch: "x64".into(),
            cancelled,
        }
    }

    /// A fake Node install: `<dir>/bin/node`, npm and its semver next to it.
    fn fake_node(dir: &Path) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let node = bin.join("node");
        std::fs::write(&node, "").unwrap();
        let npm = dir.join("lib/node_modules/npm");
        std::fs::create_dir_all(npm.join("bin")).unwrap();
        std::fs::create_dir_all(npm.join("node_modules/semver")).unwrap();
        std::fs::write(npm.join("bin/npm-cli.js"), "").unwrap();
        std::fs::write(npm.join("node_modules/semver/index.js"), "").unwrap();
        std::fs::write(npm.join("package.json"), r#"{"engines":{"node":">=18"}}"#).unwrap();
        node
    }

    #[test]
    fn a_compatible_node_is_selected_per_job_and_the_receipt_names_no_path() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("package.json"), r#"{"engines":{"node":">=20"}}"#).unwrap();
        let node = fake_node(&dir.path().join("node20"));
        let exec = Scripted(Mutex::new(vec![
            ("process.versions.node".into(), ok(), r#"{"version":"20.11.0","arch":"x64","platform":"linux"}"#.into()),
            ("npm-cli.js".into(), ok(), "10.2.4".into()),
            ("semver".into(), ok(), r#"{"valid":true,"node":{"contradictory":false},"npm":{"contradictory":false},"compatible":true,"npm_compatible":true}"#.into()),
        ]));
        let requirements = read_requirements(&project, &[vec!["node".into(), "test.js".into()]]).unwrap();
        assert_eq!(requirements.node_ranges, vec![">=20".to_string()]);
        let settings = json!({"node_path": node.to_string_lossy(), "search_known_roots": false});
        let result = assess(&requirements, &settings, &opts(&exec, dir.path(), &|| false));
        assert!(result.ready, "{result:?}");
        assert_eq!(result.versions["node"], "20.11.0");
        let path = &result.env[0].1;
        assert!(path.starts_with(&*node.parent().unwrap().to_string_lossy()));
        assert_eq!(
            result.command(&["node".into(), "x".into()]).unwrap()[0],
            node.to_string_lossy()
        );
        let public = result.public().to_string();
        assert!(!public.contains(&*dir.path().to_string_lossy()));
    }

    /// [`Scripted`], first checking the probe's npm configuration: two distinct empty files only their owner can read.
    struct NpmrcChecked(Scripted, Mutex<Vec<String>>);

    impl CommandExec for NpmrcChecked {
        fn run(
            &self,
            req: &CommandRequest,
            on_line: &mut dyn FnMut(Channel, &str),
            cancelled: &(dyn Fn() -> bool + Sync),
        ) -> Result<CommandOutcome, ExecError> {
            let file = |name: &str| {
                req.set
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| panic!("{name} is not set"))
            };
            let (user, global) = (file("npm_config_userconfig"), file("npm_config_globalconfig"));
            assert_ne!(user, global, "npm refuses one file for both");
            for path in [&user, &global] {
                let meta = std::fs::symlink_metadata(path).unwrap();
                assert!(meta.is_file() && meta.len() == 0, "{path}");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{path}");
                }
            }
            self.1.lock().unwrap().extend([user, global]);
            self.0.run(req, on_line, cancelled)
        }
    }

    // Every probe reads its npm configuration from two empty private files of its own (v1 touches them with mode
    // 0600), which are gone once the probe ran.
    #[test]
    fn each_probe_gets_two_empty_private_npm_configurations_removed_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("package.json"), r#"{"engines":{"node":">=20"}}"#).unwrap();
        let node = fake_node(&dir.path().join("node20"));
        let exec = NpmrcChecked(
            Scripted(Mutex::new(vec![
                ("process.versions.node".into(), ok(), r#"{"version":"20.11.0","arch":"x64","platform":"linux"}"#.into()),
                ("npm-cli.js".into(), ok(), "10.2.4".into()),
                ("semver".into(), ok(), r#"{"valid":true,"node":{"contradictory":false},"npm":{"contradictory":false},"compatible":true,"npm_compatible":true}"#.into()),
            ])),
            Mutex::new(Vec::new()),
        );
        let requirements = read_requirements(&project, &[vec!["node".into(), "test.js".into()]]).unwrap();
        let settings = json!({"node_path": node.to_string_lossy(), "search_known_roots": false});
        let result = assess(&requirements, &settings, &opts(&exec, dir.path(), &|| false));
        assert!(result.ready, "{result:?}");
        let seen = exec.1.lock().unwrap().clone();
        assert_eq!(seen.len(), 6, "three probes, two files each");
        assert_eq!(
            seen.iter().collect::<std::collections::BTreeSet<_>>().len(),
            6,
            "{seen:?}"
        );
        assert!(seen.iter().all(|p| !Path::new(p).exists()), "{seen:?}");
        let path = dir.path().join("touched");
        touch_private(&path).unwrap();
        assert!(touch_private(&path).is_err(), "an existing file is refused");
    }

    #[test]
    fn a_missing_or_mismatched_runtime_is_a_normalized_finding_with_an_install_request() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("package.json"), "{}").unwrap();
        let exec = Scripted(Mutex::new(vec![]));
        let requirements = read_requirements(&project, &[vec!["node".into()]]).unwrap();
        let settings = json!({"search_known_roots": false, "install_adapter": "runtime-setup"});
        let result = assess(&requirements, &settings, &opts(&exec, dir.path(), &|| false));
        assert!(!result.ready);
        assert_eq!(result.reason.as_deref(), Some("node_missing"));
        assert_eq!(result.install_request.as_ref().unwrap()["max_attempts"], 1);
        let failure = result.failure_result();
        assert_eq!(failure["error"], "runtime_missing");
        assert_eq!(failure["data"]["failure"]["repair_code"], false);
        let node = fake_node(&dir.path().join("node18"));
        let exec = Scripted(Mutex::new(vec![(
            "process.versions.node".into(),
            ok(),
            r#"{"version":"18.0.0","arch":"arm64","platform":"linux"}"#.into(),
        )]));
        let settings = json!({"node_paths": [node.to_string_lossy()], "search_known_roots": false});
        let result = assess(&requirements, &settings, &opts(&exec, dir.path(), &|| false));
        assert_eq!(result.reason.as_deref(), Some("runtime_architecture_mismatch"));
        assert_eq!(result.failure_result()["error"], "runtime_incompatible");
    }

    #[test]
    fn contradictory_python_declarations_and_bad_settings_are_configuration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"demo\"\nrequires-python = \"<3.9\"\n",
        )
        .unwrap();
        let requirements =
            read_requirements(dir.path(), &[vec!["@python".into(), "-m".into(), "pytest".into()]]).unwrap();
        assert!(requirements.python_ranges.contains(&"<3.9".to_string()));
        let exec = Scripted(Mutex::new(vec![]));
        let result = assess(&requirements, &json!({}), &opts(&exec, dir.path(), &|| false));
        assert_eq!(result.reason.as_deref(), Some("project_constraints_contradictory"));
        assert_eq!(result.failure_result()["error"], "config_conflict");
        let result = assess(&requirements, &json!([1]), &opts(&exec, dir.path(), &|| false));
        assert_eq!(result.reason.as_deref(), Some("runtime_settings_invalid"));
        let err = read_requirements(dir.path(), &[vec!["@adapter:x".into()]]).unwrap_err();
        assert_eq!(err.reason, "command_adapter_expansion_required");
    }

    #[test]
    fn settings_run_only_for_implement_and_test_and_default_to_managed() {
        assert_eq!(settings_for("review", &json!(true), &json!({})).unwrap(), None);
        assert_eq!(settings_for("test", &Value::Null, &json!({})).unwrap(), None);
        assert!(
            settings_for("test", &Value::Null, &json!({"managed": true}))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            settings_for("test", &json!(true), &json!({"runtime_preflight": false})).unwrap(),
            None
        );
        assert!(settings_for("implement", &json!(3), &json!({})).is_err());
    }
}
