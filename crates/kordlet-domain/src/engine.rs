//! The decide, apply and react entry points of the domain engine.
//!
//! Every command family has a `handle`, every event family an `apply` and a `react`, and every entity file an
//! `indexes`; this file calls each of them once. A package fills the family file and never edits this one.

use kordlet_types::{EntityDoc, Entropy, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};

use crate::command;
use crate::config::Config;
use crate::entities;
use crate::prompts::Prompts;
use crate::reply::Reply;
use crate::view::View;

/// Everything a decider may read or draw: the view, the time, the configuration and the entropy.
pub struct Ctx<'a> {
    pub view: &'a dyn View,
    pub now: TsUs,
    pub config: &'a Config,
    pub flags: &'a Flags,
    pub prompts: &'a dyn Prompts,
    pub entropy: &'a mut dyn Entropy,
}

/// Who submitted a command.
#[derive(Debug, Clone, PartialEq)]
pub struct Actor {
    pub id: String,
}

/// The idempotency key of a submission.
#[derive(Debug, Clone, PartialEq)]
pub struct IdemKey {
    pub scope: String,
    pub key: String,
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

/// A timer to set or cancel with the decision.
#[derive(Debug, Clone, PartialEq)]
pub struct TimerOp;

/// A request for the shell to do I/O after commit.
#[derive(Debug, Clone, PartialEq)]
pub struct Outbound;

/// A lease operation: stored by the writer, never journaled.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseOp;

/// A volatile write: throttle stamps and poll counters.
#[derive(Debug, Clone, PartialEq)]
pub struct VolatileOp;

/// The result of a decider: events to append and everything the shell does with them.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub events: Vec<NewEvent>,
    pub reply: Reply,
    pub timers: Vec<TimerOp>,
    pub outbox: Vec<Outbound>,
    pub leases: Vec<LeaseOp>,
    pub volatile: Vec<VolatileOp>,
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

/// Decides one submission: dispatches to the family's `handle`, then lets the ledger add its spans.
pub fn decide(ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
    let mut decision = match sub.command {
        Command::Worker(cmd) => command::worker::handle(ctx, cmd)?,
        Command::Run(cmd) => command::run::handle(ctx, cmd)?,
        Command::Card(cmd) => command::card::handle(ctx, cmd)?,
        Command::Board(cmd) => command::board::handle(ctx, cmd)?,
        Command::Brainstorm(cmd) => command::brainstorm::handle(ctx, cmd)?,
        Command::Project(cmd) => command::project::handle(ctx, cmd)?,
        Command::Node(cmd) => command::node::handle(ctx, cmd)?,
        Command::Operator(cmd) => command::operator::handle(ctx, cmd)?,
        Command::System(cmd) => command::system::handle(ctx, cmd)?,
        Command::Link(cmd) => command::link::handle(ctx, cmd)?,
        Command::Landing(cmd) => command::landing::handle(ctx, cmd)?,
        Command::Approval(cmd) => command::approval::handle(ctx, cmd)?,
        Command::Effect(cmd) => command::effect::handle(ctx, cmd)?,
        Command::Resource(cmd) => command::resource::handle(ctx, cmd)?,
        Command::Account(cmd) => command::account::handle(ctx, cmd)?,
        Command::Kit(cmd) => command::kit::handle(ctx, cmd)?,
        Command::Hub(cmd) => command::hub::handle(ctx, cmd)?,
        Command::Session(cmd) => command::session::handle(ctx, cmd)?,
        Command::Wait(cmd) => crate::wait::handle(ctx, cmd)?,
        Command::Campaign(cmd) => crate::campaign::handle(ctx, cmd)?,
    };
    // The domain skeleton applies the events to a scratch view and passes that as `after`.
    let spans = crate::ledger::spans_for(ctx.view, ctx.view, &decision.events, ctx.now);
    decision.events.extend(spans);
    Ok(decision)
}

/// The one fold used by the journal, the live state and the simulator.
pub fn apply(doc: &mut EntityDoc, event: &Event) {
    match event {
        // v1-visible events change no state beyond what a `FieldsSet` carries.
        Event::V1(_) => {}
        Event::Fields(fields) => {
            // The domain skeleton merges the patch into the document here.
            let _ = fields;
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
    all
}
