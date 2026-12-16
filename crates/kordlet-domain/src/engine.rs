//! The decide, apply and react entry points of the domain engine.
//!
//! Every command family has a `handle`, every event family an `apply` and a `react`, and every entity file an
//! `indexes`; this file calls each of them once. A package fills the family file and never edits this one.
//!
//! `decide` runs the family's decider, gives events with no actor the submitter's, folds the events into a scratch
//! [`Overlay`] of the view, drops the lease row of every step the events took out of `running` (or onto another
//! attempt), and asks the time ledger for its spans exactly once. Deciders never write spans and never need to
//! remember to drop a lease: both follow from the state before and after.
//!
//! A dropped lease row does not end the token's authority over a finished step: the grant also writes the token's
//! hash into the step document (`Step::lease_token_sha256`), and a check that admits a cancelled or finished step
//! (v1's `_lease(allow_cancelled=True)`, the idempotent completion replay) compares against that hash.

use std::fmt;

use kordlet_types::{
    EntityDoc, EntityKind, Entropy, Envelope, Event, Flags, IdemReceipt, IndexSpec, LeaseState, NewEvent, TsUs,
};

use crate::command;
use crate::config::Config;
use crate::entities;
use crate::prompts::Prompts;
use crate::reply::Reply;
use crate::view::{Overlay, View};

/// Everything a decider may read or draw: the view, the time, the configuration and the entropy.
pub struct Ctx<'a> {
    pub view: &'a dyn View,
    pub now: TsUs,
    pub config: &'a Config,
    pub flags: &'a Flags,
    pub prompts: &'a dyn Prompts,
    pub entropy: &'a mut dyn Entropy,
}

/// Who submitted a command: `owner`, `system`, `node:<id>`, `brain:<id>`, `session:<id>`, ...
#[derive(Debug, Clone, PartialEq)]
pub struct Actor {
    pub id: String,
}

impl Actor {
    /// An actor by id.
    pub fn new(id: &str) -> Actor {
        Actor { id: id.to_string() }
    }

    /// The controller itself.
    pub fn system() -> Actor {
        Actor::new("system")
    }
}

/// The idempotency key of a submission.
#[derive(Debug, Clone, PartialEq)]
pub struct IdemKey {
    pub scope: String,
    pub key: String,
}

/// An idempotency receipt to store with the decision, in the same transaction as its events.
///
/// The decider that honours a key fills it (v1's `submit`, `controller.py:259-262`, and the board's `create_card`,
/// `board.py:500-507`), because v1's digests are route-specific and conditional and only the decider knows which
/// fields went into one: a writer-derived digest would not match the receipts imported from v1's `submissions` and
/// `board_submissions` rows. The writer stores it with `Tx::put_idem` and reads it back through `View::idem`.
#[derive(Debug, Clone, PartialEq)]
pub struct IdemRecord {
    pub scope: String,
    pub key: String,
    pub receipt: IdemReceipt,
}

/// Every command family.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Worker(command::worker::Cmd),
    Run(command::run::Cmd),
    Card(command::card::Cmd),
    Board(command::board::Cmd),
    Brainstorm(command::brainstorm::Cmd),
    Project(command::project::Cmd),
    Node(command::node::Cmd),
    Operator(command::operator::Cmd),
    System(command::system::Cmd),
    Link(command::link::Cmd),
    Landing(command::landing::Cmd),
    Approval(command::approval::Cmd),
    Effect(command::effect::Cmd),
    Resource(command::resource::Cmd),
    Account(command::account::Cmd),
    Kit(command::kit::Cmd),
    Hub(command::hub::Cmd),
    Session(command::session::Cmd),
    Wait(crate::wait::Cmd),
    Campaign(crate::campaign::Cmd),
}

/// A command with its actor and idempotency key.
#[derive(Debug, Clone, PartialEq)]
pub struct Submission {
    pub command: Command,
    pub actor: Actor,
    pub idem: Option<IdemKey>,
}

impl Submission {
    /// A submission without an idempotency key.
    pub fn new(command: Command, actor: Actor) -> Submission {
        Submission {
            command,
            actor,
            idem: None,
        }
    }
}

/// A durable timer to set or cancel with the decision; the writer stores it in the same transaction.
#[derive(Debug, Clone, PartialEq)]
pub enum TimerOp {
    /// Sets (or resets) a timer; when due, the clock driver submits its firing to `stream`.
    Set {
        id: String,
        due: TsUs,
        stream: String,
        kind: String,
        payload: serde_json::Value,
    },
    /// Cancels a timer.
    Cancel { id: String },
}

/// A request for the shell to do I/O after commit. The result comes back as a new `Submission`.
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    /// Ask the external router to choose a worker for a step (v1 `controller.py:770-815`); the answer comes back as
    /// `command::worker::Cmd::RouteAnswered` with the same ticket. `request` (and the answer) are the serialized
    /// typed contract of `swarmhub/routing.py:122-231` that P1-05 defines (`RouteRequest`, `RouteAnswer`); they stay
    /// JSON here so this file does not depend on the scheduler module.
    RouteChoice {
        ticket: String,
        step_id: String,
        request: serde_json::Value,
    },
    /// Tell one worker something on its next contact.
    Worker {
        worker_id: String,
        message: serde_json::Value,
    },
    /// Work for a named controller service (push, probe, forge, ...), for families added later.
    Service {
        service: String,
        payload: serde_json::Value,
    },
}

/// A lease operation: stored by the writer in `lease_state` and `worker_liveness`, never journaled.
#[derive(Debug, Clone, PartialEq)]
pub enum LeaseOp {
    /// A grant: a new lease row.
    Put(LeaseState),
    /// A heartbeat that only renews: moves the deadline and the last beat of the current row.
    Renew {
        step: String,
        attempt: i64,
        lease_until_us: u64,
        last_beat_us: u64,
    },
    /// Expiry, completion or any other end of the attempt.
    Drop { step: String, attempt: i64 },
    /// A worker's last contact (v1's `workers.last_seen`).
    Seen {
        worker: String,
        at: TsUs,
        telemetry: String,
    },
}

/// A volatile write: throttle stamps and poll counters. `None` removes the key.
#[derive(Debug, Clone, PartialEq)]
pub struct VolatileOp {
    pub kind: EntityKind,
    pub id: String,
    pub key: String,
    pub value: Option<serde_json::Value>,
}

/// The result of a decider: events to append and everything the shell does with them.
///
/// `Debug` is written by hand: event payloads, the reply and the outbox are shown with every `lease_token` value
/// redacted (`reply::redact_lease_tokens`), so a `{:?}` in a log, an assertion or a panic never carries a live token.
#[derive(Clone, PartialEq)]
pub struct Decision {
    pub events: Vec<NewEvent>,
    pub reply: Reply,
    pub timers: Vec<TimerOp>,
    pub outbox: Vec<Outbound>,
    pub leases: Vec<LeaseOp>,
    pub volatile: Vec<VolatileOp>,
    /// The idempotency receipt the decider issues, if any (see [`IdemRecord`]).
    pub idem: Option<IdemRecord>,
}

