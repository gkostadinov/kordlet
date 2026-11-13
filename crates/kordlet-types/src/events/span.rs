//! Events of the `span` family: the time ledger (`ARCHITECTURE.md` 4.13).
//!
//! Kinds: `span.opened`, `span.closed`. Every payload is version 1. Neither is v1-visible: v1 has no spans, so the
//! family is invisible to the v1 facade and `TimeLedger` hands back exactly.
//!
//! The stream of both is `span:<card id>`: a card has exactly one open primary span at a time, and the engine closes
//! it and opens the next in the same transaction (`kordlet_domain::ledger::spans_for`). No decider writes a span.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::TsUs;
use crate::event::{DecodeError, EventFamily};

/// The version of every `span` payload.
pub const SPAN_VER: u32 = 1;

/// A card's primary span opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanOpened {
    pub card_id: String,
    /// The step the span is about, when one is (the running or queued step).
    #[serde(default)]
    pub step_id: Option<String>,
    /// The wire name of the span kind, for example `executing.agent`.
    pub kind: String,
    /// Why: a stage and machine, a recovery action, a stop class; short and without free text.
    pub cause: String,
    pub start: TsUs,
}

/// A card's primary span closed; `start` repeats the opening's, so one event says the whole interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanClosed {
    pub card_id: String,
    #[serde(default)]
    pub step_id: Option<String>,
    pub kind: String,
    pub cause: String,
    pub start: TsUs,
    pub end: TsUs,
}

/// Events of the `span` family.
#[derive(Debug, Clone, PartialEq)]
pub enum SpanEvent {
    Opened(SpanOpened),
    Closed(SpanClosed),
}

const KINDS: &[(&str, u32)] = &[("span.opened", SPAN_VER), ("span.closed", SPAN_VER)];

impl EventFamily for SpanEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            SpanEvent::Opened(_) => KINDS[0].0,
            SpanEvent::Closed(_) => KINDS[1].0,
        }
    }

    fn ver(&self) -> u32 {
        SPAN_VER
    }

    fn payload(&self) -> Value {
        let v = match self {
            SpanEvent::Opened(p) => serde_json::to_value(p),
            SpanEvent::Closed(p) => serde_json::to_value(p),
        };
        v.unwrap_or(Value::Null)
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        fn parse<T: serde::de::DeserializeOwned>(kind: &str, payload: &Value) -> Result<T, DecodeError> {
            T::deserialize(payload).map_err(|e| DecodeError::BadPayload {
                kind: kind.to_string(),
                reason: e.to_string(),
            })
        }
        Ok(match kind {
            "span.opened" => SpanEvent::Opened(parse(kind, payload)?),
            "span.closed" => SpanEvent::Closed(parse(kind, payload)?),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_events_round_trip_and_are_not_v1_visible() {
        let events = [
            SpanEvent::Opened(SpanOpened {
                card_id: "card-1".into(),
                step_id: Some("step-1".into()),
                kind: "queued".into(),
                cause: "no_slot".into(),
                start: TsUs(10),
            }),
            SpanEvent::Closed(SpanClosed {
                card_id: "card-1".into(),
                step_id: None,
                kind: "queued".into(),
                cause: "no_slot".into(),
                start: TsUs(10),
                end: TsUs(25),
            }),
        ];
        for event in events {
            let back = SpanEvent::decode(event.kind(), event.ver(), &event.payload()).expect("decodes");
            assert_eq!(back, event);
            assert!(!event.v1_visible());
        }
        assert!(matches!(
            SpanEvent::decode("span.moved", 1, &Value::Null),
            Err(DecodeError::UnknownKind(_))
        ));
    }
}
