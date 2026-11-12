//! Hub intake normalisation. Not built yet: P1-10 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// The pure part of one hub-intake refresh (`swarmhub/hub_intake.py:237-306`, the transaction inside
/// `HubIntake.refresh`): for the snapshot's candidate tasks, the cards (`board._put`), the `hub_intake_origins`
/// rows and the `card.external_imported` or `card.external_updated` events, in one decision. The hub-intake poller
/// (P1-20) reads the hub and submits each snapshot as `command::system::Cmd::ImportHub`, then records its status
/// with `Cmd::PollerSetting`.
pub fn import(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, body);
    todo!("P1-10: hub_intake::import")
}
