//! The time ledger: spans derived from state changes. Not built yet.

use kordlet_types::events::span::SpanEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, NewEvent, TsUs};

use crate::config::Config;
use crate::engine::Submission;
use crate::view::View;

/// Spans that opened or closed between two views. Deciders never write spans; `decide` calls this once.
pub fn spans_for(before: &dyn View, after: &dyn View, events: &[NewEvent], now: TsUs) -> Vec<NewEvent> {
    let _ = (before, after, events, now);
    Vec::new()
}

/// Registration point: folds one event of the `SpanEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SpanEvent) {
    let _ = doc;
    match *event {}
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
