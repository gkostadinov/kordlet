//! Ingress: the one queue that feeds the writer.
//!
//! Every submission (owner action, worker report, timer firing, reactor output, admin command) goes through one
//! channel to a dedicated thread. The queue is bounded for callers: at most `Limits::ingress_queue` submissions
//! through `Handle::submit` may wait for their commit and post-commit work at once, and one more is refused with
//! `SubmitError::Overloaded` (v1's 429) instead of growing memory. The controller's own work (the clock's tick,
//! timer firings, reactor output, shell jobs) is not counted, so overload never starves recovery; it is bounded by
//! what the counted submissions and the clock produce. The thread hands each to the journal's writer as a job and passes the
//! job's ticket to the post-commit stage in the same order, so the post-commit stage sees commits in the order the
//! writer made them. Submitting from many tasks at once therefore never reorders `LiveState` or the bus. The
//! caller's future only waits for an answer: dropping it does not stop the command or its post-commit work.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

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
        counted: bool,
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
    queued: Arc<AtomicUsize>,
    cap: usize,
}

impl Ingress {
    /// Starts the ingress thread; tickets go to `pending` in the order the writer receives the jobs.
    pub(crate) fn spawn(
        engine: Arc<Engine>,
        writer: WriterHandle,
        pending: mpsc::UnboundedSender<Pending>,
        cap: usize,
    ) -> std::io::Result<(Ingress, std::thread::JoinHandle<()>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let thread = std::thread::Builder::new()
            .name("kordlet-controller-ingress".into())
            .spawn(move || run(engine, writer, pending, rx))?;
        Ok((
            Ingress {
                tx,
                queued: Arc::new(AtomicUsize::new(0)),
                cap: cap.max(1),
            },
            thread,
        ))
    }

    /// Queues a caller's submission, or refuses it when `cap` submissions are already waiting. The answer arrives
    /// on the returned receiver after the commit and its post-commit work.
    pub(crate) fn submit(
        &self,
        sub: Submission,
        below_floor: bool,
    ) -> Result<oneshot::Receiver<Result<JobOutput, SubmitError>>, SubmitError> {
        let before = self.queued.fetch_add(1, Ordering::SeqCst);
        if before >= self.cap {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            return Err(SubmitError::Overloaded { queued: before });
        }
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(Msg::Submit {
                sub,
                below_floor,
                reply: Some(reply),
                counted: true,
            })
            .is_err()
        {
            // The receiver then answers a closed channel, which the caller reads as Unavailable.
            self.queued.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(rx)
    }

    /// A counted submission finished its post-commit work (or was dropped).
    pub(crate) fn settled(&self) {
        let _ = self
            .queued
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
    }

    /// Caller submissions waiting for their commit and post-commit work.
    pub(crate) fn queued(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }

    /// Queues a submission nobody waits for (reactor output, the start-up command, the clock's tick).
    pub(crate) fn submit_detached(&self, sub: Submission, below_floor: bool) {
        let _ = self.tx.send(Msg::Submit {
            sub,
            below_floor,
            reply: None,
            counted: false,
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
        let (ticket, reply, counted) = match msg {
            Msg::Stop => break,
            Msg::Submit {
                sub,
                below_floor,
                reply,
                counted,
            } => {
                let engine = engine.clone();
                let run = move |tx: &mut Tx<'_>| crate::writer_loop::run_submission(&engine, tx, sub, job);
                let ticket = if below_floor {
                    writer.submit_below_floor(run)
                } else {
                    writer.submit(run)
                };
                (ticket, reply, counted)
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
                (ticket, reply, false)
            }
        };
        if pending
            .send(Pending {
                job,
                ticket,
                reply,
                counted,
            })
            .is_err()
        {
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
