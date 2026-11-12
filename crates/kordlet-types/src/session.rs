//! The fields every session records from the first v2 release (`ARCHITECTURE.md` 3.5).
//!
//! Learning quality is bounded by what the journal holds, so a value that is not known is written as `"unknown"`,
//! never defaulted. Every field of [`SessionStart`] is required when it is read back: a payload that leaves one out
//! does not deserialise (rule R9).

use serde::de::{Deserializer, Error as _};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The text an unknown value serialises as.
pub const UNKNOWN: &str = "unknown";

/// A value or the explicit statement that it is not known. Serialises as the value or the string "unknown".
///
/// For `Known<String>` the text `"unknown"` itself reads back as `Unknown`; no real value of these fields is that
/// word.
#[derive(Debug, Clone, PartialEq)]
pub enum Known<T> {
    Value(T),
    Unknown,
}

impl<T> Known<T> {
    /// The value, if known.
    pub fn value(&self) -> Option<&T> {
        match self {
            Known::Value(v) => Some(v),
            Known::Unknown => None,
        }
    }

    /// Whether the value is known.
    pub fn is_known(&self) -> bool {
        matches!(self, Known::Value(_))
    }
}

impl<T> From<Option<T>> for Known<T> {
    fn from(value: Option<T>) -> Self {
        value.map_or(Known::Unknown, Known::Value)
    }
}

impl<T: Serialize> Serialize for Known<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Known::Value(v) => v.serialize(serializer),
            Known::Unknown => serializer.serialize_str(UNKNOWN),
        }
    }
}

impl<'de, T: serde::de::DeserializeOwned> Deserialize<'de> for Known<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value.as_str() == Some(UNKNOWN) {
            return Ok(Known::Unknown);
        }
        serde_json::from_value(value)
            .map(Known::Value)
            .map_err(D::Error::custom)
    }
}

/// One candidate of a routing decision: a route a step could take.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteCandidate {
    /// A stable identifier of the route within the decision.
    pub id: String,
    pub executor: Known<String>,
    pub provider: Known<String>,
    pub model: Known<String>,
    pub account: Known<String>,
    pub node: Known<String>,
    /// Further features the policy scored, kept for off-policy evaluation.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub features: Map<String, Value>,
}

/// A routing decision with the propensity of every candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteDecision {
    pub candidates: Vec<RouteCandidate>,
    pub propensities: Vec<f64>,
    pub chosen: usize,
    pub policy_version: String,
}

/// Why a [`RouteDecision`] is not well formed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteDecisionError {
    #[error("a routing decision has one propensity per candidate")]
    PropensityCount,
    #[error("the chosen index is not a candidate")]
    ChosenOutOfRange,
    #[error("propensities are finite, between 0 and 1, and sum to 1")]
    BadPropensities,
}

impl RouteDecision {
    /// Checks the shape: one propensity per candidate, each in `[0, 1]`, summing to 1 within 1e-6, and a chosen
    /// index inside the candidates.
    pub fn validate(&self) -> Result<(), RouteDecisionError> {
        if self.candidates.len() != self.propensities.len() {
            return Err(RouteDecisionError::PropensityCount);
        }
        if self.chosen >= self.candidates.len() {
            return Err(RouteDecisionError::ChosenOutOfRange);
        }
        let in_range = self
            .propensities
            .iter()
            .all(|p| p.is_finite() && (0.0..=1.0).contains(p));
        let sum: f64 = self.propensities.iter().sum();
        if !in_range || (sum - 1.0).abs() > 1e-6 {
            return Err(RouteDecisionError::BadPropensities);
        }
        Ok(())
    }
}

/// Mandatory on `session.started` and `attempt.started`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionStart {
    pub executor: Known<String>,
    pub provider: Known<String>,
    pub model: Known<String>,
    pub effort: Known<String>,
    pub account: Known<String>,
    pub kit_hash: Known<String>,
    pub kit_layers: Vec<String>,
    pub retrieval_id: Known<String>,
    pub route: Known<RouteDecision>,
    pub sandbox_profile: Known<String>,
    pub role: Known<String>,
    pub parent_session: Option<String>,
}

impl SessionStart {
    /// The field names, all required on the wire.
    pub const FIELDS: [&'static str; 12] = [
        "executor",
        "provider",
        "model",
        "effort",
        "account",
        "kit_hash",
        "kit_layers",
        "retrieval_id",
        "route",
        "sandbox_profile",
        "role",
        "parent_session",
    ];
}

