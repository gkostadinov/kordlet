//! Command family `board`: the board's own clock duty. Card commands are the `card` family; the board listing is a
//! read the facade renders from the view.

use kordlet_types::IndexSpec;

use crate::engine::{Ctx, Decision, Rejection};

/// Commands of the `board` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// One pass of v1's board tick (`swarmhub/board.py:779-806`). `System::Tick` runs the same pass.
    Tick,
}

/// Replies of the `board` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Tick => Ok(crate::board::tick::tick(ctx)),
    }
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}
