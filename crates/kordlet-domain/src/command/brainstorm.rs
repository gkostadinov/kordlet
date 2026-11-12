//! Command family `brainstorm`. Not built yet.

use crate::engine::{Ctx, Decision, Rejection};

/// Commands of the `brainstorm` family.
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd;

/// Replies of the `brainstorm` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let _ = (ctx, cmd);
    Err(Rejection::BadRequest("not built".to_string()))
}
