//! Durable owner execution defaults and explicit per-node overrides (`swarmhub/execution_settings.py`, with the
//! permission modes of `swarmhub/worker_modes.py`).
//!
//! A missing node field inherits the workspace default. An explicit `null` model or effort means "use the worker's
//! private local default", even when the workspace has a value. Nothing here changes a native harness profile, a
//! credential or an active lease: a change applies to the next job.
//!
//! Reading the Codex model cache (`models_cache.json`) is file I/O and belongs to the shell. [`catalog_from_cache`]
//! turns the parsed file into the whitelisted catalog v1 shows, and [`defaults_response`] takes that catalog. The
//! deciders cannot read the file, so their replies carry [`empty_catalog`]; the facade replaces it with its own read
//! ([`with_catalog`]) before it answers.
//!
//! That holds for every answer of `set_defaults`, a replay of an idempotent request included: the receipt stores the
//! response as the decider made it, with [`empty_catalog`], so a facade that applies [`with_catalog`] only to a fresh
//! answer shows a replay "No readable local model cache" over a cache that is there. (v1 stores the catalog it read
//! for the first answer and replays that; the facade's replay shows the cache as it reads now.) A node profile's
//! reply holds no catalog.

use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::truthy;
use crate::projects::support::{Draft, Init, casefold, identifier, invalid, py_dumps, sha256_str, v1_timestamp};
use crate::reply::Reply;
use crate::view::View;

/// The harnesses whose permission mode the owner's workspace defaults and node overrides set (v1's two).
pub const HARNESS_NAMES: [&str; 2] = ["codex", "claude"];
/// The harnesses the owner's workspace defaults and node overrides cover: [`HARNESS_NAMES`], and Paseo for its model
/// and reasoning effort only, for the provider each machine enrolled. Its provider and permission mode stay the
/// machine's own ([`unprofiled_mode`]): another provider would run in that provider's modes, and Codex and omp have no
/// read-only mode for a planning or review stage.
pub const PROFILED: [&str; 3] = ["codex", "claude", "paseo"];
/// The setting that holds the workspace's Paseo defaults, apart from [`DEFAULTS_KEY`], whose keys v1 reads and
/// refuses beyond its two harnesses.
pub const PASEO_DEFAULTS_KEY: &str = "execution_defaults_paseo";
/// The node field that holds a machine's Paseo override, apart from `execution_profiles` for the same reason.
pub const PASEO_NODE_FIELD: &str = "paseo_execution_profile";
/// The setting that holds the workspace defaults.
pub const DEFAULTS_KEY: &str = "execution_defaults";
const PROFILE_KEYS: [&str; 3] = ["permission_mode", "model", "reasoning_effort"];
/// The largest model cache v1 reads, in bytes. The shell checks it before it parses.
pub const MAX_MODEL_CACHE: u64 = 10 * 1024 * 1024;

/// The efforts each harness accepts (the values the installed Claude CLI's `--effort` help advertises for Claude).
pub fn reasoning_efforts(harness: &str) -> &'static [&'static str] {
    match harness {
        "codex" => &["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
        "omp" => &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
        // Paseo's thinking option ids of the providers it runs.
        "paseo" => &["off", "none", "minimal", "low", "medium", "high", "xhigh", "max"],
        // The API loop takes no reasoning effort.
        "api-loop" => &[],
        _ => &["low", "medium", "high", "xhigh", "max"],
    }
}

/// `worker_modes.DEFAULT_PERMISSION_MODES`.
pub fn default_permission_mode(harness: &str) -> &'static str {
    match harness {
        "codex" | "omp" | "paseo" => "full_access",
        // The API loop never runs unconfined: its widest mode writes the workspace under Kordlet's OS profile.
        "api-loop" => "workspace_write",
        _ => "bypass_permissions",
    }
}

/// The agents whose claims carry no owner permission mode: they run in their worker's own mode (full access unless
/// the worker set otherwise), Paseo outside Kordlet's sandbox. A Paseo claim carries the owner's model and effort.
pub const UNPROFILED: [&str; 2] = ["omp", "paseo"];

/// Whether a failed step must not move onto an [`UNPROFILED`] agent: it failed on a sandbox, or the owner's profile
/// recorded on its claim ran it in a mode stricter than its harness's unrestricted one. Moving it there would run it
/// with access the owner did not give it.
pub fn keeps_owner_limits(job: &Value) -> bool {
    let sandbox = job.pointer("/result/data/failure/category").and_then(Value::as_str) == Some("sandbox");
    let harness = job.get("harness").and_then(Value::as_str).unwrap_or_default();
    let stricter = job
        .pointer("/harness_profile/permission_mode")
        .and_then(Value::as_str)
        .is_some_and(|mode| mode != default_permission_mode(harness));
    sandbox || stricter
}

/// The permission mode an omp or Paseo session on this worker runs in: the worker's own reported mode, else its
/// harness's default (full access). `None` for any other harness, whose mode the owner's profiles decide.
pub fn unprofiled_mode(worker: &Value, harness: &str) -> Option<String> {
    if !UNPROFILED.contains(&harness) {
        return None;
    }
    let reported = worker
        .get("local_harness_profiles")
        .and_then(|p| p.get(harness))
        .and_then(|p| p.get("permission_mode"))
        .and_then(Value::as_str);
    Some(reported.unwrap_or_else(|| default_permission_mode(harness)).to_string())
}

/// `worker_modes._MODES`: id, label and description of each mode.
fn mode_table(harness: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match harness {
        "codex" => &[
            (
                "full_access",
                "Full access",
                "Run coding commands without the Codex sandbox or approval prompts.",
            ),
            (
                "workspace_write",
                "Workspace write",
                "Allow coding changes within the assigned workspace, without approval prompts.",
            ),
            (
                "read_only",
                "Read only",
                "Keep coding sessions in the Codex read-only sandbox.",
            ),
        ],
        // The worker's own tables (`execute::modes` of the worker): omp runs with every tool or the reading tools
        // only; the Paseo daemon runs its agent unattended or in the provider's planning mode.
        "omp" => &[
            (
                "full_access",
                "Full access",
                "Run omp sessions with every tool and no approval prompts from Kordlet.",
            ),
            ("read_only", "Read only", "Give omp sessions the reading tools only."),
        ],
        "api-loop" => &[
            (
                "workspace_write",
                "Workspace write",
                "Give API-loop sessions Kordlet's read, search, edit and run tools in the assigned workspace, with \
                 commands under Kordlet's OS sandbox.",
            ),
            (
                "read_only",
                "Read only",
                "Give API-loop sessions the reading tools only.",
            ),
        ],
        "paseo" => &[
            (
                "full_access",
                "Full access",
                "Run the agent in the Paseo daemon in its provider's unattended mode, outside Kordlet's sandbox.",
            ),
            (
                "read_only",
                "Read only",
                "Run the agent in its provider's planning mode; a provider without one cannot take the session.",
            ),
        ],
        _ => &[
            (
                "bypass_permissions",
                "Bypass permissions",
                "Run coding sessions without Claude permission checks.",
            ),
            (
                "accept_edits",
                "Accept edits",
                "Accept source edits using Claude's acceptEdits mode.",
            ),
            (
                "default",
                "CLI default",
                "Use the installed Claude CLI's default permission behavior.",
            ),
        ],
    }
}

/// `worker_modes.permission_modes()`.
pub fn permission_modes() -> Value {
    let mut out = Map::new();
    for harness in HARNESS_NAMES {
        let options: Vec<Value> = mode_table(harness)
            .iter()
            .map(|(id, label, description)| json!({"id": id, "label": label, "description": description}))
            .collect();
        out.insert(
            harness.to_string(),
            json!({"default": default_permission_mode(harness), "options": options}),
        );
    }
    Value::Object(out)
}

/// A harness the owner's stored defaults and node overrides may name.
fn is_harness(harness: &str) -> bool {
    PROFILED.contains(&harness)
}

/// An owner's profile for a [`PROFILED`] harness: [`validate_profile`], and no permission mode for a harness whose
/// mode is the worker's own (Paseo).
fn validate_owner_profile(harness: &str, profile: &Value) -> Result<Map<String, Value>, Rejection> {
    if !HARNESS_NAMES.contains(&harness) && profile.get("permission_mode").is_some() {
        return Err(invalid(format!(
            "The {harness} profile sets only model and reasoning_effort; its permission mode is each machine's own"
        )));
    }
    // `<provider>/<model>` would move a Paseo session to another provider.
    let names_provider = profile
        .get("model")
        .and_then(Value::as_str)
        .and_then(|m| m.split_once('/'))
        .is_some_and(|(head, _)| PASEO_PROVIDER_IDS.contains(&head));
    if harness == "paseo" && names_provider {
        return Err(invalid(
            "The Paseo model is one of the provider each machine runs; its provider is the machine's own",
        ));
    }
    validate_profile(harness, profile)
}

/// A harness a worker may run: one whose profile is checked and whose effective profile a claim carries.
fn is_known(harness: &str) -> bool {
    crate::worker_reg::HARNESSES.contains(&harness)
}

