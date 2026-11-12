//! Entity `settings`: one key of v1's `settings(key, data)` table.
//!
//! The document is `{"key": <key>, "data": <value>}` with the setting's key as the entity id, because a value may be
//! any JSON (`paused` is a boolean) while a field change always targets an object. `View::setting(key)` answers the
//! `data` field.

use kordlet_types::events::fields::FieldsSet;
use kordlet_types::{EntityKind, Event, IndexSpec, NewEvent};
use serde_json::{Map, Value};

use crate::entities::run::v1_entity;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("settings");

v1_entity! {
    /// One setting.
    pub struct Setting [KIND] {
        key: String,
        data: Value,
    }
}

impl Setting {
    /// A setting document.
    pub fn new(key: &str, data: Value) -> Setting {
        let mut setting = Setting::default();
        setting.key.set(key.to_string());
        if data.is_null() {
            setting.data.set_null();
        } else {
            setting.data.set(data);
        }
        setting
    }

    /// The value; `null` when it was stored as `null` or is missing.
    pub fn value(&self) -> Value {
        self.data.get().cloned().unwrap_or(Value::Null)
    }
}

/// The event that stores `value` under `key`, as v1's `set_setting` does.
pub fn put(key: &str, value: Value) -> NewEvent {
    let mut set = Map::new();
    set.insert("key".to_string(), Value::String(key.to_string()));
    set.insert("data".to_string(), value);
    NewEvent {
        stream: format!("{}:{key}", KIND.as_str()),
        event: Event::Fields(FieldsSet {
            kind: KIND,
            id: key.to_string(),
            set,
            unset: Vec::new(),
        }),
        actor: String::new(),
        cause: None,
        corr: None,
    }
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::entities::run::V1Entity;
    use crate::entities::run::testing::{assert_round_trip, v1_row};

    #[test]
    fn a_setting_holds_any_json() {
        let paused = Setting::new("paused", json!(true));
        assert_eq!(paused.to_v1(), json!({"key": "paused", "data": true}));
        assert_eq!(
            Setting::new("cursor", Value::Null).to_v1(),
            json!({"key": "cursor", "data": null})
        );
        assert_eq!(Setting::from_v1(&json!({"key": "x"})).unwrap().value(), Value::Null);
        let event = put("paused", json!(false));
        assert_eq!(event.stream, "settings:paused");
        let Event::Fields(fields) = &event.event else {
            panic!("a field change")
        };
        assert_eq!(fields.set.get("data"), Some(&json!(false)));
    }

    proptest! {
        #[test]
        fn synthetic_settings_round_trip(row in v1_row(<Setting as V1Entity>::FIELDS)) {
            assert_round_trip::<Setting>(&row);
        }
    }
}
