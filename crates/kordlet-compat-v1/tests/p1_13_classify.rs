//! P1-13: the v1 result classifier, against v1's own functions and the synthetic history.

mod p1_13_support;

mod classify {
    use kordlet_compat_v1::classify::{Classified, classify_v1_job, structured, v1_signature};
    use kordlet_compat_v1::manifest::{read_rows, table_infos};
    use kordlet_testkit::pyfunc::differential;
    use kordlet_types::{FailureClass, GateResult};
    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    use super::p1_13_support::*;

    fn pick(items: &'static [&'static str]) -> impl Strategy<Value = Value> + Clone {
        prop::sample::select(items).prop_map(|s| json!(s))
    }

    fn maybe(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
        if let Some(v) = value {
            map.insert(key.to_string(), v);
        }
    }

    fn job() -> impl Strategy<Value = Value> {
        let reason = pick(&[
            "cancelled",
            "dependency_cancelled",
            "dependency_merge_conflict",
            "checksum_mismatch",
            "scope_denied",
            "timeout",
            "network",
            "lease_expired",
            "agent_failed",
            "review_verdict_unreadable",
            "command_failed",
            "invalid_plan",
            "unknown",
            "bad reason!",
            "evidence_transport",
            "quota",
            "disk_full",
            "transport",
            "",
        ]);
        let category = pick(&[
            "quota",
            "authentication",
            "network",
            "evidence",
            "integrity",
            "authority",
            "configuration",
            "code",
            "test",
            "review",
            "plan",
            "unknown",
            "provider",
            "runtime",
            "lease",
        ]);
        let stage = prop_oneof![
            pick(&[
                "plan",
                "implement",
                "test",
                "review",
                "merge",
                "deploy",
                "answer",
                "evidence"
            ]),
            Just(Value::Null),
            Just(json!(3)),
        ];
        let summary = prop_oneof![
            pick(&[
                "Dependency merge conflict in a.rs",
                "Invalid worker evidence: hash",
                "plain",
                ""
            ]),
            Just(json!(5)),
        ];
        let failure = (
            proptest::option::of(category),
            proptest::option::of(prop_oneof![reason.clone(), Just(Value::Null)]),
            proptest::option::of(pick(&["overloaded_error", "api_error", "nope"])),
        )
            .prop_map(|(c, r, p)| {
                let mut m = Map::new();
                maybe(&mut m, "category", c);
                maybe(&mut m, "reason", r);
                maybe(&mut m, "provider_code", p);
                Value::Object(m)
            });
        let commands = proptest::collection::vec(
            prop_oneof![
                Just(json!(0)),
                Just(json!(1)),
                Just(json!(true)),
                Just(json!(1.5)),
                Just(json!("x"))
            ],
            0..4,
        )
        .prop_map(|codes| Value::Array(codes.into_iter().map(|c| json!({"returncode": c})).collect()));
        let result = (
            proptest::option::of(prop_oneof![Just(json!(true)), Just(json!(false)), Just(Value::Null)]),
            proptest::option::of(reason),
            proptest::option::of(summary),
            proptest::option::of(failure),
            proptest::option::of(commands),
        )
            .prop_map(|(ok, error, summary, failure, commands)| {
                let mut r = Map::new();
                maybe(&mut r, "ok", ok);
                maybe(&mut r, "error", error);
                maybe(&mut r, "summary", summary);
                let mut data = Map::new();
                maybe(&mut data, "failure", failure);
                maybe(&mut data, "commands", commands);
                if !data.is_empty() {
                    r.insert("data".into(), Value::Object(data));
                }
                Value::Object(r)
            });
        (
            proptest::option::of(stage),
            proptest::option::of(pick(&["failed", "cancelled", "succeeded"])),
            proptest::option::of(prop_oneof![Just(json!(true)), Just(json!(false)), Just(json!(""))]),
            prop_oneof![9 => result, 1 => Just(json!("not an object"))],
        )
            .prop_map(|(stage, status, blocked, result)| {
                let mut j = Map::new();
                maybe(&mut j, "stage", stage);
                maybe(&mut j, "status", status);
                maybe(&mut j, "dispatch_blocked", blocked);
                j.insert("result".into(), result);
                json!({"args": [Value::Object(j)], "kwargs": {}})
            })
    }

    fn decision(r: Result<Value, &'static str>) -> Value {
        match r {
            Ok(v) => json!({"value": v}),
            Err(class) => json!({"raises": class}),
        }
    }

    #[test]
    fn the_signature_equals_v1_classify_failure() {
        differential("recovery.classify_failure", job(), |req| {
            decision(v1_signature(&req["args"][0]))
        });
    }

    fn result() -> impl Strategy<Value = Value> {
        let summary = prop_oneof![
            pick(&[
                "{\"approved\": false, \"summary\": \"fix\"}",
                "```json\n{\"tasks\": [{\"id\": \"t\"}]}\n```",
                "```\n{\"approved\": true}\n```\n",
                "Some prose first.\n{\"approved\": false, \"summary\": \"x\"}",
                "prose {\"x\": 1}",
                "text {\"a\": {\"approved\": true}}",
                "{\"approved\": false} trailing",
                "  {\"approved\": true}  ",
                "[1, 2]",
                "",
                "```json\n[1]\n```",
                "Notes\n```json\n{\"approved\": false}\n```",
            ]),
            Just(json!(7)),
            Just(Value::Null),
        ];
        let data = prop_oneof![
            Just(json!({"approved": true})),
            Just(json!({"tasks": []})),
            Just(json!({"other": 1})),
            Just(json!([1])),
        ];
        (proptest::option::of(summary), proptest::option::of(data)).prop_map(|(s, d)| {
            let mut r = Map::new();
            maybe(&mut r, "summary", s);
            maybe(&mut r, "data", d);
            json!({"args": [Value::Object(r)], "kwargs": {}})
        })
    }

    #[test]
    fn structured_equals_v1() {
        differential("controller.structured", result(), |req| {
            decision(structured(&req["args"][0]).map(Value::Object))
        });
    }

    #[test]
    fn fewer_than_five_percent_of_the_synthetic_history_is_unclassified() {
        let v1 = V1Data::build(&[]);
        let conn = v1.conn();
        let infos = table_infos(&conn).unwrap();
        let jobs = infos.iter().find(|t| t.name == "jobs").unwrap();
        let mut total = 0;
        let mut unclassified = 0;
        let mut findings = 0;
        for (_, row) in read_rows(&conn, jobs, 0, 10_000).unwrap() {
            let data = &row.columns["data"];
            if data.get("result").is_none() {
                continue;
            }
            total += 1;
            let Classified { failure, gate } = classify_v1_job(data);
            if gate == Some(GateResult::Findings) && failure.is_none() {
                findings += 1;
            }
            if let Some(f) = failure
                && f.class == FailureClass::Internal
                && f.code == "unclassified"
            {
                unclassified += 1;
            }
        }
        assert!(total >= 20, "{total}");
        assert!(unclassified * 20 < total, "{unclassified} of {total} unclassified");
        assert_eq!(findings, 1, "the readable rejection is a gate result, not a failure");
    }
}
