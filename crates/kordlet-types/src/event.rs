//! The event envelope and the closed set of event families.

use crate::events::{
    account::AccountEvent, approval::ApprovalEvent, card::CardEvent, effect::EffectEvent, eval::EvalEvent,
    fields::FieldsSet, hub::HubEvent, kit::KitEvent, landing::LandingEvent, memory::MemoryEvent, node::NodeEvent,
    opaque::OpaqueEvent, release::ReleaseEvent, resource::ResourceEvent, run::RunEvent, session::SessionEvent,
    span::SpanEvent, step::StepEvent, system::SystemEvent, v1::V1Event, wait::WaitEvent,
};
use crate::time::TsUs;

/// An event on its way to the journal.
#[derive(Debug, Clone, PartialEq)]
pub struct NewEvent {
    pub stream: String,
    pub event: Event,
    pub actor: String,
    pub cause: Option<String>,
    pub corr: Option<String>,
}

/// A committed event as stored in the journal.
#[derive(Debug, Clone, PartialEq)]
pub struct Envelope {
    pub seq: i64,
    pub v1_cursor: Option<i64>,
    pub id: String,
    pub ts: TsUs,
    pub stream: String,
    pub stream_rev: i64,
    pub kind: String,
    pub ver: u32,
    pub actor: String,
    pub cause: Option<String>,
    pub corr: Option<String>,
    pub epoch: i64,
    pub payload: serde_json::Value,
    pub payload_sha256: [u8; 32],
    pub prev_hash: [u8; 32],
    pub hash: [u8; 32],
}

/// One event of one family. A kind or version this binary does not know is kept verbatim as `Opaque`.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    V1(V1Event),
    Fields(FieldsSet),
    System(SystemEvent),
    Step(StepEvent),
    Run(RunEvent),
    Card(CardEvent),
    Node(NodeEvent),
    Wait(WaitEvent),
    Effect(EffectEvent),
    Approval(ApprovalEvent),
    Landing(LandingEvent),
    Account(AccountEvent),
    Resource(ResourceEvent),
    Session(SessionEvent),
    Kit(KitEvent),
    Eval(EvalEvent),
    Memory(MemoryEvent),
    Hub(HubEvent),
    Release(ReleaseEvent),
    Span(SpanEvent),
    Opaque(OpaqueEvent),
}

#[allow(unused)]
impl Event {
    /// The event kind, for example `run.created`.
    pub fn kind(&self) -> &'static str {
        todo!()
    }

    /// The version of the event's payload shape.
    pub fn ver(&self) -> u32 {
        todo!()
    }

    /// Whether v1 sees this event on its cursor.
    pub fn v1_visible(&self) -> bool {
        todo!()
    }
}
