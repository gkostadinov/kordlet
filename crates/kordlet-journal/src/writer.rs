//! The single writer thread and the tickets that wait for its group commits.
//!
//! One dedicated OS thread owns the only read-write connection to `journal.db`. Jobs arrive over a bounded channel.
//! The thread takes up to 64 jobs, or as many as arrive within 3 ms of the first, into one immediate transaction
//! (group commit amortises the fsync of `synchronous=FULL`). Each job runs in its own savepoint under
//! `catch_unwind`: an error rolls back that job alone; a panic rolls it back, answers `TxError::Internal`, records a
//! `system.invariant_violation` event and leaves the writer running. Registered projections see each job's events
//! inside the job's savepoint. Before committing, the writer stamps `meta.last_alive_us` and records the chain head;
//! when idle it stamps at least every 5 s. Below the free-space floor a job is refused with `LowDisk` (unless it was
//! submitted with `submit_below_floor`) and the reserve stays; a real `SQLITE_FULL` releases the reserve and fails
//! the batch with `DiskFull`.
//! Tickets complete only after the commit, so a caller never sees a value that could still roll back.

use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kordlet_types::events::system::{InvariantViolation, SystemEvent};
use kordlet_types::{Envelope, Event, NewEvent};
use rusqlite::Connection;

use crate::db::{JournalError, Shared};
use crate::tx::{Projection, Tx, TxError};

/// Group commit limits.
#[derive(Debug, Clone)]
pub struct GroupCommit {
    /// Most jobs in one transaction (64).
    pub max_jobs: usize,
    /// How long the writer waits for more jobs after the first (3 ms).
    pub max_wait: Duration,
    /// Longest idle time before the writer stamps `meta.last_alive_us` on its own (5 s).
    pub alive_interval: Duration,
    /// Capacity of the job queue; `submit` blocks while it is full.
    pub queue: usize,
}

impl Default for GroupCommit {
    fn default() -> Self {
        GroupCommit {
            max_jobs: 64,
            max_wait: Duration::from_millis(3),
            alive_interval: Duration::from_secs(5),
            queue: 4096,
        }
    }
}

type Value = Box<dyn Any + Send>;
type RunFn = Box<dyn FnOnce(&mut Tx<'_>) -> Result<Value, TxError> + Send>;

/// Completes a ticket; when dropped without completing (the writer stopped first) it answers `WriterGone`.
trait Complete: Send {
    fn complete(self: Box<Self>, result: Result<(Value, Vec<Envelope>), TxError>);
}

struct Slot<R> {
    state: Mutex<SlotState<R>>,
    ready: Condvar,
}

struct SlotState<R> {
    result: Option<Result<Committed<R>, TxError>>,
    waker: Option<Waker>,
}

impl<R> Slot<R> {
    fn new() -> Arc<Self> {
        Arc::new(Slot {
            state: Mutex::new(SlotState {
                result: None,
                waker: None,
            }),
            ready: Condvar::new(),
        })
    }

    fn set(&self, result: Result<Committed<R>, TxError>) {
        let waker = {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if s.result.is_some() {
                return;
            }
            s.result = Some(result);
            s.waker.take()
        };
        self.ready.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

struct Completer<R> {
    slot: Option<Arc<Slot<R>>>,
}

impl<R: Send + 'static> Complete for Completer<R> {
    fn complete(mut self: Box<Self>, result: Result<(Value, Vec<Envelope>), TxError>) {
        if let Some(slot) = self.slot.take() {
            let r = result.and_then(|(v, events)| match v.downcast::<R>() {
                Ok(value) => Ok(Committed { value: *value, events }),
                Err(_) => Err(TxError::Internal),
            });
            slot.set(r);
        }
    }
}

impl<R> Drop for Completer<R> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.set(Err(TxError::WriterGone));
        }
    }
}

struct Job {
    run: RunFn,
    done: Box<dyn Complete>,
    /// Runs even below the free-space floor (the job that journals the degraded mode).
    below_floor: bool,
}

