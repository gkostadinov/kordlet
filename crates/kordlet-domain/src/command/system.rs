//! Command family `system`: the controller's own clock, its start, and the journal path of the families that have
//! no domain fold.

use kordlet_types::events::system::SystemEvent;
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission, on_top};
use crate::reply::Reply as AnyReply;
use crate::view::{View, v1_event};

/// Commands of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// One pass of v1's clock thread (`swarmhub/server.py:771-775`): `Controller.tick` (`_recover`, then
    /// `_rehome_unserved_harness`), then the board tick. Hub intake and history polling are I/O services.
    ///
    /// v1 commits `Controller.tick` and the board tick in separate transactions; here they are one decision, so
    /// both commit or neither does. Nothing reads between the two in v1, so the outcome is the same.
    Tick,
    /// The controller started; `last_alive` is the previous run's last-alive time. Parity mode ignores it; with
    /// `RestartGrace` it extends the leases that were live at the shutdown (`expiry::restart_grace`).
    ///
    /// As v1's `Controller.__init__` (`swarmhub/controller.py:171-174`): the event `controller.started`
    /// `{"version": "0.1.0"}` with no run, then `projects::initialize`, which rehydrates the owner-managed project
    /// settings. v1 commits the two in separate transactions, so a refused rehydration keeps the event and answers
    /// `Reply::RejectedAfterCommit` (v1's process then fails to start).
    Started { last_alive: Option<TsUs> },
    /// Appends events of the families with no domain fold (`eval`, `memory`, `release`) unchanged.
    Record { events: Vec<NewEvent> },
    /// One parsed session from the history poller (`swarmhub/session_history.py:194-263`): the import's runs,
    /// cards, messages and settings, decided by `session_history::import`.
    ImportHistory { body: Map<String, Value> },
    /// One hub snapshot from the hub-intake poller (`swarmhub/hub_intake.py:237-306`, `HubIntake.refresh`): the
    /// tasks, agents and intake settings it read, decided by `hub_intake::import` into cards, origin rows and
    /// `card.external_imported` or `card.external_updated` events in one decision, as v1's one transaction.
    ImportHub { body: Map<String, Value> },
    /// A poller's own setting (v1 `set_setting` outside any import): its status (`hub_intake.py:173`,
    /// `session_history.py:312`) or the history cursor (`session_history.py:300`). Only [`POLLER_SETTINGS`] are
    /// accepted.
    PollerSetting { key: String, data: Value },
}

/// The settings `Cmd::PollerSetting` may write: v1's `hub_intake:status`, `session_history:status` and
/// `session_history:cursor`.
pub const POLLER_SETTINGS: [&str; 3] = ["hub_intake:status", "session_history:status", "session_history:cursor"];

/// v1's controller version (`controller.py:172`), written on every start.
pub const V1_CONTROLLER_VERSION: &str = "0.1.0";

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
            let mut decision = started_with(ctx, crate::projects::initialize);
            // `RestartGrace`: leases live at the shutdown are extended by the downtime, capped.
            if ctx.flags.on(kordlet_types::Flag::RestartGrace)
                && let Some(alive) = last_alive
            {
                decision
                    .leases
                    .extend(crate::expiry::restart_grace(ctx.view, ctx.config, ctx.now, alive));
            }
            Ok(decision)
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
        Cmd::ImportHistory { body } => crate::session_history::import(ctx, &body),
        Cmd::ImportHub { body } => crate::hub_intake::import(ctx, &body),
        Cmd::PollerSetting { key, data } => {
            // `github:<project>` is the branch list the controller's own forge read stored, in the shape of a
            // worker's observation (`board::card::branches` checks it again before it uses it).
            if !POLLER_SETTINGS.contains(&key.as_str()) && !key.starts_with("github:") {
                return Err(Rejection::BadRequest(format!("{key} is not a poller setting")));
            }
            let mut events = vec![crate::entities::settings::put(&key, data.clone())];
            if key == "hub_intake:status" {
                // v1 `HubIntake._record_status` records `hub_intake.<availability>` when the status changes
                // (`swarmhub/hub_intake.py:174-175`).
                let seen = |status: &Value, field: &str| status.get(field).cloned().unwrap_or(Value::Null);
                let previous = ctx.view.setting(&key).unwrap_or(Value::Null);
                if (seen(&data, "availability"), seen(&data, "reason"))
                    != (seen(&previous, "availability"), seen(&previous, "reason"))
                    && let Some(availability) = data.get("availability").and_then(Value::as_str)
                {
                    let mut fields = Map::new();
                    fields.insert("reason".to_string(), seen(&data, "reason"));
                    events.extend(v1_event(&format!("hub_intake.{availability}"), fields, None));
                }
            }
            Ok(Decision::events(events))
        }
    }
}

/// `Started` with its rehydration part passed in (see [`Cmd::Started`]).
fn started_with(
    ctx: &mut Ctx<'_>,
    rehydrate: impl FnOnce(&mut Ctx<'_>) -> Result<Vec<NewEvent>, Rejection>,
) -> Decision {
    let mut data = Map::new();
    data.insert("version".to_string(), Value::from(V1_CONTROLLER_VERSION));
    let mut decision = Decision::events(v1_event("controller.started", data, None).into_iter().collect());
    match on_top(ctx, &decision.events, rehydrate) {
        Ok(events) => decision.events.extend(events),
        Err(rejection) => decision.reply = AnyReply::RejectedAfterCommit(rejection),
    }
    decision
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

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags};
    use serde_json::json;

    use super::*;
    use crate::entities::settings;
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Zero;

    impl Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    fn started(rehydrate: Result<(), Rejection>) -> Decision {
        let view = MemView::new();
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(0),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        started_with(&mut ctx, |ctx| {
            // Rehydration runs after the event, in v1's order.
            assert!(ctx.view.setting("managed_projects").is_none());
            rehydrate.map(|()| vec![settings::put("managed_projects", json!({}))])
        })
    }

    #[test]
    fn started_writes_v1s_controller_started_then_rehydrates() {
        let decision = started(Ok(()));
        assert_eq!(decision.events.len(), 2);
        let first = &decision.events[0];
        assert_eq!(first.stream, "system");
        assert_eq!(first.event.kind_name(), "controller.started");
        assert_eq!(first.event.payload()["data"], json!({"version": "0.1.0"}));
        assert_eq!(
            first.event.payload().get("run_id").cloned().unwrap_or(Value::Null),
            Value::Null
        );
        assert_eq!(decision.reply, AnyReply::Empty);
    }

    #[test]
    fn a_refused_rehydration_keeps_the_started_event() {
        let refused = Rejection::BadRequest("Managed project ID conflicts with operator configuration".into());
        let decision = started(Err(refused.clone()));
        assert_eq!(decision.events.len(), 1);
        assert_eq!(decision.events[0].event.kind_name(), "controller.started");
        assert_eq!(decision.reply, AnyReply::RejectedAfterCommit(refused));
    }
}
