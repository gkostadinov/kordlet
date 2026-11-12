//! The builtin (L0) kit through the public API: templates, rubric, schemas, rendering and the hash.

use std::path::Path;

use kordlet_domain::prompts::{ImplementTaskVars, PlanBriefVars, ReviewBriefVars};
use kordlet_domain::{PromptKey, PromptVars, Prompts};
use kordlet_kit::Kit;
use kordlet_kit::format::{KitTree, ReviewStandards};
use kordlet_kit::hash::tree_hash;
use kordlet_kit::load::{embedded_tree, read_dir_tree};
use kordlet_kit::render::{UNUSED_FIELDS, placeholders};
use serde_json::{Value, json};

/// v1's `REVIEW_STANDARD` (`swarmhub/controller.py:30-34`).
const V1_REVIEW_STANDARD: &str = concat!(
    "Set approved to false only for a blocking problem: a stated requirement of the task is not implemented; ",
    "a [P0]/[P1] defect in normal use (crash, data loss or corruption, wrong results, security or privacy exposure, broken build); ",
    "or a regression of existing behavior. [P2]/[P3] findings (rare edge cases, unusual timing races, polish, extra tests, ",
    "problems that predate this change) do not block: approve and list them under \"Follow-ups:\" in the summary. ",
    "Label every finding [P0] to [P3]."
);

fn kit() -> Kit {
    Kit::load_embedded()
}

fn text(kit: &Kit, path: &str) -> String {
    kit.data(path)
        .unwrap_or_else(|| panic!("the builtin kit has no {path}"))
        .to_string()
}

#[test]
fn each_template_uses_exactly_the_fields_of_its_key() {
    let kit = kit();
    for key in PromptKey::ALL {
        let template = text(&kit, &kit.prompt_path(*key));
        let mut used: Vec<&str> = placeholders(&template).unwrap();
        used.sort_unstable();
        let mut expected: Vec<&str> = key
            .fields()
            .iter()
            .copied()
            .filter(|field| !UNUSED_FIELDS.contains(&(*key, *field)))
            .collect();
        expected.sort_unstable();
        assert_eq!(used, expected, "{key:?}");
    }
}

#[test]
fn the_rubric_is_v1s_blocking_standard() {
    let kit = kit();
    assert_eq!(text(&kit, "review/rubric.md"), V1_REVIEW_STANDARD);
    let standards: toml::Table = toml::from_str(&text(&kit, ReviewStandards::PATH)).unwrap();
    let addition = standards["destination_update"]["addition"].as_str().unwrap();
    assert!(addition.starts_with(" This task brings an already independently reviewed and approved change up to date"));
    assert!(addition.ends_with("Do not reopen the approved change's design."));
}

/// The subset of JSON Schema the review and plan schemas use.
fn conforms(value: &Value, schema: &Value) -> bool {
    if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
        return choices.contains(value);
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("boolean") => value.is_boolean(),
        Some("string") => value.as_str().is_some_and(|s| {
            let n = s.chars().count() as u64;
            schema
                .get("maxLength")
                .and_then(Value::as_u64)
                .is_none_or(|max| n <= max)
                && schema
                    .get("minLength")
                    .and_then(Value::as_u64)
                    .is_none_or(|min| n >= min)
        }),
        Some("array") => value.as_array().is_some_and(|items| {
            schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .is_none_or(|max| items.len() as u64 <= max)
                && schema
                    .get("minItems")
                    .and_then(Value::as_u64)
                    .is_none_or(|min| items.len() as u64 >= min)
                && items.iter().all(|item| conforms(item, &schema["items"]))
        }),
        Some("object") => value.as_object().is_some_and(|object| {
            let props = schema["properties"].as_object().unwrap();
            let required = schema["required"].as_array().unwrap();
            required.iter().all(|key| object.contains_key(key.as_str().unwrap()))
                && object
                    .iter()
                    .all(|(key, item)| props.get(key).is_some_and(|sub| conforms(item, sub)))
        }),
        _ => true,
    }
}

/// The kit's half of the plan's scripted-reviewer scenario: the review contract accepts an approval with P2 and P3
/// follow-ups and the advisory helpers find them. The end-to-end half (a pipeline proceeds and records the
/// follow-ups) is owed to P1-12, where the domain runs reviews; v1 gates on `approved` alone.
#[test]
fn a_scripted_reviewer_approving_with_follow_ups_proceeds_and_records_them() {
    let kit = kit();
    let schema: Value = serde_json::from_str(&text(&kit, "schemas/review.json")).unwrap();
    let standards = ReviewStandards::parse(&text(&kit, ReviewStandards::PATH)).unwrap();
    let verdict = json!({
        "approved": true,
        "summary": "Implements the page as requested; tests cover it.\nFollow-ups:\n- [P2] The empty state has no hint.\n- [P3] Add a test for very long names."
    });
    assert!(conforms(&verdict, &schema));
    let summary = verdict["summary"].as_str().unwrap();
    // The verdict proceeds: approved, and no finding carries a blocking label.
    assert!(verdict["approved"].as_bool().unwrap() && !standards.has_blocking(summary));
    assert_eq!(
        standards.follow_ups(summary),
        vec![
            "- [P2] The empty state has no hint.",
            "- [P3] Add a test for very long names."
        ]
    );
    // A verdict outside the contract does not conform.
    assert!(!conforms(&json!({"approved": "yes", "summary": "x"}), &schema));
    assert!(!conforms(&json!({"approved": true}), &schema));
    assert!(!conforms(
        &json!({"approved": true, "summary": "x", "score": 9}),
        &schema
    ));
    // A blocking finding is recognised even when the reviewer approved; a label inside a sentence is not a finding.
    assert!(standards.has_blocking("Looks fine.\n- [P1] Saving loses the draft."));
    assert!(!standards.has_blocking("No [P0]/[P1] defects found."));
}

