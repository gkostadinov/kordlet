//! Entity `settings`: one key of v1's `settings(key, data)` table.
//!
//! The document is `{"key": <key>, "data": <value>}` with the setting's key as the entity id, because a value may be
//! any JSON (`paused` is a boolean) while a field change always targets an object. `View::setting(key)` answers the
//! `data` field.

use kordlet_types::events::fields::FieldsSet;
use kordlet_types::{EntityKind, Event, IndexArg, IndexSpec, NewEvent};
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

/// The index of the settings a periodic pass has work for, by family (the part of the key before the first `:`):
/// `recovery` for a recovery ledger (`recovery:<run>`) with waiting jobs, the only ledgers `expiry`'s walk over
/// deferred recoveries acts on, and `ci_recovery` for an active CI-recovery lineage (`ci_recovery:<root>`: an object
/// with an active run and no completed one), the only lineages `ci_recovery::tick` acts on.
/// The name carries a version: the index is a condition, not a field copy, and a table is rebuilt only when its
/// name or columns change, so bump the suffix whenever the condition that fills it changes.
pub const PENDING_INDEX: &str = "setting_pending_v1";

fn by_pending(doc: &Value) -> Vec<IndexArg> {
    use crate::entities::run::truthy;
    let Some(key) = doc.get("key").and_then(Value::as_str) else {
        return Vec::new();
    };
    let data = doc.get("data").unwrap_or(&Value::Null);
    let pending = match key.split_once(':') {
        Some(("recovery", _)) => data
            .get("waiting")
            .and_then(Value::as_object)
            .is_some_and(|w| !w.is_empty()),
        Some(("ci_recovery", _)) => {
            data.is_object()
                && data.get("active_run_id").is_some_and(truthy)
                && !data.get("completed_run_id").is_some_and(truthy)
        }
        _ => false,
    };
    match key.split_once(':') {
        Some((family, _)) if pending => vec![IndexArg::from(family)],
        _ => Vec::new(),
    }
}

/// The keys of the pending settings of one family (see [`PENDING_INDEX`]).
pub fn pending(view: &dyn crate::view::View, family: &str) -> Vec<String> {
    view.query(PENDING_INDEX, &[IndexArg::from(family)])
        .into_iter()
        .map(|doc| doc.id)
        .collect()
}

/// Registration point: the indexes this entity declares: [`PENDING_INDEX`], so the passes that run on every claim
/// and tick find their few settings without reading every run.
pub fn indexes() -> Vec<IndexSpec> {
    vec![IndexSpec {
        name: PENDING_INDEX,
        kind: KIND,
        columns: &["family"],
        extract: by_pending,
    }]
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
