//! P8-07 and P8-03: the resources service fires a human action's timeout and releases the leases it held through
//! the safe-release steps; a named step this release cannot run stops the resource instead; a hub lock's lease is
//! never swept.

mod p1_14_support;

use kordlet_controller::resources_svc::{RELEASE_STEP, pass_once};
use kordlet_controller::startup::Extensions;
use kordlet_domain::campaign::{Cmd as CampaignCmd, HUMAN_ACTION, HumanActionArgs};
use kordlet_domain::command::resource::{AcquireArgs, Cmd as ResourceCmd, Reply as ResourceReply};
use kordlet_domain::entities::resource::KIND as RESOURCE;
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_types::TsUs;
use p1_14_support::*;
use serde_json::{Value, json};

const SECOND: i64 = 1_000_000;

fn system(command: Command) -> Submission {
    Submission::new(command, Actor::system())
}

async fn lease_on(h: &kordlet_controller::Handle, resource: &str, holder: &str, ttl_s: i64) -> String {
    ok(
        h,
        system(Command::Resource(ResourceCmd::Define {
            id: resource.into(),
            kind: "exclusive".into(),
            capacity: 1.0,
        })),
    )
    .await;
    let by = if holder.starts_with("kordlet:") {
        "system"
    } else {
        holder
    };
    let reply = ok(
        h,
        Submission::new(
            Command::Resource(ResourceCmd::Acquire(Box::new(AcquireArgs {
                resource: resource.into(),
                holder: holder.into(),
                mode: "exclusive".into(),
                amount: 1.0,
                ttl_s,
                proof_sha256: None,
                epoch: 1,
                by: by.into(),
            }))),
            Actor::new(by),
        ),
    )
    .await;
    match reply {
        Reply::Resource(ResourceReply::Lease { lease_id, .. }) => lease_id,
        other => panic!("{other:?}"),
    }
}

async fn open_action(h: &kordlet_controller::Handle, id: &str, leases: Value, safe_release: &[&str]) {
    ok(
        h,
        Submission::new(
            Command::Campaign(CampaignCmd::OpenHumanAction(Box::new(HumanActionArgs {
                id: id.into(),
                campaign: "bench".into(),
                instruction: "Reconnect the bench cable".into(),
                evidence_expected: "A photo of the cable".into(),
                timeout_s: 60,
                leases: leases.as_array().cloned().unwrap_or_default(),
                safe_release: safe_release.iter().map(|s| s.to_string()).collect(),
            }))),
            Actor::new("owner"),
        ),
    )
    .await;
}

fn lease_of(h: &kordlet_controller::Handle, resource: &str, lease: &str) -> Value {
    h.live().entity(RESOURCE, resource).unwrap()["leases"][lease].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_out_human_action_releases_its_leases_and_a_step_without_an_executor_stops_the_resource() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock.clone(), config(), Extensions::default());
    ok(
        &h,
        Submission::new(
            Command::Campaign(CampaignCmd::Create {
                id: "bench".into(),
                objective: "Keep the bench green".into(),
                predicate: String::new(),
                invariants: vec![],
            }),
            Actor::new("owner"),
        ),
    )
    .await;
    let plain = lease_on(&h, "vm:plain", "kordlet:step-1:1", 3600).await;
    let named = lease_on(&h, "vm:named", "kordlet:step-2:1", 3600).await;
    open_action(
        &h,
        "act-plain",
        json!([{"resource": "vm:plain", "lease_id": plain}]),
        &[],
    )
    .await;
    open_action(
        &h,
        "act-named",
        json!([{"resource": "vm:named", "lease_id": named}]),
        &["restore the last healthy image"],
    )
    .await;

    // Before the deadline nothing happens.
    let early = pass_once(&h, TsUs(T0 + 30 * SECOND)).await;
    assert!(early.timed_out.is_empty() && early.submitted == 0, "{early:?}");

    // Past it: both time out and each lease gets its release hold.
    clock.advance(61 * SECOND);
    let first = pass_once(&h, kordlet_types::Clock::now(&*clock)).await;
    assert_eq!(
        first.timed_out,
        ["act-plain", "act-named"],
        "in the order they were opened"
    );
    assert_eq!(first.refused, 0, "{first:?}");
    for id in ["act-plain", "act-named"] {
        assert_eq!(h.live().entity(HUMAN_ACTION, id).unwrap()["status"], "timed_out");
    }
    assert_eq!(
        lease_of(&h, "vm:plain", &plain)["hold"]["safe_release"],
        json!([RELEASE_STEP])
    );
    assert_eq!(lease_of(&h, "vm:plain", &plain)["state"], "active");

    // Asked again at once: everything is already under its release, so nothing more is submitted.
    let again = pass_once(&h, kordlet_types::Clock::now(&*clock)).await;
    assert!(again.timed_out.is_empty() && again.submitted == 0, "{again:?}");

    // Once the holds lapse: the plain lease is released, the named step has no executor and stops its resource.
    clock.advance(2 * SECOND);
    let second = pass_once(&h, kordlet_types::Clock::now(&*clock)).await;
    assert_eq!(second.refused, 0, "{second:?}");
    assert_eq!(lease_of(&h, "vm:plain", &plain)["state"], "released");
    assert_eq!(
        lease_of(&h, "vm:named", &named)["state"],
        "active",
        "never released silently"
    );
    let stopped = h.live().entity(RESOURCE, "vm:named").unwrap()["stopped"].clone();
    assert!(stopped.as_str().is_some_and(|r| r.contains("no executor")), "{stopped}");
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweep_expires_a_kordlet_lease_but_never_a_hub_lock() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock.clone(), config(), Extensions::default());
    let hub = format!("hub.{}", "3c".repeat(32));
    let hub_lease = lease_on(&h, &hub, "external:agent-1", 60).await;
    let ours = lease_on(&h, "vm:lab", "kordlet:step-1:1", 60).await;
    let other = lease_on(&h, "vm:other", "external:session-9", 60).await;
    clock.advance(120 * SECOND);
    let pass = pass_once(&h, kordlet_types::Clock::now(&*clock)).await;
    assert_eq!(pass.refused, 0, "{pass:?}");
    assert_eq!(
        lease_of(&h, &hub, &hub_lease)["state"],
        "active",
        "a hub lock is the hub's"
    );
    assert_eq!(lease_of(&h, "vm:lab", &ours)["state"], "expired_unreleased");
    assert_eq!(lease_of(&h, "vm:other", &other)["state"], "expired_unreleased");
    // The next pass lists the external holder's expired lease for the owner, and never the hub lock.
    let next = pass_once(&h, kordlet_types::Clock::now(&*clock)).await;
    assert_eq!(next.owner_items.len(), 1, "{next:?}");
    assert_eq!(next.owner_items[0].resource, "vm:other");
    h.shutdown().await;
}