/// One event as `Decision`'s `Debug` shows it: stream, kind, actor and the redacted payload.
struct RedactedEvent<'e>(&'e NewEvent);

impl fmt::Debug for RedactedEvent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let e = self.0;
        f.debug_struct("NewEvent")
            .field("stream", &e.stream)
            .field("kind", &e.event.kind_name())
            .field("actor", &e.actor)
            .field("cause", &e.cause)
            .field("corr", &e.corr)
            .field("payload", &crate::reply::redact_lease_tokens(&e.event.payload()))
            .finish()
    }
}

struct RedactedOutbound<'o>(&'o Outbound);

impl fmt::Debug for RedactedOutbound<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::reply::redact_lease_tokens as redact;
        match self.0 {
            Outbound::RouteChoice {
                ticket,
                step_id,
                request,
            } => f
                .debug_struct("RouteChoice")
                .field("ticket", ticket)
                .field("step_id", step_id)
                .field("request", &redact(request))
                .finish(),
            Outbound::Worker { worker_id, message } => f
                .debug_struct("Worker")
                .field("worker_id", worker_id)
                .field("message", &redact(message))
                .finish(),
            Outbound::Service { service, payload } => f
                .debug_struct("Service")
                .field("service", service)
                .field("payload", &redact(payload))
                .finish(),
        }
    }
}

impl fmt::Debug for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decision")
            .field("events", &self.events.iter().map(RedactedEvent).collect::<Vec<_>>())
            .field("reply", &self.reply)
            .field("timers", &self.timers)
            .field("outbox", &self.outbox.iter().map(RedactedOutbound).collect::<Vec<_>>())
            .field("leases", &self.leases)
            .field("volatile", &self.volatile)
            .field("idem", &self.idem)
            .finish()
    }
}

impl Default for Decision {
    fn default() -> Self {
        Decision::empty()
    }
}

impl Decision {
    /// Nothing to do, and an empty reply.
    pub fn empty() -> Decision {
        Decision {
            events: Vec::new(),
            reply: Reply::Empty,
            timers: Vec::new(),
            outbox: Vec::new(),
            leases: Vec::new(),
            volatile: Vec::new(),
            idem: None,
        }
    }

    /// A decision that only answers.
    pub fn reply(reply: Reply) -> Decision {
        Decision {
            reply,
            ..Decision::empty()
        }
    }

    /// A decision that only appends events.
    pub fn events(events: Vec<NewEvent>) -> Decision {
        Decision {
            events,
            ..Decision::empty()
        }
    }

    /// Appends another decision's work after this one's. The first non-empty reply and the first receipt win.
    pub fn merge(&mut self, other: Decision) {
        if self.idem.is_none() {
            self.idem = other.idem;
        }
        self.events.extend(other.events);
        if matches!(self.reply, Reply::Empty) {
            self.reply = other.reply;
        }
        self.timers.extend(other.timers);
        self.outbox.extend(other.outbox);
        self.leases.extend(other.leases);
        self.volatile.extend(other.volatile);
    }

    /// Runs the next decider on the view as this decision leaves it, and merges its work after this one's.
    ///
    /// The next decider sees this decision's events folded into the documents. It does not see this decision's
    /// `leases`, `volatile` or `timers`: `View::lease`, `View::worker_seen`, `View::volatile` and `View::idem` still
    /// answer from the state before the command. A decider that needs its own earlier lease or throttle write reads
    /// it from the decision it is building.
    pub fn then(
        mut self,
        ctx: &mut Ctx<'_>,
        next: impl FnOnce(&mut Ctx<'_>) -> Result<Decision, Rejection>,
    ) -> Result<Decision, Rejection> {
        let more = on_top(ctx, &self.events, next)?;
        self.merge(more);
        Ok(self)
    }
}

/// Runs `f` on the view with `events` folded in, as v1's next statement reads the rows its previous one wrote.
pub fn on_top<R>(ctx: &mut Ctx<'_>, events: &[NewEvent], f: impl FnOnce(&mut Ctx<'_>) -> R) -> R {
    if events.is_empty() {
        return f(ctx);
    }
    let mut overlay = Overlay::new(ctx.view);
    overlay.apply_events(events);
    let mut layered = Ctx {
        view: &overlay,
        now: ctx.now,
        config: ctx.config,
        flags: ctx.flags,
        prompts: ctx.prompts,
        entropy: &mut *ctx.entropy,
    };
    f(&mut layered)
}

/// Why a command was refused: v1's 400, 403, 409, 404 and 429.
#[derive(Debug, Clone, PartialEq)]
pub enum Rejection {
    BadRequest(String),
    Forbidden(String),
    Conflict(String),
    NotFound,
    RateLimited,
}

impl Rejection {
    /// v1's HTTP status for this rejection.
    pub fn status(&self) -> u16 {
        match self {
            Rejection::BadRequest(_) => 400,
            Rejection::Forbidden(_) => 403,
            Rejection::Conflict(_) => 409,
            Rejection::NotFound => 404,
            Rejection::RateLimited => 429,
        }
    }
}

/// The span seam's shape: `ledger::spans_for(before, after, events, now)`.
type SpansFn<'f> = dyn FnMut(&dyn View, &dyn View, &[NewEvent], TsUs) -> Vec<NewEvent> + 'f;

/// Decides one submission: dispatches to the family's `handle`, then lets the ledger add its spans.
pub fn decide(ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
    let on = ctx.flags.on(kordlet_types::Flag::TimeLedger);
    decide_with(ctx, sub, &mut |before: &dyn View,
                                after: &dyn View,
                                events: &[NewEvent],
                                now: TsUs| {
        if on {
            crate::ledger::spans_for(before, after, events, now)
        } else {
            Vec::new()
        }
    })
}

