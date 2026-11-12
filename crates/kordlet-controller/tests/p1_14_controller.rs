//! P1-14: the writer loop, `LiveState`, the bus, idempotency, panics, timers, the outbox and restarts.

mod p1_14_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use kordlet_controller::bus::StreamItem;
use kordlet_controller::startup::Extensions;
use kordlet_controller::writer_loop::SubmitError;
use kordlet_controller::{EphemeralFrame, LiveState};
use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::engine::Outbound;
use kordlet_domain::{Actor, Command, Rejection, Reply, Submission, View};
use kordlet_journal::{AsyncProjection, JournalError, Projection, ReadPool, Tx, TxError};
use kordlet_types::{Envelope, IndexArg};
use p1_14_support::*;
use proptest::prelude::*;
use serde_json::{Value, json};

fn script() -> Vec<Submission> {
    vec![
        cmd("test:worker:worker-1", json!(null)),
        cmd("test:step:job-1", json!({"run_id": "run-1", "status": "queued"})),
        cmd("test:step:job-2", json!({"run_id": "run-1", "status": "queued"})),
        cmd("test:step:job-1", json!({"status": "running"})),
        cmd("test:lease:job-1", json!({"attempt": 1})),
        cmd("test:renew:job-1", json!({"attempt": 1, "until": 123})),
        cmd("test:volatile:job-2", json!(3)),
        cmd("test:set:paused", json!(false)),
        cmd("test:step:job-3", json!({"run_id": "run-2", "status": "queued"})),
        cmd("test:step:job-1", json!({"status": "queued"})),
        cmd("test:worker:worker-2", json!(null)),
    ]
}

fn assert_live_matches(readers: &ReadPool, live: &LiveState) {
    assert_eq!(live.documents(), readers.all_entities().unwrap(), "documents");
    assert_eq!(live.leases(), readers.leases().unwrap(), "leases");
    let rebuilt = LiveState::rebuild(readers, kordlet_controller::live_state::declared_indexes()).unwrap();
    assert_eq!(
        rebuilt.documents(),
        live.documents(),
        "a rebuilt live state equals the running one"
    );
    assert_eq!(rebuilt.last_seq(), live.last_seq());
    for (index, args) in [
        ("step_status", vec![IndexArg::from("queued")]),
        ("step_status", vec![IndexArg::from("running")]),
        ("step_run", vec![IndexArg::from("run-1")]),
    ] {
        assert_eq!(
            live.query(index, &args),
            readers.by_index(index, &args).unwrap(),
            "{index}"
        );
        assert_eq!(
            rebuilt.query(index, &args),
            live.query(index, &args),
            "{index} after a rebuild"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_state_equals_the_projections_after_every_step() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal, clock.clone(), config(), Extensions::default());
    for sub in script() {
        ok(&h, sub).await;
        clock.advance(1_000_000);
        assert_live_matches(&readers, &h.live());
    }
    // The transaction view and the live state list the same documents in the same order.
    let Reply::V1(seen) = ok(&h, cmd("test:read", json!(null))).await else {
        panic!("a v1 reply")
    };
    let live = h.live();
    let queued: Vec<String> = live.queued_steps().iter().map(|s| s.id().to_string()).collect();
    let workers: Vec<String> = live.workers().iter().map(|w| w.id().to_string()).collect();
    assert_eq!(seen["queued"], json!(queued));
    assert_eq!(
        queued,
        ["job-1", "job-2", "job-3"],
        "job-1 keeps its table position after a requeue"
    );
    assert_eq!(seen["workers"], json!(workers));
    assert_eq!(live.lease("job-1").map(|l| l.lease_until_us), Some(123));
    assert_eq!(
        live.volatile(kordlet_domain::entities::step::KIND, "job-2", "polls"),
        Some(json!(3))
    );
    assert!(live.worker_seen("worker-1").is_some());
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_in_one_group_see_each_others_documents() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock, config(), Extensions::default());
    // Queued together: the writer is likely to put them in one group, and each must see the ones before it.
    let a = h.submit_detailed(cmd("test:worker:worker-9", json!(null)));
    let b = h.submit_detailed(cmd("test:step:job-9", json!({"run_id": "run-9", "status": "queued"})));
    let c = h.submit_detailed(cmd("test:read", json!(null)));
    let (a, b, c) = tokio::join!(a, b, c);
    a.unwrap();
    b.unwrap();
    let Ok(Reply::V1(seen)) = c else { panic!("a v1 reply") };
    assert_eq!(seen, json!({"queued": ["job-9"], "workers": ["worker-9"]}));
    h.shutdown().await;
}

