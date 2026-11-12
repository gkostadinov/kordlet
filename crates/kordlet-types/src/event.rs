//! The event envelope and the closed set of event families.
//!
//! # Kinds, versions and payloads
//!
//! Every family implements [`EventFamily`]: the kinds it owns with the newest payload version of each, how one of
//! its events becomes a JSON payload, and how a stored payload becomes one of its events again. [`Event`] dispatches
//! to the families and never names a kind itself, so a family filled later needs no edit of this file beyond its
//! own `impl EventFamily` (see [`crate::empty_event_family!`]).
//!
//! [`Event::decode`] is the one way a stored row becomes an event. A kind no family claims, or a version above the
//! newest one the claiming family knows, becomes [`OpaqueEvent`], so an older release reads a newer journal.
//!
//! # The hash chain
//!
//! The journal stores `payload_sha256 = sha256(canonical_json(payload))` per row and chains rows with
//! `hash = sha256(canonical_json(header))`, where the header is the JSON object
//!
//! ```text
//! {"actor", "cause", "corr", "epoch", "id", "kind", "payload_sha256": <hex>, "prev_hash": <hex>, "seq",
//!  "stream", "stream_rev", "ts_us", "v1_cursor", "ver"}
//! ```
//!
//! with integers for the numbers, `null` for absent options and lower-case hex for the digests. The chain covers
//! `payload_sha256`, not the payload text, so an audited redaction that replaces the payload with a
//! [`tombstone`] leaves every hash unchanged. The first row's `prev_hash` is [`GENESIS_PREV_HASH`].

use std::borrow::Cow;

use serde_json::{Map, Value, json};

use crate::canonical::canonical_json;
use crate::events::{
    account::AccountEvent, approval::ApprovalEvent, card::CardEvent, effect::EffectEvent, eval::EvalEvent,
    fields::FieldsSet, hub::HubEvent, kit::KitEvent, landing::LandingEvent, memory::MemoryEvent, node::NodeEvent,
    opaque::OPAQUE_KIND, opaque::OpaqueEvent, release::ReleaseEvent, resource::ResourceEvent, run::RunEvent,
    session::SessionEvent, span::SpanEvent, step::StepEvent, system::SystemEvent, v1::V1Event, wait::WaitEvent,
};
use crate::hash::{sha256, to_hex};
use crate::time::{TsUs, rfc3339};

/// Why a stored event could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// No family owns the kind. [`Event::decode`] never returns this: it keeps such events as opaque.
    #[error("unknown event kind {0:?}")]
    UnknownKind(String),
    /// Versions start at 1.
    #[error("event kind {0:?} has version 0")]
    ZeroVersion(String),
    /// The kind is known but its payload does not have the shape of its version.
    #[error("event {kind:?} has a bad payload: {reason}")]
    BadPayload { kind: String, reason: String },
}

/// What every event family provides. Implemented in the family's own file.
pub trait EventFamily: Sized {
    /// The kinds this family owns, each with the newest payload version this binary knows.
    const KINDS: &'static [(&'static str, u32)];

    /// The newest known version of `kind` if this family owns it.
    fn claims(kind: &str) -> Option<u32> {
        Self::KINDS.iter().find(|(k, _)| *k == kind).map(|(_, v)| *v)
    }

    /// The event kind, for example `system.started`.
    fn kind(&self) -> &'static str;

    /// The version of the payload shape this event serialises as.
    fn ver(&self) -> u32;

    /// Whether v1 sees this event on its cursor.
    fn v1_visible(&self) -> bool {
        false
    }

    /// The JSON payload stored in the journal.
    fn payload(&self) -> Value;

    /// Reads a stored payload of a kind this family claims, at a version from 1 to the newest it knows.
    fn decode(kind: &str, ver: u32, payload: &Value) -> Result<Self, DecodeError>;
}

