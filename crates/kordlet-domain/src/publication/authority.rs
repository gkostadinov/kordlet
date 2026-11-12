//! Publication authority. Not built yet: P1-07 fills the body.

use serde_json::Value;

use crate::config::Config;
use crate::engine::Rejection;
use crate::entities::run::Run;
use crate::entities::step::Step;
use crate::view::View;

/// v1 `_publication_authority` (`controller.py:1109-1160`): the exact local receipt and enrollment gate; never a
/// network request. Answers what v1 returns as `expected`.
pub fn authority(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    require_available: bool,
    completed_receipt: bool,
) -> Result<Value, Rejection> {
    let _ = (view, config, run, step, require_available, completed_receipt);
    todo!("P1-07: publication::authority::authority")
}