/// `worker_modes.validate_permission_mode`: `None` or `null` means the harness's default.
pub fn validate_permission_mode(harness: &str, value: Option<&Value>) -> Result<String, Rejection> {
    if !is_known(harness) {
        return Err(invalid("Unsupported permission harness"));
    }
    let table = mode_table(harness);
    match value {
        None | Some(Value::Null) => Ok(default_permission_mode(harness).to_string()),
        Some(Value::String(mode)) if table.iter().any(|(id, ..)| id == mode) => Ok(mode.clone()),
        Some(_) => {
            let ids: Vec<&str> = table.iter().map(|(id, ..)| *id).collect();
            Err(invalid(format!(
                "Invalid {harness} permission mode; choose {}",
                ids.join(", ")
            )))
        }
    }
}

fn check_harness(harness: &str) -> Result<(), Rejection> {
    if is_known(harness) {
        Ok(())
    } else {
        Err(invalid("Unsupported execution harness"))
    }
}

/// `execution_settings.validate_model`: a bounded model id, never a flag, a URL or shell syntax. `null` stays `null`.
pub fn validate_model(model: &Value) -> Result<Value, Rejection> {
    if model.is_null() {
        return Ok(Value::Null);
    }
    let bad = || invalid("Model must be a bounded model ID without flags, URLs or shell syntax");
    let Some(text) = model.as_str() else {
        return Err(bad());
    };
    let mut chars = text.chars();
    let shape = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && text.chars().count() <= 160
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'));
    if !shape || text.contains("://") || text.contains("//") || text.split('/').any(|part| part == "." || part == "..")
    {
        return Err(bad());
    }
    Ok(model.clone())
}

/// `execution_settings.validate_reasoning_effort`: one of the harness's efforts, or `null`.
pub fn validate_reasoning_effort(harness: &str, value: &Value) -> Result<Value, Rejection> {
    check_harness(harness)?;
    if value.is_null() {
        return Ok(Value::Null);
    }
    match value.as_str() {
        Some(effort) if reasoning_efforts(harness).contains(&effort) => Ok(value.clone()),
        _ => Err(invalid(format!("Unsupported {harness} reasoning effort"))),
    }
}

/// `execution_settings.validate_profile`: only the owner-controlled keys, as a detached safe profile.
pub fn validate_profile(harness: &str, profile: &Value) -> Result<Map<String, Value>, Rejection> {
    check_harness(harness)?;
    let Some(map) = profile
        .as_object()
        .filter(|m| m.keys().all(|k| PROFILE_KEYS.contains(&k.as_str())))
    else {
        return Err(invalid(
            "Execution profile accepts only permission_mode, model and reasoning_effort",
        ));
    };
    let mut clean = Map::new();
    for (field, value) in map {
        let checked = match field.as_str() {
            "permission_mode" => Value::String(validate_permission_mode(harness, Some(value))?),
            "model" => validate_model(value)?,
            _ => validate_reasoning_effort(harness, value)?,
        };
        clean.insert(field.clone(), checked);
    }
    Ok(clean)
}

/// `execution_settings._defaults`: the built-in defaults with the owner's stored changes.
fn defaults(view: &dyn View) -> Result<Map<String, Value>, Rejection> {
    let mut out = Map::new();
    for harness in PROFILED {
        let slot = if HARNESS_NAMES.contains(&harness) {
            json!({"permission_mode": default_permission_mode(harness), "model": null, "reasoning_effort": null})
        } else {
            json!({"model": null, "reasoning_effort": null})
        };
        out.insert(harness.to_string(), slot);
    }
    let mut stored = match view.setting(DEFAULTS_KEY) {
        None => Map::new(),
        Some(Value::Object(map)) if map.keys().all(|k| HARNESS_NAMES.contains(&k.as_str())) => map,
        Some(_) => return Err(invalid("Stored execution defaults are invalid")),
    };
    match view.setting(PASEO_DEFAULTS_KEY) {
        None => {}
        Some(profile @ Value::Object(_)) => {
            stored.insert("paseo".to_string(), profile);
        }
        Some(_) => return Err(invalid("Stored execution defaults are invalid")),
    }
    for (harness, profile) in stored {
        let clean = validate_owner_profile(&harness, &profile)?;
        if let Some(Value::Object(slot)) = out.get_mut(&harness) {
            slot.extend(clean);
        }
    }
    Ok(out)
}

/// The catalog v1 shows when it cannot read a model cache.
pub fn empty_catalog() -> Value {
    json!({"available": false, "source": "codex_local_cache", "cached": true, "fetched_at": null, "models": [],
        "reason": "No readable local model cache is available; enter a model ID or use the worker default."})
}

/// Python's `str.isprintable()`: no control, format, private-use or separator character other than the ASCII space.
/// The one difference is a code point nobody has assigned yet, which counts as printable here.
fn printable(text: &str) -> bool {
    /// The format characters (`Cf`), as Python 3.15 knows them (Unicode 17).
    const FORMAT: [(u32, u32); 21] = [
        (0xad, 0xad),
        (0x600, 0x605),
        (0x61c, 0x61c),
        (0x6dd, 0x6dd),
        (0x70f, 0x70f),
        (0x890, 0x891),
        (0x8e2, 0x8e2),
        (0x180e, 0x180e),
        (0x200b, 0x200f),
        (0x202a, 0x202e),
        (0x2060, 0x2064),
        (0x2066, 0x206f),
        (0xfeff, 0xfeff),
        (0xfff9, 0xfffb),
        (0x110bd, 0x110bd),
        (0x110cd, 0x110cd),
        (0x13430, 0x1343f),
        (0x1bca0, 0x1bca3),
        (0x1d173, 0x1d17a),
        (0xe0001, 0xe0001),
        (0xe0020, 0xe007f),
    ];
    text.chars().all(|c| {
        let code = c as u32;
        c == ' '
            || !(c.is_control()
                || c.is_whitespace()
                || (0xe000..=0xf8ff).contains(&code)
                || code >= 0xf0000
                || FORMAT.iter().any(|(low, high)| (*low..=*high).contains(&code)))
    })
}

/// `execution_settings.read_local_model_catalog`, from the parsed cache file: only whitelisted metadata. Identity,
/// instructions and every other provider field are omitted. The shell reads the file (a regular file, not a
/// symlink, at most [`MAX_MODEL_CACHE`] bytes, under an absolute Codex home) and passes `None` when it cannot.
pub fn catalog_from_cache(cache: Option<&Value>) -> Value {
    let Some(rows) = cache
        .and_then(|v| v.get("models"))
        .and_then(Value::as_array)
        .filter(|r| r.len() <= 256)
    else {
        return empty_catalog();
    };
    let cache = cache.unwrap_or(&Value::Null);
    let mut models: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in rows {
        if !item.is_object() {
            continue;
        }
        let Ok(Value::String(model)) = validate_model(item.get("slug").unwrap_or(&Value::Null)) else {
            continue;
        };
        if seen.contains(&casefold(&model)) {
            continue;
        }
        let label = item
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|l| (1..=160).contains(&l.chars().count()) && printable(l))
            .unwrap_or(&model)
            .to_string();
        let mut efforts: Vec<String> = Vec::new();
        if let Some(levels) = item.get("supported_reasoning_levels").and_then(Value::as_array) {
            for level in levels.iter().take(32) {
                if let Some(effort) = level.get("effort").and_then(Value::as_str)
                    && reasoning_efforts("codex").contains(&effort)
                    && !efforts.iter().any(|e| e == effort)
                {
                    efforts.push(effort.to_string());
                }
            }
        }
        let default = item
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .filter(|d| efforts.iter().any(|e| e == d));
        let mut entry = json!({"id": model, "label": label, "reasoning_efforts": efforts,
            "default_reasoning_effort": default});
        if let Some(visibility) = item
            .get("visibility")
            .and_then(Value::as_str)
            .filter(|v| matches!(*v, "list" | "hide"))
            && let Value::Object(map) = &mut entry
        {
            map.insert("visibility".to_string(), json!(visibility));
        }
        models.push(entry);
        seen.push(casefold(&model));
    }
    let fetched = cache
        .get("fetched_at")
        .and_then(Value::as_str)
        .filter(|f| (1..=80).contains(&f.chars().count()) && printable(f));
    json!({"available": !models.is_empty(), "source": "codex_local_cache", "cached": true, "fetched_at": fetched,
        "models": models,
        "reason": "Cached model metadata; availability and effort support depend on the worker and may change."})
}

/// The providers a Paseo profile's model may name as `<provider>/<model>` (`kordlet_exec::registry::PASEO_PROVIDERS`,
/// which the domain cannot read).
pub const PASEO_PROVIDER_IDS: [&str; 3] = ["claude", "codex", "omp"];

/// The most models a machine's own catalog keeps.
pub const MACHINE_CATALOG_MODELS: usize = 64;

/// A worker's report of its own Codex model cache (the cache's own shape: `slug`, `display_name`,
/// `supported_reasoning_levels`, ...), as it can be kept: [`catalog_from_cache`] of it, at most
/// [`MACHINE_CATALOG_MODELS`] models, or nothing when it lists none. A malformed report is dropped, never refused.
pub fn clean_machine_catalog(value: Option<&Value>) -> Option<Value> {
    let mut catalog = catalog_from_cache(value);
    if let Some(Value::Array(models)) = catalog.get_mut("models") {
        models.truncate(MACHINE_CATALOG_MODELS);
    }
    (catalog.get("available") == Some(&Value::Bool(true))).then_some(catalog)
}

