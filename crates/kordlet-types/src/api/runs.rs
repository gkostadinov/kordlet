//! Runs and steps in `/api/v2`: what carried a card, phase by phase (`ARCHITECTURE.md` 9.1, BUILD_PLAN P10-01).
//!
//! A step is one phase instance (v1's job). Private fields of a step (its prompt, lease token, routing internals)
//! never appear here.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A run of a card or a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunView {
    pub id: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    /// `queued`, `planning`, `running`, `blocked`, `completed`, `failed`, `cancelled`, ...
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    pub cycle: i64,
    pub created_at: String,
    pub updated_at: String,
    pub steps: Vec<StepView>,
    /// `WorkflowTemplates`: a template run's progress, `{phases: {<id>: {status, ...}}, receipts: {<name>: {phase,
    /// ref, at}}, lane}`; only verified receipts are in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<serde_json::Value>,
}

/// One phase instance of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StepView {
    pub id: String,
    /// `plan`, `implement`, `test`, `review`, `merge`, `deploy`, `answer`, ...
    pub stage: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// `queued`, `running`, `succeeded`, `failed`, `blocked`, `cancelled`, `lost`
    pub status: String,
    pub attempt: i64,
    pub cycle: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    /// The step's own one-line outcome, when it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The model its attempt ran with, when its profile named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The reasoning effort its attempt ran with, when its profile named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// The router chose a lower model or effort than the owner's profile for this attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_profile: Option<bool>,
    /// The owner's files the step was given as context (newest first), when the card had pinned files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<StepAttachment>,
    /// How many pinned files did not fit the step's limit (12 files, 20 MB); absent when none were left out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attachments_omitted: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A file a step was given as context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StepAttachment {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub media_type: String,
    /// `image` or `pdf`.
    pub kind: String,
    pub size: u64,
    pub sha256: String,
    /// `card` or `brainstorm`.
    pub source: String,
}
