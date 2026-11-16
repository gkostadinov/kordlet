//! The shell around the domain: ingress, writer loop, bus, timers, live state, reactor and services.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod accounts_svc;
pub mod admin_sock;
pub mod approvals_svc;
pub mod bus;
pub mod clock_driver;
pub mod concierge;
pub mod consolidator;
pub mod disk_guard;
pub mod fx_sessions;
pub mod github;
pub mod hub_intake;
pub mod hub_svc;
pub mod ingress;
pub mod landing_svc;
pub mod link_svc;
pub mod live_state;
pub mod memory_svc;
pub mod model_calls;
pub mod objectives;
pub mod private_history;
pub mod probe_svc;
pub mod push;
pub mod reactor;
pub mod release;
pub mod resources_svc;
pub mod retention_svc;
pub mod router_choice;
pub mod sentinel_proto;
pub mod session_history;
pub mod session_svc;
pub mod startup;
pub mod timers;
pub mod tx_view;
pub mod watchdog;
pub mod writer_loop;

pub use bus::{EphemeralBus, EphemeralFrame, EphemeralStream, EventStream};
pub use live_state::LiveState;
pub use startup::{Config, Extensions, Handle, ServiceDeps, ServiceFactory, ServiceHandle, start, start_services};

/// Registration point: every projection this crate contributes, collected from its modules.
pub fn projections() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(startup::projection());
    all.extend(ingress::projection());
    all.extend(writer_loop::projection());
    all.extend(tx_view::projection());
    all.extend(bus::projection());
    all.extend(timers::projection());
    all.extend(clock_driver::projection());
    all.extend(live_state::projection());
    all.extend(reactor::projection());
    all.extend(session_history::projection());
    all.extend(private_history::projection());
    all.extend(hub_intake::projection());
    all.extend(router_choice::projection());
    all.extend(github::projection());
    all.extend(push::projection());
    all.extend(sentinel_proto::projection());
    all.extend(release::projection());
    all.extend(landing_svc::projection());
    all.extend(probe_svc::projection());
    all.extend(accounts_svc::projection());
    all.extend(concierge::projection());
    all.extend(consolidator::projection());
    all.extend(approvals_svc::projection());
    all.extend(resources_svc::projection());
    all.extend(link_svc::projection());
    all.extend(session_svc::projection());
    all.extend(watchdog::projection());
    all.extend(retention_svc::projection());
    all.extend(objectives::projection());
    all.extend(memory_svc::projection());
    all.extend(model_calls::projection());
    all.extend(hub_svc::projection());
    all.extend(admin_sock::projection());
    all.extend(disk_guard::projection());
    all.extend(fx_sessions::projection());
    all
}

/// Registration point: every projection with its own database this crate contributes.
pub fn async_projections() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(startup::async_projection());
    all.extend(ingress::async_projection());
    all.extend(writer_loop::async_projection());
    all.extend(tx_view::async_projection());
    all.extend(bus::async_projection());
    all.extend(timers::async_projection());
    all.extend(clock_driver::async_projection());
    all.extend(live_state::async_projection());
    all.extend(reactor::async_projection());
    all.extend(session_history::async_projection());
    all.extend(private_history::async_projection());
    all.extend(hub_intake::async_projection());
    all.extend(router_choice::async_projection());
    all.extend(github::async_projection());
    all.extend(push::async_projection());
    all.extend(sentinel_proto::async_projection());
    all.extend(release::async_projection());
    all.extend(landing_svc::async_projection());
    all.extend(probe_svc::async_projection());
    all.extend(accounts_svc::async_projection());
    all.extend(concierge::async_projection());
    all.extend(consolidator::async_projection());
    all.extend(approvals_svc::async_projection());
    all.extend(resources_svc::async_projection());
    all.extend(link_svc::async_projection());
    all.extend(session_svc::async_projection());
    all.extend(watchdog::async_projection());
    all.extend(retention_svc::async_projection());
    all.extend(objectives::async_projection());
    all.extend(memory_svc::async_projection());
    all.extend(model_calls::async_projection());
    all.extend(hub_svc::async_projection());
    all.extend(admin_sock::async_projection());
    all.extend(disk_guard::async_projection());
    all.extend(fx_sessions::async_projection());
    all
}

/// Registration point: the factory of every service module of this crate.
pub fn services() -> Vec<ServiceFactory> {
    vec![
        admin_sock::service,
        session_history::service,
        private_history::service,
        hub_intake::service,
        router_choice::service,
        github::service,
        push::service,
        sentinel_proto::service,
        release::service,
        landing_svc::service,
        probe_svc::service,
        accounts_svc::service,
        concierge::service,
        approvals_svc::service,
        resources_svc::service,
        link_svc::service,
        session_svc::service,
        watchdog::service,
        retention_svc::service,
        objectives::service,
        memory_svc::service,
        model_calls::service,
        hub_svc::service,
        fx_sessions::service,
    ]
}
