//! Stops: the owner stops `GET /api/v2/stops` lists under `owner_stops`, and the body of
//! `POST /api/v2/stops/<id>/act` (`ARCHITECTURE.md` 4.10, P4-01). The stop record itself is
//! [`crate::events::wait::Stop`], carried by `wait.opened`.

use serde::{Deserialize, Serialize};

use crate::events::wait::{StopAction, StopDefault};

/// One open owner stop as the owner sees it: a parked run's stop, or a learning stop (`audit:<scope>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerStop {
    /// The wait id, or `audit:<kit scope>` for a learning stop.
    pub id: String,
    /// The parked run; none for a learning stop.
    #[serde(default)]
    pub run_id: Option<String>,
    /// One of the six stop classes (`owner.decision`, ...), or `learning`.
    pub class: String,
    pub code: String,
    pub headline: String,
    pub because: String,
    pub kept: String,
    /// The one primary action.
    pub primary: StopAction,
    /// At most two more.
    #[serde(default)]
    pub secondary: Vec<StopAction>,
    pub blocks: String,
    /// How many reminders went out.
    #[serde(default)]
    pub escalations: u32,
    /// What Kordlet does by itself, and when, if nobody answers (a recovery ladder's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<StopDefault>,
    /// A learning stop's kit scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// `POST /api/v2/stops/<id>/act`: the id of one of the stop's actions (`default` takes a stop's default at once).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActBody {
    pub action: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owner_stop_round_trips_and_its_default_is_optional() {
        let stop = OwnerStop {
            id: "wait-1".into(),
            run_id: Some("run-1".into()),
            class: "owner.decision".into(),
            code: "recovery_stopped".into(),
            headline: "Automatic recovery stopped".into(),
            because: "The model refused the task.".into(),
            kept: "All finished work is kept.".into(),
            primary: StopAction {
                id: "default".into(),
                label: "Try another provider now".into(),
                tier: 0,
            },
            secondary: vec![],
            blocks: "This card".into(),
            escalations: 0,
            default: None,
            scope: None,
        };
        let value = serde_json::to_value(&stop).unwrap();
        assert!(value.get("default").is_none() && value.get("scope").is_none());
        let mut with = stop.clone();
        with.default = Some(StopDefault {
            remedy: "other_provider".into(),
            label: "Try another provider".into(),
            at_us: 1,
        });
        let back: OwnerStop = serde_json::from_value(serde_json::to_value(&with).unwrap()).unwrap();
        assert_eq!(back, with);
        let act: ActBody = serde_json::from_str(r#"{"action": "default"}"#).unwrap();
        assert_eq!(act.action, "default");
    }
}
