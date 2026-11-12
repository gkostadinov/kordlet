//! Command family `system`: the controller's own clock, its start, and the journal path of the families that have
//! no domain fold.

use kordlet_types::events::system::SystemEvent;
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission, on_top};
use crate::view::View;

/// Commands of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// One pass of v1's clock thread (`swarmhub/server.py:771-775`): `Controller.tick` (`_recover`, then
    /// `_rehome_unserved_harness`), then the board tick. Hub intake and history polling are I/O services.
    Tick,
    /// The controller started; `last_alive` is the previous run's last-alive time. Parity mode ignores it.
    Started { last_alive: Option<TsUs> },
    /// Appends events of the families with no domain fold (`eval`, `memory`, `release`) unchanged.
    Record { events: Vec<NewEvent> },
}

/// Replies of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Tick => {
            let mut events = crate::expiry::recover(ctx);
            let rehomed = on_top(ctx, &events, crate::sched::fallback::rehome_unserved);
            events.extend(rehomed);
            let board = on_top(ctx, &events, crate::board::tick::tick);
            let mut decision = Decision::events(events);
            decision.merge(board);
            Ok(decision)
        }
        Cmd::Started { last_alive } => {
            let _ = last_alive;
            Ok(Decision::empty())
        }
        Cmd::Record { events } => {
            if let Some(other) = events
                .iter()
                .find(|e| !matches!(e.event, Event::Eval(_) | Event::Memory(_) | Event::Release(_)))
            {
                return Err(Rejection::BadRequest(format!(
                    "Record accepts eval, memory and release events only, not {}",
                    other.event.kind_name()
                )));
            }
            Ok(Decision::events(events))
        }
    }
}

/// Registration point: folds one event of the `SystemEvent` family into an entity document. System events change
/// no entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SystemEvent) {
    let _ = doc;
    let _ = event;
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}
