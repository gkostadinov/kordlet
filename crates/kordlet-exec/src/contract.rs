//! The executor contract: one trait that every provider driver implements.

use kordlet_net::LiveGrant;
use kordlet_types::{BoxFut, FailureCode};

use crate::attest::{AttestProbe, Attestation};
use crate::events::ExecEventStream;
use crate::registry::{ExecutorConfig, ProviderSpec};
use crate::usage::UsageReport;

/// A refusal to run, with the reason in words.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub reason: String,
}

/// What is known about one executor instance.
#[derive(Debug, Clone)]
pub struct InstanceView;

/// Whether an instance can take a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    NotReady(String),
}

/// What to start.
#[derive(Debug, Clone)]
pub struct SessionSpec;

/// A started session.
#[derive(Debug, Clone)]
pub struct SessionHandle;

/// One turn of input.
#[derive(Debug, Clone)]
pub struct TurnInput;

/// Proof that the input was delivered.
#[derive(Debug, Clone)]
pub struct DeliveryAck;

/// How to interrupt a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptMode {
    Interrupt,
    Redirect,
}

/// How to close a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    Graceful,
    Kill,
}

/// The record of a closed session.
#[derive(Debug, Clone)]
pub struct SessionRecord;

/// One provider driver. The pure methods do no I/O.
pub trait Executor: Send {
    fn manifest(&self) -> &ProviderSpec;
    fn validate(&self, cfg: &ExecutorConfig) -> Result<(), Refusal>;
    fn readiness(&self, view: &InstanceView) -> Readiness;
    fn refusal(&self, spec: &SessionSpec) -> Option<Refusal>;
    fn attest<'a>(&'a mut self, g: &'a LiveGrant, probe: AttestProbe) -> BoxFut<'a, Result<Attestation, FailureCode>>;
    fn start<'a>(&'a mut self, g: &'a LiveGrant, spec: SessionSpec) -> BoxFut<'a, Result<SessionHandle, FailureCode>>;
    fn send<'a>(&'a mut self, input: TurnInput) -> BoxFut<'a, Result<DeliveryAck, FailureCode>>;
    fn interrupt<'a>(&'a mut self, mode: InterruptMode) -> BoxFut<'a, Result<(), FailureCode>>;
    /// The canonical event vocabulary.
    fn events(&mut self) -> ExecEventStream;
    fn usage<'a>(&'a mut self) -> BoxFut<'a, UsageReport>;
    fn close<'a>(&'a mut self, how: Close) -> BoxFut<'a, SessionRecord>;
}
