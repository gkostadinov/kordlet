//! Entities and every pure decider. No tokio, no clock, no filesystem, no network.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod answers;
pub mod approval;
pub mod attention;
pub mod board;
pub mod brainstorm;
pub mod campaign;
pub mod ci_recovery;
pub mod claim;
pub mod command;
pub mod complete;
pub mod config;
pub mod dedupe;
pub mod destination;
pub mod effect;
pub mod engine;
pub mod entities;
pub mod environments;
pub mod evidence_q;
pub mod exec_settings;
pub mod experiment;
pub mod expiry;
pub mod failure_routing;
pub mod handoff;
pub mod hub_intake;
pub mod human_action;
pub mod landing;
pub mod lease;
pub mod ledger;
pub mod liveness;
pub mod nodes;
pub mod operator;
pub mod permit;
pub mod pipeline;
pub mod plan;
pub mod projects;
pub mod prompts;
pub mod publication;
pub mod recovery;
pub mod reply;
pub mod resource;
pub mod routing_policy;
pub mod sched;
pub mod session_history;
pub mod stop;
pub mod tier;
pub mod usage;
pub mod view;
pub mod wait;
pub mod worker_reg;
pub mod workflow;

pub use engine::{Actor, Command, Ctx, Decision, IdemKey, Rejection, Submission, apply, decide, indexes, react};
pub use prompts::{PromptKey, PromptVars, Prompts, Rendered};
pub use reply::Reply;
pub use view::View;
