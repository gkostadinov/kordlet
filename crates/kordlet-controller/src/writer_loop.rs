//! The writer loop: what one command does inside the writer's transaction, and what happens after its commit.
//!
//! Inside the transaction (a job on the journal's writer thread, in its own savepoint and under `catch_unwind`):
//! answer a replayed idempotency key from its receipt; run the pure `decide` on a [`TxView`]; append the events;
//! fold them into the entity documents with `kordlet_domain::apply` and save them (index rows follow); record the
//! idempotency receipts; apply the timer, lease and volatile operations. A rejection writes nothing. A panic rolls
//! the job back, the journal records `system.invariant_violation` and the caller gets an internal error.
//!
//! After the commit, in commit order (`ingress.rs` hands tickets over in the order the writer runs them): publish
//! the envelopes on the bus, fold them into `LiveState`, apply the lease and volatile operations there, hand every
//! `Outbound` item to the service that performs it, run the reactor, and only then answer the caller. Events the
//! writer appended outside a command (the invariant violation of a panicking job) are read back from the journal
//! and published in their place, so subscribers and `LiveState` never see a gap.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use kordlet_domain::engine::{Decision, LeaseOp, Outbound, TimerOp, VolatileOp};
use kordlet_domain::{Ctx, Prompts, Rejection, Reply, Submission};
use kordlet_journal::{Committed, Timer, Tx, TxError};
use kordlet_types::{Clock, EntityDoc, EntityKind, Entropy, Envelope, Event, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::startup::{Config, Core};
use crate::tx_view::{Catalog, Touched, TxView};

/// Why a submission did not produce a reply.
#[derive(Debug, Clone, PartialEq)]
pub enum SubmitError {
    /// The decider refused the command (v1's 400, 403, 409, 404, 429). Nothing was written.
    Rejected(Rejection),
    /// The decider panicked or the transaction failed; everything the command did was rolled back.
    Internal,
    /// Free space on the data directory is below the floor, and the command starts new work.
    LowDisk { free: u64, floor: u64 },
    /// The disk ran full: the controller serves reads only until space returns.
    ReadOnly { free: Option<u64>, floor: u64 },
    /// The controller is stopping or stopped.
    Unavailable,
    /// The clock's tick failed: the controller refuses commands and the binary must exit so the service manager
    /// restarts it (`Handle::clock_failed_signal`).
    ClockFailed,
    /// More commands are waiting for the writer than `Limits::ingress_queue` allows; try again shortly.
    Overloaded { queued: usize },
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SubmitError::Rejected(r) => write!(f, "rejected ({}): {r:?}", r.status()),
            SubmitError::Internal => write!(f, "internal error; the command was rolled back"),
            SubmitError::LowDisk { free, floor } => write!(
                f,
                "free space is {free} bytes, below the floor of {floor} bytes; commands that start new work are refused"
            ),
            SubmitError::ReadOnly { free, floor } => match free {
                Some(free) => write!(
                    f,
                    "the disk is full ({free} bytes free, floor {floor} bytes); the controller serves reads only"
                ),
                None => write!(
                    f,
                    "the disk is full (floor {floor} bytes); the controller serves reads only"
                ),
            },
            SubmitError::Unavailable => write!(f, "the controller is not running"),
            SubmitError::ClockFailed => write!(
                f,
                "the controller's clock stopped after a failed tick; it refuses commands until it restarts"
            ),
            SubmitError::Overloaded { queued } => {
                write!(
                    f,
                    "{queued} commands are already waiting for the writer; try again shortly"
                )
            }
        }
    }
}

impl std::error::Error for SubmitError {}

impl SubmitError {
    /// The closest `Rejection`, for callers of `Handle::submit`. `Rejection` has no variant for an internal or
    /// temporary failure, so every failure of the shell answers `RateLimited` (v1's 429, try again later). An HTTP
    /// facade that must answer v1's 500 for a decider panic, or name a full disk, calls `Handle::submit_detailed`
    /// and maps [`SubmitError`] itself: `Internal` is v1's 500.
    pub fn into_rejection(self) -> Rejection {
        match self {
            SubmitError::Rejected(r) => r,
            SubmitError::Internal
            | SubmitError::LowDisk { .. }
            | SubmitError::ReadOnly { .. }
            | SubmitError::Unavailable
            | SubmitError::ClockFailed
            | SubmitError::Overloaded { .. } => Rejection::RateLimited,
        }
    }

