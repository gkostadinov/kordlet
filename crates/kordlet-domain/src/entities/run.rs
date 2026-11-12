//! Entity `run`: one card's or request's execution, and the typed-document machinery every entity file uses.
//!
//! Every entity is a v1 document made typed. A typed field is a [`Field`]: absent, explicitly `null`, or a value,
//! because v1 rows distinguish a missing key from a `null` one and a round trip must reproduce both. A v1 value
//! whose JSON type does not match the typed field (an integer where a string is expected, a status this binary does
//! not know, a float where an integer is expected) is not coerced: it stays in `ext` verbatim, under its own key,
//! and the typed field stays absent. So `from_v1` never fails on an object and `to_v1(from_v1(row))` equals `row` as
//! canonical semantic JSON, numeric literals included (an integer stays an integer, a float keeps its value).

use std::fmt;

use kordlet_types::{EntityDoc, EntityKind, IndexArg, IndexSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("run");

/// One typed field of a v1 document.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Field<T> {
    /// The key is not in the document.
    #[default]
    Absent,
    /// The key is present with the value `null`.
    Null,
    /// The key holds a value of the field's type.
    Value(T),
}

impl<T> Field<T> {
    /// The value, when there is one.
    pub fn get(&self) -> Option<&T> {
        match self {
            Field::Value(v) => Some(v),
            Field::Absent | Field::Null => None,
        }
    }

    /// A mutable reference to the value, when there is one.
    pub fn get_mut(&mut self) -> Option<&mut T> {
        match self {
            Field::Value(v) => Some(v),
            Field::Absent | Field::Null => None,
        }
    }

    /// The value, consuming the field.
    pub fn into_option(self) -> Option<T> {
        match self {
            Field::Value(v) => Some(v),
            Field::Absent | Field::Null => None,
        }
    }

    /// Whether the key is missing.
    pub fn is_absent(&self) -> bool {
        matches!(self, Field::Absent)
    }

    /// Whether the key holds `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Field::Null)
    }

    /// Whether the key holds a value.
    pub fn is_value(&self) -> bool {
        matches!(self, Field::Value(_))
    }

    /// Sets a value.
    pub fn set(&mut self, value: T) {
        *self = Field::Value(value);
    }

    /// Writes `null`, as v1 does with `job["worker_id"] = None`.
    pub fn set_null(&mut self) {
        *self = Field::Null;
    }

    /// Removes the typed value. A v1 value of another JSON type kept verbatim in `ext` under the same key is not
    /// touched and is written back by `to_v1`; the entity's `unset(key)` removes both.
    pub fn remove(&mut self) {
        *self = Field::Absent;
    }
}

impl<T: Clone> Field<T> {
    /// The value, or a default.
    pub fn value_or(&self, default: T) -> T {
        self.get().cloned().unwrap_or(default)
    }
}

impl Field<String> {
    /// The value as a string slice.
    pub fn as_deref(&self) -> Option<&str> {
        self.get().map(String::as_str)
    }
}

impl<T> From<Option<T>> for Field<T> {
    /// `None` becomes `null`, as Python writes it.
    fn from(value: Option<T>) -> Self {
        match value {
            Some(v) => Field::Value(v),
            None => Field::Null,
        }
    }
}

impl<T> From<T> for Field<T> {
    fn from(value: T) -> Self {
        Field::Value(value)
    }
}

/// A document that is not a JSON object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityError {
    pub kind: &'static str,
    pub message: String,
}

impl fmt::Display for EntityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} document: {}", self.kind, self.message)
    }
}

impl std::error::Error for EntityError {}

