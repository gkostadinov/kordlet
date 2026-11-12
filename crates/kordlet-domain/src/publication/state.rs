//! Publication state: v1's `run.publication_wait` and a merge step's `publication_pending` and
//! `publication_polling`. P1-07 types the fields.

/// `run.publication_wait` (`waiting`, `running`, `needs_owner`, `completed`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PublicationWait {
    #[serde(flatten)]
    pub ext: serde_json::Map<String, serde_json::Value>,
}

/// A merge step's `publication_pending` (`pending, pr_number, pr_url, head, target_branch, phase`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PublicationPending {
    #[serde(flatten)]
    pub ext: serde_json::Map<String, serde_json::Value>,
}