fn dispatch(ctx: &mut Ctx<'_>, command: Command) -> Result<Decision, Rejection> {
    match command {
        Command::Worker(cmd) => command::worker::handle(ctx, cmd),
        Command::Run(cmd) => command::run::handle(ctx, cmd),
        Command::Card(cmd) => command::card::handle(ctx, cmd),
        Command::Board(cmd) => command::board::handle(ctx, cmd),
        Command::Brainstorm(cmd) => command::brainstorm::handle(ctx, cmd),
        Command::Project(cmd) => command::project::handle(ctx, cmd),
        Command::Node(cmd) => command::node::handle(ctx, cmd),
        Command::Operator(cmd) => command::operator::handle(ctx, cmd),
        Command::System(cmd) => command::system::handle(ctx, cmd),
        Command::Link(cmd) => command::link::handle(ctx, cmd),
        Command::Landing(cmd) => command::landing::handle(ctx, cmd),
        Command::Approval(cmd) => command::approval::handle(ctx, cmd),
        Command::Effect(cmd) => command::effect::handle(ctx, cmd),
        Command::Resource(cmd) => command::resource::handle(ctx, cmd),
        Command::Account(cmd) => command::account::handle(ctx, cmd),
        Command::Kit(cmd) => command::kit::handle(ctx, cmd),
        Command::Hub(cmd) => command::hub::handle(ctx, cmd),
        Command::Session(cmd) => command::session::handle(ctx, cmd),
        Command::Wait(cmd) => crate::wait::handle(ctx, cmd),
        Command::Campaign(cmd) => crate::campaign::handle(ctx, cmd),
    }
}

fn fill_actor(events: &mut [NewEvent], actor: &str) {
    for event in events.iter_mut().filter(|e| e.actor.is_empty()) {
        event.actor = actor.to_string();
    }
}

/// A lease row lives exactly while its step is `running` on that attempt: every other outcome drops it. Checks on a
/// step that left `running` use the step's `lease_token_sha256` instead (see the module documentation).
fn derive_lease_drops(before: &dyn View, after: &Overlay<'_>, leases: &mut Vec<LeaseOp>) {
    for doc in after.touched().iter().filter(|d| d.kind == entities::step::KIND) {
        let Some(lease) = before.lease(&doc.id) else {
            continue;
        };
        let running = doc.doc.get("status").and_then(serde_json::Value::as_str) == Some("running");
        let attempt = doc.doc.get("attempt").and_then(serde_json::Value::as_i64);
        if running && attempt == Some(lease.attempt) {
            continue;
        }
        let already = leases.iter().any(|op| match op {
            LeaseOp::Drop { step, attempt } => *step == doc.id && *attempt == lease.attempt,
            _ => false,
        });
        if !already {
            leases.push(LeaseOp::Drop {
                step: doc.id.clone(),
                attempt: lease.attempt,
            });
        }
    }
}

/// A decision may never journal a plaintext lease token (`ARCHITECTURE.md` 3.4, 10.2): the grant writes
/// `lease_token_sha256`, and the plaintext goes to the worker once, in `Reply::Claim`. A field change that sets a
/// step's `lease_token` to anything but `null` is a decider bug; it is refused here, the one choke point, before
/// anything is written.
fn refuse_plaintext_tokens(events: &[NewEvent]) -> Result<(), Rejection> {
    let leaks = events.iter().any(|e| match &e.event {
        Event::Fields(fields) => {
            fields.kind == entities::step::KIND && fields.set.get("lease_token").is_some_and(|v| !v.is_null())
        }
        _ => false,
    });
    if leaks {
        return Err(Rejection::BadRequest(
            "a decision may not journal a plaintext lease token".to_string(),
        ));
    }
    Ok(())
}

/// The step fields only the eval role's replay queue (`command::system::Cmd::QueueReplay`) writes: a replay's job and
/// its lease terms, which the controller opens a custody session with. Any other decision that sets one on a step is
/// refused here, the one choke point, so no other path (a v1 job, a requeue, an operator's edit) makes a lease.
pub const REPLAY_ONLY_FIELDS: [&str; 2] = ["replay_job", "replay_terms"];

fn refuse_replay_fields(queues_replay: bool, events: &[NewEvent]) -> Result<(), Rejection> {
    if queues_replay {
        return Ok(());
    }
    let sets = events.iter().any(|e| match &e.event {
        Event::Fields(fields) => {
            fields.kind == entities::step::KIND && REPLAY_ONLY_FIELDS.iter().any(|f| fields.set.contains_key(*f))
        }
        _ => false,
    });
    if sets {
        return Err(Rejection::BadRequest(
            "only the eval role's replay queue sets a replay's job and lease terms".to_string(),
        ));
    }
    Ok(())
}

/// The step fields only the model-call queue (`command::system::Cmd::QueueModelCall`) writes: what a model call runs
/// on and who asked. Any other decision that sets one is refused here, so no other path (a requeue, an operator's
/// edit, a plan) makes a step that the model-call workers take.
pub const MODEL_CALL_ONLY_FIELDS: [&str; 1] = [kordlet_types::model_call::STEP_FIELD];

pub(crate) fn refuse_model_call_fields(queues_call: bool, events: &[NewEvent]) -> Result<(), Rejection> {
    if queues_call {
        return Ok(());
    }
    let sets = events.iter().any(|e| match &e.event {
        Event::Fields(fields) => {
            fields.kind == entities::step::KIND && MODEL_CALL_ONLY_FIELDS.iter().any(|f| fields.set.contains_key(*f))
        }
        _ => false,
    });
    if sets {
        return Err(Rejection::BadRequest(
            "only the model-call queue sets a step's model call".to_string(),
        ));
    }
    Ok(())
}

/// The step fields only the controller's custody records write: what a replay attempt spent
/// (`command::system::Cmd::RecordReplaySpend`) and its replicates' marks (`Cmd::RecordReplayGate`). Any other decision
/// that sets one is refused here, so no other path lowers what an attempt counts as spent or releases an oracle again.
pub const CUSTODY_ONLY_FIELDS: [&str; 2] = [
    command::system::CUSTODY_SPEND_FIELD,
    command::system::REPLAY_GATES_FIELD,
];

/// The one custody-only field `command` may write, if any.
fn custody_field_of(command: &Command) -> Option<&'static str> {
    match command {
        Command::System(command::system::Cmd::RecordReplaySpend { .. }) => Some(command::system::CUSTODY_SPEND_FIELD),
        Command::System(command::system::Cmd::RecordReplayGate { .. }) => Some(command::system::REPLAY_GATES_FIELD),
        _ => None,
    }
}

fn refuse_custody_fields(allowed: Option<&str>, events: &[NewEvent]) -> Result<(), Rejection> {
    let sets = events.iter().any(|e| match &e.event {
        Event::Fields(fields) => {
            fields.kind == entities::step::KIND
                && CUSTODY_ONLY_FIELDS
                    .iter()
                    .any(|f| Some(*f) != allowed && fields.set.contains_key(*f))
        }
        _ => false,
    });
    if sets {
        return Err(Rejection::BadRequest(
            "only the controller's custody records write a replay's spending and its replicates' marks".to_string(),
        ));
    }
    // The accounts' ledger of brokered production spending moves only with a spend record, in the same decision: no
    // other path (an operator's setting, a v1 passthrough) lowers what an account counts as spent.
    let ledger = events.iter().any(|e| {
        subject(&e.stream, &e.event).is_some_and(|(kind, id)| {
            kind == entities::settings::KIND && id == command::system::CUSTODY_ACCOUNT_SPEND_SETTING
        })
    });
    if ledger && allowed != Some(command::system::CUSTODY_SPEND_FIELD) {
        return Err(Rejection::BadRequest(
            "only the controller's custody records write the accounts' custody spending".to_string(),
        ));
    }
    Ok(())
}

