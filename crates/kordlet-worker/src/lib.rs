//! Worker runtime: configuration, v1 protocol client, link, spool, leases, job execution, preflight, reservations and the hub bridge.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod canary;
pub mod config;
pub mod egress;
pub mod evidence;
pub mod execute;
pub mod fx;
pub mod governor;
pub mod hub_bridge;
pub mod import_v1;
pub mod interactive;
pub mod kit_surface;
pub mod lease;
pub mod link;
pub mod preflight;
pub mod receipts;
pub mod replay_session;
pub mod reservation;
pub mod run_loop;
pub mod slots;
pub mod spool;
pub mod stall;
pub mod steer_inbox;
pub mod transcript_buf;
pub mod update;
pub mod v1_client;
pub mod verifier_lane;
