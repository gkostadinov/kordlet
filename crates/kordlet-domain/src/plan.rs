//! Plan extraction and validation. Not built yet: P1-03 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::Rejection;

/// v1 `structured` and `_trailing_object` (`controller.py:50-85`): the JSON object a result's summary carries.
pub fn structured(result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection> {
    let _ = result;
    todo!("P1-03: plan::structured")
}

/// v1 `validate_plan` (`controller.py:87-130`): the plan's tasks, or v1's error.
pub fn validate_plan(
    plan: &Map<String, Value>,
    allowed_harnesses: &[String],
) -> Result<Vec<Map<String, Value>>, Rejection> {
    let _ = (plan, allowed_harnesses);
    todo!("P1-03: plan::validate_plan")
}

/// v1 `single_step` (`controller.py:132-154`): one task unless the project allows parallel steps.
pub fn single_step(plan: Map<String, Value>, project: &Value) -> Map<String, Value> {
    let _ = (plan, project);
    todo!("P1-03: plan::single_step")
}
