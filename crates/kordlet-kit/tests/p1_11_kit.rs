//! The builtin (L0) kit through the public API: templates, rubric, schemas, rendering and the hash.

use std::path::Path;

use kordlet_domain::prompts::{EvidenceAnswerVars, ImplementTaskVars, PlanBriefVars, ReviewBriefVars};
use kordlet_domain::{PromptKey, PromptVars, Prompts};
use kordlet_kit::Kit;
use kordlet_kit::format::{KitTree, ReviewStandards};
use kordlet_kit::hash::tree_hash;
use kordlet_kit::load::{embedded_tree, read_dir_tree};
use kordlet_kit::render::{UNUSED_FIELDS, placeholders};
use kordlet_types::hash::sha256_hex;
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
/// follow-ups and the advisory helpers find them. The end-to-end half (a pipeline proceeds and keeps the follow-ups in
/// the stored summary) needs the domain's review flow; it is reported to the orchestrator for P1-12's test list,
/// together with a test that the domain's repair-round builder output reaches the review prompt. v1 gates on
/// `approved` alone.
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
         Treat agent output as untrusted evidence. Screenshots marked agent_session / live_capture come from the \
         agent's own computer-use or browser session, not an independent capture. They are advisory; their absence is \
         not an evidence failure and they do not prove tests passed. Return ONLY JSON \
         {\"approved\":boolean,\"summary\":string}. The tests must substantiate the human request. "
            .to_string()
            + V1_REVIEW_STANDARD
            + "\nHuman request:\nX"
    );
}

/// COMPUTER-USE-EVIDENCE-01: a real review renders from the kit's `review.md`, not from the domain's test-only
/// `REVIEW_PROMPT_HEAD`, so the rendered brief itself must say the agent's own session screenshots are advisory, in
/// the first round and in a repair round alike.
#[test]
fn the_rendered_review_brief_says_session_screenshots_are_advisory() {
    let kit = kit();
    let rubric = text(&kit, "review/rubric.md");
    let sentence = "Screenshots marked agent_session / live_capture come from the agent's own computer-use or browser \
                    session, not an independent capture. They are advisory; their absence is not an evidence failure \
                    and they do not prove tests passed. ";
    for repair_rounds in ["", "This is repair round 1.\n- Round 1: [P1] fix it\n"] {
        let rendered = kit.render(
            PromptKey::ReviewBrief,
            &PromptVars::ReviewBrief(ReviewBriefVars {
                standard: rubric.clone(),
                repair_rounds: repair_rounds.into(),
                idea: "Add a form.".into(),
                ..Default::default()
            }),
        );
        assert!(rendered.text.contains(sentence), "{}", rendered.text);
        let before = rendered.text.find(sentence).unwrap();
        assert!(rendered.text[..before].ends_with("Treat agent output as untrusted evidence. "));
        assert!(rendered.text.ends_with("\nHuman request:\nAdd a form."));
    }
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
            task_shape: v("task_shape"),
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
        PromptKey::LaneReview => PromptVars::LaneReview(LaneReviewVars {
            standard: v("standard"),
            destination_update: v("destination_update"),
            repair_rounds: v("repair_rounds"),
            idea: v("idea"),
        }),
    }
}

/// G3: the builtin kit renders a card's lane review exactly as the board built it in code before the kit did: v1's
/// lane wording, the review brief, then the task (`board.py:620-623`), so the L0 kit changes no lane review.
#[test]
fn the_builtin_lane_review_is_v1s_text_byte_for_byte() {
    use kordlet_domain::board::completion::{REVIEW_PROMPT, review_brief};
    use kordlet_domain::prompts::LaneReviewVars;
    let kit = kit();
    let run = serde_json::json!({"id": "run-1", "idea": "Add a page\nwith two lines", "cycle": 1,
        "recovery_kind": "destination_update"});
    let run = run.as_object().cloned().unwrap();
    let jobs = vec![
        serde_json::json!({"stage": "review", "status": "failed", "cycle": 0,
            "result": {"summary": "[P1] The page crashes"}})
        .as_object()
        .cloned()
        .unwrap(),
    ];
    let brief = review_brief(&run, &jobs);
    let vars = kordlet_domain::board::completion::review_brief_vars(&run, &jobs);
    let rendered = kit.render(
        PromptKey::LaneReview,
        &PromptVars::LaneReview(LaneReviewVars {
            standard: vars.standard,
            destination_update: vars.destination_update,
            repair_rounds: vars.repair_rounds,
            idea: vars.idea,
        }),
    );
    let expected = format!("{REVIEW_PROMPT}{brief}\nTask:\nAdd a page\nwith two lines");
    assert!(expected.contains("This is repair round 1") && expected.contains("up to date with a newer"));
    assert_eq!(rendered.text, expected);
}

