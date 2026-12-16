//! P1-10: differential tests against v1's own text and path functions.
//!
//! The hand-written matchers of the projects, nodes, hub-intake and session-history modules stand in for Python
//! regular expressions, `shlex`, `pathlib` and `json.dumps`. A generator that favoured the interesting tokens fed
//! each input to v1 and to the port; v1's answers are recorded (`kordlet_testkit::recorded`, one recording per v1
//! function, `text.<function>`), and the port must still give every recorded answer.
//!
//! The test lives in the test kit's `tests/` and not in `kordlet-domain`, because the domain starts no process and
//! reads no environment, not even in its tests (`cargo xtask check-boundaries`). It exercises the port through the
//! domain's public API only.

use kordlet_domain::hub_intake::{clean_text, config_redact, redact_text};
use kordlet_domain::projects::support::{self, py_dumps};
use kordlet_domain::projects::{
    binding_key, branch_name, directory, normalize_repo, parse_commands, project_id_for, shlex_split,
};
use serde_json::{Value, json};

fn rust_answer<T: serde::Serialize, E>(result: Result<T, E>) -> Value {
    match result {
        Ok(value) => json!({"value": value}),
        Err(_) => json!({"raises": "ValueError"}),
    }
}

/// Replays v1's recorded answers of `function` (`text.<function>`): for every recorded call, `port(args)` must equal
/// v1's answer.
fn differential(function: &str, port: impl Fn(&[Value]) -> Value) {
    let name = format!("text.{function}");
    for (request, v1) in kordlet_testkit::recorded::exchanges(&name) {
        assert_eq!(request["fn"], function, "the recording {name} holds another function");
        let args = request["args"].as_array().cloned().unwrap_or_default();
        let rust = port(&args);
        assert_eq!(v1, rust, "{function} on {args:?}");
    }
}

#[test]
fn credential_redaction_agrees_with_v1() {
    differential(
        "redact",
        |a| json!({"value": redact_text(a[0].as_str().unwrap_or_default())}),
    );
    differential(
        "config_redact",
        |a| json!({"value": config_redact(a[0].as_str().unwrap_or_default())}),
    );
}

#[test]
fn untrusted_text_cleaning_agrees_with_v1() {
    differential(
        "clean_text",
        |a| json!({"value": clean_text(Some(&a[0]), a[1].as_u64().unwrap_or(1) as usize)}),
    );
}

#[test]
fn repository_names_agree_with_v1() {
    differential("normalize_repo", |a| rust_answer(normalize_repo(&a[0])));
    differential(
        "project_id",
        |a| json!({"value": project_id_for(a[0].as_str().unwrap_or_default())}),
    );
}

#[test]
fn verification_commands_agree_with_v1() {
    differential("command", |a| {
        rust_answer(parse_commands(Some(&a[0])).map(|(t, c)| json!([t, c])))
    });
    differential("shlex", |a| rust_answer(shlex_split(a[0].as_str().unwrap_or_default())));
}

#[test]
fn branch_names_and_history_directories_agree_with_v1() {
    differential("branch_name", |a| rust_answer(branch_name(&a[0])));
    differential("directory", |a| rust_answer(directory(&a[0], &a[1])));
    differential("binding_key", |a| {
        let (machine, path) = binding_key(&json!({"machine": a[0], "path": a[1]}));
        json!({"value": [machine, path]})
    });
}

#[test]
fn path_normalisation_agrees_with_pathlib_and_posixpath() {
    differential(
        "normpath",
        |a| json!({"value": support::posix_normpath(a[0].as_str().unwrap_or_default())}),
    );
    differential(
        "pure_posix",
        |a| json!({"value": support::posix_pure(a[0].as_str().unwrap_or_default())}),
    );
    differential("windows", |a| {
        let parsed = support::WinPath::parse(a[0].as_str().unwrap_or_default());
        json!({"value": [parsed.is_absolute(), parsed.render(), parsed.parts_len()]})
    });
    differential("path_key", |a| {
        rust_answer(kordlet_domain::session_history::path_key(&a[0]))
    });
}

#[test]
fn json_text_agrees_with_python_dumps() {
    differential("dumps", |a| json!({"value": py_dumps(&a[0])}));
}