/// One catalog of every model `sources` list, in their order: each model's entry is the first source's that lists
/// it, with `machines` naming every machine whose cache lists it (a source's own `machines` on its models count too,
/// so a merged catalog merges again; a model no machine lists has none). The other fields are `base`'s, with the
/// newest `fetched_at`, and `machines` names the machines heard from when there are any.
fn merge_catalogs(base: &Value, sources: &[(Option<&str>, &Value)]) -> Value {
    let named_in = |value: &Value| -> Vec<String> {
        value
            .get("machines")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let note = |list: &mut Vec<String>, name: &str| {
        if !list.iter().any(|m| m == name) {
            list.push(name.to_string());
        }
    };
    let mut models: Vec<(String, Value, Vec<String>)> = Vec::new();
    let mut machines: Vec<String> = Vec::new();
    let mut newest: Option<String> = None;
    for (machine, catalog) in sources {
        let rows = catalog
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(name) = machine.filter(|_| !rows.is_empty()) {
            note(&mut machines, name);
        }
        for name in named_in(catalog) {
            note(&mut machines, &name);
        }
        if let Some(at) = catalog.get("fetched_at").and_then(Value::as_str)
            && newest.as_deref().is_none_or(|n| at > n)
        {
            newest = Some(at.to_string());
        }
        for row in rows {
            let Some(id) = row.get("id").and_then(Value::as_str).map(casefold) else {
                continue;
            };
            let at = match models.iter().position(|(seen, ..)| *seen == id) {
                Some(at) => at,
                None => {
                    let mut entry = row.clone();
                    if let Value::Object(map) = &mut entry {
                        map.remove("machines");
                    }
                    models.push((id, entry, Vec::new()));
                    models.len() - 1
                }
            };
            let named = &mut models[at].2;
            for name in named_in(&row) {
                note(named, &name);
            }
            if let Some(name) = machine {
                note(named, name);
            }
        }
    }
    let mut out = base.as_object().cloned().unwrap_or_default();
    let models: Vec<Value> = models
        .into_iter()
        .map(|(_, mut entry, named)| {
            if let (Value::Object(map), false) = (&mut entry, named.is_empty()) {
                map.insert("machines".to_string(), json!(named));
            }
            entry
        })
        .collect();
    out.insert("available".to_string(), json!(!models.is_empty()));
    out.insert("fetched_at".to_string(), newest.map_or(Value::Null, Value::String));
    if !machines.is_empty() {
        out.insert(
            "reason".to_string(),
            json!("Cached model metadata from the Codex caches of the machines named and the controller; availability and effort support depend on each worker's Codex and may change."),
        );
        out.insert("machines".to_string(), json!(machines));
    }
    out.insert("models".to_string(), Value::Array(models));
    Value::Object(out)
}

/// The catalog the owner picks Codex models from: `own` (the controller's Codex cache) with every active machine's.
fn machine_catalog(view: &dyn View, own: &Value) -> Value {
    let reports: Vec<(String, Value)> = active_workers(view)
        .iter()
        .filter_map(|worker| {
            let doc = crate::lease::dict(worker);
            let catalog = doc.get("codex_model_catalog").filter(|c| c.is_object())?.clone();
            let name = doc
                .get("machine")
                .and_then(Value::as_str)
                .unwrap_or(worker.id())
                .to_string();
            Some((name, catalog))
        })
        .collect();
    // The machines' caches first, the newest first (what the workers run); the controller's own last.
    let mut reports = reports;
    let fetched = |c: &Value| c.get("fetched_at").and_then(Value::as_str).unwrap_or("").to_string();
    reports.sort_by_key(|(_, catalog)| std::cmp::Reverse(fetched(catalog)));
    let mut sources: Vec<(Option<&str>, &Value)> = reports
        .iter()
        .map(|(name, catalog)| (Some(name.as_str()), catalog))
        .collect();
    sources.push((None, own));
    merge_catalogs(own, &sources)
}

/// The workers of machines that are neither removed nor stopped, by id: a removed or stopped machine's last report
/// would only blur what the active ones run.
fn active_workers(view: &dyn View) -> Vec<crate::entities::worker::Worker> {
    let mut workers = view.workers();
    workers.sort_by(|a, b| a.id().cmp(b.id()));
    workers.retain(|worker| {
        view.node(worker.id()).map(|n| n.to_v1()).is_none_or(|node| {
            !node.get("revoked").is_some_and(truthy) && node.get("enabled") != Some(&Value::Bool(false))
        })
    });
    workers
}

/// `execution_settings.get_defaults`: the workspace defaults, the options the owner may pick, and the model catalog
/// (`catalog`, the controller's own, with every active machine's).
pub fn defaults_response(view: &dyn View, catalog: &Value) -> Result<Value, Rejection> {
    let catalog = &machine_catalog(view, catalog);
    let defaults = defaults(view)?;
    let mut options = permission_modes();
    if let Value::Object(by_harness) = &mut options {
        for harness in HARNESS_NAMES {
            if let Some(Value::Object(entry)) = by_harness.get_mut(harness) {
                entry.insert("reasoning_efforts".to_string(), json!(reasoning_efforts(harness)));
                entry.insert("models".to_string(), json!([]));
                entry.insert(
                    "reasoning_note".to_string(),
                    json!("Supported effort levels depend on the selected model and installed worker CLI."),
                );
            }
        }
        if let Some(Value::Object(entry)) = by_harness.get_mut("codex") {
            entry.insert(
                "models".to_string(),
                catalog.get("models").cloned().unwrap_or_else(|| json!([])),
            );
        }
        // Paseo: no permission mode (each machine's own); its model may name the provider (`codex/<model>`), so the
        // page offers Codex's models for the Codex provider.
        by_harness.insert(
            "paseo".to_string(),
            json!({"providers": PASEO_PROVIDER_IDS, "reasoning_efforts": reasoning_efforts("paseo"), "models": [],
                "reasoning_note": "Supported effort levels depend on the provider, the model and the Paseo daemon."}),
        );
    }
    Ok(
        json!({"defaults": defaults, "options": options, "model_catalog": catalog,
        "machines": machine_defaults(view)}),
    )
}

/// Where a worker says a value of its effective defaults came from (the worker's `modes::DEFAULT_SOURCES`).
const EFFECTIVE_SOURCES: [&str; 4] = ["worker", "env", "cli_config", "cli_builtin"];

/// A worker's report of what each agent runs with when the owner's profile leaves a field unset, as it can be kept:
/// at most 8 agents of `known`, each with a model and a reasoning effort (an id of at most 120 characters, or null)
/// and where each came from, and a Paseo session's provider. It is shown to the owner and never decides anything, so
/// anything else is dropped instead of refusing the registration.
pub fn clean_effective_defaults(value: Option<&Value>, known: &[&str]) -> Map<String, Value> {
    let shown = |v: Option<&Value>| match v {
        Some(Value::String(s))
            if !s.is_empty()
                && s.chars().count() <= 120
                && s.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/' | '@' | '[' | ']' | '+')
                }) =>
        {
            Some(Value::String(s.clone()))
        }
        _ => None,
    };
    let mut out = Map::new();
    let Some(Value::Object(reported)) = value else {
        return out;
    };
    for (harness, entry) in reported.iter().take(8) {
        let (true, Some(entry)) = (known.contains(&harness.as_str()), entry.as_object()) else {
            continue;
        };
        let mut clean = Map::new();
        for field in ["model", "reasoning_effort"] {
            let source = entry
                .get(&format!("{field}_source"))
                .and_then(Value::as_str)
                .filter(|s| EFFECTIVE_SOURCES.contains(s));
            let value = shown(entry.get(field));
            let source = match (&value, source) {
                (None, _) => "cli_builtin",
                (Some(_), Some(s)) if s != "cli_builtin" => s,
                (Some(_), _) => continue,
            };
            clean.insert(field.to_string(), value.unwrap_or(Value::Null));
            clean.insert(format!("{field}_source"), json!(source));
        }
        if let Some(provider) = entry
            .get("provider")
            .and_then(Value::as_str)
            .filter(|p| known.contains(p))
        {
            clean.insert("provider".to_string(), json!(provider));
        }
        if clean.contains_key("model") && clean.contains_key("reasoning_effort") {
            out.insert(harness.clone(), Value::Object(clean));
        }
    }
    out
}

/// Each registered worker's effective defaults (see [`clean_effective_defaults`]), by worker id, for the owner's
/// settings page: what "Worker default" means on each machine, and what Paseo and OMP run with. Machines that are
/// removed or take no new work are left out.
fn machine_defaults(view: &dyn View) -> Value {
    let rows: Vec<Value> = active_workers(view)
        .iter()
        .map(|worker| {
            let doc = crate::lease::dict(worker);
            json!({
                "id": worker.id(),
                "machine": doc.get("machine").cloned().unwrap_or(Value::Null),
                "effective": doc.get("effective_harness_defaults").cloned().unwrap_or_else(|| json!({})),
            })
        })
        .collect();
    Value::Array(rows)
}