    fn from_tx(e: &TxError, floor: u64) -> SubmitError {
        match e {
            TxError::LowDisk { free, floor } => SubmitError::LowDisk {
                free: *free,
                floor: *floor,
            },
            TxError::DiskFull => SubmitError::ReadOnly { free: None, floor },
            TxError::WriterGone => SubmitError::Unavailable,
            TxError::NotFound(_) => SubmitError::Rejected(Rejection::NotFound),
            TxError::Conflict(m) => SubmitError::Rejected(Rejection::Conflict(m.clone())),
            TxError::Invalid(m) => SubmitError::Rejected(Rejection::BadRequest(m.clone())),
            _ => SubmitError::Internal,
        }
    }
}

/// The decide function the writer calls; `kordlet_domain::decide` unless a test or the simulator plants another.
pub type Decider = fn(&mut Ctx<'_>, Submission) -> Result<Decision, Rejection>;

/// Everything a job on the writer thread needs. Shared by the ingress and the jobs; holds no journal handle.
pub struct Engine {
    pub(crate) cfg: Arc<Config>,
    pub(crate) prompts: Arc<dyn Prompts + Send + Sync>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) entropy: Mutex<Box<dyn Entropy>>,
    pub(crate) catalog: Arc<Catalog>,
    pub(crate) decider: Decider,
    pub(crate) timer_route: crate::timers::TimerRoute,
}

/// What a committed job leaves for the post-commit stage.
#[derive(Debug, Default)]
pub struct JobOutput {
    pub reply: Option<Result<Reply, Rejection>>,
    pub leases: Vec<LeaseOp>,
    pub volatile: Vec<VolatileOp>,
    pub outbox: Vec<Outbound>,
    /// A shell job's own answer (the sequence of a redaction, a timer firing).
    pub value: Value,
    /// The sequence of the first event the job appended, if any.
    pub first_seq: Option<i64>,
    /// The ids of the timers the decision set or cancelled.
    pub timers_touched: Vec<String>,
    /// Envelopes whose committed form changed (a redacted payload): the bus replaces its copy before publishing.
    pub replaced: Vec<Envelope>,
}

impl JobOutput {
    fn rejected(r: Rejection) -> JobOutput {
        JobOutput {
            reply: Some(Err(r)),
            ..JobOutput::default()
        }
    }
}

/// The scope prefix of the receipts the writer keeps for `Submission::idem`. Separate from the scopes deciders use
/// for their own receipts (v1's `submissions` and `board_submissions` digests), so the two never collide.
pub const SUBMISSION_SCOPE_PREFIX: &str = "submission:";

/// The digest of a submission for its idempotency receipt: the command and the actor. Only the hash is stored.
pub fn submission_digest(sub: &Submission) -> Vec<u8> {
    let text = format!("{:?}\u{0}{}", sub.command, sub.actor.id);
    kordlet_types::sha256(text.as_bytes()).to_vec()
}

/// True when a JSON value carries a lease token anywhere: such a reply is never stored.
fn carries_token(v: &Value) -> bool {
    match v {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| (k == "lease_token" && !v.is_null()) || carries_token(v)),
        Value::Array(items) => items.iter().any(carries_token),
        _ => false,
    }
}

fn encode_rejection(r: &Rejection) -> Value {
    match r {
        Rejection::BadRequest(m) => json!({"status": 400, "message": m}),
        Rejection::Forbidden(m) => json!({"status": 403, "message": m}),
        Rejection::Conflict(m) => json!({"status": 409, "message": m}),
        Rejection::NotFound => json!({"status": 404}),
        Rejection::RateLimited => json!({"status": 429}),
    }
}

fn decode_rejection(v: &Value) -> Option<Rejection> {
    let message = || v.get("message").and_then(Value::as_str).unwrap_or_default().to_string();
    Some(match v.get("status")?.as_u64()? {
        400 => Rejection::BadRequest(message()),
        403 => Rejection::Forbidden(message()),
        409 => Rejection::Conflict(message()),
        404 => Rejection::NotFound,
        429 => Rejection::RateLimited,
        _ => return None,
    })
}