// ---------------------------------------------------------------------------------------------------------------
// The deciders' own pure parts: case folding, timestamps, account merging, hub-intake normalisation and mapping,
// execution-settings validators, publication scopes and command arrays.
// ---------------------------------------------------------------------------------------------------------------

use kordlet_domain::config::Config;
use kordlet_domain::exec_settings;
use kordlet_domain::hub_intake::{self, IntakeSettings, Unmapped};
use kordlet_domain::nodes::publication_scopes;
use kordlet_domain::projects::validate_commands;
use kordlet_domain::session_history;
use kordlet_domain::usage::merge_account_observations_for;
use kordlet_types::TsUs;

#[test]
fn case_folding_agrees_with_python_casefold() {
    differential(
        "casefold",
        |a| json!({"value": support::casefold(a[0].as_str().unwrap_or_default())}),
    );
}

#[test]
fn timestamps_agree_with_python() {
    differential("hub_date", |a| {
        rust_answer(hub_intake::date(Some(&a[0])).map(support::v1_timestamp))
    });
}

#[test]
fn identifiers_and_command_arrays_agree_with_the_configuration_loader() {
    differential("identifier", |a| rust_answer(support::identifier(Some(&a[0]), "id")));
    differential("commands", |a| {
        rust_answer(validate_commands(&a[0]).map(|()| a[0].clone()))
    });
    differential("commands", |a| {
        rust_answer(validate_commands(&a[0]).map(|()| a[0].clone()))
    });
}

/// The merge's "now": a whole second, so both languages print the same instants.
const NOW: i64 = 1_800_000_000;

#[test]
fn account_observations_merge_as_v1_merges_them() {
    differential("merge_accounts", |a| {
        let merged =
            merge_account_observations_for(&a[0], &a[1], TsUs(NOW * 1_000_000), a[3].as_f64().unwrap_or(900.0));
        json!({"value": merged})
    });
}

#[test]
fn a_hub_task_becomes_the_card_v1_makes() {
    differential("hub_normalize", |a| {
        let agents: std::collections::BTreeMap<String, Value> = a[1]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|row| row.is_object())
                    .filter_map(|row| Some((row.get("id")?.as_str()?.to_string(), row.clone())))
                    .collect()
            })
            .unwrap_or_default();
        let previous = (!a[3].is_null()).then(|| a[3].clone());
        let task = a[0].as_object().cloned().unwrap_or_default();
        rust_answer(
            hub_intake::normalize(&task, &agents, "demo", previous.as_ref()).map(|card| card.map(Value::Object)),
        )
    });
}

#[test]
fn a_hub_project_maps_as_v1_maps_it() {
    differential("hub_target", |a| {
        let settings = IntakeSettings {
            command: vec!["hub".to_string()],
            since: TsUs(0),
            project_map: a[1]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            auto_map_projects: a[2].as_bool().unwrap_or(false),
            interval_s: 30.0,
            timeout_s: 20.0,
            maximum: 50,
        };
        let projects = a[3]
            .as_object()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let (target, reason) = match hub_intake::project_target(a[0].as_str().unwrap_or_default(), &settings, &projects)
        {
            Ok(target) => (json!(target), Value::Null),
            Err(Unmapped::Unmatched) => (Value::Null, json!("unmatched")),
            Err(Unmapped::Ambiguous) => (Value::Null, json!("ambiguous")),
        };
        json!({"value": [target, reason]})
    });
}

#[test]
fn the_hub_intake_configuration_is_validated_as_v1_validates_it() {
    differential("hub_settings", |a| {
        let config = Config::from_v1(&json!({"hub_intake": a[0]}));
        match hub_intake::settings(&config) {
            Ok(None) => json!({"value": null}),
            Ok(Some(s)) => json!({"value": {
                    "command": s.command, "since": support::v1_timestamp(s.since), "project_map": s.project_map,
                    "auto_map_projects": s.auto_map_projects, "interval_s": s.interval_s, "timeout_s": s.timeout_s,
                    "maximum": s.maximum}}),
            Err(_) => json!({"raises": "ValueError"}),
        }
    });
}

#[test]
fn execution_settings_validators_agree_with_v1() {
    differential("validate_model", |a| rust_answer(exec_settings::validate_model(&a[0])));
    differential("validate_profile", |a| {
        rust_answer(exec_settings::validate_profile(a[0].as_str().unwrap_or_default(), &a[1]).map(Value::Object))
    });
}

