//! Explain records: why a ready step was not assigned in a scheduling pass, and what would lift it
//! (`ARCHITECTURE.md` 4.3). The time ledger uses the code as the cause of every queued second; the UI shows the
//! detail.

use serde_json::{Value, json};

/// Why one ready step stayed unassigned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explain {
    pub step_id: String,
    /// `queued.no_slot`, `queued.provider_unavailable`, `queued.quota`, `queued.resource`, `queued.workspace_busy`,
    /// `queued.landing_train`, `capacity.memory_pressure`, `capacity.disk_low`, `queued.ineligible`,
    /// `queued.publisher_unavailable`, `queued.idea_landing`, `queued.unknown_machine`.
    pub code: String,
    /// The numbers: `4 of 4 agent slots busy`, the reset time, the binding reason.
    pub detail: String,
    /// What would lift it.
    pub lifts: String,
}

impl Explain {
    pub fn new(step_id: &str, code: &str, detail: impl Into<String>, lifts: impl Into<String>) -> Explain {
        Explain {
            step_id: step_id.to_string(),
            code: code.to_string(),
            detail: detail.into(),
            lifts: lifts.into(),
        }
    }

    /// The span cause the time ledger records: the code after `queued.` (`no_slot`, `quota`, ...).
    pub fn cause(&self) -> &str {
        self.code.strip_prefix("queued.").unwrap_or(&self.code)
    }

    pub fn to_json(&self) -> Value {
        json!({"step_id": self.step_id, "code": self.code, "detail": self.detail, "lifts": self.lifts})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cause_is_the_code_without_its_family() {
        let e = Explain::new("s1", "queued.no_slot", "4 of 4 agent slots busy", "a slot frees");
        assert_eq!(e.cause(), "no_slot");
        assert_eq!(
            Explain::new("s1", "capacity.disk_low", "", "").cause(),
            "capacity.disk_low"
        );
        assert_eq!(e.to_json()["detail"], "4 of 4 agent slots busy");
    }
}