/// What every typed v1 document offers. Implemented by [`v1_entity!`].
pub trait V1Entity: Sized + Clone {
    /// The entity kind.
    const KIND: EntityKind;
    /// The keys of the typed fields.
    const FIELDS: &'static [&'static str];
    /// Reads a v1 row. Fails only when the row is not a JSON object.
    fn from_v1(value: &Value) -> Result<Self, EntityError>;
    /// Writes the v1 row back.
    fn to_v1(&self) -> Value;

    /// The document's id, when it has a string one.
    fn doc_id(&self) -> Option<String> {
        self.to_v1().get("id").and_then(Value::as_str).map(str::to_string)
    }

    /// The document's status column: its `status` field when that is a string.
    fn doc_status(&self) -> Option<String> {
        self.to_v1().get("status").and_then(Value::as_str).map(str::to_string)
    }

    /// The journal form of this document.
    fn to_doc(&self, id: &str, rev: i64) -> EntityDoc {
        let doc = self.to_v1();
        let status = doc.get("status").and_then(Value::as_str).map(str::to_string);
        EntityDoc {
            kind: Self::KIND,
            id: id.to_string(),
            rev,
            status,
            doc,
        }
    }

    /// Reads the journal form; `None` when the document is of another kind or not an object.
    fn from_doc(doc: &EntityDoc) -> Option<Self> {
        if doc.kind != Self::KIND {
            return None;
        }
        Self::from_v1(&doc.doc).ok()
    }
}

/// Reads one typed field out of a v1 object. A value of another JSON type stays in `ext`.
#[doc(hidden)]
pub fn take_field<T: serde::de::DeserializeOwned + Serialize>(ext: &mut Map<String, Value>, key: &str) -> Field<T> {
    match ext.get(key) {
        None => Field::Absent,
        Some(Value::Null) => {
            ext.remove(key);
            Field::Null
        }
        Some(raw) => match serde_json::from_value::<T>(raw.clone()) {
            // Only a value that writes back to exactly the same JSON is typed; anything lossy stays verbatim.
            Ok(typed) if serde_json::to_value(&typed).ok().as_ref() == Some(raw) => {
                ext.remove(key);
                Field::Value(typed)
            }
            _ => Field::Absent,
        },
    }
}

/// Writes one typed field into a v1 object.
#[doc(hidden)]
pub fn put_field<T: Serialize>(out: &mut Map<String, Value>, key: &str, field: &Field<T>) {
    match field {
        Field::Absent => {}
        Field::Null => {
            out.insert(key.to_string(), Value::Null);
        }
        Field::Value(v) => {
            if let Ok(value) = serde_json::to_value(v) {
                out.insert(key.to_string(), value);
            }
        }
    }
}

