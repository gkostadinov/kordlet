//! The single writer thread and the tickets that wait for its group commits.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};

use kordlet_types::Envelope;

use crate::tx::{Tx, TxError};

/// A handle on the writer thread; cloning it is cheap.
#[derive(Clone)]
pub struct WriterHandle;

impl WriterHandle {
    /// Runs a job on the writer thread, in a savepoint of the group transaction.
    #[allow(unused)]
    pub fn submit<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Tx<'_>) -> Result<R, TxError> + Send + 'static,
    ) -> Ticket<R> {
        todo!()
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
    _result: PhantomData<R>,
}

impl<R> Ticket<R> {
    /// Blocks until the job's group commit.
    #[allow(unused)]
    pub fn wait(self) -> Result<Committed<R>, TxError> {
        todo!()
    }
}

impl<R> Future for Ticket<R> {
    type Output = Result<Committed<R>, TxError>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        todo!()
    }
}
