//! The domain configuration: every limit and default a decider reads.
//!
//! In parity mode the deciders read v1's configuration, so the configuration keeps v1's `controller.json` keys
//! verbatim in `v1` (translated from the file by `kordlet-compat-v1::config_v1`) beside the constants v1 hard-codes.
//!
//! Effective project policy has one owner: [`effective_project`]. v1's `self.project(id)` reads the live
//! `config["projects"]` dict, which `projects.initialize` rehydrates at start from the `managed_projects`,
//! `project_catalog` and `project_history_bindings` settings and which create and update change together with those
//! settings. Here [`Config::projects`] stays the file's policies, immutable, and the settings stay the source of
//! everything the owner changed: [`effective_projects`] overlays them on the file's policies on every read, so no
//! decider reads `Config::project` or `View::project` for a policy. Nothing seeds `project` entities from the
//! configuration; that kind is reserved for the phase that journals policies as entities.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::engine::Rejection;
use crate::entities::project::Project;
use crate::view::View;

/// v1's `projects._KEY` (`swarmhub/projects.py:26`): the owner-managed project definitions.
pub const MANAGED_PROJECTS: &str = "managed_projects";
/// v1's `projects._CATALOG` (`projects.py:27`): the imported catalog projects.
pub const PROJECT_CATALOG: &str = "project_catalog";
/// v1's `projects._BINDINGS` (`projects.py:28`): history directories per project.
pub const PROJECT_HISTORY_BINDINGS: &str = "project_history_bindings";

/// Every effective project policy by id, as v1's `config["projects"]` after `projects.initialize`
/// (`swarmhub/projects.py:339-371`): the file's policies, then each managed definition (with v1's defaults
/// `auto_install_dependencies: true` and `evidence_globs: ["*.png", "*.json"]`), then each catalog project, each
/// replacing a policy of the same id whole, and finally `history_directories` from the bindings of every project
/// present, `idea_branches` of every project with a live idea (`crate::ideas::overlay`, not v1's) and which of the
/// owner-named new merge branches GitHub lists (`crate::projects::overlay_new_branches`, not v1's). The id conflicts
/// v1 refuses at start are refused by `projects::initialize`, not here.
pub fn effective_projects(view: &dyn View, config: &Config) -> BTreeMap<String, Value> {
    let mut projects = config.projects.clone();
    if let Some(Value::Object(managed)) = view.setting(MANAGED_PROJECTS) {
        for (id, definition) in managed {
            let mut definition = definition;
            if let Value::Object(map) = &mut definition {
                map.entry("auto_install_dependencies").or_insert(Value::Bool(true));
                map.entry("evidence_globs")
                    .or_insert_with(|| serde_json::json!(["*.png", "*.json"]));
            }
            projects.insert(id, definition);
        }
    }
    if let Some(Value::Object(catalog)) = view.setting(PROJECT_CATALOG) {
        projects.extend(catalog);
    }
    if let Some(Value::Object(bindings)) = view.setting(PROJECT_HISTORY_BINDINGS) {
        for (id, directories) in bindings {
            if let Some(Value::Object(policy)) = projects.get_mut(&id) {
                policy.insert("history_directories".to_string(), directories);
            }
        }
    }
    // IDEAS-01: the live idea branches of each project, so every check that takes the policy accepts them.
    crate::ideas::overlay(view, &mut projects);
    // NEW-TARGET-BRANCH-01: the owner-named new merge branches GitHub's branch list shows exist.
    crate::projects::overlay_new_branches(view, &mut projects);
    projects
}

/// v1's `Controller.project(project_id)` (`controller.py:176-179`): the effective policy (see
/// [`effective_projects`]), or v1's `ValueError("Project is not enrolled")` as a 400. The id is filled in when the
/// policy has none, as the file's policies do not repeat their key.
pub fn effective_project(view: &dyn View, config: &Config, id: &str) -> Result<Project, Rejection> {
    let not_enrolled = || Rejection::BadRequest("Project is not enrolled".to_string());
    let mut policy = effective_projects(view, config).remove(id).ok_or_else(not_enrolled)?;
    if let Value::Object(map) = &mut policy {
        map.entry("id").or_insert_with(|| Value::String(id.to_string()));
    }
    Project::from_v1(&policy).map_err(|_| not_enrolled())
}

/// v1 `LEASE_SECONDS` (`controller.py:20`): a grant and every heartbeat set `lease_until = now + 90 s`.
pub const LEASE_SECONDS: i64 = 90;
/// v1 `FRESH_SECONDS` (`controller.py:21`): a worker is online while its last contact is younger than 45 s.
pub const FRESH_SECONDS: i64 = 45;
/// v1's clock thread period (`swarmhub/server.py:769`).
pub const TICK_SECONDS: i64 = 2;

/// Configuration the deciders read.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Lease length in seconds.
    pub lease_seconds: i64,
    /// Worker freshness in seconds.
    pub fresh_seconds: i64,
    /// The tick period in seconds.
    pub tick_seconds: i64,
    /// Configured project policies by id, as `controller.json` holds them.
    pub projects: BTreeMap<String, Value>,
    /// Every other `controller.json` key, verbatim (for example `evidence_answer_workers`, `session_history`).
    pub v1: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            lease_seconds: LEASE_SECONDS,
            fresh_seconds: FRESH_SECONDS,
            tick_seconds: TICK_SECONDS,
            projects: BTreeMap::new(),
            v1: Map::new(),
        }
    }
}