/// Declares a typed v1 document: every field a [`Field`], the rest in `ext`, with `from_v1`, `to_v1` and serde.
macro_rules! v1_entity {
    (
        $(#[$meta:meta])*
        pub struct $name:ident [$kind:path] {
            $( $(#[$fmeta:meta])* $field:ident : $ty:ty ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq)]
        pub struct $name {
            $( $(#[$fmeta])* pub $field: $crate::entities::run::Field<$ty>, )*
            /// Every key this type does not name, and every named key whose v1 value has another JSON type, verbatim.
            pub ext: serde_json::Map<String, serde_json::Value>,
        }

        impl $name {
            /// Reads a v1 row. Fails only when the row is not a JSON object.
            pub fn from_v1(value: &serde_json::Value) -> Result<Self, $crate::entities::run::EntityError> {
                let Some(object) = value.as_object() else {
                    return Err($crate::entities::run::EntityError {
                        kind: stringify!($name),
                        message: "not a JSON object".to_string(),
                    });
                };
                let mut ext = object.clone();
                $( let $field = $crate::entities::run::take_field(&mut ext, stringify!($field)); )*
                Ok($name { $( $field, )* ext })
            }

            /// Removes a key: the typed field and any verbatim value `ext` keeps under it, as v1's `row.pop(key)`.
            pub fn unset(&mut self, key: &str) {
                $( if key == stringify!($field) { self.$field.remove(); } )*
                self.ext.remove(key);
            }

            /// Writes the v1 row back: typed fields, then `ext` for every key no typed field holds.
            pub fn to_v1(&self) -> serde_json::Value {
                let mut out = serde_json::Map::new();
                $( $crate::entities::run::put_field(&mut out, stringify!($field), &self.$field); )*
                for (key, value) in &self.ext {
                    if !out.contains_key(key) {
                        out.insert(key.clone(), value.clone());
                    }
                }
                serde_json::Value::Object(out)
            }
        }

        impl $crate::entities::run::V1Entity for $name {
            const KIND: kordlet_types::EntityKind = $kind;
            const FIELDS: &'static [&'static str] = &[$( stringify!($field) ),*];
            fn from_v1(value: &serde_json::Value) -> Result<Self, $crate::entities::run::EntityError> {
                $name::from_v1(value)
            }
            fn to_v1(&self) -> serde_json::Value {
                $name::to_v1(self)
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.to_v1().serialize(serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = serde_json::Value::deserialize(deserializer)?;
                $name::from_v1(&value).map_err(serde::de::Error::custom)
            }
        }
    };
}
pub(crate) use v1_entity;

/// A run's status: v1's seventeen written values plus `parked` and `landing` (written only with flags on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Planning,
    Running,
    Implementing,
    Testing,
    Reviewing,
    Merging,
    Deploying,
    Planned,
    Implemented,
    Tested,
    Verified,
    Completed,
    Failed,
    Blocked,
    Cancelled,
    Brainstorming,
    BrainstormReady,
    Parked,
    Landing,
}

impl RunStatus {
    /// Every status, v1's first.
    pub const ALL: [RunStatus; 19] = [
        RunStatus::Planning,
        RunStatus::Running,
        RunStatus::Implementing,
        RunStatus::Testing,
        RunStatus::Reviewing,
        RunStatus::Merging,
        RunStatus::Deploying,
        RunStatus::Planned,
        RunStatus::Implemented,
        RunStatus::Tested,
        RunStatus::Verified,
        RunStatus::Completed,
        RunStatus::Failed,
        RunStatus::Blocked,
        RunStatus::Cancelled,
        RunStatus::Brainstorming,
        RunStatus::BrainstormReady,
        RunStatus::Parked,
        RunStatus::Landing,
    ];

    /// The stored text.
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Planning => "planning",
            RunStatus::Running => "running",
            RunStatus::Implementing => "implementing",
            RunStatus::Testing => "testing",
            RunStatus::Reviewing => "reviewing",
            RunStatus::Merging => "merging",
            RunStatus::Deploying => "deploying",
            RunStatus::Planned => "planned",
            RunStatus::Implemented => "implemented",
            RunStatus::Tested => "tested",
            RunStatus::Verified => "verified",
            RunStatus::Completed => "completed",
            RunStatus::Failed => "failed",
            RunStatus::Blocked => "blocked",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Brainstorming => "brainstorming",
            RunStatus::BrainstormReady => "brainstorm_ready",
            RunStatus::Parked => "parked",
            RunStatus::Landing => "landing",
        }
    }

    /// Parses the stored text.
    pub fn parse(text: &str) -> Option<RunStatus> {
        RunStatus::ALL.into_iter().find(|s| s.as_str() == text)
    }

    /// v1's `TERMINAL` (`controller.py:26`): completed, failed, cancelled and blocked.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled | RunStatus::Blocked
        )
    }

    /// Whether v1 ever writes it.
    pub fn is_v1(self) -> bool {
        !matches!(self, RunStatus::Parked | RunStatus::Landing)
    }
}

/// Whether a run status text is terminal; an unknown text is not.
pub fn is_terminal_text(status: Option<&str>) -> bool {
    status.and_then(RunStatus::parse).is_some_and(RunStatus::is_terminal)
}

/// Why a run is finished as `blocked`: one variant per `_finish_run(run, "blocked", ...)` site of v1, so phase 4
/// can turn every site into a wait in one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockCause {
    /// `board.py:257`: the source merged, but deployment cannot proceed.
    DeployCannotProceed,
    /// `board.py:844`: merge completion lacks exact target and head evidence.
    MergeProofMissing,
    /// `board.py:860`: deploy completion lacks exact source and healthy-revision evidence.
    DeployProofMissing,
    /// `controller.py:707`: the dispatch workspace policy refused the step.
    WorkspacePolicy,
    /// `controller.py:952`: the worker lease expired with no retry left.
    LeaseExpired,
    /// `controller.py:1203`: publication polling stopped.
    PublicationStopped,
    /// `controller.py:1768`: the recovery target did not become available in time.
    RecoveryTargetTimeout,
    /// `controller.py:1997`: recovery decided to stop.
    RecoveryStopped,
    /// `controller.py:2056`: a merge was interrupted three times before it ran.
    MergeInterrupted,
    /// `controller.py:2060`: a CI-recovery run failed on authority, integrity or configuration.
    CiRecoveryRefused,
    /// `controller.py:2066`: a merge or deploy did not confirm completion.
    OutcomeUnconfirmed,
    /// `controller.py:2071`: review evidence is unavailable.
    ReviewEvidenceUnavailable,
    /// `controller.py:2454`: `_retry` found the run's work blocked.
    WorkBlocked,
}

