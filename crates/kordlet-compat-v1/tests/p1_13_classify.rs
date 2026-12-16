//! P1-13: the v1 result classifier, against v1's recorded decisions and the synthetic history.

mod p1_13_support;

mod classify {
    use kordlet_compat_v1::classify::{Classified, classify_v1_job, structured, v1_signature};
    use kordlet_compat_v1::manifest::{read_rows, table_infos};
    use kordlet_testkit::recorded::differential;
    use kordlet_types::{FailureClass, GateResult};
    use serde_json::{Value, json};

    use super::p1_13_support::*;

    fn decision(r: Result<Value, &'static str>) -> Value {
        match r {
            Ok(v) => json!({"value": v}),
            Err(class) => json!({"raises": class}),
        }
    }

    #[test]
    fn the_signature_equals_v1_classify_failure() {
        differential("classify.classify_failure", "recovery.classify_failure", |req| {
            decision(v1_signature(&req["args"][0]))
        });
    }

    #[test]
    fn structured_equals_v1() {
        differential("classify.structured", "controller.structured", |req| {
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