enum Msg {
    Job(Job),
    Projection(Box<dyn Projection>),
    /// Stamp `meta.last_alive_us` now, as the idle timeout does, and answer when it committed.
    Idle(Box<dyn Complete>),
    Stop,
}

/// A handle on the writer thread; cloning it is cheap.
#[derive(Clone)]
pub struct WriterHandle {
    tx: SyncSender<Msg>,
}

impl std::fmt::Debug for WriterHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriterHandle").finish_non_exhaustive()
    }
}

impl WriterHandle {
    /// Runs a job on the writer thread, in a savepoint of the group transaction.
    ///
    /// Below the free-space floor the job is refused with `TxError::LowDisk { free, floor }`.
    pub fn submit<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Tx<'_>) -> Result<R, TxError> + Send + 'static,
    ) -> Ticket<R> {
        self.submit_job(job, false)
    }

    /// Like `submit`, but the job runs even below the free-space floor. It is meant for the few jobs that must be
    /// journaled on a nearly full disk, such as `system.degraded{disk_full}`; a real full disk still fails it.
    pub fn submit_below_floor<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Tx<'_>) -> Result<R, TxError> + Send + 'static,
    ) -> Ticket<R> {
        self.submit_job(job, true)
    }

    fn submit_job<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Tx<'_>) -> Result<R, TxError> + Send + 'static,
        below_floor: bool,
    ) -> Ticket<R> {
        let slot = Slot::new();
        let msg = Msg::Job(Job {
            run: Box::new(move |tx| job(tx).map(|v| Box::new(v) as Value)),
            done: Box::new(Completer {
                slot: Some(slot.clone()),
            }),
            below_floor,
        });
        // A failed send drops the job, whose completer answers WriterGone.
        let _ = self.tx.send(msg);
        Ticket { slot }
    }

    /// Stamps `meta.last_alive_us` (and the chain head) in a commit of its own, as the writer does when it has been
    /// idle for `GroupCommit::alive_interval`; the ticket completes after that commit.
    pub fn stamp_alive(&self) -> Ticket<()> {
        let slot = Slot::new();
        let _ = self.tx.send(Msg::Idle(Box::new(Completer {
            slot: Some(slot.clone()),
        })));
        Ticket { slot }
    }

    /// Registers a projection; it sees the events of every job submitted after this call.
    pub fn register_projection(&self, p: Box<dyn Projection>) -> Result<(), JournalError> {
        self.tx.send(Msg::Projection(p)).map_err(|_| JournalError::WriterGone)
    }

    /// Asks the writer to stop after the jobs already queued.
    /// When `block` is false and the queue is full the request is dropped; the writer then stops once every handle
    /// is gone.
    pub(crate) fn stop(&self, block: bool) {
        match self.tx.try_send(Msg::Stop) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(m)) => {
                if block {
                    let _ = self.tx.send(m);
                }
            }
        }
    }
}

/// What a committed job returned and the events it appended.
#[derive(Debug)]
pub struct Committed<R> {
    pub value: R,
    pub events: Vec<Envelope>,
}

/// A submitted job: a future of its commit, which can also be waited for synchronously.
pub struct Ticket<R> {
    slot: Arc<Slot<R>>,
}

impl<R> Ticket<R> {
    /// Blocks until the job's group commit.
    pub fn wait(self) -> Result<Committed<R>, TxError> {
        let mut s = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(r) = s.result.take() {
                return r;
            }
            s = self.slot.ready.wait(s).unwrap_or_else(|p| p.into_inner());
        }
    }
}