/// The stored form of a reply. A reply with a lease token in it (a claim) or a family reply is recorded as not
/// replayable: a retry with the same key is then answered with a conflict instead of running twice.
pub fn encode_reply(reply: &Reply) -> String {
    let v = match reply {
        Reply::Empty => json!({"t": "empty"}),
        Reply::V1(body) if !carries_token(body) => json!({"t": "v1", "body": body}),
        Reply::ClaimPending { ticket } => json!({"t": "claim_pending", "ticket": ticket}),
        Reply::RejectedAfterCommit(r) => json!({"t": "rejected_after_commit", "rejection": encode_rejection(r)}),
        _ => json!({"t": "unreplayable"}),
    };
    kordlet_types::canonical::canonical_string(&v)
}

/// The reply a receipt stored, or the conflict a retry gets when it cannot be replayed.
pub fn decode_reply(text: &str) -> Result<Reply, Rejection> {
    let unreplayable =
        || Rejection::Conflict("this idempotency key was used before and its reply cannot be replayed".to_string());
    let v: Value = serde_json::from_str(text).map_err(|_| unreplayable())?;
    match v.get("t").and_then(Value::as_str) {
        Some("empty") => Ok(Reply::Empty),
        Some("v1") => Ok(Reply::V1(v.get("body").cloned().unwrap_or(Value::Null))),
        Some("claim_pending") => Ok(Reply::ClaimPending {
            ticket: v.get("ticket").and_then(Value::as_str).unwrap_or_default().to_string(),
        }),
        Some("rejected_after_commit") => v
            .get("rejection")
            .and_then(decode_rejection)
            .map(Reply::RejectedAfterCommit)
            .ok_or_else(unreplayable),
        _ => Err(unreplayable()),
    }
}

/// The entity an envelope folds into, with its decoded event; `None` for a redacted payload, a payload that does
/// not decode, or an event that changes no document.
pub fn subject_of(e: &Envelope) -> Option<(EntityKind, String, Event)> {
    if kordlet_types::event::is_tombstone(&e.payload) {
        return None;
    }
    let event = e.event().ok()?;
    let (kind, id) = kordlet_domain::engine::subject(&e.stream, &event)?;
    Some((kind, id, event))
}

/// Folds envelopes into the stored documents and saves each touched document once, in the order first touched.
/// The same fold `LiveState` and a rebuild use.
pub fn fold_envelopes(tx: &mut Tx<'_>, envelopes: &[Envelope]) -> Result<Vec<Touched>, TxError> {
    let mut touched: Vec<(EntityDoc, bool)> = Vec::new();
    for e in envelopes {
        let Some((kind, id, event)) = subject_of(e) else {
            continue;
        };
        let at = touched.iter().position(|(d, _)| d.kind == kind && d.id == id);
        let i = match at {
            Some(i) => i,
            None => {
                let (doc, created) = match tx.entity(kind.clone(), &id)? {
                    Some(doc) => (doc, false),
                    None => (
                        EntityDoc {
                            kind: kind.clone(),
                            id: id.clone(),
                            rev: 0,
                            status: None,
                            doc: Value::Object(Map::new()),
                        },
                        true,
                    ),
                };
                touched.push((doc, created));
                touched.len() - 1
            }
        };
        let doc = &mut touched[i].0;
        kordlet_domain::apply(doc, &event);
        doc.rev += 1;
    }
    let mut out = Vec::with_capacity(touched.len());
    for (doc, created) in touched {
        tx.put_entity(&doc)?;
        out.push(Touched {
            kind: doc.kind,
            id: doc.id,
            status: doc.status,
            created,
        });
    }
    Ok(out)
}

/// The fold of one envelope, for `Journal::rebuild` (`kordlet admin rebuild`): the documents it produces equal the
/// ones the writer loop saved.
pub fn rebuild_fold(tx: &mut Tx<'_>, e: &Envelope) -> Result<(), TxError> {
    fold_envelopes(tx, std::slice::from_ref(e)).map(|_| ())
}

