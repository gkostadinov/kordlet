//! Recovery state: v1's `run.recovery` sub-object and its `recovery:<run_id>` setting. P1-04 types the fields.

/// `run.recovery` (`needs_owner`, `waiting`, `queued`, `running`, `recovered`, and what each carries).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecoveryState {
    #[serde(flatten)]
    pub ext: serde_json::Map<String, serde_json::Value>,
}

/// The `recovery:<run_id>` setting: `{history[], waiting{job_id: {failure_id, not_before}}}`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecoveryLedger {
    #[serde(flatten)]
    pub ext: serde_json::Map<String, serde_json::Value>,
}