/// A decider's `get_defaults`-shaped reply (whose catalog holds the machines' models) with the facade's own catalog
/// merged in.
pub fn with_catalog(mut response: Value, catalog: &Value) -> Value {
    let machines = response.get("model_catalog").cloned().unwrap_or_else(empty_catalog);
    let catalog = &merge_catalogs(catalog, &[(None, &machines), (None, catalog)]);
    if let Value::Object(map) = &mut response {
        if let Some(Value::Object(options)) = map.get_mut("options")
            && let Some(Value::Object(codex)) = options.get_mut("codex")
        {
            codex.insert(
                "models".to_string(),
                catalog.get("models").cloned().unwrap_or_else(|| json!([])),
            );
        }
        map.insert("model_catalog".to_string(), catalog.clone());
    }
    response
}

/// `execution_settings._overrides`: a node's stored profiles, validated.
fn overrides(node: &Value) -> Result<Map<String, Value>, Rejection> {
    let bad = || invalid("Stored node execution profiles are invalid");
    let mut stored = match node.get("execution_profiles") {
        None => Map::new(),
        Some(Value::Object(map)) if map.keys().all(|k| HARNESS_NAMES.contains(&k.as_str())) => map.clone(),
        Some(_) => return Err(bad()),
    };
    match node.get(PASEO_NODE_FIELD) {
        None | Some(Value::Null) => {}
        Some(profile @ Value::Object(_)) => {
            stored.insert("paseo".to_string(), profile.clone());
        }
        Some(_) => return Err(bad()),
    }
    let mut out = Map::new();
    for (harness, profile) in stored {
        out.insert(
            harness.clone(),
            Value::Object(validate_owner_profile(&harness, &profile)?),
        );
    }
    Ok(out)
}

fn node_value(view: &dyn View, worker_id: &str) -> Value {
    view.node(worker_id).map(|n| n.to_v1()).unwrap_or_else(|| json!({}))
}

/// `execution_settings.effective_profile`: what a job on this worker and harness runs with. A field that is `null`
/// is left out, so the worker's private model and provider effort stay in force.
pub fn effective_profile(view: &dyn View, worker_id: &str, harness: &str) -> Result<Map<String, Value>, Rejection> {
    identifier(Some(&json!(worker_id)), "worker id")?;
    check_harness(harness)?;
    let mut profile = match defaults(view)?.remove(harness) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let node = node_value(view, worker_id);
    if let Some(Value::Object(over)) = overrides(&node)?.remove(harness) {
        profile.extend(over);
    }
    profile.retain(|_, v| !v.is_null());
    Ok(profile)
}

/// `execution_settings.node_profiles`: the safe fields the node listing adds; overrides and effective values differ.
pub fn node_profiles(view: &dyn View, worker_id: &str) -> Result<Map<String, Value>, Rejection> {
    identifier(Some(&json!(worker_id)), "worker id")?;
    let node = node_value(view, worker_id);
    let mut effective = Map::new();
    let mut modes = Map::new();
    for harness in PROFILED {
        let profile = effective_profile(view, worker_id, harness)?;
        if HARNESS_NAMES.contains(&harness) {
            modes.insert(
                harness.to_string(),
                profile.get("permission_mode").cloned().unwrap_or(Value::Null),
            );
        }
        effective.insert(harness.to_string(), Value::Object(profile));
    }
    let mut out = Map::new();
    out.insert("execution_profiles".to_string(), Value::Object(overrides(&node)?));
    out.insert("effective_profiles".to_string(), Value::Object(effective));
    out.insert("permission_modes".to_string(), Value::Object(modes));
    out.insert(
        "execution_profile_updated_at".to_string(),
        node.get("execution_profile_updated_at").cloned().unwrap_or(Value::Null),
    );
    // How many jobs at once: the owner's limit (`nodes::set`) and what the worker registered as its capacity.
    out.insert(
        "max_jobs".to_string(),
        node.get("max_jobs")
            .filter(|v| v.is_i64())
            .cloned()
            .unwrap_or(Value::Null),
    );
    // DESKTOP-AGENTS-01: named only when the owner set them.
    if let Some(agents) = node.get(crate::nodes::DESKTOP_AGENTS_KEY) {
        out.insert(crate::nodes::DESKTOP_AGENTS_KEY.to_string(), agents.clone());
    }
    let capacity = view
        .worker(worker_id)
        .and_then(|w| crate::lease::dict(&w).get("capacity").cloned())
        .filter(Value::is_i64)
        .unwrap_or(Value::Null);
    out.insert("capacity".to_string(), capacity);
    Ok(out)
}

/// `execution_settings._request`: the receipt key and digest of an idempotent request, and what it answered before.
/// A key used for other values is a 409.
fn request(
    draft: &Draft<'_>,
    namespace: &str,
    key: Option<&Value>,
    body: &Value,
) -> Result<Option<(String, String, Option<Value>)>, Rejection> {
    let Some(key) = key.filter(|k| !k.is_null()) else {
        return Ok(None);
    };
    let valid = key
        .as_str()
        .filter(|k| (1..=160).contains(&k.trim().chars().count()) && !k.chars().any(|c| (c as u32) < 32));
    let Some(key) = valid else {
        return Err(invalid("Invalid execution settings idempotency key"));
    };
    let receipt_key = format!("execution_request:{namespace}:{}", sha256_str(key));
    let digest = sha256_str(&py_dumps(body));
    let prior = draft.setting(&receipt_key).filter(truthy);
    if let Some(prior) = &prior
        && prior.get("digest").and_then(Value::as_str) != Some(digest.as_str())
    {
        return Err(Rejection::Conflict(
            "Execution settings idempotency key was already used for different values".to_string(),
        ));
    }
    Ok(Some((receipt_key, digest, prior)))
}

fn answer(draft: Draft<'_>, value: Value) -> Decision {
    Decision {
        events: draft.into_events(),
        reply: Reply::V1(value),
        ..Decision::empty()
    }
}