/// Decides one submission and writes its effects inside the job's transaction.
pub(crate) fn run_submission(
    engine: &Engine,
    tx: &mut Tx<'_>,
    sub: Submission,
    job: u64,
) -> Result<JobOutput, TxError> {
    let now = engine.clock.now();
    let receipt_key = sub.idem.as_ref().map(|k| {
        (
            format!("{SUBMISSION_SCOPE_PREFIX}{}", k.scope),
            k.key.clone(),
            submission_digest(&sub),
        )
    });
    if let Some((scope, key, digest)) = &receipt_key
        && let Some(receipt) = tx.idem(scope, key)?
    {
        if receipt.digest != *digest {
            return Ok(JobOutput::rejected(Rejection::Conflict(
                "this idempotency key was used before with a different request".to_string(),
            )));
        }
        return Ok(JobOutput {
            reply: Some(decode_reply(&receipt.response)),
            ..JobOutput::default()
        });
    }
    let actor = sub.actor.id.clone();
    let decided = {
        let view = TxView::new(tx, &engine.catalog);
        let mut entropy = engine.entropy.lock().unwrap_or_else(|p| p.into_inner());
        let mut ctx = Ctx {
            view: &view,
            now,
            config: &engine.cfg.domain,
            flags: &engine.cfg.flags,
            prompts: &*engine.prompts,
            entropy: &mut **entropy,
        };
        (engine.decider)(&mut ctx, sub)
    };
    let mut decision = match decided {
        Ok(d) => d,
        Err(r) => return Ok(JobOutput::rejected(r)),
    };
    // `decide` already gives events without an actor the submitter's; a planted decider may not.
    for e in decision.events.iter_mut().filter(|e| e.actor.is_empty()) {
        e.actor = actor.clone();
    }
    let expires = engine.cfg.limits.idem_ttl_us.map(|ttl| TsUs(now.0.saturating_add(ttl)));
    let receipt = receipt_key.map(|(scope, key, digest)| (scope, key, digest, encode_reply(&decision.reply), expires));
    write_decision(engine, tx, decision, receipt, now, job)
}

type Receipt = (String, String, Vec<u8>, String, Option<TsUs>);

/// Writes a decision's events, documents, receipts, timers, leases and volatile values.
pub(crate) fn write_decision(
    engine: &Engine,
    tx: &mut Tx<'_>,
    decision: Decision,
    receipt: Option<Receipt>,
    now: TsUs,
    job: u64,
) -> Result<JobOutput, TxError> {
    let Decision {
        events,
        reply,
        timers,
        outbox,
        leases,
        volatile,
        idem,
    } = decision;
    let envelopes = if events.is_empty() {
        Vec::new()
    } else {
        tx.append(events, now)?
    };
    let touched = fold_envelopes(tx, &envelopes)?;
    if let Some(rec) = idem {
        tx.put_idem(
            &rec.scope,
            &rec.key,
            &rec.receipt.digest,
            &rec.receipt.response,
            rec.receipt.expires,
        )?;
    }
    if let Some((scope, key, digest, response, expires)) = receipt {
        tx.put_idem(&scope, &key, &digest, &response, expires)?;
    }
    let mut timers_touched = Vec::with_capacity(timers.len());
    for op in timers {
        match &op {
            TimerOp::Set { id, .. } | TimerOp::Cancel { id } => timers_touched.push(id.clone()),
        }
        match op {
            TimerOp::Set {
                id,
                due,
                stream,
                kind,
                payload,
            } => tx.timer_set(Timer {
                id,
                due,
                stream,
                kind,
                payload,
            })?,
            TimerOp::Cancel { id } => tx.timer_cancel(&id)?,
        }
    }
    for op in &leases {
        match op {
            LeaseOp::Put(l) => tx.lease_put(l)?,
            LeaseOp::Renew {
                step,
                attempt,
                lease_until_us,
                last_beat_us,
            } => match tx.lease(step)? {
                Some(mut l) if l.attempt == *attempt => {
                    l.lease_until_us = *lease_until_us;
                    l.last_beat_us = *last_beat_us;
                    tx.lease_put(&l)?;
                }
                _ => tracing::debug!(step = %step, attempt, "a renewal named no current lease; ignored"),
            },
            LeaseOp::Drop { step, attempt } => tx.lease_drop(step, *attempt)?,
            LeaseOp::Seen { worker, at, telemetry } => tx.seen_put(worker, *at, telemetry)?,
        }
    }
    for op in &volatile {
        tx.volatile_put(op.kind.clone(), &op.id, &op.key, op.value.as_ref())?;
    }
    engine.catalog.stage(job, &touched);
    Ok(JobOutput {
        reply: Some(Ok(reply)),
        leases,
        volatile,
        outbox,
        value: Value::Null,
        first_seq: envelopes.first().map(|e| e.seq),
        timers_touched,
        replaced: Vec::new(),
    })
}

