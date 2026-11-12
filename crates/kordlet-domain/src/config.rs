//! The domain configuration: every limit and default a decider reads.
//!
//! In parity mode the deciders read v1's configuration, so the configuration keeps v1's `controller.json` keys
//! verbatim in `v1` (translated from the file by `kordlet-compat-v1::config_v1`) beside the constants v1 hard-codes.
//! Project policies are entities (`entities::project`); the configured ones seed them.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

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

    /// A configured project policy.
    pub fn project(&self, id: &str) -> Option<&Value> {
        self.projects.get(id)
    }

    /// A top-level v1 key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.v1.get(key)
    }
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
}
