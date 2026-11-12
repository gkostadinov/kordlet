//! P1-14: the firing contract of timers, the clock's failure, redaction of the bus ring, the reactor's loop guard,
//! a tampered chain tail, a restart after a kill, and the bounded ingress.

mod p1_14_support;

use std::time::Duration;

use kordlet_controller::bus::StreamItem;
use kordlet_controller::clock_driver::{self, CLOCK_FAILED};
use kordlet_controller::startup::{Extensions, StartOptions};
use kordlet_controller::writer_loop::SubmitError;
use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::engine::Decision;
use kordlet_domain::{Command, Ctx, Rejection, Submission, View};
use kordlet_journal::ReadPool;
use kordlet_types::{Clock, Envelope, Flags, TsUs};
use p1_14_support::*;
use serde_json::{Value, json};

fn violations(readers: &ReadPool) -> Vec<Envelope> {
    readers
        .events_after(0, 100_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "system.invariant_violation")
        .collect()
}

fn timer_cmd(id: &str, due: i64, kind: &str, payload: Value) -> Submission {
    cmd(
        &format!("test:timer:{id}"),
        json!({"due": due, "kind": kind, "payload": payload}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_that_re_arms_itself_stays_due_at_its_new_time() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal, clock.clone(), config(), Extensions::default());
    let next = T0 + 30_000_000;
    ok(
        &h,
        timer_cmd("t-r", T0 + 10_000_000, "test.rearm", json!({"next": next})),
    )
    .await;
    clock.advance(10_000_000);
    assert_eq!(clock_driver::fire_due(&h).await, 1);
    assert_eq!(h.live().setting("rearmed"), Some(json!("t-r")));
    assert_eq!(clock_driver::fire_due(&h).await, 0, "not due again before its new time");
    let at_new = readers.due_timers(TsUs(next)).unwrap();
    assert_eq!(
        at_new.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["t-r"],
        "the re-armed timer is due at its new time"
    );
    clock.advance(20_000_000);
    assert_eq!(clock_driver::fire_due(&h).await, 1);
    assert_eq!(h.live().setting("pinged"), Some(json!({"id": "t-r"})));
    assert!(readers.due_timers(TsUs(next + 1)).unwrap().is_empty());
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_that_cancels_itself_fires_once_and_its_events_commit() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal, clock.clone(), config(), Extensions::default());
    ok(&h, timer_cmd("t-c", T0 + 1_000_000, "test.cancel", json!({}))).await;
    clock.advance(1_000_000);
    assert_eq!(clock_driver::fire_due(&h).await, 1);
    assert_eq!(h.live().setting("cancelled"), Some(json!("t-c")));
    assert_eq!(clock_driver::fire_due(&h).await, 0);
    assert!(readers.due_timers(TsUs(T0 + 3_600_000_000)).unwrap().is_empty());
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_or_panicking_firing_does_not_loop() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal, clock.clone(), config(), Extensions::default());
    ok(&h, timer_cmd("t-x", T0 + 1_000_000, "test.reject", json!({}))).await;
    ok(&h, timer_cmd("t-p", T0 + 2_000_000, "test.panic", json!({}))).await;
    ok(&h, timer_cmd("t-u", T0 + 2_000_000, "test.unknown", json!({}))).await;
    clock.advance(2_000_000);
    let head = readers.head().unwrap().map_or(0, |c| c.seq);
    // The rejected one fires (and writes nothing but its mark); the panicking one rolls back; the unknown one waits.
    assert_eq!(clock_driver::fire_due(&h).await, 1);
    assert_eq!(violations(&readers).len(), 1, "the panic was recorded once");
    let head_after = readers.head().unwrap().map_or(0, |c| c.seq);
    assert_eq!(head_after, head + 1, "only the violation was appended");
    for _ in 0..3 {
        assert_eq!(clock_driver::fire_due(&h).await, 0);
    }
    assert_eq!(
        violations(&readers).len(),
        1,
        "the failed firing is skipped until the next start"
    );
    assert_eq!(
        readers.head().unwrap().map_or(0, |c| c.seq),
        head_after,
        "later passes wrote nothing"
    );
    let due: Vec<String> = readers
        .due_timers(clock.now())
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(
        due,
        ["t-p", "t-u"],
        "the failed and the unknown timers stay due for a later release"
    );
    h.shutdown().await;
}