/// Appends shell events that go through no decider (`system.degraded`, a reactor's invariant violation).
pub(crate) fn append_shell_events(tx: &mut Tx<'_>, events: Vec<NewEvent>, now: TsUs) -> Result<JobOutput, TxError> {
    if !events.is_empty() {
        tx.append(events, now)?;
    }
    Ok(JobOutput::default())
}

/// Where a finished job's answer goes.
pub(crate) type ReplyTx = tokio::sync::oneshot::Sender<Result<JobOutput, SubmitError>>;

/// A ticket the post-commit stage waits for, in the order the writer runs jobs.
pub(crate) struct Pending {
    pub job: u64,
    pub ticket: kordlet_journal::Ticket<JobOutput>,
    pub reply: Option<ReplyTx>,
    /// Counted against `Limits::ingress_queue` until its post-commit work is done.
    pub counted: bool,
}

/// The post-commit stage: waits for each ticket in order and does everything that follows a commit.
///
/// Each item runs under `catch_unwind`: a panic in the post-commit work of one commit is recorded (degraded mode
/// `post_commit`, `system.invariant_violation`), `LiveState` is rebuilt, the caller gets an internal error, and the
/// stage goes on with the next commit, so the ingress never stops answering.
pub(crate) async fn post_commit_loop(core: Arc<Core>, mut rx: tokio::sync::mpsc::UnboundedReceiver<Pending>) {
    use futures_util::FutureExt;
    while let Some(p) = rx.recv().await {
        let Pending {
            job,
            ticket,
            reply,
            counted,
        } = p;
        let item = AssertUnwindSafe(post_commit_item(&core, job, ticket))
            .catch_unwind()
            .await;
        if counted {
            core.ingress.settled();
        }
        let answer = match item {
            Ok(answer) => answer,
            Err(_) => {
                tracing::error!(
                    job,
                    "the post-commit work of a commit panicked; the live state is rebuilt"
                );
                core.engine.catalog.discard(job);
                core.live.set_degraded(POST_COMMIT_FAILED, Some(Map::new()));
                crate::reactor::record_violation(&core, "post_commit_panicked", None);
                core.live_doubt();
                Err(SubmitError::Internal)
            }
        };
        if let Some(reply) = reply {
            let _ = reply.send(answer);
        }
    }
}

/// The degraded mode a panic in the post-commit stage leaves.
pub const POST_COMMIT_FAILED: &str = "post_commit";

async fn post_commit_item(
    core: &Arc<Core>,
    job: u64,
    ticket: kordlet_journal::Ticket<JobOutput>,
) -> Result<JobOutput, SubmitError> {
    match ticket.await {
        Ok(Committed { value, events }) => {
            core.engine.catalog.promote(job);
            after_commit(core, &events, &value).await;
            Ok(value)
        }
        Err(e) => {
            core.engine.catalog.discard(job);
            after_failure(core, &e).await;
            Err(SubmitError::from_tx(&e, core.cfg.limits.disk_floor_bytes))
        }
    }
}

/// Publishes envelopes the bus has not seen, reading any gap before them from the journal, and folds them into
/// `LiveState`. Returns the envelopes newly published.
pub(crate) async fn publish(core: &Core, envelopes: &[Envelope]) -> Vec<Envelope> {
    let mut out = Vec::new();
    let last = core.bus.last_seq();
    let first = envelopes.iter().map(|e| e.seq).filter(|s| *s > last).min();
    let gap_to = match first {
        Some(first) if first > last + 1 => Some(first - 1),
        _ => None,
    };
    if let Some(gap_to) = gap_to {
        out.extend(read_from(core, last, Some(gap_to)).await);
    }
    out.extend(envelopes.iter().filter(|e| e.seq > last).cloned());
    out.sort_by_key(|e| e.seq);
    out.dedup_by_key(|e| e.seq);
    publish_all(core, &out)
}

/// Reads committed envelopes after `after` (up to `upto`, or the head) from the journal.
async fn read_from(core: &Core, after: i64, upto: Option<i64>) -> Vec<Envelope> {
    let readers = core.journal.readers();
    let read = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut cursor = after;
        loop {
            let batch = readers.events_after(cursor, 1024)?;
            let Some(last) = batch.last().map(|e| e.seq) else {
                break;
            };
            for e in batch {
                if upto.is_none_or(|u| e.seq <= u) {
                    out.push(e);
                }
            }
            if upto.is_some_and(|u| last >= u) {
                break;
            }
            cursor = last;
        }
        Ok::<_, kordlet_journal::JournalError>(out)
    })
    .await;
    match read {
        Ok(Ok(events)) => events,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "could not read committed events back from the journal");
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

