//! The Paseo driver (`paseo-bridge`): an agent run by a local Paseo daemon, reached through a small Node bridge.
//!
//! Paseo is an orchestrator the owner runs as a local daemon with its own desktop and phone apps. The daemon starts
//! and supervises the provider's agent (Claude Code, Codex or oh-my-pi); Kordlet's session process is only the bridge
//! ([`BRIDGE`]), which uses the installed Paseo client to create one agent, stream its timeline and pass steers on.
//! The agent is therefore not confined by anything Kordlet applies ([`crate::registry::AgentHost::ExternalDaemon`]),
//! and it stays in the Paseo app after the session, where the owner can see and continue it.
//!
//! [`wire`] holds the pure part (enrollment settings, the bridge's line protocol); [`driver`] owns the process.

pub mod driver;
pub mod wire;

/// The bridge, written into a private directory of each session and run with the configured Node.
pub const BRIDGE: &str = include_str!("bridge.mjs");