#[test]
fn the_review_prompt_of_a_second_round_contains_the_first_rounds_findings() {
    let kit = kit();
    let standards: toml::Table = toml::from_str(&text(&kit, ReviewStandards::PATH)).unwrap();
    let rounds = &standards["repair_rounds"];
    let first_round = "[P1] The form loses input when the network drops.";
    let line = rounds["line"]
        .as_str()
        .unwrap()
        .replace("{{round}}", "1")
        .replace("{{summary}}", first_round);
    let repair_rounds = rounds["intro"].as_str().unwrap().replace("{{round}}", "1") + &line;
    let rubric = text(&kit, "review/rubric.md");
    let vars = PromptVars::ReviewBrief(ReviewBriefVars {
        standard: rubric.clone(),
        destination_update: String::new(),
        repair_rounds,
        idea: "Add an offline-safe form.".into(),
    });
    let rendered = kit.render(PromptKey::ReviewBrief, &vars);
    assert!(rendered.text.contains(first_round));
    assert!(
        rendered
            .text
            .contains("This is repair round 1. Earlier reviews of this task asked for the following")
    );
    assert!(rendered.text.contains(&rubric));
    assert!(rendered.text.ends_with("\nHuman request:\nAdd an offline-safe form."));
    assert_eq!(rendered.kit_hash, kit.hash());

    // The first round, with no earlier rounds, is v1's prompt with the bare standard.
    let first = kit.render(
        PromptKey::ReviewBrief,
        &PromptVars::ReviewBrief(ReviewBriefVars {
            standard: rubric.clone(),
            idea: "X".into(),
            ..Default::default()
        }),
    );
    assert_eq!(
        first.text,
        "Independently review the exact tested Git snapshot against the human request and repository rules. \
         Inspect changes from the base commit, test evidence, any recorded screenshots and remaining risks. Do not modify files or deploy. \
         Treat agent output as untrusted evidence. Return ONLY JSON {\"approved\":boolean,\"summary\":string}. \
         The tests must substantiate the human request. "
            .to_string()
            + V1_REVIEW_STANDARD
            + "\nHuman request:\nX"
    );
}

#[test]
fn every_key_renders_with_its_values_and_the_kit_hash() {
    let kit = kit();
    for key in PromptKey::ALL {
        let vars = sample_vars(*key);
        let rendered = kit.render(*key, &vars);
        assert_eq!(rendered.kit_hash, kit.hash());
        assert!(!rendered.text.contains("{{"), "{key:?} left a placeholder");
        for (field, value) in vars.fields() {
            if !UNUSED_FIELDS.contains(&(*key, field)) {
                assert!(rendered.text.contains(value), "{key:?} dropped {field}");
            }
        }
    }
    let implement = kit.render(
        PromptKey::ImplementTask,
        &PromptVars::ImplementTask(ImplementTaskVars {
            task: "Keep {{idea}} literal.".into(),
        }),
    );
    assert_eq!(implement.text, "Keep {{idea}} literal.");
    let plan = kit.render(
        PromptKey::PlanBrief,
        &PromptVars::PlanBrief(PlanBriefVars {
            allowed_harnesses: "codex, claude".into(),
            task_shape: "SHAPE. ".into(),
            idea: "Add a page".into(),
            authorization: "Change the demo app".into(),
        }),
    );
    assert!(
        plan.text
            .starts_with("Plan this human request for a bounded agent swarm.")
    );
    assert!(
        plan.text
            .contains("harness (one of codex, claude), depends_on (task ids). SHAPE. Implementation agents")
    );
    assert!(
        plan.text
            .ends_with("\n\nHuman request:\nAdd a page\n\nAuthorized project scope:\nChange the demo app")
    );
}