async fn run_all(h: &kordlet_controller::Handle, subs: &[Submission]) {
    for sub in subs {
        ok(h, sub.clone()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_at_every_commit_boundary_loses_nothing_committed() {
    let all = script();
    // The uninterrupted run.
    let reference = {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at(T0);
        let journal = open_journal(dir.path(), clock.clone());
        let readers = journal.readers();
        let h = start(journal, clock, config(), Extensions::default());
        run_all(&h, &all).await;
        h.shutdown().await;
        (readers.all_entities().unwrap(), readers.leases().unwrap())
    };
    for k in 0..=all.len() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at(T0);
        let (docs, leases) = {
            let journal = open_journal(dir.path(), clock.clone());
            let readers = journal.readers();
            let h = start(journal, clock.clone(), config(), Extensions::default());
            run_all(&h, &all[..k]).await;
            let before = (h.live().documents(), h.live().leases());
            h.shutdown().await;
            drop(h);
            assert_eq!(before.0, readers.all_entities().unwrap());
            before
        };
        let journal = open_journal(dir.path(), clock.clone());
        let readers = journal.readers();
        let h = start(journal, clock, config(), Extensions::default());
        assert_eq!(h.live().documents(), docs, "restart after {k} commands: documents");
        assert_eq!(h.live().leases(), leases, "restart after {k} commands: leases");
        run_all(&h, &all[k..]).await;
        assert_eq!(
            readers.all_entities().unwrap(),
            reference.0,
            "after {k} commands and a restart"
        );
        assert_eq!(readers.leases().unwrap(), reference.1);
        assert_live_matches(&readers, &h.live());
        assert!(h.journal().verify_chain(None).is_ok());
        h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_command_leaves_no_events() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal, clock, config(), Extensions::default());
    ok(&h, cmd("test:set:a", json!(1))).await;
    let head = readers.head().unwrap();
    // The real decider refuses a setting that is not a poller's.
    let refused = h
        .submit(Submission::new(
            Command::System(SystemCmd::PollerSetting {
                key: "paused".into(),
                data: json!(true),
            }),
            Actor::new("owner"),
        ))
        .await;
    assert!(matches!(refused, Err(Rejection::BadRequest(_))), "{refused:?}");
    let unknown = h.submit(cmd("test:nothing", json!(null))).await;
    assert!(matches!(unknown, Err(Rejection::BadRequest(_))));
    assert_eq!(readers.head().unwrap(), head, "no event was appended");
    assert_eq!(h.live().last_seq(), head.map(|c| c.seq).unwrap_or(0));
    assert_eq!(h.live().setting("paused"), None);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_submissions_with_one_idempotency_key_return_the_same_reply() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal, clock, config(), Extensions::default());
    let first = ok(&h, cmd_idem("test:random", json!(null), "key-1")).await;
    let head = readers.head().unwrap();
    let again = ok(&h, cmd_idem("test:random", json!(null), "key-1")).await;
    assert_eq!(first, again, "the stored reply is replayed");
    assert_eq!(readers.head().unwrap(), head, "the replay wrote nothing");
    let other = h.submit(cmd_idem("test:set:x", json!(1), "key-1")).await;
    assert!(matches!(other, Err(Rejection::Conflict(_))), "{other:?}");
    // Without a key the command runs again and draws a new number.
    let fresh = ok(&h, cmd("test:random", json!(null))).await;
    assert_ne!(fresh, first);
    // The receipt survives a restart.
    h.shutdown().await;
    drop(h);
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock, config(), Extensions::default());
    assert_eq!(ok(&h, cmd_idem("test:random", json!(null), "key-1")).await, first);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_subscriber_is_told_to_resync_and_does_not_block_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let mut cfg = config();
    cfg.limits.bus.lag = 4;
    cfg.limits.bus.ring = 8;
    cfg.limits.bus.catch_up_batch = 3;
    let h = start(journal, clock, cfg, Extensions::default());
    ok(&h, cmd("test:set:start", json!(0))).await;
    let start_seq = h.live().last_seq();
    let mut slow = h.subscribe(start_seq);
    for n in 0..40 {
        // Every command commits although nobody reads the subscription.
        ok(&h, cmd("test:set:n", json!(n))).await;
    }
    let mut delivered = Vec::new();
    let resync = loop {
        match slow.next().await {
            Some(StreamItem::Event(e)) => delivered.push(e.seq),
            Some(StreamItem::Resync { last_seq }) => break last_seq,
            None => panic!("the stream ended without a resync"),
        }
    };
    assert!(delivered.len() < 40, "the slow subscriber did not get everything");
    assert_eq!(resync, delivered.last().copied().unwrap_or(start_seq));
    assert!(slow.next().await.is_none(), "the stream ends after the resync");
    // Resuming from the beginning catches up from the journal (the ring holds 8), in order, then goes live.
    let mut resumed = h.subscribe(0);
    let head = h.live().last_seq();
    let mut seqs = Vec::new();
    while seqs.len() < head as usize {
        match resumed.next().await {
            Some(StreamItem::Event(e)) => seqs.push(e.seq),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(seqs, (1..=head).collect::<Vec<_>>());
    ok(&h, cmd("test:set:live", json!(1))).await;
    assert!(matches!(resumed.next().await, Some(StreamItem::Event(e)) if e.seq == head + 1));
    // A per-viewer filter is applied at send time and the cursor still advances.
    let only_live = Arc::new(|e: &Envelope| e.stream == "settings:live");
    let mut filtered = h.subscribe(0).filter(only_live);
    assert!(matches!(filtered.next().await, Some(StreamItem::Event(e)) if e.seq == head + 1));
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscriber_catching_up_while_the_writer_commits_is_not_told_to_resync() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let mut cfg = config();
    cfg.limits.bus.lag = 4;
    cfg.limits.bus.ring = 8;
    cfg.limits.bus.catch_up_batch = 3;
    let h = start(journal, clock, cfg, Extensions::default());
    for n in 0..20 {
        ok(&h, cmd("test:set:before", json!(n))).await;
    }
    let mut catching_up = h.subscribe(0);
    assert!(matches!(catching_up.next().await, Some(StreamItem::Event(e)) if e.seq == 1));
    // Far more than the live channel holds commits while the subscriber is still reading old events.
    for n in 0..20 {
        ok(&h, cmd("test:set:during", json!(n))).await;
    }
    let head = h.live().last_seq();
    let mut seqs = vec![1];
    while seqs.len() < head as usize {
        match catching_up.next().await {
            Some(StreamItem::Event(e)) => seqs.push(e.seq),
            other => panic!("a catching-up subscriber got {other:?}"),
        }
    }
    assert_eq!(seqs, (1..=head).collect::<Vec<_>>());
    // Caught up: the subscriber now waits on the live channel, which must not hold the backlog against it.
    let (next, _) = tokio::join!(catching_up.next(), ok(&h, cmd("test:set:after", json!(1))));
    assert!(
        matches!(next, Some(StreamItem::Event(ref e)) if e.seq == head + 1),
        "{next:?}"
    );
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ephemeral_frames_fan_out_from_memory_only() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal, clock, config(), Extensions::default());
    let bus = h.ephemeral();
    let mut a = bus.subscribe();
    let mut b = bus.subscribe();
    let frame = EphemeralFrame {
        stream: "step:job-1".into(),
        payload: json!({"delta": "tok"}),
    };
    bus.send(frame.clone());
    assert_eq!(a.next().await, Some(frame.clone()));
    assert_eq!(b.next().await, Some(frame));
    assert!(readers.head().unwrap().is_none(), "nothing reached the journal");
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timers_fire_once_when_due_in_the_same_transaction_as_their_command() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock.clone(), config(), Extensions::default());
    ok(&h, cmd("test:timer:t-1", json!({"due": T0 + 10_000_000}))).await;
    assert_eq!(kordlet_controller::clock_driver::fire_due(&h).await, 0, "not due yet");
    clock.advance(10_000_000);
    let pass = kordlet_controller::clock_driver::pass(&h).await;
    assert_eq!(pass.fired, 1);
    assert_eq!(pass.tick, Ok(()));
    assert_eq!(h.live().setting("pinged"), Some(json!({"id": "t-1"})));
    assert_eq!(
        kordlet_controller::clock_driver::fire_due(&h).await,
        0,
        "a timer fires once"
    );
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_items_reach_their_service_after_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock, config(), Extensions::default());
    ok(&h, cmd("test:outbox:push", json!({"n": 1}))).await;
    let mut rx = h.outbox("push");
    ok(&h, cmd("test:outbox:push", json!({"n": 2}))).await;
    for n in [1, 2] {
        assert_eq!(
            rx.recv().await,
            Some(Outbound::Service {
                service: "push".into(),
                payload: json!({"n": n}),
            })
        );
    }
    h.shutdown().await;
}