fn tick_panics(ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
    if matches!(sub.command, Command::System(SystemCmd::Tick)) {
        panic!("a planted tick bug");
    }
    planted(ctx, sub)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_tick_stops_the_clock_refuses_commands_and_signals_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let mut cfg = config();
    cfg.limits.clock_driver = true;
    cfg.domain.tick_seconds = 1;
    let h = start_with_decider(journal, clock, cfg, Extensions::default(), tick_panics);
    ok(&h, cmd("test:set:before", json!(1))).await;
    tokio::time::timeout(Duration::from_secs(20), h.clock_failed_signal())
        .await
        .expect("the clock's failure is signalled");
    assert!(h.clock_failed());
    assert!(h.live().degraded().iter().any(|d| d.mode == CLOCK_FAILED));
    assert_eq!(
        h.submit_detailed(cmd("test:set:after", json!(1))).await,
        Err(SubmitError::ClockFailed)
    );
    assert_eq!(h.live().setting("after"), None);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_subscriber_never_sees_a_redacted_payload() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock, config(), Extensions::default());
    ok(&h, cmd("test:set:before", json!(0))).await;
    ok(&h, cmd("test:set:leak", json!("canary-7f3a"))).await;
    let seq = h.live().last_seq();
    h.redact_event(seq, "a secret slipped through", "owner").await.unwrap();
    let mut resumed = h.subscribe(seq - 1);
    let Some(StreamItem::Event(e)) = resumed.next().await else {
        panic!("an event")
    };
    assert_eq!(e.seq, seq);
    assert!(kordlet_types::event::is_tombstone(&e.payload), "{:?}", e.payload);
    assert!(!e.payload.to_string().contains("canary-7f3a"));
    let Some(StreamItem::Event(audit)) = resumed.next().await else {
        panic!("the redaction event")
    };
    assert_eq!(audit.kind, "system.event_redacted");
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscriber_resuming_beyond_the_head_is_told_to_resync() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock, config(), Extensions::default());
    ok(&h, cmd("test:set:a", json!(1))).await;
    let head = h.live().last_seq();
    let mut ahead = h.subscribe(head + 100);
    assert_eq!(ahead.next().await, Some(StreamItem::Resync { last_seq: head }));
    assert!(ahead.next().await.is_none());
    h.shutdown().await;
}

fn panicking_reactor(
    _: &dyn kordlet_domain::View,
    _: &[Envelope],
    _: TsUs,
    _: &Flags,
    _: &kordlet_domain::config::Config,
) -> Vec<Submission> {
    panic!("a planted reactor bug driven by state")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reactor_that_always_panics_does_not_feed_itself() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let opts = StartOptions {
        reactor: panicking_reactor,
        ..test_options()
    };
    let h = start_with_options(journal, clock.clone(), config(), Extensions::default(), opts);
    for n in 0..5 {
        ok(&h, cmd("test:set:n", json!(n))).await;
    }
    // Give a runaway loop time to show itself.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let recorded = violations(&readers);
    assert_eq!(recorded.len(), 1, "one violation per minute per invariant");
    assert_eq!(recorded[0].payload["invariant"], json!("reactor_panicked"));
    let head = readers.head().unwrap().map(|c| c.seq);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        readers.head().unwrap().map(|c| c.seq),
        head,
        "nothing more is appended on its own"
    );
    // A minute later the next one is recorded with the count of the ones suppressed.
    clock.advance(61_000_000);
    ok(&h, cmd("test:set:later", json!(true))).await;
    for _ in 0..100 {
        if violations(&readers).len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let recorded = violations(&readers);
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].payload["detail"]["suppressed"], json!(4));
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tampered_chain_tail_leaves_the_degraded_mode_chain_and_a_violation() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    // A single-file copy of a journal (a backup), so its bytes can be changed outside SQLite.
    let copy = dir.path().join("copy");
    {
        let source = dir.path().join("source");
        let journal = open_journal(&source, clock.clone());
        let h = start(journal.clone(), clock.clone(), config(), Extensions::default());
        ok(&h, cmd("test:set:a", json!("CANARYTAIL"))).await;
        ok(&h, cmd("test:set:b", json!(2))).await;
        h.shutdown().await;
        kordlet_journal::backup::backup(&journal, &copy).unwrap();
    }
    let db = copy.join("journal.db");
    let mut bytes = std::fs::read(&db).unwrap();
    let needle = b"CANARYTAIL";
    let mut changed = 0;
    for i in 0..bytes.len().saturating_sub(needle.len()) {
        if &bytes[i..i + needle.len()] == needle {
            bytes[i + needle.len() - 1] = b'K';
            changed += 1;
        }
    }
    assert!(changed > 0, "the payload is in the database file");
    std::fs::write(&db, bytes).unwrap();
    let journal = open_journal(&copy, clock.clone());
    let readers = journal.readers();
    assert!(kordlet_controller::startup::verify_tail(&readers, 16).is_err());
    let h = start(journal, clock, config(), Extensions::default());
    ok(&h, cmd("test:set:c", json!(3))).await;
    assert!(h.live().degraded().iter().any(|d| d.mode == "chain"));
    let recorded = violations(&readers);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].payload["invariant"], json!("chain_tail"));
    h.shutdown().await;
}