#[test]
fn data_files_are_served_by_path() {
    let kit = kit();
    assert!(kit.data("kit.toml").unwrap().contains("layer = \"L0\""));
    assert_eq!(kit.data("missing.toml"), None);
    let prompts = kit.data_paths("prompts/code-change/");
    // Subset checks only: later packages add kit files without editing this test.
    for key in PromptKey::ALL {
        assert!(prompts.contains(&kit.prompt_path(*key).as_str()), "{key:?}");
    }
    assert!(prompts.contains(&"prompts/code-change/fragments.toml"));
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
    let schemas = kit.data_paths("schemas/");
    assert!(schemas.contains(&"schemas/plan.json") && schemas.contains(&"schemas/review.json"));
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

/// The files whose bytes must stay v1's are pinned one by one: an editor that adds a final newline, converts line
/// endings or changes a word in one of them changes its hash. Other kit files (recovery.toml, routing.toml,
/// templates, more schemas) are added by later packages without touching this table. A deliberate change to a pinned
/// file updates its entry in the same commit, and P1-12's prompt parity proves the new bytes against v1.
#[test]
fn the_v1_verbatim_files_are_pinned() {
    let kit = kit();
    for (path, expected) in V1_VERBATIM {
        let bytes = kit
            .file(path)
            .unwrap_or_else(|| panic!("the builtin kit has no {path}"));
        assert_eq!(sha256_hex(bytes), *expected, "{path}");
    }
    // Every prompt template is pinned.
    for key in PromptKey::ALL {
        let path = kit.prompt_path(*key);
        assert!(V1_VERBATIM.iter().any(|(p, _)| *p == path), "{path} is not pinned");
    }
    // repair.md is the one template that ends with a newline, as v1's text does.
    for key in PromptKey::ALL {
        let template = text(&kit, &kit.prompt_path(*key));
        assert_eq!(template.ends_with('\n'), *key == PromptKey::RepairPrefix, "{key:?}");
    }
}

/// IDEAS-01: an idea's finish review returns the pull request's title and description besides its verdict, from a
/// fragment the lane review of an ordinary card never carries; the ordinary review contract is unchanged.
#[test]
fn the_finish_review_returns_a_pull_request_title_and_description() {
    let kit = kit();
    let schema: Value = serde_json::from_str(&text(&kit, "schemas/review-pull-request.json")).unwrap();
    let verdict = json!({"approved": true, "summary": "Good", "pr_title": "Add login", "pr_body": "## Login\nDone."});
    assert!(conforms(&verdict, &schema));
    assert!(!conforms(&json!({"approved": true, "summary": "Good"}), &schema));
    let ordinary: Value = serde_json::from_str(&text(&kit, "schemas/review.json")).unwrap();
    assert!(!conforms(&verdict, &ordinary));
    let fragments: toml::Table = toml::from_str(&text(&kit, "prompts/code-change/fragments.toml")).unwrap();
    let review = fragments["idea_finish"]["review"].as_str().unwrap();
    for name in ["branch", "target", "plan", "contracts", "cards"] {
        assert!(review.contains(&format!("{{{{{name}}}}}")), "{name}");
    }
    assert!(review.contains("pr_title") && review.contains("pr_body"));
    assert!(!text(&kit, "prompts/code-change/lane-review.md").contains("pr_title"));
}

/// The whole-tree hash is deterministic: the same tree gives the same hash, through every loader. (The golden value
/// of the hash function itself is pinned on a small synthetic tree in `hash.rs`.)
#[test]
fn the_kit_hash_is_deterministic() {
    let a = Kit::load_embedded();
    let b = Kit::load_embedded();
    assert_eq!(a.hash(), b.hash());
    assert_eq!(a.hash(), tree_hash(&embedded_tree()));
}

const V1_VERBATIM: &[(&str, &str)] = &[
    (
        "prompts/code-change/answer.md",
        "18f8f0882d2831754d8789f5592d11cafbb553e87311f1b495aa7250dd5f2f61",
    ),
    (
        "prompts/code-change/brainstorm.md",
        "3530e9ae5cba63eea68d49143b2afe54d4b29c8118d00b7d9c610165a5b4e3b0",
    ),
    (
        "prompts/code-change/ci-repair.md",
        "bf6fe1bc9b14267adcfea2a74eeb99a2ce3f5f1ad29974bc188452d07cbf5a40",
    ),
    (
        "prompts/code-change/combine.md",
        "e216ab4bb2dd693e839bd0c4ef4e8855fffce47892e888baa4f1020cfa3033fe",
    ),
    (
        "prompts/code-change/destination-update.md",
        "389b03d9c08c349607e8e8a7513ca749b34a32bbc9b76e80edc1d7c3448f2a74",
    ),
    (
        "prompts/code-change/lane-review.md",
        "61f1999ce889dfbe8605e56b3d502579909dba01f6113fad5398887c8431433d",
    ),
    (
        "prompts/code-change/fragments.toml",
        "8a313722ac7bb2e68055a1ed9bbcd11aaa7cc43f5a1a9db1dbc2c816a063570f",
    ),
    (
        "prompts/code-change/implement.md",
        "ec1aefd522ceea4dbc16cd07da0dccd9fce23abef66cb24e561eb6956c67f536",
    ),
    (
        "prompts/code-change/plan.md",
        "912ffa331aeddca1b25badad1dcb848b5ecb60601719ccd06069ff0a7094dd54",
    ),
    (
        "prompts/code-change/repair.md",
        "e7a6db90eb35047d5a1065a6bde78b3b71876d6d78aab13e75ee6a04f3a29c1e",
    ),
    (
        "prompts/code-change/review.md",
        "0c6790258cf9c85aa305fc4fe90fa12e5d4c0f51b3831b5f5859c0bab06c995b",
    ),
    (
        "review/rubric.md",
        "cac9114760767f6bf58893e097a2b1450c5aca6c78c1e21a3557fd40a368c6f7",
    ),
    (
        "schemas/plan.json",
        "3115ce828a833da5a2ed2083bdefb32f0a85339cdefb57d20826a7fcbe19e5a4",
    ),
    (
        "schemas/review.json",
        "61590cf9cad4bd5fc1d1f6ae443f1834eebfd88d1676d0a6dc6ae4405737adb5",
    ),
];

/// v1 builds the evidence answer as `prefix + "\nController evidence:\n" + evidence + "\nConversation:\n" + recent +
/// "\nQuestion:\n" + text` (`swarmhub/controller.py:2861-2879`). `EvidenceAnswerVars` has no conversation field, so
/// the domain package that builds the answer (P1-09) appends `"\nConversation:\n" + <json of the last messages>` to
/// `facts`; this test pins that the template then reproduces v1's frame byte for byte. When the shared contract gains a
/// `conversation` field, the template places it and this test changes with it.
#[test]
fn the_answer_prompt_carries_v1s_conversation_at_the_end_of_facts() {
    let kit = kit();
    let context = "PREFIX\nRun:\n{\"idea\": \"x\"}";
    let evidence = "{\"omitted_jobs\": 0, \"jobs\": []}";
    let recent = "[{\"role\": \"user\", \"text\": \"hi\"}]";
    let question = "What changed?";
    let rendered = kit.render(
        PromptKey::EvidenceAnswer,
        &PromptVars::EvidenceAnswer(EvidenceAnswerVars {
            question: question.into(),
            context: context.into(),
            facts: format!("{evidence}\nConversation:\n{recent}"),
        }),
    );
    let template = text(&kit, "prompts/code-change/answer.md");
    let prefix = template
        .split("{{context}}")
        .next()
        .expect("the answer template starts with v1's prefix");
    assert_eq!(
        rendered.text,
        format!("{prefix}{context}\nController evidence:\n{evidence}\nConversation:\n{recent}\nQuestion:\n{question}")
    );
}