/// The commands only one actor may submit: a replay is queued and a weakness's source card filed by the eval role
/// only (`eval`), and a replay's spending and a workflow custody phase's progress are recorded by the controller's
/// custody services only (`custody`), whatever channel the submission came through.
fn refuse_wrong_actor(command: &Command, actor: &str) -> Result<(), Rejection> {
    use command::system::{CUSTODY_ACTOR, Cmd, EVAL_ACTOR};
    // `WorkflowTemplates`: an acceptance is decided by the submission's authenticated actor, never by the actor the
    // command names (the family records and checks the one named here, so it must be the submitter).
    if let Command::Card(command::card::Cmd::WorkflowAccept { actor: named, .. }) = command {
        return if named == actor {
            Ok(())
        } else {
            Err(Rejection::Forbidden(
                "A workflow phase is accepted only as its submitter".to_string(),
            ))
        };
    }
    // COMPUTER-USE-REQUEST-01: a card's computer-use request is set as its submitter, never as another (the owner's is
    // in force at once, anyone else's waits for the owner).
    if let Command::Card(command::card::Cmd::SetComputerUse { by, .. }) = command {
        return if by == actor {
            Ok(())
        } else {
            Err(Rejection::Forbidden(
                "A computer-use request is set only as its submitter".to_string(),
            ))
        };
    }
    if let Command::Card(command::card::Cmd::Create { body, actor: named, .. }) = command
        && body.contains_key("computer_use")
        && named != actor
    {
        return Err(Rejection::Forbidden(
            "A computer-use request is set only as its submitter".to_string(),
        ));
    }
    // IDEAS-01: a new card's auto-merge of its idea's pull request is asked for as its submitter (the owner's is set,
    // anyone else's waits for the owner).
    if let Command::Card(command::card::Cmd::Create { body, actor: named, .. }) = command
        && body.contains_key("pr_auto_merge")
        && named != actor
    {
        return Err(Rejection::Forbidden(
            "An idea's auto-merge is asked for only as its submitter".to_string(),
        ));
    }
    // A model call is queued by the eval role or the controller's own clients, each under its own name.
    if let Command::System(Cmd::QueueModelCall { body }) = command {
        let requester = body.get("requester").and_then(serde_json::Value::as_str);
        return if [EVAL_ACTOR, crate::model_call::CONTROLLER_ACTOR].contains(&actor) && requester == Some(actor) {
            Ok(())
        } else {
            Err(Rejection::Forbidden(
                "Only the eval role and the controller's own clients queue a model call, each as itself".to_string(),
            ))
        };
    }
    let (only, what) = match command {
        Command::System(Cmd::QueueReplay { .. }) => (EVAL_ACTOR, "Only the eval role queues a replay"),
        Command::System(Cmd::FileSourceCard { .. }) => {
            (EVAL_ACTOR, "Only the eval role files a weakness's source card")
        }
        Command::System(Cmd::RecordReplaySpend { .. }) => {
            (CUSTODY_ACTOR, "Only the custody sessions record a replay's spending")
        }
        Command::System(Cmd::RecordReplayGate { .. }) => {
            (CUSTODY_ACTOR, "Only the controller records a replicate's marks")
        }
        Command::System(Cmd::PinReceiptKey { .. }) => (
            CUSTODY_ACTOR,
            "Only the controller's custody service pins the custody process's receipt key",
        ),
        Command::Card(command::card::Cmd::WorkflowCustody { .. }) => (
            CUSTODY_ACTOR,
            "Only the controller's custody service records a custody phase's progress",
        ),
        Command::System(Cmd::SetReplayOwnerUid { .. }) => (
            command::system::OWNER_ACTOR,
            "Only the owner records their login user on a worker's host",
        ),
        Command::System(Cmd::SetMachineRunMode { .. }) => (
            command::system::OWNER_ACTOR,
            "Only the owner sets how a machine runs its sessions",
        ),
        Command::System(Cmd::RequestComputerUseCheck { .. }) => (
            command::system::OWNER_ACTOR,
            "Only the owner asks a machine to check computer use again",
        ),
        Command::System(Cmd::SetMachineApps { .. }) => (
            command::system::OWNER_ACTOR,
            "Only the owner sets the apps agents may use on a machine",
        ),
        Command::System(Cmd::DecideComputerUseApp { .. }) => {
            (command::system::OWNER_ACTOR, "Only the owner decides an app approval")
        }
        Command::Hub(command::hub::Cmd::ReopenAdoption { .. }) => (
            command::system::OWNER_ACTOR,
            "Only the owner reopens the hub's adoption window",
        ),
        _ => return Ok(()),
    };
    if actor == only {
        Ok(())
    } else {
        Err(Rejection::Forbidden(what.to_string()))
    }
}

fn decide_with(ctx: &mut Ctx<'_>, sub: Submission, spans: &mut SpansFn<'_>) -> Result<Decision, Rejection> {
    let actor = sub.actor.id;
    refuse_wrong_actor(&sub.command, &actor)?;
    let queues_replay = matches!(&sub.command, Command::System(command::system::Cmd::QueueReplay { .. }));
    let custody_field = custody_field_of(&sub.command);
    let queues_call = matches!(
        &sub.command,
        Command::System(command::system::Cmd::QueueModelCall { .. })
    );
    let mut decision = dispatch(ctx, sub.command)?;
    refuse_plaintext_tokens(&decision.events)?;
    refuse_replay_fields(queues_replay, &decision.events)?;
    refuse_model_call_fields(queues_call, &decision.events)?;
    refuse_custody_fields(custody_field, &decision.events)?;
    fill_actor(&mut decision.events, &actor);
    let mut after = Overlay::new(ctx.view);
    after.apply_events(&decision.events);
    derive_lease_drops(ctx.view, &after, &mut decision.leases);
    let mut derived = spans(ctx.view, &after, &decision.events, ctx.now);
    fill_actor(&mut derived, &actor);
    decision.events.extend(derived);
    Ok(decision)
}

/// The kind of the hub tasks the hub family (phase 6) keeps, whose stream prefix is `hub.task`.
pub const HUB_TASK_KIND: EntityKind = EntityKind::new("hub_task");