fn publish_all(core: &Core, envelopes: &[Envelope]) -> Vec<Envelope> {
    let fresh: Vec<Envelope> = envelopes
        .iter()
        .filter(|e| core.bus.publish(Arc::new((*e).clone())))
        .cloned()
        .collect();
    let folded = catch_unwind(AssertUnwindSafe(|| core.live.apply_envelopes(&fresh)));
    if folded.is_err() {
        tracing::error!("folding committed events into the live state panicked; it is rebuilt");
        core.live_doubt();
    }
    fresh
}

async fn after_commit(core: &Arc<Core>, events: &[Envelope], out: &JobOutput) {
    for e in &out.replaced {
        core.bus.replace(Arc::new(e.clone()));
    }
    let fresh = publish(core, events).await;
    core.live.apply_ops(&out.leases, &out.volatile);
    for o in &out.outbox {
        core.outbox.dispatch(o.clone());
    }
    crate::reactor::react(core, &fresh);
}

async fn after_failure(core: &Arc<Core>, e: &TxError) {
    match e {
        TxError::LowDisk { .. } | TxError::WriterGone => {}
        TxError::DiskFull => {
            crate::disk_guard::on_disk_full(core);
            catch_up(core).await;
        }
        _ => catch_up(core).await,
    }
}

/// Publishes whatever the journal committed beyond the bus (the invariant violation a panicking job left).
pub(crate) async fn catch_up(core: &Arc<Core>) {
    let fresh = read_from(core, core.bus.last_seq(), None).await;
    let fresh = publish_all(core, &fresh);
    crate::reactor::react(core, &fresh);
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_domain::command::system::Cmd as SystemCmd;
    use kordlet_domain::{Actor, Command};

    use super::*;

    #[test]
    fn replies_round_trip_through_their_receipt_except_tokens() {
        for reply in [
            Reply::Empty,
            Reply::V1(json!({"ok": true, "lease_token": null})),
            Reply::ClaimPending { ticket: "t-1".into() },
            Reply::RejectedAfterCommit(Rejection::BadRequest("no".into())),
            Reply::RejectedAfterCommit(Rejection::NotFound),
        ] {
            assert_eq!(decode_reply(&encode_reply(&reply)), Ok(reply));
        }
        let claim = Reply::Claim {
            job: Some(json!({"lease_token": "secret-token"})),
        };
        let stored = encode_reply(&claim);
        assert!(!stored.contains("secret-token"), "a lease token is never stored");
        assert!(matches!(decode_reply(&stored), Err(Rejection::Conflict(_))));
        let body = Reply::V1(json!({"job": {"lease_token": "secret-token"}}));
        assert!(!encode_reply(&body).contains("secret-token"));
    }

    #[test]
    fn the_digest_covers_the_command_and_the_actor() {
        let sub = |key: &str, actor: &str| {
            Submission::new(
                Command::System(SystemCmd::PollerSetting {
                    key: key.into(),
                    data: json!(1),
                }),
                Actor::new(actor),
            )
        };
        assert_eq!(
            submission_digest(&sub("a", "owner")),
            submission_digest(&sub("a", "owner"))
        );
        assert_ne!(
            submission_digest(&sub("a", "owner")),
            submission_digest(&sub("b", "owner"))
        );
        assert_ne!(
            submission_digest(&sub("a", "owner")),
            submission_digest(&sub("a", "system"))
        );
    }

    #[test]
    fn internal_failures_answer_rate_limited_with_the_cause_kept() {
        let low = SubmitError::LowDisk { free: 10, floor: 20 };
        assert!(low.to_string().contains("10 bytes") && low.to_string().contains("20 bytes"));
        assert_eq!(low.into_rejection(), Rejection::RateLimited);
        assert_eq!(
            SubmitError::Rejected(Rejection::NotFound).into_rejection(),
            Rejection::NotFound
        );
        assert_eq!(
            SubmitError::from_tx(&TxError::DiskFull, 5),
            SubmitError::ReadOnly { free: None, floor: 5 }
        );
        assert_eq!(SubmitError::from_tx(&TxError::Internal, 5), SubmitError::Internal);
    }
}
