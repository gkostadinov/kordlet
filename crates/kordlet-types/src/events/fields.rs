//! Document field changes that have no v1 event.
//!
//! State that v1 keeps in document fields with no event of its own is carried by `<entity kind>.fields_set` events
//! (`run.fields_set`, `step.fields_set`, `card.fields_set`, ...) with a field delta: the fields to set and the
//! fields to remove. The payload is `{"id", "kind", "set", "unset"}`; the entity kind is in the payload as well as
//! in the event kind, so a kind this binary has no name for still reads back exactly.

use serde_json::{Map, Value};

use crate::event::{DecodeError, EventFamily};
use crate::index::EntityKind;

/// The suffix of every field-change kind.
pub const SUFFIX: &str = ".fields_set";

/// The version of the field-change payload.
pub const FIELDS_VER: u32 = 1;

/// The entity kinds whose field-change kind has a static name. A field change of any other kind is written under
/// the same `<kind>.fields_set` name by [`FieldsSet::kind_name`]; [`FieldsSet::kind`] then answers the generic
/// `entity.fields_set`.
pub const NAMED: &[(&str, &str)] = &[
    ("account", "account.fields_set"),
    ("approval", "approval.fields_set"),
    ("brainstorm", "brainstorm.fields_set"),
    ("campaign", "campaign.fields_set"),
    ("card", "card.fields_set"),
    ("effect", "effect.fields_set"),
    ("experiment", "experiment.fields_set"),
    ("human_action", "human_action.fields_set"),
    ("landing", "landing.fields_set"),
    ("message", "message.fields_set"),
    ("node", "node.fields_set"),
    ("project", "project.fields_set"),
    ("resource", "resource.fields_set"),
    ("run", "run.fields_set"),
    ("session", "session.fields_set"),
    ("settings", "settings.fields_set"),
    ("step", "step.fields_set"),
    ("wait", "wait.fields_set"),
    ("worker", "worker.fields_set"),
];

/// The static kind answered for an entity kind outside [`NAMED`].
pub const GENERIC: &str = "entity.fields_set";

/// A set of field changes on one document.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldsSet {
    pub kind: EntityKind,
    pub id: String,
    pub set: Map<String, Value>,
    pub unset: Vec<String>,
}

impl FieldsSet {
    /// The exact event kind: `<entity kind>.fields_set`.
    pub fn kind_name(&self) -> String {
        format!("{}{SUFFIX}", self.kind.as_str())
    }

    /// Applies the delta to a JSON object: sets, then removes. A document that is not an object becomes one.
    pub fn apply_to(&self, doc: &mut Value) {
        if !doc.is_object() {
            *doc = Value::Object(Map::new());
        }
        if let Value::Object(map) = doc {
            for (key, value) in &self.set {
                map.insert(key.clone(), value.clone());
            }
            for key in &self.unset {
                map.remove(key);
            }
        }
    }
}

impl EventFamily for FieldsSet {
    const KINDS: &'static [(&'static str, u32)] = &[];

    fn claims(kind: &str) -> Option<u32> {
        let entity = kind.strip_suffix(SUFFIX)?;
        EntityKind::is_valid_name(entity).then_some(FIELDS_VER)
    }

    fn kind(&self) -> &'static str {
        NAMED
            .iter()
            .find(|(entity, _)| *entity == self.kind.as_str())
            .map_or(GENERIC, |(_, kind)| kind)
    }

    fn ver(&self) -> u32 {
        FIELDS_VER
    }

    fn payload(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".to_string(), Value::String(self.id.clone()));
        out.insert("kind".to_string(), Value::String(self.kind.as_str().to_string()));
        out.insert("set".to_string(), Value::Object(self.set.clone()));
        out.insert(
            "unset".to_string(),
            Value::Array(self.unset.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(out)
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        let bad = |why: &str| DecodeError::BadPayload {
            kind: kind.to_string(),
            reason: why.to_string(),
        };
        let named = kind
            .strip_suffix(SUFFIX)
            .ok_or_else(|| DecodeError::UnknownKind(kind.to_string()))?;
        let object = payload.as_object().ok_or_else(|| bad("the payload is not an object"))?;
        let entity = match object.get("kind") {
            Some(Value::String(s)) => s.clone(),
            None => named.to_string(),
            Some(_) => return Err(bad("`kind` is not a string")),
        };
        if !EntityKind::is_valid_name(&entity) || (named != "entity" && named != entity) {
            return Err(bad("the entity kind does not match the event kind"));
        }
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("`id` is not a string"))?;
        let set = match object.get("set") {
            Some(Value::Object(map)) => map.clone(),
            None => Map::new(),
            Some(_) => return Err(bad("`set` is not an object")),
        };
        let unset = match object.get("unset") {
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| bad("`unset` holds a non-string"))?,
            None => Vec::new(),
            Some(_) => return Err(bad("`unset` is not an array")),
        };
        Ok(FieldsSet {
            kind: EntityKind::owned(entity),
            id: id.to_string(),
            set,
            unset,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample(kind: &'static str) -> FieldsSet {
        let mut set = Map::new();
        set.insert("summary".into(), json!("Waiting for checks"));
        FieldsSet {
            kind: EntityKind::new(kind),
            id: "run-1".into(),
            set,
            unset: vec!["routing".into()],
        }
    }

    #[test]
    fn kinds() {
        assert_eq!(sample("run").kind(), "run.fields_set");
        assert_eq!(sample("gizmo").kind(), GENERIC);
        assert_eq!(sample("gizmo").kind_name(), "gizmo.fields_set");
        assert_eq!(FieldsSet::claims("run.fields_set"), Some(1));
        assert_eq!(FieldsSet::claims("Run.fields_set"), None);
        assert_eq!(FieldsSet::claims("run.created"), None);
    }

    #[test]
    fn round_trip_under_either_name() {
        for kind in ["run", "gizmo"] {
            let f = sample(kind);
            assert_eq!(FieldsSet::decode(&f.kind_name(), 1, &f.payload()).unwrap(), f);
            assert_eq!(FieldsSet::decode(f.kind(), 1, &f.payload()).unwrap(), f);
        }
        assert!(FieldsSet::decode("card.fields_set", 1, &sample("run").payload()).is_err());
        assert!(FieldsSet::decode("run.fields_set", 1, &json!({"set": {}})).is_err());
    }

    #[test]
    fn apply_sets_then_unsets() {
        let mut doc = json!({"routing": {"x": 1}, "status": "running"});
        sample("run").apply_to(&mut doc);
        assert_eq!(doc, json!({"status": "running", "summary": "Waiting for checks"}));
        let mut not_object = json!(3);
        sample("run").apply_to(&mut not_object);
        assert_eq!(not_object, json!({"summary": "Waiting for checks"}));
    }
}