/// Stream prefixes that are not their entity kind's name (`ARCHITECTURE.md` 3.4 names the streams `lease:<uri>` and
/// `hub.task:<id>`). Every other family's stream prefix must equal its entity kind: a family whose prefix differs
/// adds it here, in the same serialized change that adds the family.
pub const STREAM_ALIASES: [(&str, EntityKind); 2] = [("lease", entities::resource::KIND), ("hub.task", HUB_TASK_KIND)];

/// The entity an event folds into: a field change names its own; any other event the `<kind>:<id>` of its stream,
/// when that prefix is an entity kind name or one of [`STREAM_ALIASES`]. `None` means the event changes no
/// document (a `system` event, a v1 event on a run stream changes the run only through the field changes that
/// accompany it).
pub fn subject(stream: &str, event: &Event) -> Option<(EntityKind, String)> {
    match event {
        Event::Fields(fields) => Some((fields.kind.clone(), fields.id.clone())),
        Event::V1(_) | Event::Eval(_) | Event::Memory(_) | Event::Release(_) | Event::Opaque(_) => None,
        _ => {
            let (prefix, id) = stream.split_once(':')?;
            if id.is_empty() {
                return None;
            }
            if let Some((_, kind)) = STREAM_ALIASES.iter().find(|(alias, _)| *alias == prefix) {
                return Some((kind.clone(), id.to_string()));
            }
            EntityKind::is_valid_name(prefix).then(|| (EntityKind::owned(prefix.to_string()), id.to_string()))
        }
    }
}

/// The one fold used by the journal, the live state and the simulator. It never changes `rev`: the caller counts
/// the events it folds.
pub fn apply(doc: &mut EntityDoc, event: &Event) {
    match event {
        // v1-visible events change no state beyond what a `FieldsSet` carries.
        Event::V1(_) => {}
        Event::Fields(fields) => {
            if fields.kind == doc.kind && fields.id == doc.id {
                fields.apply_to(&mut doc.doc);
                doc.status = doc
                    .doc
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
            }
        }
        Event::System(e) => command::system::apply(doc, e),
        Event::Step(e) => command::run::apply_step(doc, e),
        Event::Run(e) => command::run::apply(doc, e),
        Event::Card(e) => command::card::apply(doc, e),
        Event::Node(e) => command::node::apply(doc, e),
        Event::Wait(e) => crate::wait::apply(doc, e),
        Event::Effect(e) => command::effect::apply(doc, e),
        Event::Approval(e) => command::approval::apply(doc, e),
        Event::Landing(e) => command::landing::apply(doc, e),
        Event::Account(e) => command::account::apply(doc, e),
        Event::Resource(e) => command::resource::apply(doc, e),
        Event::Session(e) => command::session::apply(doc, e),
        Event::Kit(e) => command::kit::apply(doc, e),
        Event::Hub(e) => command::hub::apply(doc, e),
        Event::Span(e) => crate::ledger::apply(doc, e),
        // Families with no domain fold, and kinds this binary does not know.
        Event::Eval(_) | Event::Memory(_) | Event::Release(_) | Event::Opaque(_) => {}
    }
}

/// Collects what every family reacts with after events were applied.
pub fn react(view: &dyn View, applied: &[Envelope], now: TsUs, flags: &Flags, config: &Config) -> Vec<Submission> {
    let mut out = Vec::new();
    out.extend(command::run::react_step(view, applied, now, flags, config));
    out.extend(command::run::react(view, applied, now, flags, config));
    out.extend(command::card::react(view, applied, now, flags, config));
    out.extend(command::system::react(view, applied, now, flags, config));
    out.extend(command::node::react(view, applied, now, flags, config));
    out.extend(crate::wait::react(view, applied, now, flags, config));
    out.extend(command::effect::react(view, applied, now, flags, config));
    out.extend(command::approval::react(view, applied, now, flags, config));
    out.extend(command::landing::react(view, applied, now, flags, config));
    out.extend(command::account::react(view, applied, now, flags, config));
    out.extend(command::resource::react(view, applied, now, flags, config));
    out.extend(command::session::react(view, applied, now, flags, config));
    out.extend(command::kit::react(view, applied, now, flags, config));
    out.extend(command::hub::react(view, applied, now, flags, config));
    out.extend(crate::ledger::react(view, applied, now, flags, config));
    out
}

/// Every index any entity file or family declares.
pub fn indexes() -> Vec<IndexSpec> {
    let mut all = Vec::new();
    all.extend(entities::card::indexes());
    all.extend(entities::run::indexes());
    all.extend(entities::step::indexes());
    all.extend(entities::worker::indexes());
    all.extend(entities::node::indexes());
    all.extend(entities::project::indexes());
    all.extend(entities::message::indexes());
    all.extend(entities::brainstorm::indexes());
    all.extend(entities::settings::indexes());
    all.extend(entities::account::indexes());
    all.extend(entities::wait::indexes());
    all.extend(entities::effect::indexes());
    all.extend(entities::approval::indexes());
    all.extend(entities::landing::indexes());
    all.extend(entities::resource::indexes());
    all.extend(entities::session::indexes());
    all.extend(command::board::indexes());
    all.extend(command::operator::indexes());
    all.extend(command::system::indexes());
    all.extend(command::link::indexes());
    all.extend(command::kit::indexes());
    all.extend(command::hub::indexes());
    all.extend(crate::campaign::indexes());
    all.extend(crate::session_history::indexes());
    all
}

#[cfg(test)]
mod tests {
    use kordlet_types::events::fields::FieldsSet;
    use kordlet_types::{IndexArg, LeaseState};
    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::entities::run::{Run, V1Entity};
    use crate::entities::step::Step;
    use crate::prompts::{PromptKey, PromptVars, Rendered};
    use crate::view::{MemView, fields_set};

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
            Rendered {
                text: format!("{}:{}", key.name(), vars.fields().len()),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    /// Seeded test entropy: a counter, so ids are reproducible.
    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    struct World {
        view: MemView,
        config: Config,
        flags: Flags,
        entropy: Counter,
    }

    impl World {
        fn new(view: MemView) -> World {
            World {
                view,
                config: Config::default(),
                flags: Flags::none(),
                entropy: Counter(0),
            }
        }

        fn ctx(&mut self) -> Ctx<'_> {
            Ctx {
                view: &self.view,
                now: TsUs(1_700_000_000_000_000),
                config: &self.config,
                flags: &self.flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            }
        }
    }

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn doc(kind: EntityKind, id: &str, value: Value) -> EntityDoc {
        EntityDoc {
            kind,
            id: id.to_string(),
            rev: 1,
            status: None,
            doc: value,
        }
    }

    fn sub(command: Command) -> Submission {
        Submission::new(command, Actor::new("owner"))
    }

