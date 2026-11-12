//! Recovery state: v1's `run.recovery` sub-object (what the owner sees) and its `recovery:<run_id>` setting (the
//! durable decision history and the deferred waits).
//!
//! Both are typed documents in the style of the entity files: named fields are typed, every other key stays in
//! `ext`, and a round trip reproduces the v1 JSON.

use serde_json::{Map, Value};

/// The setting key of a run's recovery ledger.
pub fn ledger_key(run_id: &str) -> String {
    format!("recovery:{run_id}")
}

/// `run.recovery` (`controller.py:1887-1918, 1762-1779, 2009-2031`): `status` is `needs_owner`, `waiting`,
/// `queued`, `running` or `recovered`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecoveryState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_owner: Option<bool>,
    #[serde(flatten)]
    pub ext: Map<String, Value>,
}

impl RecoveryState {
    /// Reads `run.recovery`; anything that is not an object reads as empty.
    pub fn from_v1(value: &Value) -> RecoveryState {
        let Some(map) = value.as_object() else {
            return RecoveryState::default();
        };
        let mut ext = map.clone();
        let mut text = |key: &str| match ext.get(key) {
            Some(Value::String(s)) => {
                let s = s.clone();
                ext.remove(key);
                Some(s)
            }
            _ => None,
        };
        let status = text("status");
        let reason_code = text("reason_code");
        let summary = text("summary");
        let job_id = text("job_id");
        let stage = text("stage");
        let requires_owner = match ext.get("requires_owner") {
            Some(Value::Bool(b)) => {
                let b = *b;
                ext.remove("requires_owner");
                Some(b)
            }
            _ => None,
        };
        RecoveryState {
            status,
            reason_code,
            summary,
            job_id,
            stage,
            requires_owner,
            ext,
        }
    }

    /// Writes `run.recovery` back.
    pub fn to_v1(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Object(Map::new()))
    }
}

/// The `recovery:<run_id>` setting: `{history: [decision...], waiting: {job_id: {failure_id, not_before}}}`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecoveryLedger {
    /// Applied decisions (`applied: true`) and the first record of every other action per failure.
    #[serde(default)]
    pub history: Vec<Value>,
    /// Deferred waits by step id.
    #[serde(default)]
    pub waiting: Map<String, Value>,
    #[serde(flatten)]
    pub ext: Map<String, Value>,
}

impl RecoveryLedger {
    /// Reads the setting; a missing or malformed setting is v1's default `{"history": [], "waiting": {}}`.
    pub fn from_v1(value: Option<&Value>) -> RecoveryLedger {
        let Some(Value::Object(map)) = value else {
            return RecoveryLedger::default();
        };
        let mut ext = map.clone();
        let history = match ext.remove("history") {
            Some(Value::Array(items)) => items,
            Some(other) => {
                ext.insert("history".to_string(), other);
                Vec::new()
            }
            None => Vec::new(),
        };
        let waiting = match ext.remove("waiting") {
            Some(Value::Object(map)) => map,
            Some(other) => {
                ext.insert("waiting".to_string(), other);
                Map::new()
            }
            None => Map::new(),
        };
        RecoveryLedger { history, waiting, ext }
    }

    /// Writes the setting back.
    pub fn to_v1(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Object(Map::new()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_public_state_and_the_ledger_round_trip() {
        let public = json!({"status": "waiting", "reason_code": "workflow_jobs_active", "summary": "s",
            "job_id": "job-1", "stage": "review", "requires_owner": false, "attempt": 1, "limit": 8,
            "not_before": 1700000005.5, "next_action": null});
        let state = RecoveryState::from_v1(&public);
        assert_eq!(state.status.as_deref(), Some("waiting"));
        assert_eq!(state.requires_owner, Some(false));
        assert_eq!(state.to_v1(), public);
        assert_eq!(RecoveryState::from_v1(&json!("x")), RecoveryState::default());
        let ledger = json!({"history": [{"failure_id": "f", "action": "wait"}],
            "waiting": {"job-1": {"failure_id": "f", "not_before": 1.5}}, "x": 1});
        let typed = RecoveryLedger::from_v1(Some(&ledger));
        assert_eq!(typed.history.len(), 1);
        assert_eq!(typed.to_v1(), ledger);
        assert_eq!(
            RecoveryLedger::from_v1(None).to_v1(),
            json!({"history": [], "waiting": {}})
        );
        assert_eq!(ledger_key("run-1"), "recovery:run-1");
    }
}