impl BlockCause {
    /// Every cause.
    pub const ALL: [BlockCause; 13] = [
        BlockCause::DeployCannotProceed,
        BlockCause::MergeProofMissing,
        BlockCause::DeployProofMissing,
        BlockCause::WorkspacePolicy,
        BlockCause::LeaseExpired,
        BlockCause::PublicationStopped,
        BlockCause::RecoveryTargetTimeout,
        BlockCause::RecoveryStopped,
        BlockCause::MergeInterrupted,
        BlockCause::CiRecoveryRefused,
        BlockCause::OutcomeUnconfirmed,
        BlockCause::ReviewEvidenceUnavailable,
        BlockCause::WorkBlocked,
    ];
}

v1_entity! {
    /// A `runs.data` row (`swarmhub/store.py:36`; written by `controller.py:216-306` and the board). Sub-objects stay
    /// JSON until their package types them.
    pub struct Run [KIND] {
        id: String,
        project: String,
        idea: String,
        source: String,
        status: RunStatus,
        summary: String,
        cycle: i64,
        brain_harness: String,
        ci_autofix: bool,
        terminal_permissions: Map<String, Value>,
        created_at: String,
        updated_at: String,
        plan: Value,
        plan_source: Value,
        base_commit: String,
        source_context: Value,
        kind: String,
        execution_mode: String,
        card_id: String,
        assignee: Value,
        autopilot: bool,
        target_branch: String,
        requested_lane: String,
        completion_action: String,
        brain_mode: String,
        recovery: Value,
        recovery_kind: String,
        ci_recovery: Value,
        publication_wait: Value,
        approvals: Vec<Value>,
        deployments: Vec<Value>,
        deployment: Value,
        metrics: Map<String, Value>,
        verified_commit: String,
        tested_commit: String,
        tested_job_id: String,
        review_job_id: String,
        merge_job_id: String,
        observed_cost_usd: Number,
        observed_cost_complete: bool,
        operator_repair_counts: Map<String, Value>,
        operator_repair_origin_job_id: String,
        recovery_clock_at: Number,
        continuation: Value,
        prerequisite_seed: Value,
        required_ancestor_commits: Vec<String>,
        task_deleted: bool,
        task_dependency_blocked: Value,
        ci_repair: Value,
        ci_recovery_root_run_id: String,
        ci_recovery_root_card_id: String,
        publication_requested: Value,
        publication_title: String,
        run_history: Vec<Value>,
    }
}

impl Run {
    /// The status, when it is one this binary knows.
    pub fn status(&self) -> Option<RunStatus> {
        self.status.get().copied()
    }

