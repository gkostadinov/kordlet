//! Differential tests of plan extraction and validation against v1's recorded decisions (`controller.structured`,
//! `controller.validate_plan`, `controller.single_step`; `kordlet_testkit::recorded`).

mod plan {
    use kordlet_domain::Rejection;
    use kordlet_domain::plan::{structured, try_single_step, validate_plan};
    use kordlet_testkit::recorded::differential;
    use serde_json::{Value, json};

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

    #[test]
    fn structured_agrees_with_v1() {
        differential("plan.structured", "controller.structured", |request| {
            let result = request["args"][0].as_object().cloned().unwrap_or_default();
            decision(structured(&result).map(Value::Object))
        });
    }

    #[test]
    fn validate_plan_agrees_with_v1() {
        differential("plan.validate_plan", "controller.validate_plan", |request| {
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

    #[test]
    fn single_step_agrees_with_v1() {
        differential("plan.single_step", "controller.single_step", |request| {
            let plan = request["args"][0].as_object().cloned().unwrap_or_default();
            decision(try_single_step(plan, &request["args"][1]).map(Value::Object))
        });
    }
}