    /// RFC 7396.
    fn merge_patch(target: &mut Value, patch: &Value) {
        let Value::Object(patch) = patch else {
            *target = patch.clone();
            return;
        };
        if !target.is_object() {
            *target = Value::Object(Map::new());
        }
        if let Value::Object(map) = target {
            for (key, value) in patch {
                if value.is_null() {
                    map.remove(key);
                } else {
                    merge_patch(map.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
        }
    }

    fn scalar() -> impl Strategy<Value = Value> {
        prop_oneof![
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(|n| json!(n)),
            "[a-z]{0,6}".prop_map(Value::String),
            prop::collection::vec(any::<i32>().prop_map(|n| json!(n)), 0..3).prop_map(Value::Array),
        ]
    }

    fn document() -> impl Strategy<Value = Value> {
        prop::collection::btree_map(
            "[a-e]",
            prop_oneof![scalar(), Just(Value::Null), Just(json!({"x": 1}))],
            0..5,
        )
        .prop_map(|m| Value::Object(m.into_iter().collect()))
    }

    // `FieldsSet` is a shallow set and unset of top-level keys, not an RFC 7396 merge patch: a set value replaces
    // the key whole (sub-objects are not merged) and a set `null` is kept. On scalar and array values, which is all
    // this property draws, the two agree; the next test pins where they differ.
    proptest! {
        #[test]
        fn a_field_change_of_scalar_values_agrees_with_a_json_merge_patch(
            before in document(),
            set in prop::collection::btree_map("[a-g]", scalar(), 0..4),
            unset in prop::collection::btree_set("[a-g]", 0..3),
        ) {
            let unset: Vec<String> = unset.into_iter().filter(|k| !set.contains_key(k)).collect();
            let set: Map<String, Value> = set.into_iter().collect();
            let mut patch = set.clone();
            for key in &unset {
                patch.insert(key.clone(), Value::Null);
            }
            let mut expected = before.clone();
            merge_patch(&mut expected, &Value::Object(patch));
            let mut folded = doc(crate::entities::run::KIND, "run-1", before);
            let event = Event::Fields(FieldsSet { kind: crate::entities::run::KIND, id: "run-1".into(), set, unset });
            apply(&mut folded, &event);
            prop_assert_eq!(folded.doc, expected);
            prop_assert_eq!(folded.rev, 1);
        }
    }

    #[test]
    fn a_field_change_keeps_nulls_replaces_objects_and_tracks_status() {
        let mut folded = doc(
            crate::entities::step::KIND,
            "job-1",
            json!({"result": {"a": 1, "b": 2}, "worker_id": "w"}),
        );
        let change = fields_set(
            crate::entities::step::KIND,
            "job-1",
            obj(json!({"result": {"a": 3}, "worker_id": null, "status": "queued"})),
            vec![],
        );
        apply(&mut folded, &change.event);
        // v1 writes whole sub-objects and explicit nulls; a merge patch would merge the one and drop the other.
        assert_eq!(
            folded.doc,
            json!({"result": {"a": 3}, "worker_id": null, "status": "queued"})
        );
        assert_eq!(folded.status.as_deref(), Some("queued"));
    }

    #[test]
    fn apply_ignores_other_documents_v1_events_and_unknown_kinds() {
        let original = doc(crate::entities::run::KIND, "run-1", json!({"status": "running"}));
        let mut folded = original.clone();
        let other_id = fields_set(
            crate::entities::run::KIND,
            "run-2",
            obj(json!({"status": "failed"})),
            vec![],
        );
        apply(&mut folded, &other_id.event);
        let other_kind = fields_set(
            crate::entities::step::KIND,
            "run-1",
            obj(json!({"status": "failed"})),
            vec![],
        );
        apply(&mut folded, &other_kind.event);
        let v1 = crate::view::v1_event("run.completed", obj(json!({"summary": "done"})), Some("run-1")).unwrap();
        apply(&mut folded, &v1.event);
        for kind in ["landing.queued", "kit.promoted", "future.kind"] {
            let opaque = Event::decode(kind, 1, &json!({"id": "run-1"})).expect("unknown kinds decode as opaque");
            assert!(matches!(opaque, Event::Opaque(_)), "{kind}");
            apply(&mut folded, &opaque);
        }
        assert_eq!(folded, original);
    }

    #[test]
    fn subject_names_the_folded_entity() {
        let event = fields_set(crate::entities::card::KIND, "card-1", Map::new(), vec![]);
        assert_eq!(
            subject(&event.stream, &event.event),
            Some((crate::entities::card::KIND, "card-1".to_string()))
        );
        let v1 = crate::view::v1_event("job.queued", Map::new(), Some("run-1")).unwrap();
        assert_eq!(subject(&v1.stream, &v1.event), None);
        let opaque = Event::decode("future.kind", 1, &json!({})).unwrap();
        assert_eq!(subject("run:run-1", &opaque), None);
        // A family event folds by its stream: the prefix is the kind, or one of the declared aliases.
        let started = Event::decode(
            "system.started",
            1,
            &json!({"version": "2.0.0", "epoch": 1, "mode": "parity"}),
        );
        if let Ok(event @ Event::System(_)) = started {
            assert_eq!(
                subject("hub.task:abc", &event),
                Some((HUB_TASK_KIND, "abc".to_string()))
            );
            assert_eq!(
                subject("lease:repo:git:demo", &event),
                Some((crate::entities::resource::KIND, "repo:git:demo".to_string()))
            );
            assert_eq!(
                subject("card:card-1", &event),
                Some((crate::entities::card::KIND, "card-1".to_string()))
            );
            assert_eq!(subject("Bad Prefix:x", &event), None);
            assert_eq!(subject("card:", &event), None);
        } else {
            panic!("system.started decodes as a system event");
        }
    }

    #[test]
    fn decide_on_an_unknown_entity_is_not_found() {
        let mut world = World::new(MemView::new());
        let cancel = Command::Operator(command::operator::Cmd::Cancel { run_id: "run-x".into() });
        assert_eq!(decide(&mut world.ctx(), sub(cancel)), Err(Rejection::NotFound));
        assert_eq!(Rejection::NotFound.status(), 404);
    }

    #[test]
    fn spans_are_derived_only_while_the_time_ledger_is_on() {
        for (flags, spans) in [
            (Flags::none(), 0),
            (Flags::from_iter([kordlet_types::Flag::TimeLedger]), 1),
        ] {
            let mut world = World::new(MemView::new());
            world
                .config
                .projects
                .insert("demo".into(), json!({"id": "demo", "name": "Demo"}));
            world.flags = flags;
            let create = Command::Card(command::card::Cmd::Create {
                body: obj(json!({"project": "demo", "title": "Add CSV export"})),
                actor: "owner".into(),
                terminal_permissions: Map::new(),
            });
            let decision = decide(&mut world.ctx(), sub(create)).expect("a card is created");
            let opened = decision
                .events
                .iter()
                .filter(|e| e.event.kind() == "span.opened")
                .count();
            assert_eq!(opened, spans);
        }
    }

    #[test]
    fn every_decide_calls_spans_for_exactly_once_and_rejections_never() {
        let mut world = World::new(MemView::new());
        let mut calls = 0;
        let mut spans = |_: &dyn View, _: &dyn View, events: &[NewEvent], _: TsUs| {
            calls += 1;
            assert_eq!(events.len().min(1), events.len(), "at most the poller setting");
            vec![fields_set(
                crate::entities::card::KIND,
                "card-1",
                obj(json!({"spans": 1})),
                vec![],
            )]
        };
        let status = || {
            Command::System(command::system::Cmd::PollerSetting {
                key: "hub_intake:status".into(),
                data: json!({"availability": "disabled"}),
            })
        };
        let decision = decide_with(&mut world.ctx(), sub(status()), &mut spans).expect("a poller status is accepted");
        assert_eq!(decision.events.len(), 2, "the setting, then the spans");
        assert!(decision.events.iter().all(|e| e.actor == "owner"));
        let record = Command::System(command::system::Cmd::Record { events: Vec::new() });
        decide_with(&mut world.ctx(), sub(record), &mut spans).expect("an empty record is accepted");
        let refused = Command::System(command::system::Cmd::Record {
            events: vec![fields_set(crate::entities::run::KIND, "run-1", Map::new(), vec![])],
        });
        let result = decide_with(&mut world.ctx(), sub(refused), &mut spans);
        assert!(matches!(result, Err(Rejection::BadRequest(text)) if text.contains("run.fields_set")));
        let unknown = Command::Hub(command::hub::Cmd::Unavailable {
            reason: String::new(),
            failures: 0,
            next_at_us: 0,
        });
        assert!(decide_with(&mut world.ctx(), sub(unknown), &mut spans).is_err());
        assert_eq!(calls, 2);
        // The real ledger adds nothing in parity mode.
        let decision = decide(&mut world.ctx(), sub(status())).expect("accepted");
        assert_eq!(decision.events.len(), 1);
        let other = Command::System(command::system::Cmd::PollerSetting {
            key: "paused".into(),
            data: json!(true),
        });
        assert_eq!(
            decide(&mut world.ctx(), sub(other)),
            Err(Rejection::BadRequest("paused is not a poller setting".into()))
        );
    }

    #[test]
    fn a_decision_that_journals_a_plaintext_lease_token_is_refused() {
        let step = crate::entities::step::KIND;
        let leak = vec![fields_set(
            step.clone(),
            "job-1",
            obj(json!({"lease_token": "plain"})),
            vec![],
        )];
        assert!(matches!(refuse_plaintext_tokens(&leak), Err(Rejection::BadRequest(_))));
        let cleared = vec![
            fields_set(
                step,
                "job-1",
                obj(json!({"lease_token": null, "lease_token_sha256": "ab"})),
                vec![],
            ),
            crate::entities::settings::put("other", json!({"lease_token": "not a step"})),
        ];
        assert_eq!(refuse_plaintext_tokens(&cleared), Ok(()));
    }

    // A replay's job and lease terms are set by the eval role's replay queue only: the same field change from any
    // other decision is refused, and a step change without them passes.
    #[test]
    fn only_the_replay_queue_sets_a_replays_terms() {
        let step = crate::entities::step::KIND;
        for field in REPLAY_ONLY_FIELDS {
            let set = vec![fields_set(
                step.clone(),
                "job-1",
                obj(json!({field: {"provider": "p", "models": ["m"], "spend_cap_usd": 1.0}})),
                vec![],
            )];
            assert!(matches!(
                refuse_replay_fields(false, &set),
                Err(Rejection::BadRequest(_))
            ));
            assert_eq!(refuse_replay_fields(true, &set), Ok(()));
        }
        let other = vec![
            fields_set(step, "job-1", obj(json!({"status": "queued"})), vec![]),
            crate::entities::settings::put("other", json!({"replay_terms": "not a step"})),
        ];
        assert_eq!(refuse_replay_fields(false, &other), Ok(()));
    }

    // BROKER-PROD-01: the accounts' ledger of brokered production spending is written only with a spend record: any
    // other decision that sets the setting (the gate command, an operator's setting) is refused.
    #[test]
    fn only_a_spend_record_writes_the_accounts_custody_ledger() {
        use crate::command::system::{CUSTODY_ACCOUNT_SPEND_SETTING, CUSTODY_SPEND_FIELD, REPLAY_GATES_FIELD};
        let ledger = vec![crate::entities::settings::put(
            CUSTODY_ACCOUNT_SPEND_SETTING,
            json!({"metered-a": {"day_usd": 0.0, "total_usd": 0.0}}),
        )];
        assert_eq!(refuse_custody_fields(Some(CUSTODY_SPEND_FIELD), &ledger), Ok(()));
        for allowed in [Some(REPLAY_GATES_FIELD), None] {
            assert!(
                matches!(refuse_custody_fields(allowed, &ledger), Err(Rejection::BadRequest(_))),
                "{allowed:?}"
            );
        }
        let other = vec![crate::entities::settings::put("paused", json!(true))];
        assert_eq!(refuse_custody_fields(None, &other), Ok(()));
    }

    // A replay's spend record and its replicates' marks are written only by their own command: any other decision,
    // and the other custody command, is refused when it sets one.
    #[test]
    fn only_its_custody_command_writes_a_replays_spend_or_marks() {
        use crate::command::system::{CUSTODY_SPEND_FIELD, Cmd, GateMark, REPLAY_GATES_FIELD};
        let step = crate::entities::step::KIND;
        let spend_cmd = Command::System(Cmd::RecordReplaySpend {
            step_id: "job-1".into(),
            attempt: 1,
            account: json!({}),
        });
        let gate_cmd = Command::System(Cmd::RecordReplayGate {
            step_id: "job-1".into(),
            attempt: 1,
            replicate: 0,
            mark: GateMark::Started,
        });
        for (field, own, other) in [
            (CUSTODY_SPEND_FIELD, &spend_cmd, &gate_cmd),
            (REPLAY_GATES_FIELD, &gate_cmd, &spend_cmd),
        ] {
            let set = vec![fields_set(
                step.clone(),
                "job-1",
                obj(json!({field: {"1": {}}})),
                vec![],
            )];
            assert_eq!(refuse_custody_fields(custody_field_of(own), &set), Ok(()), "{field}");
            for allowed in [custody_field_of(other), None] {
                assert!(
                    matches!(refuse_custody_fields(allowed, &set), Err(Rejection::BadRequest(_))),
                    "{field}"
                );
            }
        }
        let elsewhere = vec![crate::entities::settings::put(
            "other",
            json!({REPLAY_GATES_FIELD: "not a step"}),
        )];
        assert_eq!(refuse_custody_fields(None, &elsewhere), Ok(()));
    }

    #[test]
    fn a_step_leaving_running_drops_its_lease_exactly_once() {
        let mut view = MemView::new();
        for (id, attempt) in [("job-1", 1), ("job-2", 2), ("job-3", 1)] {
            view.put(
                &Step::from_v1(&json!({"id": id, "run_id": "run-1", "status": "running", "attempt": attempt})).unwrap(),
            );
            let lease = LeaseState {
                step: id.into(),
                attempt,
                token_hash: vec![1],
                lease_until_us: 9,
                last_beat_us: 1,
            };
            view.leases.insert(id.into(), lease);
        }
        let step = crate::entities::step::KIND;
        let events = vec![
            fields_set(
                step.clone(),
                "job-1",
                obj(json!({"status": "blocked", "lease_fenced": true})),
                vec![],
            ),
            fields_set(step.clone(), "job-2", obj(json!({"steering": []})), vec![]),
            fields_set(step, "job-3", obj(json!({"status": "queued"})), vec![]),
        ];
        let mut after = Overlay::new(&view);
        after.apply_events(&events);
        let mut leases = vec![LeaseOp::Drop {
            step: "job-3".into(),
            attempt: 1,
        }];
        derive_lease_drops(&view, &after, &mut leases);
        assert_eq!(
            leases,
            vec![
                LeaseOp::Drop {
                    step: "job-3".into(),
                    attempt: 1
                },
                LeaseOp::Drop {
                    step: "job-1".into(),
                    attempt: 1
                }
            ]
        );
    }

    #[test]
    fn composed_deciders_read_what_the_earlier_part_wrote() {
        let mut view = MemView::new();
        view.put(&Run::from_v1(&json!({"id": "run-1", "status": "running", "cycle": 0})).unwrap());
        let mut world = World::new(view);
        let mut ctx = world.ctx();
        let run = crate::entities::run::KIND;
        let first = Decision::events(vec![fields_set(run.clone(), "run-1", obj(json!({"cycle": 1})), vec![])]);
        let combined = first
            .then(&mut ctx, |ctx| {
                let cycle = ctx.view.run("run-1").and_then(|r| r.cycle.get().copied());
                assert_eq!(cycle, Some(1));
                let mut next = Decision::reply(Reply::V1(json!({"ok": true})));
                next.events.push(fields_set(
                    crate::entities::run::KIND,
                    "run-1",
                    obj(json!({"cycle": 2})),
                    vec![],
                ));
                next.volatile.push(VolatileOp {
                    kind: crate::entities::card::KIND,
                    id: "card-1".into(),
                    key: "auto_checked".into(),
                    value: Some(json!(1)),
                });
                Ok(next)
            })
            .expect("composed");
        assert_eq!(combined.events.len(), 2);
        assert_eq!(combined.reply, Reply::V1(json!({"ok": true})));
        assert_eq!(combined.volatile.len(), 1);
        let seen = on_top(&mut ctx, &combined.events, |ctx| {
            ctx.view.run("run-1").and_then(|r| r.cycle.get().copied())
        });
        assert_eq!(seen, Some(2));
        let failed = Decision::empty().then(&mut ctx, |_| Err(Rejection::Conflict("busy".into())));
        assert_eq!(failed, Err(Rejection::Conflict("busy".into())));
        // The base view is untouched.
        assert_eq!(world.view.run("run-1").and_then(|r| r.cycle.get().copied()), Some(0));
    }

    fn by_owner(doc: &Value) -> Vec<IndexArg> {
        doc.get("owner")
            .and_then(Value::as_str)
            .map(|s| vec![IndexArg::from(s)])
            .unwrap_or_default()
    }

    #[test]
    fn query_serves_an_index_a_family_declares() {
        let gadget = EntityKind::new("gadget");
        let mut view = MemView::new();
        view.add_index(IndexSpec {
            name: "gadget_owner",
            kind: gadget.clone(),
            columns: &["owner"],
            extract: by_owner,
        });
        view.put_doc(doc(gadget.clone(), "g-1", json!({"owner": "a"})));
        view.put_doc(doc(gadget.clone(), "g-2", json!({"owner": "b"})));
        view.put_doc(doc(gadget.clone(), "g-3", json!({"owner": "a"})));
        let ids = |docs: Vec<EntityDoc>| docs.into_iter().map(|d| d.id).collect::<Vec<_>>();
        assert_eq!(ids(view.query("gadget_owner", &[IndexArg::from("a")])), ["g-1", "g-3"]);
        let mut overlay = Overlay::new(&view);
        overlay.apply_events(&[fields_set(gadget.clone(), "g-1", obj(json!({"owner": "b"})), vec![])]);
        // An index the base view declares is folded too: g-1 left owner `a`.
        assert_eq!(ids(overlay.query("gadget_owner", &[IndexArg::from("a")])), ["g-3"]);
        assert_eq!(
            ids(overlay.query("gadget_owner", &[IndexArg::from("b")])),
            ["g-1", "g-2"]
        );
        assert_eq!(
            overlay.entity(gadget, "g-1").and_then(|d| d.get("owner").cloned()),
            Some(json!("b"))
        );
    }

    #[test]
    fn declared_indexes_have_unique_names_and_react_is_quiet_in_parity_mode() {
        let mut names: Vec<_> = indexes().into_iter().map(|s| s.name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
        assert!(names.contains(&"step_status"));
        let world = World::new(MemView::new());
        assert!(react(&world.view, &[], TsUs(0), &world.flags, &world.config).is_empty());
    }

    #[test]
    fn decisions_merge_in_order() {
        let mut a = Decision::events(vec![fields_set(
            crate::entities::run::KIND,
            "run-1",
            Map::new(),
            vec![],
        )]);
        a.leases.push(LeaseOp::Seen {
            worker: "worker-1".into(),
            at: TsUs(1),
            telemetry: "{}".into(),
        });
        let mut b = Decision::reply(Reply::Claim { job: None });
        b.outbox.push(Outbound::RouteChoice {
            ticket: "t".into(),
            step_id: "job-1".into(),
            request: json!({}),
        });
        b.timers.push(TimerOp::Cancel { id: "t".into() });
        a.merge(b);
        a.merge(Decision::reply(Reply::V1(json!({}))));
        assert_eq!(a.reply, Reply::Claim { job: None });
        assert_eq!(
            (a.events.len(), a.leases.len(), a.outbox.len(), a.timers.len()),
            (1, 1, 1, 1)
        );
        assert_eq!(Decision::default(), Decision::empty());
        assert_eq!(Run::default().to_doc("run-1", 0).status, None);
    }
}