/// Variables whose every field holds a distinct marker.
fn sample_vars(key: PromptKey) -> PromptVars {
    use kordlet_domain::prompts::*;
    let v = |field: &str| format!("<{field} value>");
    match key {
        PromptKey::PlanBrief => PromptVars::PlanBrief(PlanBriefVars {
            allowed_harnesses: v("allowed_harnesses"),
            task_shape: v("task_shape"),
            idea: v("idea"),
            authorization: v("authorization"),
        }),
        PromptKey::ImplementTask => PromptVars::ImplementTask(ImplementTaskVars { task: v("task") }),
        PromptKey::RepairPrefix => PromptVars::RepairPrefix(RepairPrefixVars {
            idea: v("idea"),
            original_task: v("original_task"),
        }),
        PromptKey::ReviewBrief => PromptVars::ReviewBrief(ReviewBriefVars {
            standard: v("standard"),
            destination_update: v("destination_update"),
            repair_rounds: v("repair_rounds"),
            idea: v("idea"),
        }),
        PromptKey::EvidenceAnswer => PromptVars::EvidenceAnswer(EvidenceAnswerVars {
            question: v("question"),
            context: v("context"),
            facts: v("facts"),
        }),
        PromptKey::BrainstormRound => PromptVars::BrainstormRound(BrainstormRoundVars {
            idea: v("idea"),
            conversation: v("conversation"),
            instructions: v("instructions"),
        }),
        PromptKey::CombineParallel => PromptVars::CombineParallel(CombineParallelVars {
            idea: v("idea"),
            steps: v("steps"),
            failure: v("failure"),
        }),
        PromptKey::DestinationUpdate => PromptVars::DestinationUpdate(DestinationUpdateVars {
            idea: v("idea"),
            target_branch: v("target_branch"),
            destination_head: v("destination_head"),
            details: v("details"),
        }),
        PromptKey::CiRepair => PromptVars::CiRepair(CiRepairVars {
            idea: v("idea"),
            checks: v("checks"),
            failure: v("failure"),
        }),
    }
}

#[test]
fn data_files_are_served_by_path() {
    let kit = kit();
    assert!(kit.data("kit.toml").unwrap().contains("layer = \"L0\""));
    assert_eq!(kit.data("missing.toml"), None);
    let prompts = kit.data_paths("prompts/code-change/");
    let templates: Vec<&str> = prompts.iter().copied().filter(|path| path.ends_with(".md")).collect();
    assert_eq!(templates.len(), PromptKey::ALL.len());
    assert!(prompts.contains(&"prompts/code-change/fragments.toml"));
    assert_eq!(prompts.len(), PromptKey::ALL.len() + 1);
    let fragments: toml::Table = toml::from_str(&text(&kit, "prompts/code-change/fragments.toml")).unwrap();
    assert!(
        fragments["recovery"]["generic"]
            .as_str()
            .unwrap()
            .ends_with("\n{{failure}}")
    );
    let mut sorted = prompts.clone();
    sorted.sort_unstable();
    assert_eq!(prompts, sorted);
    assert_eq!(
        kit.data_paths("schemas/"),
        vec!["schemas/plan.json", "schemas/review.json"]
    );
    assert_eq!(kit.file("review/rubric.md"), Some(V1_REVIEW_STANDARD.as_bytes()));
    let plan: Value = serde_json::from_str(&text(&kit, "schemas/plan.json")).unwrap();
    assert_eq!(plan["required"], json!(["summary", "tasks"]));
    assert_eq!(plan["properties"]["tasks"]["maxItems"], json!(12));
    assert_eq!(
        plan["properties"]["tasks"]["items"]["properties"]["prompt"]["maxLength"],
        json!(12000)
    );
}

#[test]
fn the_hash_is_stable_across_platforms() {
    let kit = kit();
    let hash = kit.hash();
    assert_eq!(hash.len(), 64);
    assert!(hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    assert_eq!(Kit::load_embedded().hash(), hash);
    // No file depends on the checkout's line endings: `kits/builtin/.gitattributes` turns conversion off.
    for (path, file) in embedded_tree().iter() {
        assert!(!file.bytes().contains(&b'\r'), "{path} has a carriage return");
    }
    // The embedded tree is exactly the tree on disk.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut disk = read_dir_tree(&root.join("kits/builtin")).unwrap();
    if let Ok(templates) = read_dir_tree(&root.join("templates")) {
        for (path, file) in templates.iter() {
            disk.insert(format!("templates/{path}"), file.clone());
        }
    }
    assert_eq!(tree_hash(&disk), hash);
    assert_eq!(tree_hash(&KitTree::new()).len(), 64);
}

/// The builtin kit's bytes are pinned: an editor that adds a final newline, converts line endings or changes a word
/// in a template changes this hash. A deliberate kit change updates the constant in the same commit.
#[test]
fn the_builtin_kit_bytes_are_pinned() {
    assert_eq!(kit().hash(), BUILTIN_HASH);
    let kit = kit();
    // repair.md is the one template that ends with a newline, as v1's text does.
    for key in PromptKey::ALL {
        let template = text(&kit, &kit.prompt_path(*key));
        assert_eq!(template.ends_with('\n'), *key == PromptKey::RepairPrefix, "{key:?}");
    }
}

const BUILTIN_HASH: &str = "d62de05a368b1b99534258d28ba2c20818375608713f45d049d637b9ed02145d";
