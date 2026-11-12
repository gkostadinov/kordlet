//! Starting the controller: configuration, extensions, the handle and the services.

use std::any::Any;
use std::sync::Arc;

use kordlet_domain::{Rejection, Reply, Submission};
use kordlet_journal::{AsyncProjection, Journal, Projection};
use kordlet_kit::Kit;
use kordlet_net::LiveGrant;
use kordlet_types::{BoxFut, Clock};

use crate::bus::{EphemeralBus, EventStream};
use crate::live_state::LiveState;

/// Controller configuration: the domain configuration plus listeners, data paths and limits.
#[derive(Debug, Clone)]
pub struct Config {
    pub domain: kordlet_domain::config::Config,
}

/// What the binary hands to `start` beyond the controller's own parts.
pub struct Extensions {
    pub services: Vec<ServiceFactory>,
    pub projections: Vec<Box<dyn Projection>>,
    pub async_projections: Vec<Box<dyn AsyncProjection>>,
}

/// What a service may use.
pub struct ServiceDeps {
    pub handle: Handle,
    pub config: Arc<Config>,
    pub clock: Arc<dyn Clock>,
    pub grant: LiveGrant,
    pub kit: Arc<Kit>,
}

/// Starts a service, or returns `None` when it has nothing to run.
pub type ServiceFactory = fn(&ServiceDeps) -> Option<ServiceHandle>;

/// A running service.
pub struct ServiceHandle {
    pub name: &'static str,
    /// The service's shared state, for example an index that the API reads.
    pub state: Option<Arc<dyn Any + Send + Sync>>,
    pub task: tokio::task::JoinHandle<()>,
}

/// The only way other crates reach the controller. Cloneable.
#[derive(Clone)]
pub struct Handle;

#[allow(unused)]
impl Handle {
    /// Submits a command to the single writer.
    pub fn submit(&self, sub: Submission) -> BoxFut<'static, Result<Reply, Rejection>> {
        todo!()
    }

    /// Events after a sequence number, then live; yields a resync when too far behind.
    pub fn subscribe(&self, after_seq: i64) -> EventStream {
        todo!()
    }

    /// The derived live state; read-only.
    pub fn live(&self) -> Arc<LiveState> {
        todo!()
    }

    /// The journal.
    pub fn journal(&self) -> &Journal {
        todo!()
    }

    /// In-memory frames that are never written to the database.
    pub fn ephemeral(&self) -> EphemeralBus {
        todo!()
    }

    /// A service's shared state by name.
    pub fn service_state(&self, name: &'static str) -> Option<Arc<dyn Any + Send + Sync>> {
        todo!()
    }
}

/// Starts the controller.
#[allow(unused)]
pub fn start(
    cfg: Config,
    journal: Journal,
    kit: Kit,
    clock: Arc<dyn Clock>,
    grant: LiveGrant,
    ext: Extensions,
) -> Handle {
    todo!()
}

/// Runs the factory of every service module of this crate and then the ones the binary handed in.
pub fn start_services(deps: &ServiceDeps, ext: &[ServiceFactory]) -> Vec<ServiceHandle> {
    crate::services()
        .into_iter()
        .chain(ext.iter().copied())
        .filter_map(|factory| factory(deps))
        .collect()
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