struct Counting {
    seen: Arc<AtomicUsize>,
}

impl Projection for Counting {
    fn name(&self) -> &'static str {
        "counting"
    }
    fn apply(&mut self, _tx: &mut Tx<'_>, _e: &Envelope) -> Result<(), TxError> {
        self.seen.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Mirror {
    watermark: Arc<Mutex<i64>>,
    notify: Arc<tokio::sync::Notify>,
}

impl AsyncProjection for Mirror {
    fn name(&self) -> &'static str {
        "mirror"
    }
    fn watermark(&self) -> Result<i64, JournalError> {
        Ok(*self.watermark.lock().unwrap())
    }
    fn apply_batch(&mut self, events: &[Envelope], _read: &ReadPool) -> Result<i64, JournalError> {
        let last = events.last().map_or(0, |e| e.seq);
        *self.watermark.lock().unwrap() = last;
        self.notify.notify_waiters();
        Ok(last)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projections_see_every_event_and_async_projections_follow_from_their_watermark() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    // Events committed before the controller starts: the async projection catches up on them.
    {
        let h = start(journal.clone(), clock.clone(), config(), Extensions::default());
        ok(&h, cmd("test:set:a", json!(1))).await;
        ok(&h, cmd("test:set:b", json!(2))).await;
        h.shutdown().await;
    }
    let seen = Arc::new(AtomicUsize::new(0));
    let watermark = Arc::new(Mutex::new(1));
    let notify = Arc::new(tokio::sync::Notify::new());
    let ext = Extensions {
        services: Vec::new(),
        projections: vec![Box::new(Counting { seen: seen.clone() })],
        async_projections: vec![Box::new(Mirror {
            watermark: watermark.clone(),
            notify: notify.clone(),
        })],
    };
    let h = start(journal, clock, config(), ext);
    ok(&h, cmd("test:set:c", json!(3))).await;
    ok(&h, cmd("test:set:d", json!(4))).await;
    assert_eq!(
        seen.load(Ordering::SeqCst),
        2,
        "the projection saw the events of the two commands"
    );
    let head = h.live().last_seq();
    loop {
        let waiting = notify.notified();
        if *watermark.lock().unwrap() >= head {
            break;
        }
        waiting.await;
    }
    assert_eq!(*watermark.lock().unwrap(), head);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shut_down_controller_answers_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock, config(), Extensions::default());
    h.shutdown().await;
    assert_eq!(
        h.submit_detailed(cmd("test:set:a", json!(1))).await,
        Err(SubmitError::Unavailable)
    );
    assert_eq!(h.submit(cmd("test:set:a", json!(1))).await, Err(Rejection::RateLimited));
}

