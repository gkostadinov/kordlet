//! Ingress: the one queue that feeds the writer.
//!
//! Every submission (owner action, worker report, timer firing, reactor output, admin command) goes through one
//! unbounded channel to a dedicated thread. The thread hands each to the journal's writer as a job and passes the
//! job's ticket to the post-commit stage in the same order, so the post-commit stage sees commits in the order the
//! writer made them. Submitting from many tasks at once therefore never reorders `LiveState` or the bus. The
//! caller's future only waits for an answer: dropping it does not stop the command or its post-commit work.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kordlet_domain::Submission;
use kordlet_journal::{Tx, TxError, WriterHandle};
use tokio::sync::{mpsc, oneshot};

use crate::writer_loop::{Engine, JobOutput, Pending, ReplyTx, SubmitError};

/// A job that runs on the writer thread without a decider: shell events, a redaction, a timer firing.
pub(crate) type ShellJob = Box<dyn FnOnce(&Engine, &mut Tx<'_>, u64) -> Result<JobOutput, TxError> + Send>;

pub(crate) enum Msg {
    Submit {
        sub: Submission,
        below_floor: bool,
        reply: Option<ReplyTx>,
    },
    Shell {
        job: ShellJob,
        below_floor: bool,
        reply: Option<ReplyTx>,
    },
    Stop,
}

/// The sending side of the ingress queue. Cloning is cheap.
#[derive(Clone)]
pub(crate) struct Ingress {
    tx: mpsc::UnboundedSender<Msg>,
}

impl Ingress {
    /// Starts the ingress thread; tickets go to `pending` in the order the writer receives the jobs.
    pub(crate) fn spawn(
        engine: Arc<Engine>,
        writer: WriterHandle,
        pending: mpsc::UnboundedSender<Pending>,
    ) -> std::io::Result<(Ingress, std::thread::JoinHandle<()>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let thread = std::thread::Builder::new()
            .name("kordlet-controller-ingress".into())
            .spawn(move || run(engine, writer, pending, rx))?;
        Ok((Ingress { tx }, thread))
    }

    /// Queues a submission. The answer arrives on the returned receiver after the commit and its post-commit work.
    pub(crate) fn submit(
        &self,
        sub: Submission,
        below_floor: bool,
    ) -> oneshot::Receiver<Result<JobOutput, SubmitError>> {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(Msg::Submit {
                sub,
                below_floor,
                reply: Some(reply),
            })
            .is_err()
        {
            // The receiver then answers a closed channel, which the caller reads as Unavailable.
        }
        rx
    }

    /// Queues a submission nobody waits for (reactor output, the start-up command, the clock's tick).
    pub(crate) fn submit_detached(&self, sub: Submission, below_floor: bool) {
        let _ = self.tx.send(Msg::Submit {
            sub,
            below_floor,
            reply: None,
        });
    }

    /// Queues a shell job.
    pub(crate) fn shell(&self, job: ShellJob, below_floor: bool) -> oneshot::Receiver<Result<JobOutput, SubmitError>> {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(Msg::Shell {
            job,
            below_floor,
            reply: Some(reply),
        });
        rx
    }

    /// Asks the thread to stop after the messages already queued.
    pub(crate) fn stop(&self) {
        let _ = self.tx.send(Msg::Stop);
    }
}

static JOBS: AtomicU64 = AtomicU64::new(1);

fn run(
    engine: Arc<Engine>,
    writer: WriterHandle,
    pending: mpsc::UnboundedSender<Pending>,
    mut rx: mpsc::UnboundedReceiver<Msg>,
) {
    while let Some(msg) = rx.blocking_recv() {
        let job = JOBS.fetch_add(1, Ordering::Relaxed);
        let (ticket, reply) = match msg {
            Msg::Stop => break,
            Msg::Submit {
                sub,
                below_floor,
                reply,
            } => {
                let engine = engine.clone();
                let run = move |tx: &mut Tx<'_>| crate::writer_loop::run_submission(&engine, tx, sub, job);
                let ticket = if below_floor {
                    writer.submit_below_floor(run)
                } else {
                    writer.submit(run)
                };
                (ticket, reply)
            }
            Msg::Shell {
                job: shell,
                below_floor,
                reply,
            } => {
                let engine = engine.clone();
                let run = move |tx: &mut Tx<'_>| shell(&engine, tx, job);
                let ticket = if below_floor {
                    writer.submit_below_floor(run)
                } else {
                    writer.submit(run)
                };
                (ticket, reply)
            }
        };
        if pending.send(Pending { job, ticket, reply }).is_err() {
            break;
        }
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
