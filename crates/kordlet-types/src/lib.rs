//! Ids, time, canonical JSON, resource URIs, failure codes, gate results, the event envelope and event families, API payloads, mandatory session fields, feature flags and JSON-RPC message types. No I/O.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod api;
pub mod canonical;
pub mod clock;
pub mod event;
pub mod events;
pub mod failure;
pub mod flags;
pub mod gate;
pub mod hash;
pub mod ids;
pub mod index;
pub mod jsonrpc;
pub mod link;
pub mod model_call;
pub mod receipt;
pub mod session;
pub mod tier;
pub mod time;
pub mod uri;

use std::future::Future;
use std::pin::Pin;

/// A boxed future: the return type of the async methods of the driver traits.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub use canonical::canonical_json;
pub use clock::{Clock, Entropy};
pub use event::{Envelope, Event, NewEvent};
pub use failure::{FailureClass, FailureCode};
pub use flags::{Flag, Flags, HandbackClass};
pub use gate::GateResult;
pub use hash::sha256;
pub use ids::new_id;
pub use index::{EntityDoc, EntityKind, IndexArg, IndexSpec};
pub use receipt::{IdemReceipt, LeaseState};
pub use session::{Known, RouteCandidate, RouteDecision, SessionStart};
pub use tier::Tier;
pub use time::{TsUs, parse_rfc3339, rfc3339};
pub use uri::ResourceUri;
