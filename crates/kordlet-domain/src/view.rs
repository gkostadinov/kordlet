//! The read-only view of state that deciders see.

use kordlet_types::{EntityDoc, EntityKind, IdemReceipt, IndexArg, LeaseState, TsUs};

use crate::entities::card::Card;
use crate::entities::message::Message;
use crate::entities::node::Node;
use crate::entities::project::Project;
use crate::entities::run::Run;
use crate::entities::step::Step;
use crate::entities::worker::Worker;

/// Owned values; implementations cache per transaction.
pub trait View {
    fn run(&self, id: &str) -> Option<Run>;
    fn step(&self, id: &str) -> Option<Step>;
    fn steps_of_run(&self, run_id: &str) -> Vec<Step>;
    fn card(&self, id: &str) -> Option<Card>;
    fn worker(&self, id: &str) -> Option<Worker>;
    fn workers(&self) -> Vec<Worker>;
    fn node(&self, id: &str) -> Option<Node>;
    fn project(&self, id: &str) -> Option<Project>;
    fn setting(&self, key: &str) -> Option<serde_json::Value>;
    /// Insertion order, as v1's table order.
    fn queued_steps(&self) -> Vec<Step>;
    fn running_steps(&self) -> Vec<Step>;
    fn nonterminal_runs(&self) -> Vec<Run>;
    fn messages_of_run(&self, run_id: &str) -> Vec<Message>;
    fn idem(&self, scope: &str, key: &str) -> Option<IdemReceipt>;
    /// Any other entity kind.
    fn entity(&self, kind: EntityKind, id: &str) -> Option<serde_json::Value>;
    /// Any index a family declares; no family adds a `View` method.
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc>;
    /// Not journaled: token hash, deadline, last beat.
    fn lease(&self, step_id: &str) -> Option<LeaseState>;
    /// Not journaled: last contact.
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs>;
    /// Not journaled: throttle stamps and poll counters.
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<serde_json::Value>;
}
