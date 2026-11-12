//! Quota admission of a dispatch.
//!
//! The quota ledger arrives with the account pool; until then every dispatch is admitted, which keeps
//! callers working against a stable signature.

use kordlet_types::TsUs;

use crate::config::Config;
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::view::View;

/// Whether a step may be dispatched to a worker now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Admit,
    Defer { until: Option<TsUs>, reason: String },
}

/// Admits every dispatch until the quota ledger exists.
pub fn admit(view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> Admission {
    let _ = (view, step, worker, config, now);
    Admission::Admit
}

#[cfg(test)]
mod tests {
    use kordlet_types::{EntityDoc, EntityKind, IdemReceipt, IndexArg, LeaseState};

    use super::*;
    use crate::entities::card::Card;
    use crate::entities::message::Message;
    use crate::entities::node::Node;
    use crate::entities::project::Project;
    use crate::entities::run::Run;

    struct EmptyView;

    impl View for EmptyView {
        fn run(&self, _: &str) -> Option<Run> {
            None
        }
        fn step(&self, _: &str) -> Option<Step> {
            None
        }
        fn steps_of_run(&self, _: &str) -> Vec<Step> {
            Vec::new()
        }
        fn card(&self, _: &str) -> Option<Card> {
            None
        }
        fn worker(&self, _: &str) -> Option<Worker> {
            None
        }
        fn workers(&self) -> Vec<Worker> {
            Vec::new()
        }
        fn node(&self, _: &str) -> Option<Node> {
            None
        }
        fn project(&self, _: &str) -> Option<Project> {
            None
        }
        fn setting(&self, _: &str) -> Option<serde_json::Value> {
            None
        }
        fn queued_steps(&self) -> Vec<Step> {
            Vec::new()
        }
        fn running_steps(&self) -> Vec<Step> {
            Vec::new()
        }
        fn nonterminal_runs(&self) -> Vec<Run> {
            Vec::new()
        }
        fn messages_of_run(&self, _: &str) -> Vec<Message> {
            Vec::new()
        }
        fn idem(&self, _: &str, _: &str) -> Option<IdemReceipt> {
            None
        }
        fn entity(&self, _: EntityKind, _: &str) -> Option<serde_json::Value> {
            None
        }
        fn query(&self, _: &str, _: &[IndexArg]) -> Vec<EntityDoc> {
            Vec::new()
        }
        fn lease(&self, _: &str) -> Option<LeaseState> {
            None
        }
        fn worker_seen(&self, _: &str) -> Option<TsUs> {
            None
        }
        fn volatile(&self, _: EntityKind, _: &str, _: &str) -> Option<serde_json::Value> {
            None
        }
    }

    #[test]
    fn admits_every_dispatch_until_the_quota_ledger_exists() {
        let admission = admit(
            &EmptyView,
            &Step::default(),
            &Worker::default(),
            &Config::default(),
            TsUs(0),
        );
        assert_eq!(admission, Admission::Admit);
    }
}
