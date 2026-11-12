//! Durable timers: firing the ones that are due.
//!
//! A decision sets and cancels timers in its own transaction (`TimerOp`). When a timer is due, the clock driver
//! fires it: one writer job per timer re-reads it inside the transaction (a timer cancelled or already fired in the
//! meantime is left alone), turns it into a submission through the [`TimerRoute`], decides and writes that
//! submission exactly as an ingress command, and marks the timer fired by the first event it produced, all in one
//! transaction. A timer fires at most once, and a crash before the commit leaves it due.
//!
//! The route maps a timer's `kind` to a command. No family in parity mode sets a timer, so the default route knows
//! no kind; a timer of a kind the route does not know is left due (a newer release may know it) and is skipped.

use kordlet_domain::Submission;
use kordlet_journal::{Timer, Tx, TxError};
use serde_json::{Value, json};

use crate::writer_loop::{Engine, JobOutput};

/// Turns a due timer into the submission that fires it; `None` when this release does not know its kind.
pub type TimerRoute = fn(&Timer) -> Option<Submission>;

/// The route of this release: no timer kind has a command yet (the families that set timers fill it, see
/// `ARCHITECTURE.md` 4.9).
pub fn route(timer: &Timer) -> Option<Submission> {
    let _ = timer;
    None
}

/// Fires one timer inside a writer job; answers `{"fired": bool}`.
pub(crate) fn fire(engine: &Engine, tx: &mut Tx<'_>, id: &str, job: u64) -> Result<JobOutput, TxError> {
    let now = engine.clock.now();
    let Some(timer) = tx.timers_due(now)?.into_iter().find(|t| t.id == id) else {
        return Ok(JobOutput {
            value: json!({"fired": false}),
            ..JobOutput::default()
        });
    };
    let Some(sub) = (engine.timer_route)(&timer) else {
        return Ok(JobOutput {
            value: json!({"fired": false, "unknown_kind": timer.kind}),
            ..JobOutput::default()
        });
    };
    let mut out = crate::writer_loop::run_submission(engine, tx, sub, job)?;
    let first = out.first_seq.unwrap_or(0);
    tx.timer_fired(&timer.id, first)?;
    out.value = json!({"fired": true, "id": timer.id, "seq": first});
    Ok(out)
}

/// Whether a firing answer says it fired.
pub fn fired(value: &Value) -> bool {
    value.get("fired").and_then(Value::as_bool) == Some(true)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
