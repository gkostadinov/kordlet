//! Campaigns, experiments and human actions: command family `campaign`. Not built yet.
//!
//! State changes are `FieldsSet` events and the entity kinds are constants of this file, so the family has no
//! event enum of its own.

use kordlet_types::IndexSpec;

use crate::engine::{Ctx, Decision, Rejection};

/// Commands of the `campaign` family.
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd;

/// Replies of the `campaign` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let _ = (ctx, cmd);
    Err(Rejection::BadRequest("not built".to_string()))
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}