    /// Whether the status is in v1's `TERMINAL`.
    pub fn is_terminal(&self) -> bool {
        self.status().is_some_and(RunStatus::is_terminal)
    }

    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }

    /// The project, or the empty string.
    pub fn project(&self) -> &str {
        self.project.as_deref().unwrap_or_default()
    }

    /// Whether this run is a board card's lane run.
    pub fn is_lane(&self) -> bool {
        self.execution_mode.as_deref() == Some("lane")
    }

    /// v1 `_public_run` (`controller.py:315-343`): the document plus `retry` (v1's `retry_advice(run)`) and
    /// `followup_actions` (`followups.actions`), both computed by their owners and passed in, as for
    /// `Step::public_v1`.
    ///
    /// `card` is the run's card after `task_management.apply_lifecycle`, or `None` when the run has no `card_id` or
    /// the card is unknown (v1's `KeyError`): its `deleted_at`, `restored_at`, `restore_paused` and `deletion` are
    /// copied when present, and `view_only` is v1's `bool(run.task_deleted or card.deleted_at or
    /// card.restore_paused)`. `plan_display` is the `(plan, plan_source)` pair of the newest valid succeeded plan
    /// step that v1 shows when the run has no plan and is not a brainstorm or history run (328-342); the caller
    /// finds it, since it needs plan validation, and passes `None` when v1 would show nothing.
    pub fn public_v1(
        &self,
        retry: Value,
        followup_actions: Value,
        card: Option<&Map<String, Value>>,
        plan_display: Option<(Value, Value)>,
    ) -> Value {
        let mut public = match self.to_v1() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        public.insert("retry".to_string(), retry);
        public.insert("followup_actions".to_string(), followup_actions);
        let has_card = public.get("card_id").is_some_and(truthy);
        if let (true, Some(card)) = (has_card, card) {
            for key in ["deleted_at", "restored_at", "restore_paused", "deletion"] {
                if let Some(value) = card.get(key) {
                    public.insert(key.to_string(), value.clone());
                }
            }
            let view_only = public.get("task_deleted").is_some_and(truthy)
                || card.get("deleted_at").is_some_and(truthy)
                || card.get("restore_paused").is_some_and(truthy);
            public.insert("view_only".to_string(), Value::Bool(view_only));
        }
        if let Some((plan, plan_source)) = plan_display {
            public.insert("plan".to_string(), plan);
            public.insert("plan_source".to_string(), plan_source);
        }
        Value::Object(public)
    }
}

/// Python's truthiness of a JSON value: `null`, `false`, `0`, `0.0`, `""`, `[]` and `{}` are false.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// The index key of a document by one string field: empty (not in the index) when the field is not a string.
pub fn text_of(doc: &Value, key: &str) -> Vec<IndexArg> {
    doc.get(key)
        .and_then(Value::as_str)
        .map(|s| vec![IndexArg::from(s)])
        .unwrap_or_default()
}

fn by_status(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "status")
}

fn by_card(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "card_id")
}

fn by_project(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "project")
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: "run_status",
            kind: KIND,
            columns: &["status"],
            extract: by_status,
        },
        IndexSpec {
            name: "run_card",
            kind: KIND,
            columns: &["card_id"],
            extract: by_card,
        },
        IndexSpec {
            name: "run_project",
            kind: KIND,
            columns: &["project"],
            extract: by_project,
        },
    ]
}

#[cfg(test)]
mod tests {
    use kordlet_types::canonical::canonical_json;
    use proptest::prelude::*;
    use serde_json::json;

    use super::testing::{assert_round_trip, v1_row};
    use super::*;

    #[test]
    fn the_public_run_adds_retry_followups_card_lifecycle_and_plan_display() {
        let run = Run::from_v1(&json!({"id": "run-1", "card_id": "card-1", "status": "running", "x": 1})).unwrap();
        let card = json!({"id": "card-1", "deleted_at": "2026-01-01T00:00:00+00:00", "deletion": {"by": "owner"},
            "lane": "build"});
        let public = run.public_v1(
            json!({"allowed": false}),
            json!([]),
            card.as_object(),
            Some((
                json!({"summary": "s", "tasks": []}),
                json!({"job_id": "job-1", "historical": true}),
            )),
        );
        assert_eq!(
            public,
            json!({"id": "run-1", "card_id": "card-1", "status": "running", "x": 1, "retry": {"allowed": false},
                "followup_actions": [], "deleted_at": "2026-01-01T00:00:00+00:00", "deletion": {"by": "owner"},
                "view_only": true, "plan": {"summary": "s", "tasks": []},
                "plan_source": {"job_id": "job-1", "historical": true}})
        );
        // No card known: no lifecycle keys and no `view_only`, as v1's `KeyError` path.
        let bare = run.public_v1(json!(null), json!(["repair"]), None, None);
        assert_eq!(bare.get("view_only"), None);
        assert_eq!(bare["followup_actions"], json!(["repair"]));
        // A run without a card ignores a card passed in; a deleted task is view only.
        let deleted = Run::from_v1(&json!({"id": "run-2", "card_id": "card-2", "task_deleted": true})).unwrap();
        let live = json!({"restore_paused": false});
        assert_eq!(
            deleted.public_v1(json!(null), json!([]), live.as_object(), None)["view_only"],
            json!(true)
        );
        let no_card = Run::from_v1(&json!({"id": "run-3", "card_id": ""})).unwrap();
        assert_eq!(
            no_card
                .public_v1(json!(null), json!([]), card.as_object(), None)
                .get("view_only"),
            None
        );
        assert!(!truthy(&json!(0.0)) && !truthy(&json!({})) && truthy(&json!("x")));
    }