fn step_cmd(id: &str) -> Submission {
    cmd(
        &format!("test:step:{id}"),
        json!({"run_id": "run-1", "status": "queued"}),
    )
}

#[test]
fn a_kill_between_commit_and_post_commit_work_loses_nothing_committed() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let journal = open_journal(dir.path(), clock.clone());
        rt.block_on(async {
            let h = start(journal, clock.clone(), config(), Extensions::default());
            ok(&h, cmd("test:worker:worker-1", json!(null))).await;
            // Queued and never awaited: the runtime goes away while some commit and others wait.
            let pending: Vec<_> = (0..40)
                .map(|n| h.submit_detailed(step_cmd(&format!("job-{n}"))))
                .collect();
            drop(pending);
            drop(h);
        });
        // Killing the runtime aborts the post-commit stage mid-way, as a crash would; no shutdown is called.
        rt.shutdown_timeout(Duration::from_millis(0));
    }
    // The old writer may still be finishing its last group.
    std::thread::sleep(Duration::from_millis(500));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let journal = open_journal(dir.path(), clock.clone());
        let readers = journal.readers();
        let h = start(journal, clock.clone(), config(), Extensions::default());
        let committed = readers.all_entities().unwrap();
        assert_eq!(h.live().documents(), committed, "the live state is what committed");
        assert_eq!(h.live().last_seq(), readers.head().unwrap().map_or(0, |c| c.seq));
        assert!(h.journal().verify_chain(None).is_ok());
        // The controller goes on where the journal stopped.
        ok(&h, step_cmd("job-after")).await;
        let Ok(kordlet_domain::Reply::V1(seen)) = h.submit_detailed(cmd("test:read", json!(null))).await else {
            panic!("a v1 reply")
        };
        let queued = seen["queued"].as_array().unwrap();
        assert_eq!(queued.last(), Some(&json!("job-after")));
        let steps = committed.iter().filter(|d| d.id.starts_with("job-")).count();
        assert_eq!(queued.len(), steps + 1);
        h.shutdown().await;
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submissions_beyond_the_ingress_bound_are_refused_and_the_rest_commit() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let mut cfg = config();
    cfg.limits.ingress_queue = 2;
    let h = start(journal, clock, cfg, Extensions::default());
    let futures: Vec<_> = (0..50)
        .map(|n| h.submit_detailed(cmd(&format!("test:set:k{n}"), json!(n))))
        .collect();
    let results = futures_util::future::join_all(futures).await;
    let refused = results
        .iter()
        .filter(|r| matches!(r, Err(SubmitError::Overloaded { .. })))
        .count();
    let committed = results.iter().filter(|r| r.is_ok()).count();
    assert!(refused > 0, "some submissions were refused");
    assert_eq!(refused + committed, 50, "{results:?}");
    assert!(h.submit(cmd("test:set:x", json!(1))).await.is_ok(), "the queue drains");
    assert_eq!(h.queued(), 0);
    assert_eq!(
        SubmitError::Overloaded { queued: 2 }.into_rejection(),
        Rejection::RateLimited
    );
    h.shutdown().await;
}