fn invariant_violations(readers: &ReadPool) -> usize {
    readers
        .events_after(0, 100_000)
        .unwrap()
        .iter()
        .filter(|e| e.kind == "system.invariant_violation")
        .count()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 12, .. ProptestConfig::default() })]

    /// A decider that panics rolls back, answers an internal error, records an invariant violation, and the next
    /// command commits.
    #[test]
    fn a_panicking_decider_rolls_back_and_the_next_command_commits(ops in proptest::collection::vec(any::<bool>(), 1..12)) {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let clock = ManualClock::at(T0);
            let journal = open_journal(dir.path(), clock.clone());
            let readers = journal.readers();
            let h = start(journal, clock, config(), Extensions::default());
            let mut panics = 0;
            let mut writes = 0;
            for (i, panic) in ops.iter().enumerate() {
                let docs = readers.all_entities().unwrap();
                if *panic {
                    let r = h.submit_detailed(cmd("test:panic", json!(null))).await;
                    assert_eq!(r, Err(SubmitError::Internal));
                    panics += 1;
                    assert_eq!(readers.all_entities().unwrap(), docs, "the panicking command changed nothing");
                } else {
                    ok(&h, cmd(&format!("test:set:k{i}"), json!(i))).await;
                    writes += 1;
                    assert_eq!(h.live().setting(&format!("k{i}")), Some(json!(i)));
                }
                assert_eq!(invariant_violations(&readers), panics);
            }
            // The last command after the last panic commits.
            ok(&h, cmd("test:set:after", json!(true))).await;
            assert_eq!(h.live().setting("after"), Some(json!(true)));
            assert_eq!(readers.all_entities().unwrap().len(), writes + 1);
            // The violations reached the bus and the live state too: nothing is missing in sequence.
            assert_eq!(h.live().last_seq(), readers.head().unwrap().map_or(0, |c| c.seq));
            let mut stream = h.subscribe(0);
            for seq in 1..=h.live().last_seq() {
                let item = stream.next().await;
                assert!(matches!(item, Some(StreamItem::Event(ref e)) if e.seq == seq), "{item:?}");
            }
            h.shutdown().await;
        });
    }
}

#[test]
fn the_verified_tail_accepts_an_intact_chain_of_any_length() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock);
    let readers = journal.readers();
    assert_eq!(
        kordlet_controller::startup::verify_tail(&readers, 16),
        Ok(()),
        "an empty journal verifies"
    );
    let w = journal.writer();
    for n in 0..5 {
        w.submit(move |tx| {
            let mut e = kordlet_domain::entities::settings::put("n", Value::from(n));
            e.actor = "system".into();
            tx.append(vec![e], kordlet_types::TsUs(T0))
        })
        .wait()
        .unwrap();
    }
    assert_eq!(kordlet_controller::startup::verify_tail(&readers, 2), Ok(()));
    assert_eq!(kordlet_controller::startup::verify_tail(&readers, 100), Ok(()));
}