impl<R> Future for Ticket<R> {
    type Output = Result<Committed<R>, TxError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut s = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
        match s.result.take() {
            Some(r) => Poll::Ready(r),
            None => {
                s.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// Starts the writer thread on a migrated read-write connection.
pub(crate) fn spawn(
    conn: Connection,
    shared: Arc<Shared>,
    group: GroupCommit,
) -> Result<(WriterHandle, JoinHandle<()>), JournalError> {
    let (tx, rx) = sync_channel(group.queue.max(1));
    let thread = std::thread::Builder::new()
        .name("kordlet-journal-writer".into())
        .spawn(move || Writer::new(conn, shared, group).run(rx))?;
    Ok((WriterHandle { tx }, thread))
}

struct Writer {
    conn: Connection,
    shared: Arc<Shared>,
    group: GroupCommit,
    projections: Vec<Box<dyn Projection>>,
}

/// One job's outcome before the commit.
type Outcome = Result<(Value, Vec<Envelope>), TxError>;

impl Writer {
    fn new(conn: Connection, shared: Arc<Shared>, group: GroupCommit) -> Self {
        Writer {
            conn,
            shared,
            group,
            projections: Vec::new(),
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        let mut stopping = false;
        while !stopping {
            let first = match rx.recv_timeout(self.group.alive_interval) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    let _ = self.commit_batch(Vec::new());
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut jobs = Vec::new();
            let mut acks = Vec::new();
            stopping = self.take(first, &mut jobs, &mut acks);
            let deadline = Instant::now() + self.group.max_wait;
            while !stopping && jobs.len() < self.group.max_jobs.max(1) {
                let left = deadline.saturating_duration_since(Instant::now());
                let next = if left.is_zero() {
                    match rx.try_recv() {
                        Ok(m) => m,
                        Err(_) => break,
                    }
                } else {
                    match rx.recv_timeout(left) {
                        Ok(m) => m,
                        Err(_) => break,
                    }
                };
                stopping = self.take(next, &mut jobs, &mut acks);
            }
            if !jobs.is_empty() || !acks.is_empty() {
                let committed = self.commit_batch(jobs);
                for a in acks {
                    a.complete(committed.clone().map(|()| (Box::new(()) as Value, Vec::new())));
                }
            }
        }
        // Answer anything still queued after a stop.
        while let Ok(m) = rx.try_recv() {
            drop(m);
        }
    }

    /// Sorts one message; returns true for a stop.
    fn take(&mut self, m: Msg, jobs: &mut Vec<Job>, acks: &mut Vec<Box<dyn Complete>>) -> bool {
        match m {
            Msg::Job(j) => {
                jobs.push(j);
                false
            }
            Msg::Idle(a) => {
                acks.push(a);
                false
            }
            Msg::Projection(p) => {
                self.projections.push(p);
                false
            }
            Msg::Stop => true,
        }
    }

    fn exec(&self, sql: &str) -> Result<(), TxError> {
        self.conn.execute_batch(sql).map_err(TxError::from)
    }

    /// Runs one group: every job in its savepoint, then the stamps, then one commit. Answers whether the group
    /// transaction committed.
    fn commit_batch(&mut self, jobs: Vec<Job>) -> Result<(), TxError> {
        let mut jobs = jobs;
        let floor = self.shared.min_free_bytes;
        if !jobs.is_empty()
            && let Some(Ok(free)) = crate::reserve::free_bytes(&self.shared.dir, self.shared.free_bytes)
            && free < floor
        {
            // Under the floor, not out of space: refuse new work with the numbers and keep the reserve.
            tracing::warn!(free, floor, "free space is below the journal's floor; refusing jobs");
            let (keep, refuse): (Vec<Job>, Vec<Job>) = jobs.into_iter().partition(|j| j.below_floor);
            for j in refuse {
                j.done.complete(Err(TxError::LowDisk { free, floor }));
            }
            jobs = keep;
        }
        if let Err(e) = self.exec("BEGIN IMMEDIATE") {
            self.fail_all(jobs, e.clone());
            return Err(e);
        }
        let mut results: Vec<(Box<dyn Complete>, Outcome)> = Vec::with_capacity(jobs.len());
        let mut aborted: Option<TxError> = None;
        let mut jobs = jobs.into_iter();
        for job in jobs.by_ref() {
            match self.run_job(job.run) {
                Ok(outcome) => results.push((job.done, outcome)),
                Err(e) => {
                    // The savepoint machinery itself failed: the whole group rolls back.
                    results.push((job.done, Err(e.clone())));
                    aborted = Some(e);
                    break;
                }
            }
        }
        let commit = match aborted {
            Some(e) => Err(e),
            None => self.finish(),
        };
        match commit {
            Ok(()) => {
                for (done, outcome) in results {
                    done.complete(outcome);
                }
                Ok(())
            }
            Err(e) => {
                let _ = self.exec("ROLLBACK");
                if e == TxError::DiskFull {
                    self.shared.on_disk_full();
                }
                for (done, outcome) in results {
                    done.complete(match outcome {
                        Ok(_) => Err(e.clone()),
                        Err(own) => Err(own),
                    });
                }
                for job in jobs {
                    job.done.complete(Err(e.clone()));
                }
                Err(e)
            }
        }
    }

    fn fail_all(&self, jobs: Vec<Job>, e: TxError) {
        if e == TxError::DiskFull {
            self.shared.on_disk_full();
        }
        for j in jobs {
            j.done.complete(Err(e.clone()));
        }
    }

    /// Stamps last-alive and the chain head, then commits.
    fn finish(&self) -> Result<(), TxError> {
        crate::lease_state::stamp_alive(&self.conn, self.shared.now())?;
        crate::chain::record_head(&self.conn, self.shared.head_key.as_deref())?;
        self.exec("COMMIT")
    }

    /// Runs one job in a savepoint. The outer `Err` means the savepoint itself failed.
    fn run_job(&mut self, run: RunFn) -> Result<Outcome, TxError> {
        self.exec("SAVEPOINT job")?;
        let conn = &self.conn;
        let shared: &Shared = &self.shared;
        let projections = &mut self.projections;
        let caught = catch_unwind(AssertUnwindSafe(|| {
            let mut tx = Tx::new(conn, shared);
            let value = run(&mut tx)?;
            let events = tx.take_appended();
            for e in &events {
                for p in projections.iter_mut() {
                    p.apply(&mut tx, e)?;
                }
            }
            // A projection may not append; anything it did append is ignored by the caller but kept in the chain.
            let mut events = events;
            events.extend(tx.take_appended());
            Ok::<_, TxError>((value, events))
        }));
        match caught {
            Ok(Ok(done)) => {
                self.exec("RELEASE job")?;
                Ok(Ok(done))
            }
            Ok(Err(e)) => {
                // Some errors (a full disk among them) make SQLite roll back the whole transaction.
                if self.conn.is_autocommit() || e == TxError::DiskFull {
                    return Err(e);
                }
                self.exec("ROLLBACK TO job")?;
                self.exec("RELEASE job")?;
                Ok(Err(e))
            }
            Err(panic) => {
                if self.conn.is_autocommit() {
                    self.record_panic_outside();
                    return Err(TxError::Internal);
                }
                self.exec("ROLLBACK TO job")?;
                self.exec("RELEASE job")?;
                self.record_panic(panic.as_ref());
                Ok(Err(TxError::Internal))
            }
        }
    }

    /// A panicking job whose transaction SQLite already rolled back: the group fails, and the violation is logged.
    fn record_panic_outside(&self) {
        tracing::error!("a journal writer job panicked after its transaction was rolled back");
    }

    /// Records a panicking job as an invariant violation, in its own savepoint. The panic message is not recorded:
    /// it could carry anything the job held.
    fn record_panic(&self, _panic: &(dyn Any + Send)) {
        tracing::error!("a journal writer job panicked; it was rolled back");
        if self.exec("SAVEPOINT violation").is_err() {
            return;
        }
        let event = NewEvent {
            stream: "system:invariants".into(),
            event: Event::System(SystemEvent::InvariantViolation(InvariantViolation {
                invariant: "writer_job_panicked".into(),
                subject: None,
                detail: serde_json::Map::new(),
            })),
            actor: "system".into(),
            cause: None,
            corr: None,
        };
        let mut tx = Tx::new(&self.conn, &self.shared);
        let ok = tx.append(vec![event], self.shared.now()).is_ok();
        let _ = self.exec(if ok {
            "RELEASE violation"
        } else {
            "ROLLBACK TO violation"
        });
        if !ok {
            let _ = self.exec("RELEASE violation");
        }
    }
}
