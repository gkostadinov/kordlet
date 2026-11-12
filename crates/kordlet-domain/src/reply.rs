//! The reply of a decided command, and the redaction every hand-written `Debug` of a token-bearing type uses.

use std::fmt;

use serde_json::{Map, Value};

use crate::command;
use crate::engine::Rejection;

/// What every redacted `Debug` shows in place of a lease token.
pub const REDACTED: &str = "[redacted]";

/// A copy of `value` with the value of every `lease_token` key, at any depth, replaced by [`REDACTED`]. A `null`
/// token stays `null`, so a redacted value still shows whether a token was there.
pub fn redact_lease_tokens(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(redact_map(map)),
        Value::Array(items) => Value::Array(items.iter().map(redact_lease_tokens).collect()),
        other => other.clone(),
    }
}

/// [`redact_lease_tokens`] of an object.
pub fn redact_map(map: &Map<String, Value>) -> Map<String, Value> {
    map.iter()
        .map(|(key, value)| {
            let shown = if key == "lease_token" && !value.is_null() {
                Value::String(REDACTED.to_string())
            } else {
                redact_lease_tokens(value)
            };
            (key.clone(), shown)
        })
        .collect()
}

/// What a command answers with. One variant per family, each defined in the family's file.
///
/// `Debug` is written by hand: `Claim` carries the lease token in plaintext once, and `V1` may carry a v1 body with
/// one, so both are shown through [`redact_lease_tokens`].
#[derive(Clone, PartialEq)]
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

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reply::Empty => f.write_str("Empty"),
            Reply::V1(value) => f.debug_tuple("V1").field(&redact_lease_tokens(value)).finish(),
            Reply::Claim { job } => f
                .debug_struct("Claim")
                .field("job", &job.as_ref().map(redact_lease_tokens))
                .finish(),
            Reply::ClaimPending { ticket } => f.debug_struct("ClaimPending").field("ticket", ticket).finish(),
            Reply::RejectedAfterCommit(rejection) => f.debug_tuple("RejectedAfterCommit").field(rejection).finish(),
            Reply::Worker(r) => f.debug_tuple("Worker").field(r).finish(),
            Reply::Run(r) => f.debug_tuple("Run").field(r).finish(),
            Reply::Card(r) => f.debug_tuple("Card").field(r).finish(),
            Reply::Board(r) => f.debug_tuple("Board").field(r).finish(),
            Reply::Brainstorm(r) => f.debug_tuple("Brainstorm").field(r).finish(),
            Reply::Project(r) => f.debug_tuple("Project").field(r).finish(),
            Reply::Node(r) => f.debug_tuple("Node").field(r).finish(),
            Reply::Operator(r) => f.debug_tuple("Operator").field(r).finish(),
            Reply::System(r) => f.debug_tuple("System").field(r).finish(),
            Reply::Link(r) => f.debug_tuple("Link").field(r).finish(),
            Reply::Landing(r) => f.debug_tuple("Landing").field(r).finish(),
            Reply::Approval(r) => f.debug_tuple("Approval").field(r).finish(),
            Reply::Effect(r) => f.debug_tuple("Effect").field(r).finish(),
            Reply::Resource(r) => f.debug_tuple("Resource").field(r).finish(),
            Reply::Account(r) => f.debug_tuple("Account").field(r).finish(),
            Reply::Kit(r) => f.debug_tuple("Kit").field(r).finish(),
            Reply::Hub(r) => f.debug_tuple("Hub").field(r).finish(),
            Reply::Session(r) => f.debug_tuple("Session").field(r).finish(),
            Reply::Wait(r) => f.debug_tuple("Wait").field(r).finish(),
            Reply::Campaign(r) => f.debug_tuple("Campaign").field(r).finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn debug_of_a_claim_and_a_v1_body_never_shows_the_token() {
        let canary = "lease-canary-6f1d2c";
        let claim = Reply::Claim {
            job: Some(json!({"id": "job-1", "lease_token": canary, "nested": [{"lease_token": canary}]})),
        };
        let shown = format!("{claim:?}");
        assert!(!shown.contains(canary), "{shown}");
        assert!(shown.contains(REDACTED) && shown.contains("job-1"));
        let v1 = Reply::V1(json!({"job": {"lease_token": canary}}));
        assert!(!format!("{v1:?}").contains(canary));
        assert_eq!(
            redact_lease_tokens(&json!({"lease_token": null, "other": canary})),
            json!({"lease_token": null, "other": canary})
        );
    }
}