/// `execution_settings.set_defaults` (`POST /api/v1/execution/defaults`): the workspace defaults for the next job.
/// The reply, and the one an idempotent replay answers from its receipt, carry [`empty_catalog`] for the facade to
/// replace with [`with_catalog`] (see the module documentation).
pub fn set_defaults(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    if body.keys().any(|k| k != "defaults" && k != "idempotency_key") {
        return Err(invalid(
            "Execution defaults accepts defaults and optional idempotency_key",
        ));
    }
    let values = body
        .get("defaults")
        .and_then(Value::as_object)
        .filter(|v| !v.is_empty() && v.keys().all(|k| is_harness(k)));
    let Some(values) = values else {
        return Err(invalid("Select Codex, Claude or Paseo execution defaults"));
    };
    let mut clean = Map::new();
    for (harness, profile) in values {
        clean.insert(
            harness.clone(),
            Value::Object(validate_owner_profile(harness, profile)?),
        );
    }
    let mut d = Draft::new(ctx, Init::File);
    let receipt = request(
        &d,
        "defaults",
        body.get("idempotency_key"),
        &Value::Object(clean.clone()),
    )?;
    if let Some((_, _, Some(prior))) = &receipt {
        return Ok(answer(d, prior.get("response").cloned().unwrap_or(Value::Null)));
    }
    let mut merged = defaults(d.view())?;
    for (harness, profile) in &clean {
        if let (Some(Value::Object(slot)), Value::Object(update)) = (merged.get_mut(harness), profile) {
            slot.extend(update.clone());
        }
    }
    let paseo = merged.remove("paseo");
    d.set_setting(DEFAULTS_KEY, Value::Object(merged));
    if clean.contains_key("paseo")
        && let Some(paseo) = paseo
    {
        d.set_setting(PASEO_DEFAULTS_KEY, paseo);
    }
    let mut harnesses: Vec<&String> = clean.keys().collect();
    harnesses.sort();
    d.event(
        "execution.defaults_updated",
        json!({"harnesses": harnesses, "applies_to": "next_job"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        None,
    );
    let response = defaults_response(d.view(), &empty_catalog())?;
    if let Some((receipt_key, digest, _)) = receipt {
        d.set_setting(&receipt_key, json!({"digest": digest, "response": response}));
    }
    Ok(answer(d, response))
}

/// `execution_settings.set_node_profile` (`POST /api/v1/nodes/<id>/permissions`): a node's permission modes and its
/// model and effort overrides. An override replaces the node's earlier model and effort whole; a mode or a profile
/// of `null` returns that part to the workspace default.
pub fn set_node_profile(ctx: &mut Ctx<'_>, node_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    identifier(Some(&json!(node_id)), "worker id")?;
    let keys_ok = body
        .keys()
        .all(|k| matches!(k.as_str(), "modes" | "profiles" | "idempotency_key"))
        && (body.contains_key("modes") || body.contains_key("profiles"));
    if !keys_ok {
        return Err(invalid(
            "Node execution settings accepts modes, profiles and optional idempotency_key",
        ));
    }
    let empty = json!({});
    let modes = body.get("modes").unwrap_or(&empty);
    let profiles = body.get("profiles").unwrap_or(&empty);
    if !modes
        .as_object()
        .is_some_and(|m| m.keys().all(|k| HARNESS_NAMES.contains(&k.as_str())))
    {
        return Err(invalid("Node permission modes must select Codex or Claude"));
    }
    if !profiles.as_object().is_some_and(|m| m.keys().all(|k| is_harness(k))) {
        return Err(invalid("Node execution settings must select Codex, Claude or Paseo"));
    }
    let mut clean_modes = Map::new();
    for (harness, value) in modes.as_object().into_iter().flatten() {
        let mode = if value.is_null() {
            Value::Null
        } else {
            Value::String(validate_permission_mode(harness, Some(value))?)
        };
        clean_modes.insert(harness.clone(), mode);
    }
    let mut clean_profiles = Map::new();
    for (harness, profile) in profiles.as_object().into_iter().flatten() {
        if !profile.is_null()
            && !profile
                .as_object()
                .is_some_and(|p| p.keys().all(|k| k == "model" || k == "reasoning_effort"))
        {
            return Err(invalid("Node profile accepts only model and reasoning_effort"));
        }
        let checked = if profile.is_null() {
            Value::Null
        } else {
            Value::Object(validate_profile(harness, profile)?)
        };
        clean_profiles.insert(harness.clone(), checked);
    }
    let mut d = Draft::new(ctx, Init::File);
    let stamp = v1_timestamp(ctx.now);
    let stored = d.node_map(node_id);
    let worker = d.worker_map(node_id).unwrap_or_default();
    let mut node = match stored {
        Some(node) => node,
        None if !worker.is_empty() || crate::projects::worker_token_ids(ctx.config).contains(node_id) => {
            json!({"id": node_id, "created_at": stamp})
                .as_object()
                .cloned()
                .unwrap_or_default()
        }
        None => return Err(Rejection::NotFound),
    };
    if node.get("revoked").is_some_and(truthy) {
        return Err(Rejection::Forbidden(
            "Revoked node execution settings cannot be changed".to_string(),
        ));
    }
    let digest_body = json!({"modes": clean_modes, "profiles": clean_profiles});
    let receipt = request(
        &d,
        &format!("node:{node_id}"),
        body.get("idempotency_key"),
        &digest_body,
    )?;
    if let Some((_, _, Some(prior))) = &receipt {
        return Ok(answer(d, prior.get("response").cloned().unwrap_or(Value::Null)));
    }
    let mut changed = overrides(&Value::Object(node.clone()))?;
    for (harness, profile) in &clean_profiles {
        if let Some(entry) = changed
            .entry(harness.clone())
            .or_insert_with(|| json!({}))
            .as_object_mut()
        {
            entry.remove("model");
            entry.remove("reasoning_effort");
            if let Value::Object(update) = profile {
                entry.extend(update.clone());
            }
        }
    }
    for (harness, mode) in &clean_modes {
        if let Some(Value::Object(entry)) = Some(changed.entry(harness.clone()).or_insert_with(|| json!({}))) {
            if mode.is_null() {
                entry.remove("permission_mode");
            } else {
                entry.insert("permission_mode".to_string(), mode.clone());
            }
        }
    }
    changed.retain(|_, profile| truthy(profile));
    match changed.remove("paseo") {
        Some(paseo) => node.insert(PASEO_NODE_FIELD.to_string(), paseo),
        None => node.remove(PASEO_NODE_FIELD),
    };
    node.insert("execution_profiles".to_string(), Value::Object(changed));
    node.insert("execution_profile_updated_at".to_string(), json!(stamp));
    d.put_node(node.clone());
    let mut touched: Vec<&String> = clean_modes.keys().chain(clean_profiles.keys()).collect();
    touched.sort();
    touched.dedup();
    d.event(
        "node.execution_updated",
        json!({"node_id": node_id, "harnesses": touched, "applies_to": "next_job"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        None,
    );
    let projects = match node.get("projects") {
        Some(projects) => projects.clone(),
        None => {
            let allowlists = crate::projects::effective_worker_projects(ctx.view, ctx.config, ctx.now);
            match allowlists.get(node_id) {
                Some(list) => crate::projects::support::string_array(list.clone()),
                None => worker.get("projects").cloned().unwrap_or_else(|| json!([])),
            }
        }
    };
    let enabled = node.get("enabled").is_none_or(truthy);
    let public = {
        let mut public = Map::new();
        public.insert("id".to_string(), json!(node_id));
        public.insert(
            "machine".to_string(),
            worker
                .get("machine")
                .or_else(|| node.get("machine"))
                .cloned()
                .unwrap_or_else(|| json!(node_id)),
        );
        public.insert("enabled".to_string(), json!(node.get("enabled").is_none_or(truthy)));
        public.insert(
            "online".to_string(),
            json!(crate::projects::is_fresh(ctx.view, ctx.config, ctx.now, node_id)),
        );
        let status = if node.get("enabled") == Some(&Value::Bool(false)) {
            "disabled"
        } else if !worker.is_empty() {
            "enabled"
        } else {
            "pending"
        };
        public.insert("status".to_string(), json!(status));
        public.insert("projects".to_string(), projects);
        public.insert(
            "harnesses".to_string(),
            worker.get("harnesses").cloned().unwrap_or_else(|| json!([])),
        );
        public.extend(node_profiles(d.view(), node_id)?);
        Value::Object(public)
    };
    let _ = enabled;
    let response = json!({"node": public});
    if let Some((receipt_key, digest, _)) = receipt {
        d.set_setting(&receipt_key, json!({"digest": digest, "response": response}));
    }
    Ok(answer(d, response))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::command::operator::Cmd;
    use crate::engine::Command;
    use crate::entities::step::Step;
    use crate::projects::testing::{World, obj};

    fn world() -> World {
        let mut world = World::new(json!({"projects": {"demo": {"authorization": "Fixture"}},
            "worker_tokens": {"one": "p"}, "worker_projects": {"one": ["demo"]}}));
        world.node(
            json!({"id": "one", "machine": "fixture-node", "projects": ["demo"], "enabled": false,
            "revoked": false, "credential_hash": "PRIVATE_NEVER_RETURN"}),
        );
        world
    }

    fn set_defaults(world: &mut World, body: Value) -> Result<Value, Rejection> {
        world.answer(Command::Operator(Cmd::SetExecutionDefaults { body: obj(body) }))
    }

    fn set_node(world: &mut World, id: &str, body: Value) -> Result<Value, Rejection> {
        world.answer(Command::Operator(Cmd::SetNodeProfile {
            node_id: id.to_string(),
            body: obj(body),
        }))
    }

    fn effective(world: &World, harness: &str) -> Value {
        Value::Object(effective_profile(&world.view, "one", harness).expect("a profile"))
    }

    fn shown(world: &World) -> Value {
        defaults_response(&world.view, &empty_catalog()).expect("defaults")
    }

    #[test]
    fn fresh_defaults_options_and_an_unavailable_catalog_are_truthful() {
        let world = world();
        let value = shown(&world);
        assert_eq!(
            value["defaults"],
            json!({"codex": {"permission_mode": "full_access", "model": null, "reasoning_effort": null},
                "claude": {"permission_mode": "bypass_permissions", "model": null, "reasoning_effort": null},
                "paseo": {"model": null, "reasoning_effort": null}})
        );
        assert!(
            value["options"]["codex"]["reasoning_efforts"]
                .as_array()
                .is_some_and(|a| a.contains(&json!("high")))
        );
        assert!(
            value["options"]["claude"]["reasoning_efforts"]
                .as_array()
                .is_some_and(|a| a.contains(&json!("xhigh")))
        );
        assert_eq!(value["options"]["codex"]["default"], json!("full_access"));
        assert_eq!(value["options"]["claude"]["options"][2]["id"], json!("default"));
        assert_eq!(value["model_catalog"]["available"], json!(false));
        assert_eq!(effective(&world, "codex"), json!({"permission_mode": "full_access"}));
    }

    #[test]
    fn a_workspace_patch_is_durable_idempotent_and_keeps_the_unedited_provider() {
        let mut world = world();
        let body = json!({"defaults": {"codex": {"permission_mode": "workspace_write", "model": "owner/model-v2",
            "reasoning_effort": "high"}}, "idempotency_key": "defaults"});
        let first = set_defaults(&mut world, body.clone()).expect("set");
        assert_eq!(set_defaults(&mut world, body), Ok(first.clone()));
        assert_eq!(first["defaults"]["claude"]["model"], json!(null));
        assert_eq!(first["defaults"]["codex"]["model"], json!("owner/model-v2"));
        assert_eq!(shown(&world)["defaults"], first["defaults"]);
        assert_eq!(
            effective(&world, "codex"),
            json!({"permission_mode": "workspace_write", "model": "owner/model-v2", "reasoning_effort": "high"})
        );
        assert_eq!(
            set_defaults(
                &mut world,
                json!({"defaults": {"codex": {"model": "different-model"}}, "idempotency_key": "defaults"})
            ),
            Err(Rejection::Conflict(
                "Execution settings idempotency key was already used for different values".into()
            ))
        );
        // One v1-visible event per change; a replay writes nothing.
        let again = world
            .run(Command::Operator(Cmd::SetExecutionDefaults {
                body: obj(
                    json!({"defaults": {"codex": {"permission_mode": "workspace_write", "model": "owner/model-v2",
                    "reasoning_effort": "high"}}, "idempotency_key": "defaults"}),
                ),
            }))
            .expect("replayed");
        assert!(again.events.is_empty());
    }

    #[test]
    fn a_replay_answers_with_the_placeholder_catalog_that_the_facade_replaces_like_a_fresh_answer() {
        let mut world = world();
        let body = json!({"defaults": {"codex": {"model": "owner/model-v2"}}, "idempotency_key": "defaults"});
        let first = set_defaults(&mut world, body.clone()).expect("set");
        let replay = set_defaults(&mut world, body).expect("replayed");
        // Both come from the decider with the catalog it cannot read ...
        assert_eq!(first["model_catalog"], empty_catalog());
        assert_eq!(replay["model_catalog"], empty_catalog());
        assert_eq!(replay["options"]["codex"]["models"], json!([]));
        // ... and the facade's one read makes them the same answer.
        let cache = json!({"fetched_at": "2026-10-24T10:00:00Z", "models": [{"slug": "gpt-fixture"}]});
        let catalog = catalog_from_cache(Some(&cache));
        let fresh = with_catalog(first, &catalog);
        assert_eq!(with_catalog(replay, &catalog), fresh);
        assert_eq!(fresh["model_catalog"]["available"], json!(true));
        assert_eq!(fresh["options"]["codex"]["models"][0]["id"], json!("gpt-fixture"));
    }

    #[test]
    fn a_node_null_means_the_local_default_and_absent_means_workspace_inheritance() {
        let mut world = world();
        set_defaults(
            &mut world,
            json!({"defaults": {"codex": {"model": "global-model", "reasoning_effort": "high"}}}),
        )
        .expect("set");
        let body = json!({"modes": {"codex": "read_only"}, "profiles": {"codex": {"model": null, "reasoning_effort": "low"}},
            "idempotency_key": "node-profile"});
        let first = set_node(&mut world, "one", body.clone()).expect("set");
        assert_eq!(
            first["node"]["execution_profiles"]["codex"],
            json!({"permission_mode": "read_only", "model": null, "reasoning_effort": "low"})
        );
        assert_eq!(
            first["node"]["effective_profiles"]["codex"],
            json!({"permission_mode": "read_only", "reasoning_effort": "low"})
        );
        assert_eq!(first["node"]["permission_modes"]["codex"], json!("read_only"));
        assert_eq!(set_node(&mut world, "one", body), Ok(first));
        // A profile replaces the node's earlier model and effort whole; an explicit null effort drops the workspace one.
        set_node(
            &mut world,
            "one",
            json!({"profiles": {"codex": {"reasoning_effort": null}}}),
        )
        .expect("set");
        assert_eq!(
            effective(&world, "codex"),
            json!({"permission_mode": "read_only", "model": "global-model"})
        );
        set_node(
            &mut world,
            "one",
            json!({"modes": {"codex": null}, "profiles": {"codex": null}}),
        )
        .expect("set");
        assert_eq!(
            node_profiles(&world.view, "one").expect("profiles")["execution_profiles"],
            json!({})
        );
        assert_eq!(
            effective(&world, "codex"),
            json!({"permission_mode": "full_access", "model": "global-model", "reasoning_effort": "high"})
        );
    }

    #[test]
    fn the_defaults_name_what_each_machine_runs_when_a_field_is_left_unset() {
        let mut world = world();
        assert_eq!(shown(&world)["machines"], json!([]));
        // The fixture's node takes no new work; this test needs it active.
        world.node(json!({"id": "one", "machine": "fixture-node", "projects": ["demo"], "enabled": true}));
        let effective = json!({"claude": {"model": "sonnet", "model_source": "cli_config",
            "reasoning_effort": null, "reasoning_effort_source": "cli_builtin"}});
        for (id, report) in [("two", json!({})), ("one", effective.clone())] {
            let worker = crate::entities::worker::Worker::from_v1(&json!({"id": id, "machine": format!("{id}-mac"),
                "harnesses": ["claude"], "effective_harness_defaults": report}))
            .expect("a worker");
            world.view.put(&worker);
        }
        let other = crate::entities::worker::Worker::from_v1(&json!({"id": "three", "machine": "old"})).unwrap();
        world.view.put(&other);
        assert_eq!(
            shown(&world)["machines"],
            json!([
                {"id": "one", "machine": "one-mac", "effective": effective},
                {"id": "three", "machine": "old", "effective": {}},
                {"id": "two", "machine": "two-mac", "effective": {}},
            ])
        );
        // A machine that takes no new work, or was removed, is left out.
        world.node(json!({"id": "two", "machine": "two-mac", "enabled": false}));
        assert_eq!(
            shown(&world)["machines"]
                .as_array()
                .map(|rows| rows.iter().map(|r| r["id"].clone()).collect::<Vec<_>>()),
            Some(vec![json!("one"), json!("three")])
        );
        // Saving the defaults answers with the same list, so the page keeps showing it.
        let saved = set_defaults(&mut world, json!({"defaults": {"codex": {"model": "m"}}})).expect("saved");
        assert_eq!(saved["machines"][0]["effective"], effective);
    }

    // Paseo takes the owner's model (which may name its provider) and effort, from the workspace and from a machine,
    // but never a permission mode: that stays each machine's own.
    #[test]
    fn a_paseo_profile_sets_model_and_effort_and_never_its_permission_mode() {
        let mut world = world();
        assert_eq!(effective(&world, "paseo"), json!({}));
        let saved = set_defaults(
            &mut world,
            json!({"defaults": {"paseo": {"model": "gpt-next", "reasoning_effort": "high"}}}),
        )
        .expect("saved");
        assert_eq!(
            saved["defaults"]["paseo"],
            json!({"model": "gpt-next", "reasoning_effort": "high"})
        );
        assert_eq!(saved["options"]["paseo"]["providers"], json!(PASEO_PROVIDER_IDS));
        assert!(
            saved["options"]["paseo"].get("options").is_none(),
            "no permission choices"
        );
        assert_eq!(
            effective(&world, "paseo"),
            json!({"model": "gpt-next", "reasoning_effort": "high"})
        );
        // v1 reads the workspace defaults and refuses a harness it does not know: Paseo's are kept apart.
        assert_eq!(
            world.view.setting(DEFAULTS_KEY).and_then(|d| d.get("paseo").cloned()),
            None
        );
        assert!(
            set_defaults(&mut world, json!({"defaults": {"paseo": {"model": "codex/gpt-next"}}})).is_err(),
            "another provider's model would move the session to that provider"
        );
        set_defaults(&mut world, json!({"defaults": {"paseo": {"model": "team/model-v2"}}}))
            .expect("a model path that names no provider");
        set_defaults(&mut world, json!({"defaults": {"paseo": {"model": "gpt-next"}}})).expect("back");
        assert!(
            set_defaults(
                &mut world,
                json!({"defaults": {"paseo": {"permission_mode": "full_access"}}})
            )
            .is_err(),
            "the workspace never sets Paseo's permission mode"
        );
        assert!(
            set_defaults(
                &mut world,
                json!({"defaults": {"paseo": {"reasoning_effort": "ultra"}}})
            )
            .is_err()
        );
        set_node(&mut world, "one", json!({"profiles": {"paseo": {"model": "sonnet"}}})).expect("a machine's model");
        let stored = node_value(&world.view, "one");
        assert_eq!(
            stored["execution_profiles"].get("paseo"),
            None,
            "v1's field keeps its two harnesses"
        );
        assert_eq!(stored[PASEO_NODE_FIELD], json!({"model": "sonnet"}));
        assert_eq!(
            effective(&world, "paseo"),
            json!({"model": "sonnet", "reasoning_effort": "high"})
        );
        assert!(
            set_node(&mut world, "one", json!({"modes": {"paseo": "read_only"}})).is_err(),
            "a machine never sets Paseo's permission mode"
        );
        let node = node_profiles(&world.view, "one").expect("profiles");
        assert_eq!(
            node["effective_profiles"]["paseo"],
            json!({"model": "sonnet", "reasoning_effort": "high"})
        );
        assert!(node["permission_modes"].get("paseo").is_none());
    }

    // The owner picks Codex models from every machine's cache with the controller's: one entry per model, the newest
    // cache's first, each naming the machines that list it.
    #[test]
    fn the_model_choices_merge_every_active_machines_codex_cache() {
        let mut world = world();
        world.node(json!({"id": "one", "machine": "fixture-node", "projects": ["demo"], "enabled": true}));
        let cache = |fetched: &str, slugs: &[&str]| {
            json!({"fetched_at": fetched, "models": slugs.iter().map(|s| json!({"slug": s, "display_name": s.to_uppercase(),
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}], "default_reasoning_level": "low"}))
                .collect::<Vec<_>>()})
        };
        let mut report = |id: &str, catalog: Option<Value>| {
            let mut doc = json!({"id": id, "machine": format!("{id}-mac"), "harnesses": ["codex"]});
            if let Some(catalog) = catalog {
                doc["codex_model_catalog"] = catalog;
            }
            world_put(&mut world, doc);
        };
        report(
            "one",
            clean_machine_catalog(Some(&cache("2026-11-19T00:00:00Z", &["new-b", "old-a"]))),
        );
        report(
            "two",
            clean_machine_catalog(Some(&cache("2026-11-10T00:00:00Z", &["old-a", "other-c"]))),
        );
        report("three", None);
        let own = catalog_from_cache(Some(&cache("2026-11-15T00:00:00Z", &["old-a", "ctl-d"])));
        let value = defaults_response(&world.view, &own).expect("defaults");
        let catalog = &value["model_catalog"];
        let ids: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["new-b", "old-a", "other-c", "ctl-d"],
            "the newest machine's order first, the controller's last"
        );
        assert_eq!(catalog["models"][1]["machines"], json!(["one-mac", "two-mac"]));
        assert_eq!(catalog["models"][2]["machines"], json!(["two-mac"]));
        assert_eq!(
            catalog["models"][3].get("machines"),
            None,
            "listed by the controller only"
        );
        assert_eq!(catalog["machines"], json!(["one-mac", "two-mac"]));
        assert_eq!(catalog["fetched_at"], "2026-11-19T00:00:00Z");
        assert_eq!(value["options"]["codex"]["models"], catalog["models"]);
        // Saving answers with the decider's machine catalog; the facade merges its own in again.
        let saved = set_defaults(&mut world, json!({"defaults": {"codex": {"model": "new-b"}}})).expect("saved");
        assert_eq!(saved["model_catalog"]["models"].as_array().map(Vec::len), Some(3));
        let answered = with_catalog(saved, &own);
        assert_eq!(answered["model_catalog"]["models"], catalog["models"]);
        assert_eq!(answered["options"]["codex"]["models"], catalog["models"]);
        // A stopped machine's cache no longer counts.
        world.node(json!({"id": "two", "machine": "two-mac", "enabled": false}));
        let value = defaults_response(&world.view, &empty_catalog()).expect("defaults");
        assert_eq!(value["model_catalog"]["machines"], json!(["one-mac"]));
    }

    #[test]
    fn a_machines_catalog_keeps_only_what_the_page_shows() {
        assert_eq!(clean_machine_catalog(None), None);
        assert_eq!(clean_machine_catalog(Some(&json!({"models": "no"}))), None);
        assert_eq!(
            clean_machine_catalog(Some(&json!({"models": [{"slug": "--flag"}]}))),
            None
        );
        let many: Vec<Value> = (0..100)
            .map(|n| json!({"slug": format!("m{n}"), "secret": "x"}))
            .collect();
        let kept = clean_machine_catalog(Some(&json!({"models": many}))).expect("kept");
        assert_eq!(kept["models"].as_array().map(Vec::len), Some(MACHINE_CATALOG_MODELS));
        assert!(kept["models"][0].get("secret").is_none());
    }

    fn world_put(world: &mut World, doc: Value) {
        let worker = crate::entities::worker::Worker::from_v1(&doc).expect("a worker");
        world.view.put(&worker);
    }

    #[test]
    fn a_kept_report_never_carries_more_than_it_can_show() {
        let known = ["codex", "claude", "omp", "paseo"];
        let long = "m".repeat(121);
        let clean = clean_effective_defaults(
            Some(&json!({
                "codex": {"model": long, "model_source": "worker", "reasoning_effort": "high",
                    "reasoning_effort_source": "cli_builtin"},
                "omp": {"model": null, "model_source": "worker", "reasoning_effort": null},
                "paseo": {"provider": "nope", "model": "x", "model_source": "env", "reasoning_effort": "low",
                    "reasoning_effort_source": "worker"},
            })),
            &known,
        );
        // A value too long reads as unknown; a value claimed as built-in is dropped with its agent.
        assert!(clean.get("codex").is_none());
        assert_eq!(
            clean["omp"],
            json!({"model": null, "model_source": "cli_builtin", "reasoning_effort": null,
                "reasoning_effort_source": "cli_builtin"})
        );
        assert_eq!(clean["paseo"].get("provider"), None);
        assert_eq!(clean["paseo"]["model_source"], "env");
        assert!(clean_effective_defaults(None, &known).is_empty());
    }

    #[test]
    fn node_scope_credentials_the_disabled_state_and_an_active_job_are_preserved() {
        let mut world = world();
        let before = world.view.node("one").expect("a node").to_v1();
        let job = Step::from_v1(
            &json!({"id": "active-job", "run_id": "run-fixture", "project": "demo", "status": "running",
            "worker_id": "one", "harness_profile": {"permission_mode": "workspace_write", "model": "captured-model"}}),
        )
        .expect("a step");
        world.view.put(&job);
        let response = set_node(
            &mut world,
            "one",
            json!({"profiles": {"codex": {"model": "new-model"}}}),
        )
        .expect("set");
        let after = world.view.node("one").expect("a node").to_v1();
        for (key, value) in before.as_object().cloned().unwrap_or_default() {
            assert_eq!(after[&key], value, "{key}");
        }
        assert_eq!(world.view.step("active-job"), Some(job));
        assert_eq!(response["node"]["enabled"], json!(false));
        assert_eq!(response["node"]["status"], json!("disabled"));
        assert_eq!(response["node"]["projects"], json!(["demo"]));
        assert!(!response.to_string().contains("PRIVATE_NEVER_RETURN"));
        assert_eq!(effective(&world, "codex")["model"], json!("new-model"));
        assert!(after["execution_profile_updated_at"].is_string());
    }

    #[test]
    fn unknown_and_revoked_nodes_and_unsupported_fields_are_rejected() {
        let mut world = world();
        assert_eq!(
            set_node(&mut world, "unknown", json!({"modes": {"codex": "read_only"}})),
            Err(Rejection::NotFound)
        );
        for body in [
            json!({"defaults": {"codex": {"args": ["--danger"]}}}),
            json!({"defaults": {"other": {}}}),
            json!({"defaults": {"claude": {"reasoning_effort": "ultra"}}}),
            json!({"defaults": {"codex": {"binary": "/private/executable"}}}),
            json!({"defaults": {}}),
            json!({"defaults": {"codex": {"permission_mode": "root"}}}),
            json!({"defaults": {"codex": {"model": "--model=x"}}}),
            json!({"idempotency_key": "k"}),
            json!({"defaults": {"codex": {}}, "extra": 1}),
        ] {
            assert!(
                matches!(set_defaults(&mut world, body.clone()), Err(Rejection::BadRequest(_))),
                "{body}"
            );
        }
        for body in [
            json!({"profiles": {"codex": {"permission_mode": "full_access"}}}),
            json!({"modes": {"other": "read_only"}}),
            json!({"shell": "run"}),
            json!({}),
            json!({"idempotency_key": "k"}),
            json!({"modes": ["codex"]}),
            json!({"profiles": {"codex": "gpt"}}),
        ] {
            assert!(
                matches!(set_node(&mut world, "one", body.clone()), Err(Rejection::BadRequest(_))),
                "{body}"
            );
        }
        world.node(json!({"id": "one", "projects": ["demo"], "revoked": true, "enabled": false}));
        assert_eq!(
            set_node(&mut world, "one", json!({"profiles": {"codex": {"model": "model"}}})),
            Err(Rejection::Forbidden(
                "Revoked node execution settings cannot be changed".into()
            ))
        );
        // A worker with only a configured token gets a row when its settings are set.
        let mut fresh = World::new(json!({"projects": {}, "worker_tokens": {"tok": "p"}}));
        let shown = set_node(&mut fresh, "tok", json!({"modes": {"claude": "accept_edits"}})).expect("set");
        assert_eq!(shown["node"]["permission_modes"]["claude"], json!("accept_edits"));
        assert_eq!(shown["node"]["status"], json!("pending"));
        assert!(fresh.view.node("tok").is_some());
    }

    #[test]
    fn validation_allows_model_ids_but_never_flags_urls_or_shell_strings() {
        for model in [
            "gpt-6.1-sol",
            "claude-opus-4-6",
            "owner/model",
            "us.anthropic.claude-v1:0",
        ] {
            assert_eq!(validate_model(&json!(model)), Ok(json!(model)));
        }
        for model in [
            json!("--model=other"),
            json!("a b"),
            json!("a;run"),
            json!("$(command)"),
            json!("`command`"),
            json!("https://user:password@example.invalid/model"),
            json!("owner/../secret"),
            json!("x".repeat(161)),
            json!({}),
            json!("a//b"),
            json!("./a"),
        ] {
            assert!(validate_model(&model).is_err(), "{model}");
        }
        assert_eq!(validate_model(&Value::Null), Ok(Value::Null));
        assert_eq!(
            validate_profile("claude", &json!({"model": null, "reasoning_effort": "max"})).map(Value::Object),
            Ok(json!({"model": null, "reasoning_effort": "max"}))
        );
        assert!(validate_reasoning_effort("codex", &json!(false)).is_err());
        assert_eq!(validate_reasoning_effort("codex", &json!("ultra")), Ok(json!("ultra")));
        assert!(validate_reasoning_effort("claude", &json!("ultra")).is_err());
        assert_eq!(validate_reasoning_effort("claude", &Value::Null), Ok(Value::Null));
        assert_eq!(
            validate_profile("other", &json!({})),
            Err(Rejection::BadRequest("Unsupported execution harness".into()))
        );
    }

    // A worker's omp or Paseo profile is checked against that harness's own modes and efforts, and a claim of an
    // omp or Paseo step carries no permission mode (the worker's local one stays in force). The owner's workspace
    // defaults and node overrides cover omp not at all, and Paseo's model and effort only.
    #[test]
    fn omp_and_paseo_profiles_are_checked_and_claimed_without_workspace_defaults() {
        let mut world = world();
        for harness in ["omp", "paseo"] {
            assert_eq!(validate_permission_mode(harness, None), Ok("full_access".into()));
            assert_eq!(
                validate_permission_mode(harness, Some(&json!("read_only"))),
                Ok("read_only".into())
            );
            assert!(validate_permission_mode(harness, Some(&json!("bypass_permissions"))).is_err());
            assert_eq!(validate_reasoning_effort(harness, &json!("off")), Ok(json!("off")));
            assert!(validate_reasoning_effort(harness, &json!("ultra")).is_err());
            assert_eq!(effective(&world, harness), json!({}));
        }
        assert!(matches!(
            set_defaults(&mut world, json!({"defaults": {"omp": {"model": "m"}}})),
            Err(Rejection::BadRequest(_))
        ));
        set_defaults(&mut world, json!({"defaults": {"paseo": {"model": "m"}}})).expect("Paseo's model");
        assert_eq!(effective(&world, "paseo"), json!({"model": "m"}));
        assert_eq!(permission_modes().as_object().map(|m| m.len()), Some(2));
    }

    // A step keeps the owner's limits after a sandbox failure or a mode stricter than its harness's unrestricted one;
    // omp and Paseo report the worker's own mode, full access unless it said otherwise.
    #[test]
    fn owner_limits_and_the_mode_of_omp_and_paseo() {
        let job = |harness: &str, mode: Value, category: &str| {
            json!({"harness": harness, "harness_profile": {"permission_mode": mode},
                "result": {"data": {"failure": {"category": category}}}})
        };
        assert!(!keeps_owner_limits(&job("codex", json!("full_access"), "network")));
        assert!(!keeps_owner_limits(&job(
            "claude",
            json!("bypass_permissions"),
            "network"
        )));
        assert!(!keeps_owner_limits(&json!({"harness": "codex"})));
        assert!(keeps_owner_limits(&job("codex", json!("workspace_write"), "network")));
        assert!(keeps_owner_limits(&job("claude", json!("default"), "network")));
        assert!(keeps_owner_limits(&job("codex", json!("full_access"), "sandbox")));
        assert_eq!(unprofiled_mode(&json!({}), "paseo"), Some("full_access".into()));
        let worker = json!({"local_harness_profiles": {"omp": {"permission_mode": "read_only"}}});
        assert_eq!(unprofiled_mode(&worker, "omp"), Some("read_only".into()));
        assert_eq!(unprofiled_mode(&worker, "codex"), None);
    }

    #[test]
    fn printable_follows_python_isprintable() {
        for text in ["", "GPT 5", "é ü", "日本語", "a b"] {
            assert!(printable(text), "{text:?}");
        }
        for text in [
            "a\tb",
            "a\nb",
            "a\u{a0}b",
            "a\u{200b}b",
            "a\u{feff}",
            "a\u{e000}",
            "a\u{2028}",
            "a\u{f0000}",
            "\u{7f}",
        ] {
            assert!(!printable(text), "{text:?}");
        }
    }

    #[test]
    fn permission_modes_are_validated_with_v1s_texts() {
        assert_eq!(validate_permission_mode("codex", None), Ok("full_access".to_string()));
        assert_eq!(
            validate_permission_mode("claude", Some(&Value::Null)),
            Ok("bypass_permissions".to_string())
        );
        assert_eq!(
            validate_permission_mode("claude", Some(&json!("accept_edits"))),
            Ok("accept_edits".to_string())
        );
        assert_eq!(
            validate_permission_mode("codex", Some(&json!("root"))),
            Err(Rejection::BadRequest(
                "Invalid codex permission mode; choose full_access, workspace_write, read_only".into()
            ))
        );
        assert_eq!(
            validate_permission_mode("gemini", None),
            Err(Rejection::BadRequest("Unsupported permission harness".into()))
        );
        let modes = permission_modes();
        assert_eq!(modes["codex"]["options"].as_array().map(Vec::len), Some(3));
        assert_eq!(modes["claude"]["default"], json!("bypass_permissions"));
    }

    #[test]
    fn stored_defaults_that_are_not_valid_are_refused_not_guessed() {
        let mut world = world();
        world.view.put_setting(DEFAULTS_KEY, json!({"codex": {"model": "--x"}}));
        assert_eq!(
            defaults_response(&world.view, &empty_catalog()),
            Err(Rejection::BadRequest(
                "Model must be a bounded model ID without flags, URLs or shell syntax".into()
            ))
        );
        world.view.put_setting(DEFAULTS_KEY, json!({"other": {}}));
        assert_eq!(
            defaults_response(&world.view, &empty_catalog()),
            Err(Rejection::BadRequest("Stored execution defaults are invalid".into()))
        );
        world.view.put_setting(DEFAULTS_KEY, json!([]));
        assert!(defaults_response(&world.view, &empty_catalog()).is_err());
        world.view.put_setting(DEFAULTS_KEY, json!({}));
        world.node(json!({"id": "one", "execution_profiles": {"codex": "x"}}));
        assert!(node_profiles(&world.view, "one").is_err());
        world.node(json!({"id": "one", "execution_profiles": {"other": {}}}));
        assert_eq!(
            node_profiles(&world.view, "one"),
            Err(Rejection::BadRequest(
                "Stored node execution profiles are invalid".into()
            ))
        );
    }

    #[test]
    fn an_idempotency_key_is_bounded_text() {
        let mut world = world();
        for key in [
            json!(""),
            json!("   "),
            json!("a\u{1}b"),
            json!("k".repeat(161)),
            json!(7),
        ] {
            let result = set_defaults(
                &mut world,
                json!({"defaults": {"codex": {"model": "m"}}, "idempotency_key": key.clone()}),
            );
            assert_eq!(
                result,
                Err(Rejection::BadRequest(
                    "Invalid execution settings idempotency key".into()
                )),
                "{key}"
            );
        }
        let fine = set_defaults(
            &mut world,
            json!({"defaults": {"codex": {"model": "m"}}, "idempotency_key": "k".repeat(160)}),
        );
        assert!(fine.is_ok());
        let null_key = set_defaults(
            &mut world,
            json!({"defaults": {"codex": {"model": "m2"}}, "idempotency_key": null}),
        );
        assert!(null_key.is_ok(), "a null key is no key");
    }

    #[test]
    fn the_model_catalog_whitelists_cached_metadata_and_never_identity_or_instructions() {
        let cache = json!({"fetched_at": "2026-10-24T10:00:00Z", "identity": "PRIVATE_IDENTITY_SENTINEL",
            "etag": "PRIVATE_ETAG_SENTINEL",
            "models": [{"slug": "gpt-fixture", "display_name": "Fixture model", "visibility": "list",
                "default_reasoning_level": "high",
                "supported_reasoning_levels": [{"effort": "low", "description": "PRIVATE_DESCRIPTION_SENTINEL"},
                    {"effort": "high"}, {"effort": "unknown-effort"}, {"effort": "high"}],
                "base_instructions": "PRIVATE_INSTRUCTIONS_SENTINEL", "other_field": "PRIVATE_OTHER_SENTINEL"},
                {"slug": "--override"}, {"slug": "GPT-FIXTURE"}]});
        let catalog = catalog_from_cache(Some(&cache));
        assert_eq!(catalog["available"], json!(true));
        assert_eq!(catalog["cached"], json!(true));
        assert_eq!(catalog["fetched_at"], json!("2026-10-24T10:00:00Z"));
        assert_eq!(
            catalog["models"],
            json!([{"id": "gpt-fixture", "label": "Fixture model", "visibility": "list",
                "reasoning_efforts": ["low", "high"], "default_reasoning_effort": "high"}])
        );
        assert!(!catalog.to_string().contains("PRIVATE_"));
        let world = world();
        let response = with_catalog(shown(&world), &catalog);
        assert_eq!(response["options"]["codex"]["models"], catalog["models"]);
        assert_eq!(response["options"]["claude"]["models"], json!([]));
        assert_eq!(response["model_catalog"]["available"], json!(true));
        assert_eq!(defaults_response(&world.view, &catalog).expect("defaults"), response);
    }

    #[test]
    fn a_missing_invalid_or_malformed_cache_is_unavailable() {
        assert_eq!(catalog_from_cache(None), empty_catalog());
        for cache in [
            json!("not-json"),
            json!({"identity": "PRIVATE_SENTINEL", "models": {}}),
            json!({"models": vec![json!({"slug": "m"}); 257]}),
            json!([]),
        ] {
            let result = catalog_from_cache(Some(&cache));
            assert_eq!(result["available"], json!(false), "{cache}");
            assert!(!result.to_string().contains("PRIVATE_SENTINEL"));
        }
        let no_valid = json!({"models": [{"slug": "--bad"}, 3]});
        assert_eq!(catalog_from_cache(Some(&no_valid))["available"], json!(false));
        let long_label = json!({"models": [{"slug": "m", "display_name": "x".repeat(161)}], "fetched_at": "a\nb"});
        let catalog = catalog_from_cache(Some(&long_label));
        assert_eq!(catalog["models"][0]["label"], json!("m"));
        assert_eq!(catalog["fetched_at"], json!(null));
    }
}
