//! Process trees: new sessions, groups, job objects and detached spawns.

use crate::run::BoundedCommand;

/// Starts a command in a new session (POSIX) or outside the caller's job (Windows) and does not wait for it.
#[allow(unused)]
pub fn spawn_detached(cmd: &BoundedCommand) -> std::io::Result<u32> {
    todo!()
}
