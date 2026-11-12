//! Publication result validation. Not built yet: P1-07 fills the body.

use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::Rejection;
use crate::entities::run::Run;
use crate::entities::step::Step;
use crate::view::View;

/// v1 `_publication_validate` (`controller.py:1162-1195`).
pub fn validate(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    result: &Map<String, Value>,
    operator: bool,
) -> Result<Value, Rejection> {
    let _ = (view, config, run, step, result, operator);
    todo!("P1-07: publication::validate::validate")
}