/// Implements [`EventFamily`] for a family that has no events yet (an empty enum). A package that fills the family
/// removes its name from the list at the end of this file and implements the trait in the family's own file.
#[macro_export]
macro_rules! empty_event_family {
    ($($family:ty),+ $(,)?) => {$(
        impl $crate::event::EventFamily for $family {
            const KINDS: &'static [(&'static str, u32)] = &[];

            fn kind(&self) -> &'static str {
                match *self {}
            }

            fn ver(&self) -> u32 {
                match *self {}
            }

            fn payload(&self) -> serde_json::Value {
                match *self {}
            }

            fn decode(kind: &str, _ver: u32, _payload: &serde_json::Value) -> Result<Self, $crate::event::DecodeError> {
                Err($crate::event::DecodeError::UnknownKind(kind.to_string()))
            }
        }
    )+};
}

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

/// Calls `$body` with `$e` bound to the family event inside any variant but `Opaque`.
macro_rules! each_family {
    ($self:expr, $e:ident => $body:expr, opaque $o:ident => $obody:expr) => {
        match $self {
            Event::V1($e) => $body,
            Event::Fields($e) => $body,
            Event::System($e) => $body,
            Event::Step($e) => $body,
            Event::Run($e) => $body,
            Event::Card($e) => $body,
            Event::Node($e) => $body,
            Event::Wait($e) => $body,
            Event::Effect($e) => $body,
            Event::Approval($e) => $body,
            Event::Landing($e) => $body,
            Event::Account($e) => $body,
            Event::Resource($e) => $body,
            Event::Session($e) => $body,
            Event::Kit($e) => $body,
            Event::Eval($e) => $body,
            Event::Memory($e) => $body,
            Event::Hub($e) => $body,
            Event::Release($e) => $body,
            Event::Span($e) => $body,
            Event::Opaque($o) => $obody,
        }
    };
}

/// Tries each family in order; the first that claims the kind decodes it.
macro_rules! decode_in {
    ($kind:expr, $ver:expr, $payload:expr; $($variant:ident: $family:ty),+ $(,)?) => {
        $(
            if let Some(newest) = <$family as EventFamily>::claims($kind) {
                if $ver > newest {
                    return Ok(Event::Opaque(OpaqueEvent::new($kind, $ver, $payload.clone())));
                }
                return <$family as EventFamily>::decode($kind, $ver, $payload).map(Event::$variant);
            }
        )+
    };
}

/// Lists the kinds of each family, for the uniqueness check.
macro_rules! family_kinds {
    ($($name:literal: $family:ty),+ $(,)?) => {
        &[$(($name, <$family as EventFamily>::KINDS)),+]
    };
}

/// The static kinds of every family, by family name. `fields` is absent: it owns every `<kind>.fields_set`.
pub const FAMILY_KINDS: &[(&str, &[(&str, u32)])] = family_kinds![
    "v1": V1Event,
    "system": SystemEvent,
    "step": StepEvent,
    "run": RunEvent,
    "card": CardEvent,
    "node": NodeEvent,
    "wait": WaitEvent,
    "effect": EffectEvent,
    "approval": ApprovalEvent,
    "landing": LandingEvent,
    "account": AccountEvent,
    "resource": ResourceEvent,
    "session": SessionEvent,
    "kit": KitEvent,
    "eval": EvalEvent,
    "memory": MemoryEvent,
    "hub": HubEvent,
    "release": ReleaseEvent,
    "span": SpanEvent,
];