    #[test]
    fn unset_removes_a_shadowed_v1_value_too() {
        let mut run = Run::from_v1(&json!({"id": "run-1", "status": "lost"})).unwrap();
        run.status.remove();
        assert_eq!(
            run.to_v1(),
            json!({"id": "run-1", "status": "lost"}),
            "remove keeps the verbatim value"
        );
        run.unset("status");
        assert_eq!(run.to_v1(), json!({"id": "run-1"}));
        let mut typed = Run::from_v1(&json!({"id": "run-1", "status": "running", "extra": 1})).unwrap();
        typed.unset("status");
        typed.unset("extra");
        assert_eq!(typed.to_v1(), json!({"id": "run-1"}));
    }

    #[test]
    fn statuses_round_trip_and_terminal_set_matches_v1() {
        for status in RunStatus::ALL {
            assert_eq!(RunStatus::parse(status.as_str()), Some(status));
            assert_eq!(serde_json::to_value(status).unwrap(), json!(status.as_str()));
        }
        let terminal: Vec<_> = RunStatus::ALL
            .into_iter()
            .filter(|s| s.is_terminal())
            .map(RunStatus::as_str)
            .collect();
        assert_eq!(terminal, ["completed", "failed", "blocked", "cancelled"]);
        assert_eq!(RunStatus::ALL.into_iter().filter(|s| s.is_v1()).count(), 17);
        assert!(is_terminal_text(Some("blocked")));
        assert!(!is_terminal_text(Some("lost")));
        assert!(!is_terminal_text(None));
        assert_eq!(BlockCause::ALL.len(), 13);
    }

    #[test]
    fn field_distinguishes_absent_null_and_value() {
        let run = Run::from_v1(&json!({"id": "run-1", "plan": null, "cycle": 2})).unwrap();
        assert!(run.plan.is_null());
        assert!(run.base_commit.is_absent());
        assert_eq!(run.cycle.get(), Some(&2));
        assert_eq!(run.id(), "run-1");
        assert_eq!(run.to_v1(), json!({"id": "run-1", "plan": null, "cycle": 2}));
    }

    #[test]
    fn mismatched_types_stay_verbatim_in_ext() {
        let row = json!({"id": 7, "status": "lost", "cycle": 1.0, "autopilot": "yes", "observed_cost_usd": 0.1,
                         "recovery_clock_at": 1700000000});
        let run = Run::from_v1(&row).unwrap();
        assert!(run.id.is_absent());
        assert!(run.status.is_absent());
        assert!(run.cycle.is_absent());
        assert_eq!(run.ext.get("status"), Some(&json!("lost")));
        assert_eq!(run.observed_cost_usd.get().and_then(Number::as_f64), Some(0.1));
        assert_eq!(
            run.recovery_clock_at.get().and_then(Number::as_i64),
            Some(1_700_000_000)
        );
        assert_eq!(canonical_json(&run.to_v1()), canonical_json(&row));
    }

    #[test]
    fn non_objects_are_refused() {
        assert!(Run::from_v1(&json!([1])).is_err());
        assert!(serde_json::from_value::<Run>(json!("x")).is_err());
    }