impl Config {
    /// The configuration of a v1 `controller.json`: `projects` split out, every other key kept. Secrets are never
    /// in it: v1 refers to token files by path, and the translator drops those paths before the domain sees them.
    pub fn from_v1(controller: &Value) -> Config {
        let mut v1 = controller.as_object().cloned().unwrap_or_default();
        let projects = match v1.remove("projects") {
            Some(Value::Object(map)) => map.into_iter().collect(),
            _ => BTreeMap::new(),
        };
        Config {
            projects,
            v1,
            ..Config::default()
        }
    }

    /// A project policy of the file only; deciders read [`effective_project`], which adds the owner's changes.
    pub fn project(&self, id: &str) -> Option<&Value> {
        self.projects.get(id)
    }

    /// A top-level v1 key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.v1.get(key)
    }
}

/// v1's steering cap per job (`swarmhub/live.py` `MAX_STEERS`).
pub const V1_STEER_LIMIT: usize = 10;
/// The largest steering cap the configuration may set under `SteerLimit`.
pub const MAX_STEER_LIMIT: usize = 100;
/// The configuration key of the steering cap (`SteerLimit`), beside v1's `controller.json` keys.
pub const STEER_LIMIT_KEY: &str = "steer_limit";

/// The most steering messages one job takes (pending and applied ones count).
///
/// In parity mode this is v1's 10. With `SteerLimit` it is a configurable safety limit: the configuration's
/// `steer_limit`, an integer clamped to 1 to [`MAX_STEER_LIMIT`]; a missing or malformed value keeps v1's 10.
pub fn steer_limit(flags: &kordlet_types::Flags, config: &Config) -> usize {
    if !flags.on(kordlet_types::Flag::SteerLimit) {
        return V1_STEER_LIMIT;
    }
    config
        .get(STEER_LIMIT_KEY)
        .and_then(Value::as_u64)
        .map_or(V1_STEER_LIMIT, |n| {
            usize::try_from(n).unwrap_or(MAX_STEER_LIMIT).clamp(1, MAX_STEER_LIMIT)
        })
}

/// v1's refusal of a steer past the cap, with the cap in force ([`steer_limit`]); at v1's cap it is v1's text.
pub fn steer_limit_reason(limit: usize) -> String {
    format!("This agent already received the maximum of {limit} steering messages")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn v1_configuration_splits_projects_and_keeps_the_rest() {
        let config = Config::from_v1(
            &json!({"projects": {"demo": {"max_attempts": 2}}, "evidence_answer_workers": ["worker-1"]}),
        );
        assert_eq!(config.project("demo"), Some(&json!({"max_attempts": 2})));
        assert_eq!(config.get("evidence_answer_workers"), Some(&json!(["worker-1"])));
        assert_eq!(config.lease_seconds, 90);
        assert_eq!(config.fresh_seconds, 45);
        assert_eq!(Config::from_v1(&json!(null)), Config::default());
    }

    // `SteerLimit` off keeps v1's 10 whatever the configuration says; on, the configured cap applies, clamped, and a
    // missing or malformed value keeps 10. v1's refusal text is unchanged at 10.
    #[test]
    fn the_steer_limit_is_v1s_ten_unless_the_flag_lets_the_configuration_set_it() {
        let off = kordlet_types::Flags::default();
        let on = kordlet_types::Flags::from_iter([kordlet_types::Flag::SteerLimit]);
        let set = |v: Value| Config::from_v1(&json!({ STEER_LIMIT_KEY: v }));
        assert_eq!(steer_limit(&off, &set(json!(25))), 10);
        assert_eq!(steer_limit(&on, &Config::default()), 10);
        assert_eq!(steer_limit(&on, &set(json!(25))), 25);
        assert_eq!(steer_limit(&on, &set(json!(0))), 1);
        assert_eq!(steer_limit(&on, &set(json!(100_000))), MAX_STEER_LIMIT);
        assert_eq!(steer_limit(&on, &set(json!("25"))), 10);
        assert_eq!(steer_limit(&on, &set(json!(-3))), 10);
        assert_eq!(
            steer_limit_reason(V1_STEER_LIMIT),
            "This agent already received the maximum of 10 steering messages"
        );
    }

    #[test]
    fn the_effective_policy_overlays_the_owner_settings_on_the_file() {
        use crate::view::MemView;
        let config = Config::from_v1(&json!({"projects": {
            "demo": {"max_attempts": 2},
            "other": {"max_attempts": 1, "github_repo": "o/other"},
        }}));
        let mut view = MemView::new();
        assert_eq!(
            effective_project(&view, &config, "demo").map(|p| p.to_v1()),
            Ok(json!({"id": "demo", "max_attempts": 2}))
        );
        view.put_setting(
            MANAGED_PROJECTS,
            json!({"managed-1": {"managed": true, "max_attempts": 3}}),
        );
        view.put_setting(PROJECT_CATALOG, json!({"other": {"catalog": true, "max_attempts": 2}}));
        view.put_setting(
            PROJECT_HISTORY_BINDINGS,
            json!({"demo": [{"path": "/h"}], "missing": [{"path": "/x"}]}),
        );
        let all = effective_projects(&view, &config);
        assert_eq!(all.keys().collect::<Vec<_>>(), ["demo", "managed-1", "other"]);
        assert_eq!(
            all["managed-1"],
            json!({"managed": true, "max_attempts": 3, "auto_install_dependencies": true,
                "evidence_globs": ["*.png", "*.json"]})
        );
        // A catalog project replaces the file's policy whole.
        assert_eq!(all["other"], json!({"catalog": true, "max_attempts": 2}));
        assert_eq!(all["demo"]["history_directories"], json!([{"path": "/h"}]));
        assert_eq!(
            effective_project(&view, &config, "nope"),
            Err(Rejection::BadRequest("Project is not enrolled".into()))
        );
        assert_eq!(
            effective_project(&view, &config, "managed-1").map(|p| p.id().to_string()),
            Ok("managed-1".to_string())
        );
    }
}