#[test]
fn the_model_catalog_is_read_as_v1_reads_it() {
    differential(
        "catalog",
        |a| json!({"value": exec_settings::catalog_from_cache(Some(&a[0]))}),
    );
}

#[test]
fn publication_scopes_agree_with_v1() {
    differential("publication_scopes", |a| {
        rust_answer(publication_scopes(&a[0]).map(Value::Array))
    });
}

#[test]
fn an_archive_listing_item_becomes_the_metadata_v1_makes() {
    differential(
        "history_meta",
        |a| json!({"value": session_history::metadata(&a[0]).map_or(Value::Null, |m| json!(m))}),
    );
}

#[test]
fn a_session_matches_a_project_directory_as_v1_matches_it() {
    differential("history_match", |a| {
        let projects = a[0]
            .as_object()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        json!({"value": session_history::match_project(
                &projects, a[1].as_str().unwrap_or_default(), a[2].as_str().unwrap_or_default())})
    });
}

use kordlet_domain::engine::{Ctx, Rejection};
use kordlet_domain::entities::worker::Worker;
use kordlet_domain::nodes;
use kordlet_domain::prompts::{PromptKey, PromptVars, Prompts, Rendered};
use kordlet_domain::view::MemView;
use kordlet_types::events::fields::FieldsSet;
use kordlet_types::{Entropy, Event, Flags, NewEvent};

struct NoKit;

impl Prompts for NoKit {
    fn render(&self, _: PromptKey, _: &PromptVars) -> Rendered {
        Rendered {
            text: String::new(),
            kit_hash: "none".into(),
        }
    }
    fn data(&self, _: &str) -> Option<&str> {
        None
    }
    fn data_paths(&self, _: &str) -> Vec<&str> {
        Vec::new()
    }
}

struct Counter(u8);

impl Entropy for Counter {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
        }
    }
}

/// The Python exception class v1 raises for a refusal.
fn refusal_class(rejection: &Rejection) -> &'static str {
    match rejection {
        Rejection::BadRequest(_) => "ValueError",
        Rejection::Forbidden(_) => "PermissionError",
        Rejection::NotFound => "KeyError",
        Rejection::Conflict(_) | Rejection::RateLimited => "Conflict",
    }
}

/// The `data` of the setting `key` that `events` write, if they write it.
fn written_setting(events: &[NewEvent], key: &str) -> Option<Value> {
    events.iter().find_map(|event| match &event.event {
        Event::Fields(FieldsSet { kind, id, set, .. }) if kind.as_str() == "settings" && id == key => {
            set.get("data").cloned()
        }
        _ => None,
    })
}

#[test]
fn a_workers_account_report_is_validated_and_merged_as_v1_does() {
    differential("save_accounts", |a| {
        let mut view = MemView::new();
        if !a[1].is_null() {
            view.put_setting("accounts:w1", a[1].clone());
        }
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Counter(0);
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(NOW * 1_000_000),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        match nodes::save_accounts(&mut ctx, "w1", &a[0]) {
            Ok(events) => {
                json!({"value": written_setting(&events, "accounts:w1").or_else(|| Some(a[1].clone()).filter(|p| !p.is_null()))})
            }
            Err(rejection) => json!({"raises": refusal_class(&rejection)}),
        }
    });
}

#[test]
fn a_workers_branch_report_is_validated_as_v1_does() {
    differential("save_github", |a| {
        let mut view = MemView::new();
        view.put(&Worker::from_v1(&json!({"id": "w1", "projects": a[2]})).expect("a worker"));
        let config = Config::from_v1(&json!({"projects": a[1]}));
        let flags = Flags::none();
        let mut entropy = Counter(0);
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(NOW * 1_000_000),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        match nodes::save_github(&mut ctx, "w1", &a[0]) {
            Ok(events) => {
                let mut written = serde_json::Map::new();
                for project in ["demo", "other", "missing"] {
                    let key = format!("github:{project}");
                    if let Some(value) = written_setting(&events, &key) {
                        written.insert(key, value);
                    }
                }
                json!({"value": written})
            }
            Err(rejection) => json!({"raises": refusal_class(&rejection)}),
        }
    });
}
