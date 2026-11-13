//! Command family `node`: node enrollment (`swarmhub/management.py:76-150`, routes at `server.py:599-627`).
//! The `node` event family records route attestations (`node.route_attested`, P5-01).

use kordlet_types::events::node::NodeEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;

/// Commands of the `node` family. `actor` is `operator` or `brain:<id>`.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/nodes`.
    Enroll { body: Map<String, Value>, actor: String },
    /// `POST /api/v1/nodes/<id>`.
    Set {
        node_id: String,
        body: Map<String, Value>,
        actor: String,
    },
    /// `DELETE /api/v1/nodes/<id>`.
    Deregister { node_id: String, actor: String },
}

/// Replies of the `node` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Enroll { body, actor } => crate::nodes::enroll(ctx, &body, &actor),
        Cmd::Set { node_id, body, actor } => crate::nodes::set(ctx, &node_id, &body, &actor),
        Cmd::Deregister { node_id, actor } => crate::nodes::deregister(ctx, &node_id, &actor),
    }
}

/// Registration point: folds one event of the `NodeEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &NodeEvent) {
    match event {
        // A route's last attestation, kept on the node's document by route; a route is eligible only while it passed.
        NodeEvent::RouteAttested(a) => {
            let mut map = doc.doc.as_object().cloned().unwrap_or_default();
            let routes = map.entry("routes").or_insert_with(|| Value::Object(Map::new()));
            if !routes.is_object() {
                *routes = Value::Object(Map::new());
            }
            if let Some(routes) = routes.as_object_mut() {
                let mut entry = a.attestation.clone();
                if let Some(e) = entry.as_object_mut() {
                    e.insert("eligible".into(), Value::Bool(a.eligible));
                }
                routes.insert(a.route_key.clone(), entry);
            }
            doc.doc = Value::Object(map);
        }
    }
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