impl Event {
    /// The event kind, for example `run.created`.
    ///
    /// Two kinds are not static: a field change of an entity kind outside [`crate::events::fields::NAMED`] answers
    /// `entity.fields_set`, and an opaque event answers `opaque`. Code that stores or forwards an event uses
    /// [`Event::kind_name`], which is exact for every event.
    pub fn kind(&self) -> &'static str {
        each_family!(self, e => e.kind(), opaque _o => OPAQUE_KIND)
    }

    /// The exact kind to store: the static kind, `<entity kind>.fields_set`, or an opaque event's stored kind.
    pub fn kind_name(&self) -> Cow<'_, str> {
        match self {
            Event::Fields(f) => Cow::Owned(f.kind_name()),
            Event::Opaque(o) => Cow::Borrowed(&o.kind),
            other => Cow::Borrowed(other.kind()),
        }
    }

    /// The version of the event's payload shape.
    pub fn ver(&self) -> u32 {
        each_family!(self, e => e.ver(), opaque o => o.ver)
    }

    /// Whether v1 sees this event on its cursor.
    pub fn v1_visible(&self) -> bool {
        each_family!(self, e => e.v1_visible(), opaque _o => false)
    }

    /// The JSON payload stored in the journal.
    pub fn payload(&self) -> Value {
        each_family!(self, e => e.payload(), opaque o => o.payload.clone())
    }

    /// The canonical bytes of the payload, as the journal stores them.
    pub fn payload_bytes(&self) -> Vec<u8> {
        canonical_json(&self.payload())
    }

    /// Reads a stored event. A kind no family claims, or a version above the newest its family knows, becomes
    /// `Opaque`; a known kind with a payload that does not fit is an error.
    pub fn decode(kind: &str, ver: u32, payload: &Value) -> Result<Event, DecodeError> {
        if ver == 0 {
            return Err(DecodeError::ZeroVersion(kind.to_string()));
        }
        decode_in!(kind, ver, payload;
            V1: V1Event,
            Fields: FieldsSet,
            System: SystemEvent,
            Step: StepEvent,
            Run: RunEvent,
            Card: CardEvent,
            Node: NodeEvent,
            Wait: WaitEvent,
            Effect: EffectEvent,
            Approval: ApprovalEvent,
            Landing: LandingEvent,
            Account: AccountEvent,
            Resource: ResourceEvent,
            Session: SessionEvent,
            Kit: KitEvent,
            Eval: EvalEvent,
            Memory: MemoryEvent,
            Hub: HubEvent,
            Release: ReleaseEvent,
            Span: SpanEvent,
        );
        Ok(Event::Opaque(OpaqueEvent::new(kind, ver, payload.clone())))
    }

    /// Reads a stored event from its canonical payload bytes.
    pub fn decode_bytes(kind: &str, ver: u32, payload: &[u8]) -> Result<Event, DecodeError> {
        let value: Value = serde_json::from_slice(payload).map_err(|e| DecodeError::BadPayload {
            kind: kind.to_string(),
            reason: e.to_string(),
        })?;
        Event::decode(kind, ver, &value)
    }
}

/// The `prev_hash` of the first row of a journal.
pub const GENESIS_PREV_HASH: [u8; 32] = [0u8; 32];

/// The digest the journal stores per row and the chain covers: SHA-256 of the payload's canonical JSON.
pub fn payload_sha256(payload: &Value) -> [u8; 32] {
    sha256(&canonical_json(payload))
}

/// The payload left by an audited redaction: `{"at", "by", "reason", "redacted": true}`, with `at` in RFC 3339.
pub fn tombstone(reason: &str, at: TsUs, by: &str) -> Value {
    json!({"redacted": true, "reason": reason, "at": rfc3339(at), "by": by})
}

/// Whether a stored payload is a redaction tombstone.
pub fn is_tombstone(payload: &Value) -> bool {
    payload.get("redacted") == Some(&Value::Bool(true))
        && payload
            .as_object()
            .is_some_and(|o| o.len() == 4 && ["reason", "at", "by"].iter().all(|k| o.contains_key(*k)))
}