/// Every field is required, `parent_session` included (as `null` when there is none), so a writer cannot leave a
/// learning field out by accident.
impl<'de> Deserialize<'de> for SessionStart {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::<String, Value>::deserialize(deserializer)?;
        if let Some(missing) = SessionStart::FIELDS.iter().find(|f| !map.contains_key(**f)) {
            return Err(D::Error::custom(format!("session start field `{missing}` is missing")));
        }
        fn take<T: serde::de::DeserializeOwned, E: serde::de::Error>(
            map: &mut Map<String, Value>,
            key: &str,
        ) -> Result<T, E> {
            let value = map.remove(key).unwrap_or(Value::Null);
            serde_json::from_value(value).map_err(|e| E::custom(format!("session start field `{key}`: {e}")))
        }
        Ok(SessionStart {
            executor: take(&mut map, "executor")?,
            provider: take(&mut map, "provider")?,
            model: take(&mut map, "model")?,
            effort: take(&mut map, "effort")?,
            account: take(&mut map, "account")?,
            kit_hash: take(&mut map, "kit_hash")?,
            kit_layers: take(&mut map, "kit_layers")?,
            retrieval_id: take(&mut map, "retrieval_id")?,
            route: take(&mut map, "route")?,
            sandbox_profile: take(&mut map, "sandbox_profile")?,
            role: take(&mut map, "role")?,
            parent_session: take(&mut map, "parent_session")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decision() -> RouteDecision {
        let candidate = |id: &str| RouteCandidate {
            id: id.to_string(),
            executor: Known::Value("claude-cli".to_string()),
            provider: Known::Value("anthropic".to_string()),
            model: Known::Unknown,
            account: Known::Value("acct-1".to_string()),
            node: Known::Value("worker-1".to_string()),
            features: Map::new(),
        };
        RouteDecision {
            candidates: vec![candidate("a"), candidate("b")],
            propensities: vec![0.75, 0.25],
            chosen: 0,
            policy_version: "parity-1".to_string(),
        }
    }

    #[test]
    fn unknown_serialises_as_the_word() {
        assert_eq!(
            serde_json::to_value(Known::<String>::Unknown).unwrap(),
            json!("unknown")
        );
        assert_eq!(serde_json::to_value(Known::Value(3)).unwrap(), json!(3));
        assert_eq!(
            serde_json::from_value::<Known<u32>>(json!("unknown")).unwrap(),
            Known::Unknown
        );
        assert_eq!(serde_json::from_value::<Known<u32>>(json!(4)).unwrap(), Known::Value(4));
        assert!(serde_json::from_value::<Known<u32>>(json!("four")).is_err());
        assert_eq!(Known::from(None::<u8>), Known::Unknown);
        assert!(Known::Value(1).is_known());
    }

    #[test]
    fn route_decision_validation() {
        let mut d = decision();
        assert_eq!(d.validate(), Ok(()));
        d.chosen = 2;
        assert_eq!(d.validate(), Err(RouteDecisionError::ChosenOutOfRange));
        d.chosen = 1;
        d.propensities = vec![0.5, 0.6];
        assert_eq!(d.validate(), Err(RouteDecisionError::BadPropensities));
        d.propensities = vec![1.0];
        assert_eq!(d.validate(), Err(RouteDecisionError::PropensityCount));
    }

    #[test]
    fn session_start_round_trips_and_requires_every_field() {
        let start = SessionStart {
            executor: Known::Value("codex-appserver".to_string()),
            provider: Known::Value("openai".to_string()),
            model: Known::Unknown,
            effort: Known::Value("medium".to_string()),
            account: Known::Unknown,
            kit_hash: Known::Value("ab".repeat(32)),
            kit_layers: vec!["builtin".to_string()],
            retrieval_id: Known::Unknown,
            route: Known::Value(decision()),
            sandbox_profile: Known::Value("workspace".to_string()),
            role: Known::Value("implement".to_string()),
            parent_session: None,
        };
        let value = serde_json::to_value(&start).unwrap();
        assert_eq!(value["model"], "unknown");
        assert_eq!(value["parent_session"], Value::Null);
        assert_eq!(serde_json::from_value::<SessionStart>(value.clone()).unwrap(), start);
        for field in SessionStart::FIELDS {
            let mut partial = value.clone();
            partial.as_object_mut().unwrap().remove(field);
            let err = serde_json::from_value::<SessionStart>(partial).unwrap_err().to_string();
            assert!(err.contains(field), "{field}: {err}");
        }
    }
}
