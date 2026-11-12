//! Differential tests of plan extraction and validation against v1's pure functions (`controller.structured`,
//! `controller.validate_plan`, `controller.single_step`) through the test kit's shim.

mod plan {
    use kordlet_domain::Rejection;
    use kordlet_domain::plan::{structured, try_single_step, validate_plan};
    use kordlet_testkit::pyfunc::differential;
    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    /// v1's exception class for a refusal: `identifier` raises `ConfigError`, everything else `ValueError`.
    fn class_of(rejection: &Rejection) -> &'static str {
        let text = match rejection {
            Rejection::BadRequest(text) | Rejection::Conflict(text) | Rejection::Forbidden(text) => text.as_str(),
            _ => "",
        };
        match text {
            "Invalid plan task id" | "Invalid required worker" | "Invalid machines" | "Invalid capabilities" => {
                "ConfigError"
            }
            _ => "ValueError",
        }
    }

    fn decision(result: Result<Value, Rejection>) -> Value {
        match result {
            Ok(value) => json!({"value": value}),
            Err(rejection) => json!({"raises": class_of(&rejection)}),
        }
    }

    fn piece() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "Here is the plan.",
            "\n",
            " ",
            "\t",
            "\u{1c}",
            "é",
            "```json\n",
            "```",
            "\n```",
            "{",
            "}",
            "[1, 2]",
            "\"text\"",
            "{\"a\": 1}",
            "{\"tasks\": []}",
            "{\"summary\": \"s\", \"tasks\": [{\"id\": \"a\"}]}",
            "{\"approved\": true, \"summary\": \"ok {x}\"}",
            "{\"approved\": false, \"nested\": {\"tasks\": 1}}",
            "prose {not json} more",
            "null",
            "3",
            // Non-ASCII text, escapes and nesting (the serde_json limits on NaN, depth and huge integers are a
            // documented divergence of `plan::structured` and are not generated).
            "日本語のプラン",
            "{\"summary\": \"caf\\u00e9 \\\"q\\\" \\n\", \"tasks\": []}",
            "{\"approved\": true, \"summary\": \"ü ✓\"}",
            "{\"a\": {\"b\": {\"c\": [[{\"d\": [1, 2.5, -3e2]}]]}}}",
            "\\",
            "\"",
        ])
    }

    fn result_object() -> impl Strategy<Value = Value> {
        let summary = prop::collection::vec(piece(), 0..8).prop_map(|parts| parts.concat());
        let data = prop_oneof![
            Just(None),
            Just(Some(json!({"git": {"head": "x"}}))),
            Just(Some(json!({"tasks": [{"id": "d"}]}))),
            Just(Some(json!({"approved": true}))),
            Just(Some(json!(["tasks"]))),
        ];
        (prop::option::of(summary), data).prop_map(|(summary, data)| {
            let mut result = Map::new();
            if let Some(summary) = summary {
                result.insert("summary".into(), json!(summary));
            }
            if let Some(data) = data {
                result.insert("data".into(), data);
            }
            Value::Object(result)
        })
    }

    #[test]
    fn structured_agrees_with_v1() {
        let strategy = result_object().prop_map(|result| json!({"args": [result], "kwargs": {}}));
        differential("controller.structured", strategy, |request| {
            let result = request["args"][0].as_object().cloned().unwrap_or_default();
            decision(structured(&result).map(Value::Object))
        });
    }

    fn task() -> impl Strategy<Value = Value> {
        let id = prop::sample::select(vec![
            json!("a"),
            json!("b"),
            json!("c"),
            json!("-x"),
            json!(""),
            json!(1),
            json!("a b"),
        ]);
        let title = prop::sample::select(vec![json!("Title"), json!(""), json!("t".repeat(241)), json!(5)]);
        let prompt = prop::sample::select(vec![json!("Prompt"), json!(""), json!(null)]);
        let harness = prop::sample::select(vec![json!("codex"), json!("claude"), json!("other"), json!(null)]);
        let deps = prop::sample::select(vec![
            None,
            Some(json!([])),
            Some(json!(["a"])),
            Some(json!(["b"])),
            Some(json!(["c", "a"])),
            Some(json!(["a", "a"])),
            Some(json!([1])),
            Some(json!("a")),
        ]);
        let requirements = prop::sample::select(vec![
            None,
            Some(json!({})),
            Some(json!({"machines": ["host-a"]})),
            Some(json!({"worker_id": ""})),
            Some(json!({"worker_id": "bad id"})),
            Some(json!({"worker_id": "worker-1"})),
            Some(json!({"os": "x"})),
            Some(json!({"capabilities": ["gpu", "two words"]})),
            Some(json!({"machines": null})),
            Some(json!([])),
        ]);
        (id, title, prompt, harness, deps, requirements).prop_map(|(id, title, prompt, harness, deps, requirements)| {
            let mut t = Map::new();
            t.insert("id".into(), id);
            t.insert("title".into(), title);
            t.insert("prompt".into(), prompt);
            t.insert("harness".into(), harness);
            if let Some(deps) = deps {
                t.insert("depends_on".into(), deps);
            }
            if let Some(requirements) = requirements {
                t.insert("requirements".into(), requirements);
            }
            Value::Object(t)
        })
    }

    #[test]
    fn validate_plan_agrees_with_v1() {
        let tasks = prop_oneof![
            prop::collection::vec(task(), 0..4).prop_map(Value::Array),
            prop::collection::vec(
                Just(json!({"id": "x", "title": "t", "prompt": "p", "harness": "codex"})),
                11..14
            )
            .prop_map(|tasks| {
                // Unique ids, so only the count decides.
                Value::Array(
                    tasks
                        .into_iter()
                        .enumerate()
                        .map(|(i, mut t)| {
                            t["id"] = json!(format!("t{i}"));
                            t
                        })
                        .collect(),
                )
            }),
            Just(json!("not a list")),
        ];
        let allowed = prop::sample::select(vec![json!(["codex", "claude"]), json!(["codex"])]);
        let strategy =
            (tasks, allowed).prop_map(|(tasks, allowed)| json!({"args": [{"tasks": tasks}, allowed], "kwargs": {}}));
        differential("controller.validate_plan", strategy, |request| {
            let plan = request["args"][0].as_object().cloned().unwrap_or_default();
            let allowed: Vec<String> = request["args"][1]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            decision(
                validate_plan(&plan, &allowed)
                    .map(|tasks| Value::Array(tasks.into_iter().map(Value::Object).collect())),
            )
        });
    }

    fn valid_plan() -> impl Strategy<Value = Value> {
        let shape = (
            2usize..5,
            prop::collection::vec(any::<bool>(), 8),
            prop::collection::vec(0usize..3, 4),
        );
        let summary = prop::sample::select(vec![
            None,
            Some(json!("")),
            Some(json!("Line one\nLine two")),
            Some(json!("   spaced title  ")),
            Some(json!(5)),
            Some(json!(null)),
            Some(json!("x".repeat(300))),
        ]);
        (shape, summary).prop_map(|((n, links, reqs), summary)| {
            let ids = ["a", "b", "c", "d"];
            let tasks: Vec<Value> = (0..n)
                .map(|i| {
                    let deps: Vec<&str> = (0..i).filter(|j| links[(i + j) % links.len()]).map(|j| ids[j]).collect();
                    let mut task = json!({"id": ids[i], "title": format!("Part {i}"), "prompt": "P".repeat(1000 * (i + 1)),
                        "harness": if i % 2 == 0 { "codex" } else { "claude" }, "depends_on": deps});
                    match reqs[i] {
                        1 => task["requirements"] = json!({}),
                        2 => task["requirements"] = json!({"machines": ["host-a"]}),
                        _ => {}
                    }
                    task
                })
                .collect();
            let mut plan = json!({"tasks": tasks});
            if let Some(summary) = summary {
                plan["summary"] = summary;
            }
            plan
        })
    }

    #[test]
    fn single_step_agrees_with_v1() {
        let project = prop::sample::select(vec![
            json!({}),
            json!({"parallel_steps": true}),
            json!({"parallel_steps": "yes"}),
            json!({"allowed_harnesses": ["codex"]}),
        ]);
        let strategy =
            (valid_plan(), project).prop_map(|(plan, project)| json!({"args": [plan, project], "kwargs": {}}));
        differential("controller.single_step", strategy, |request| {
            let plan = request["args"][0].as_object().cloned().unwrap_or_default();
            decision(try_single_step(plan, &request["args"][1]).map(Value::Object))
        });
    }
}