impl Envelope {
    /// The header object the chain hash is computed over (see the module documentation).
    pub fn header(&self) -> Value {
        let mut h = Map::new();
        h.insert("actor".into(), Value::from(self.actor.clone()));
        h.insert("cause".into(), self.cause.clone().map_or(Value::Null, Value::from));
        h.insert("corr".into(), self.corr.clone().map_or(Value::Null, Value::from));
        h.insert("epoch".into(), Value::from(self.epoch));
        h.insert("id".into(), Value::from(self.id.clone()));
        h.insert("kind".into(), Value::from(self.kind.clone()));
        h.insert("payload_sha256".into(), Value::from(to_hex(&self.payload_sha256)));
        h.insert("prev_hash".into(), Value::from(to_hex(&self.prev_hash)));
        h.insert("seq".into(), Value::from(self.seq));
        h.insert("stream".into(), Value::from(self.stream.clone()));
        h.insert("stream_rev".into(), Value::from(self.stream_rev));
        h.insert("ts_us".into(), Value::from(self.ts.0));
        h.insert("v1_cursor".into(), self.v1_cursor.map_or(Value::Null, Value::from));
        h.insert("ver".into(), Value::from(self.ver));
        Value::Object(h)
    }

    /// The chain hash this envelope should carry: SHA-256 of the header's canonical JSON.
    pub fn compute_hash(&self) -> [u8; 32] {
        sha256(&canonical_json(&self.header()))
    }

    /// Fills `payload_sha256` from the payload and `hash` from the header. Used when a row is first written.
    pub fn seal(&mut self) {
        self.payload_sha256 = payload_sha256(&self.payload);
        self.hash = self.compute_hash();
    }

    /// Whether the stored hash matches the header (true also for a redacted row).
    pub fn hash_ok(&self) -> bool {
        self.hash == self.compute_hash()
    }

    /// Whether the payload is the original one: its digest matches, or it is a redaction tombstone.
    pub fn payload_ok(&self) -> bool {
        is_tombstone(&self.payload) || payload_sha256(&self.payload) == self.payload_sha256
    }

    /// The event this row holds. A redacted row reads as an opaque event of its kind, with the tombstone payload.
    pub fn event(&self) -> Result<Event, DecodeError> {
        if is_tombstone(&self.payload) {
            return Ok(Event::Opaque(OpaqueEvent::new(
                &self.kind,
                self.ver,
                self.payload.clone(),
            )));
        }
        Event::decode(&self.kind, self.ver, &self.payload)
    }
}

empty_event_family!(
    StepEvent,
    RunEvent,
    CardEvent,
    NodeEvent,
    WaitEvent,
    EffectEvent,
    ApprovalEvent,
    LandingEvent,
    AccountEvent,
    ResourceEvent,
    SessionEvent,
    KitEvent,
    EvalEvent,
    MemoryEvent,
    HubEvent,
    ReleaseEvent,
    SpanEvent,
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn no_two_families_claim_one_kind() {
        let mut owner: BTreeMap<&str, &str> = BTreeMap::new();
        for (family, kinds) in FAMILY_KINDS {
            for (kind, ver) in *kinds {
                assert!(*ver >= 1, "{kind} has version 0");
                assert!(
                    !kind.ends_with(crate::events::fields::SUFFIX),
                    "{kind} collides with field changes"
                );
                if let Some(other) = owner.insert(kind, family) {
                    panic!("{kind} is claimed by {other} and {family}");
                }
            }
        }
    }

    #[test]
    fn zero_version_is_refused() {
        assert_eq!(
            Event::decode("run.created", 0, &json!({"data": {}})),
            Err(DecodeError::ZeroVersion("run.created".into()))
        );
    }

    #[test]
    fn tombstone_shape() {
        let t = tombstone("secret", TsUs(0), "owner");
        assert!(is_tombstone(&t));
        assert_eq!(t["at"], "1970-01-01T00:00:00.000000Z");
        assert!(!is_tombstone(&json!({"redacted": true})));
        assert!(!is_tombstone(
            &json!({"redacted": true, "reason": "x", "at": "y", "by": "z", "more": 1})
        ));
    }
}
