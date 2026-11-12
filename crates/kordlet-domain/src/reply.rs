//! The reply of a decided command.

use crate::command;
use crate::engine::Rejection;

/// What a command answers with. One variant per family, each defined in the family's file.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Nothing to say.
    Empty,
    /// v1's JSON response body, exactly as v1 answers.
    V1(serde_json::Value),
    /// A claim: the v1 claim response's job (lease token in plaintext, once), or `None` for `{"job": null}`.
    Claim {
        job: Option<serde_json::Value>,
    },
    /// A claim waiting for the external router; the facade submits the claim again with this ticket.
    ClaimPending {
        ticket: String,
    },
    /// The decision's effects commit and the facade then answers this rejection. v1 does this where one route runs
    /// several transactions and a later one raises after an earlier one committed: worker register and heartbeat
    /// keep their registration or renewal when the enrollment or history report is refused (`server.py:383-385,
    /// 396-398`).
    RejectedAfterCommit(Rejection),
    Worker(command::worker::Reply),
    Run(command::run::Reply),
    Card(command::card::Reply),
    Board(command::board::Reply),
    Brainstorm(command::brainstorm::Reply),
    Project(command::project::Reply),
    Node(command::node::Reply),
    Operator(command::operator::Reply),
    System(command::system::Reply),
    Link(command::link::Reply),
    Landing(command::landing::Reply),
    Approval(command::approval::Reply),
    Effect(command::effect::Reply),
    Resource(command::resource::Reply),
    Account(command::account::Reply),
    Kit(command::kit::Reply),
    Hub(command::hub::Reply),
    Session(command::session::Reply),
    Wait(crate::wait::Reply),
    Campaign(crate::campaign::Reply),
}