    #[test]
    fn serde_goes_through_v1_form_and_doc_form() {
        let row = json!({"id": "run-1", "status": "planning", "project": "demo", "extra": {"a": [1, 2.5]}});
        let run: Run = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(serde_json::to_value(&run).unwrap(), row);
        assert_eq!(run.status(), Some(RunStatus::Planning));
        let doc = V1Entity::to_doc(&run, "run-1", 3);
        assert_eq!(doc.status.as_deref(), Some("planning"));
        assert_eq!(doc.rev, 3);
        assert_eq!(Run::from_doc(&doc), Some(run.clone()));
        assert_eq!(run.doc_id().as_deref(), Some("run-1"));
        assert!(<Run as V1Entity>::FIELDS.contains(&"idea"));
    }

    #[test]
    fn indexes_extract_status_and_card() {
        let specs = indexes();
        let doc = json!({"status": "running", "card_id": "card-1"});
        assert_eq!(specs[0].key(&doc), Some(vec![IndexArg::from("running")]));
        assert_eq!(specs[1].key(&doc), Some(vec![IndexArg::from("card-1")]));
        assert_eq!(specs[2].key(&doc), None);
    }

    proptest! {
        #[test]
        fn synthetic_runs_round_trip(row in v1_row(<Run as V1Entity>::FIELDS)) {
            assert_round_trip::<Run>(&row);
        }
    }
}

/// Test helpers every entity file shares: synthetic v1 rows and the round-trip assertion.
#[cfg(test)]
pub(crate) mod testing {
    use kordlet_types::canonical::canonical_json;
    use proptest::prelude::*;
    use serde_json::{Map, Number, Value, json};

    use super::V1Entity;

    /// A JSON leaf as v1 writes them: null, booleans, integers, floats (Python's repr round-trips), strings.
    fn leaf() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(|n| json!(n)),
            (-1.0e12f64..1.0e12f64).prop_map(|f| Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)),
            // Epoch floats such as `time.time() + 90`.
            (1_600_000_000.0f64..1_900_000_000.0f64).prop_map(|f| json!(f)),
            "[a-z0-9 _.:-]{0,12}".prop_map(Value::String),
            prop_oneof![
                Just("planning"),
                Just("running"),
                Just("queued"),
                Just("succeeded"),
                Just("blocked"),
                Just("lost"),
                Just("parked"),
                Just("brainstorm_ready"),
                Just("codex"),
                Just("claude"),
            ]
            .prop_map(|s| Value::String(s.to_string())),
        ]
    }

    /// Any JSON value v1 might store, nested a little.
    fn value() -> impl Strategy<Value = Value> {
        leaf().prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map("[a-z_]{1,8}", inner, 0..4)
                    .prop_map(|m| Value::Object(m.into_iter().collect::<Map<String, Value>>())),
            ]
        })
    }

    /// A synthetic v1 row: some of the typed keys with values of any type, plus unknown extra keys.
    pub(crate) fn v1_row(fields: &'static [&'static str]) -> impl Strategy<Value = Value> {
        let known = prop::collection::vec((prop::sample::select(fields.to_vec()), value()), 0..24);
        let extra = prop::collection::btree_map("x_[a-z_]{1,10}", value(), 0..6);
        (known, extra).prop_map(|(known, extra)| {
            let mut row: Map<String, Value> = extra.into_iter().collect();
            for (key, value) in known {
                row.insert(key.to_string(), value);
            }
            Value::Object(row)
        })
    }

    /// `to_v1(from_v1(row))` equals `row` as canonical JSON, and so does the serde path.
    pub(crate) fn assert_round_trip<T: V1Entity + serde::Serialize + serde::de::DeserializeOwned>(row: &Value) {
        let typed = T::from_v1(row).expect("an object always reads");
        assert_eq!(canonical_json(&typed.to_v1()), canonical_json(row));
        let via_serde: T = serde_json::from_value(row.clone()).expect("serde reads an object");
        assert_eq!(
            canonical_json(&serde_json::to_value(&via_serde).unwrap()),
            canonical_json(row)
        );
    }
}
