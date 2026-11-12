//! The dispatch workspace of a step. Not built yet: P1-05 fills the body.

use serde_json::Value;

use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::view::View;

/// What `_workspace` decides for a step.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkspaceDecision {
    /// The workspace dict v1 hands to the worker (base, expected head, bundles, source).
    Ready(Value),
    /// v1 raised `ValueError` or `ConfigError`: the step cannot be dispatched, with v1's text.
    Refused(String),
}

/// v1 `_workspace` (`controller.py:591-683`).
pub fn workspace(view: &dyn View, step: &Step, worker: &Worker) -> WorkspaceDecision {
    let _ = (view, step, worker);
    todo!("P1-05: sched::workspace::workspace")
}
