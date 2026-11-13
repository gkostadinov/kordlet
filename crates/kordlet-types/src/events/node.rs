//! Events of the `node` family: what a node can really run (`ARCHITECTURE.md` 5.3, P5-01).
//!
//! Kind: `node.route_attested`, version 1, on the stream `node:<node id>`. It records one route's attestation
//! (`kordlet_exec::attest::RouteAttestation`) as JSON, keyed by account, provider, model and effort on the node's document;
//! a route is eligible only while its last attestation passed. Not v1-visible: v1 sees the node's enrollment as
//! before.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `node` payload.
pub const NODE_VER: u32 = 1;

/// A route of a node was attested.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteAttested {
    pub node: String,
    /// `account|provider|model|effort`.
    pub route_key: String,
    pub eligible: bool,
    /// The attestation as `kordlet_exec::attest::RouteAttestation` serialises it.
    pub attestation: Value,
}

/// Events of the `node` family.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeEvent {
    RouteAttested(Box<RouteAttested>),
}

const KINDS: &[(&str, u32)] = &[("node.route_attested", NODE_VER)];

impl EventFamily for NodeEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            NodeEvent::RouteAttested(_) => KINDS[0].0,
        }
    }

    fn ver(&self) -> u32 {
        NODE_VER
    }

    fn payload(&self) -> Value {
        match self {
            NodeEvent::RouteAttested(p) => serde_json::to_value(p).unwrap_or(Value::Null),
        }
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        match kind {
            "node.route_attested" => RouteAttested::deserialize(payload)
                .map(|p| NodeEvent::RouteAttested(Box::new(p)))
                .map_err(|e| DecodeError::BadPayload {
                    kind: kind.to_string(),
                    reason: e.to_string(),
                }),
            _ => Err(DecodeError::UnknownKind(kind.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_route_attestation_round_trips_and_is_not_v1_visible() {
        let e = NodeEvent::RouteAttested(Box::new(RouteAttested {
            node: "mac".into(),
            route_key: "personal|claude-code|opus|high".into(),
            eligible: false,
            attestation: json!({"reasons": ["the micro-request failed: auth.login_expired"]}),
        }));
        assert_eq!(NodeEvent::decode(e.kind(), e.ver(), &e.payload()).unwrap(), e);
        assert!(!e.v1_visible());
    }
}
