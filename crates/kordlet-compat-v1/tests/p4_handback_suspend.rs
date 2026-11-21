//! The handback and attempts held past their lease deadline (`PartitionGrace`, P4-11; `Slots`, P4-10): production
//! never stores an `attempt` entity, so the handback derives each running step's attempt state as the expiry does and
//! refuses while one is `disconnected` or `suspended`. v1 knows only its own lease and would expire such a step and
//! dispatch it again while its worker still runs it. Past its hold the attempt is expired in the Rust controller's
//! eyes too, and the handback goes through. The fields those flags write on steps reach v1, which ignores them, and
//! the mirror's self-check accepts them.

mod p1_13_support;

use kordlet_compat_v1::handback::{self, HandbackError, HandbackOpts};
use kordlet_compat_v1::manifest;
use kordlet_compat_v1::mirror::{self, MIRROR_DB, MirrorOpts};
use kordlet_domain::command::link::{HELD, LINK, SUSPENDED_FIELD};
use kordlet_domain::entities::step;
use kordlet_domain::lease::SUSPEND_LIMIT_FIELD;
use kordlet_domain::sched::lanes::EXPLAIN_FIELD;
use kordlet_journal::Journal;
use kordlet_journal::db::{self, Mode};
use kordlet_types::{Flag, Flags, TsUs};
use serde_json::{Value, json};

use p1_13_support::*;

const SECOND: i64 = 1_000_000;

fn opts(now: i64) -> HandbackOpts {
    let mut flags = Flags::none();
    for f in [Flag::Slots, Flag::PartitionGrace] {
        flags.set(f, true);
    }
    HandbackOpts {
        mirror: MirrorOpts {
            pragmas: pragmas(),
            vault: None,
        },
        flags,
        now: TsUs(now),
        ..HandbackOpts::default()
    }
}

/// A journal imported from v1 that holds authority, whose running job carries `fields` as a Slots or PartitionGrace
/// grant writes them; answers the job's id and its lease deadline.
fn holding(fields: Value) -> (V1Data, tempfile::TempDir, Journal, String, i64) {
    let v1 = V1Data::build(&[]);
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    manifest::import(&v1.db(), &j, &import_opts()).unwrap();
    let running = v1.info["running_job"].as_str().unwrap().to_string();
    let mut doc = j
        .readers()
        .entity(step::KIND, &running)
        .unwrap()
        .expect("the running job");
    for (k, v) in fields.as_object().unwrap() {
        doc.doc[k] = v.clone();
    }
    doc.rev += 1;
    j.writer()
        .submit(move |tx| {
            tx.authority_acquire("rust-controller", TsUs(T0))?;
            tx.put_entity(&doc)
        })
        .wait()
        .unwrap();
    let lease = j.readers().lease(&running).unwrap().expect("the running job's lease");
    let deadline = i64::try_from(lease.lease_until_us).unwrap();
    (v1, dir, j, running, deadline)
}

/// Records a link beat of `worker-1` at `at` that holds `jobs`.
fn beat(j: &Journal, at: i64, jobs: &[&str]) {
    let jobs: Vec<String> = jobs.iter().map(|s| s.to_string()).collect();
    j.writer()
        .submit(move |tx| {
            tx.volatile_put(
                LINK,
                "worker-1",
                "beat",
                Some(&json!({"boot": 1, "sequence": 9, "at": at})),
            )?;
            tx.volatile_put(LINK, "worker-1", HELD, Some(&json!({"jobs": jobs, "at": at})))
        })
        .wait()
        .unwrap();
}

fn refused_for(result: Result<handback::HandbackReport, HandbackError>) -> String {
    match result {
        Err(HandbackError::OpenAttempts(ids)) => ids,
        other => panic!(
            "expected a refusal for open attempts, got {:?}",
            other.map(|r| r.released_epoch)
        ),
    }
}

#[test]
fn a_handback_refuses_a_running_step_in_its_partition_grace_and_goes_through_once_the_grace_is_over() {
    let (_v1, dir, j, running, deadline) = holding(json!({"partition_grace_s": 1200}));
    let head = j.readers().head().unwrap().unwrap().seq;

    // A minute past the deadline the worker may still be working inside its grace: v1 would expire it at once.
    let ids = refused_for(handback::handback(&j, &opts(deadline + 60 * SECOND)));
    assert!(ids.starts_with(&format!("{running} (disconnected until ")), "{ids}");
    assert_eq!(j.readers().head().unwrap().unwrap().seq, head, "nothing journaled");
    assert!(
        !mirror::mirror_dir(dir.path()).join(MIRROR_DB).exists(),
        "a refused handback builds nothing"
    );
    // The last instant of the hold (grace plus 120 s) is still refused.
    let last = deadline + (1200 + 120) * SECOND - 1;
    refused_for(handback::handback(&j, &opts(last)));

    // Past it the Rust controller would expire the attempt too, so v1 may: the handback goes through.
    let report = handback::handback(&j, &opts(last + 1)).unwrap();
    assert!(report.released_epoch.is_some());
}

#[test]
fn a_handback_refuses_a_suspended_step_while_its_worker_is_silent_or_still_holds_it() {
    let (_v1, _dir, j, running, deadline) = holding(json!({SUSPEND_LIMIT_FIELD: 1800}));
    // Ten minutes past the deadline, its worker silent since before it (asleep): suspended.
    let now = deadline + 600 * SECOND;
    beat(&j, deadline - 30 * SECOND, &[&running]);
    let ids = refused_for(handback::handback(&j, &opts(now)));
    assert!(ids.starts_with(&format!("{running} (suspended until ")), "{ids}");
    // The worker woke and beat with the step still held: the suspension holds.
    beat(&j, deadline + 300 * SECOND, &[&running]);
    refused_for(handback::handback(&j, &opts(now)));
    // A beat after the deadline without the step (the worker restarted or gave it up) ends it at once.
    beat(&j, deadline + 300 * SECOND, &[]);
    let report = handback::handback(&j, &opts(now)).unwrap();
    assert!(report.released_epoch.is_some());
}

#[test]
fn a_step_with_both_holds_is_disconnected_then_suspended_and_a_step_before_its_deadline_carries_across() {
    let (_v1, _dir, j, running, deadline) = holding(json!({"partition_grace_s": 60, SUSPEND_LIMIT_FIELD: 900}));
    let ids = refused_for(handback::handback(&j, &opts(deadline + 30 * SECOND)));
    assert!(ids.contains("(disconnected until "), "{ids}");
    // Past the grace (60 + 120 s), inside the suspension (900 + 120 s).
    let ids = refused_for(handback::handback(&j, &opts(deadline + 400 * SECOND)));
    assert!(ids.starts_with(&format!("{running} (suspended until ")), "{ids}");
    // Before its deadline the attempt is running: it carries across with its token, as v1 expects.
    let report = handback::handback(&j, &opts(deadline - SECOND)).unwrap();
    assert!(report.released_epoch.is_some());
    assert_eq!(report.mirror.tokens_restored, 1);
}

#[test]
fn the_fields_slots_and_partition_grace_write_on_steps_reach_v1_and_pass_the_mirror_self_check() {
    let suspended = json!({"since_us": T0, "resumed_us": T0 + 60 * SECOND, "slept_us": 55 * SECOND});
    let (v1, _dir, j, running, deadline) = holding(json!({
        "partition_grace_s": 1200,
        SUSPEND_LIMIT_FIELD: 1800,
        SUSPENDED_FIELD: suspended,
    }));
    // Another step with the explain record the Slots tick keeps on a waiting step.
    let plan = v1.info["plan_job"].as_str().unwrap().to_string();
    let explain = json!({"code": "capacity.slot_closed", "detail": "agent closed: memory", "lifts": "memory frees",
        "at": T0});
    let mut doc = j.readers().entity(step::KIND, &plan).unwrap().expect("the plan job");
    doc.doc[EXPLAIN_FIELD] = explain.clone();
    doc.rev += 1;
    j.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();

    let report = handback::handback(&j, &opts(deadline - SECOND)).unwrap();
    assert!(report.released_epoch.is_some());
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let data = |id: &str| -> Value {
        let text: String = conn
            .query_row("SELECT data FROM jobs WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let job = data(&running);
    assert_eq!(job["partition_grace_s"], json!(1200));
    assert_eq!(job[SUSPEND_LIMIT_FIELD], json!(1800));
    assert_eq!(job[SUSPENDED_FIELD], suspended);
    assert!(job["lease_token"].is_string(), "the worker's token keeps working");
    assert_eq!(data(&plan)[EXPLAIN_FIELD], explain);
}

/// The `lease_until` (seconds) of job `id` in the mirror a handback built.
fn mirrored_lease_until(report: &handback::HandbackReport, id: &str) -> f64 {
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let text: String = conn
        .query_row("SELECT data FROM jobs WHERE id = ?1", [id], |r| r.get(0))
        .unwrap();
    let data: Value = serde_json::from_str(&text).unwrap();
    data["lease_until"].as_f64().unwrap()
}

// "Tell Rust workers to use the v1 protocol": a link v2 worker cannot tell the swap from a controller restart, so it
// may work past its deadline inside its grace (or asleep inside its suspension) until it reaches the Python controller
// and goes back to v1. The handback therefore holds the lease of each step such a worker holds with a hold over to the
// end of that hold, as the Rust controller would have kept it; v1 expires the step no earlier, and the worker's first
// v1 heartbeat renews it with v1's lease. A worker that never spoke link v2 keeps no hold, and its row stays v1's.
#[test]
fn a_link_v2_workers_lease_is_held_over_to_the_end_of_its_hold_and_a_v1_workers_is_not() {
    let (_v1, _dir, j, running, deadline) = holding(json!({"partition_grace_s": 1200, SUSPEND_LIMIT_FIELD: 1800}));
    let report = handback::handback(&j, &opts(deadline - SECOND)).unwrap();
    assert_eq!(report.held_leases, 0, "no link beat: a v1-protocol worker");
    assert!((mirrored_lease_until(&report, &running) - deadline as f64 / 1e6).abs() < 1e-3);
    assert_eq!(
        j.readers().lease(&running).unwrap().unwrap().lease_until_us,
        u64::try_from(deadline).unwrap()
    );

    let (_v1, _dir, j, running, deadline) = holding(json!({"partition_grace_s": 1200, SUSPEND_LIMIT_FIELD: 1800}));
    beat(&j, deadline - 30 * SECOND, &[&running]);
    let report = handback::handback(&j, &opts(deadline - SECOND)).unwrap();
    assert_eq!(report.held_leases, 1);
    // The longer of the grace and the suspension, each plus the 120 s the Rust controller adds.
    let held = deadline + (1800 + 120) * SECOND;
    assert_eq!(
        j.readers().lease(&running).unwrap().unwrap().lease_until_us,
        u64::try_from(held).unwrap(),
        "held over in the journal's lease row, in the release's transaction"
    );
    assert!((mirrored_lease_until(&report, &running) - held as f64 / 1e6).abs() < 1e-3);
    assert_eq!(report.mirror.tokens_restored, 1, "the worker's token keeps working");

    // A grace alone holds it over by the grace.
    let (_v1, _dir, j, running, deadline) = holding(json!({"partition_grace_s": 60}));
    beat(&j, deadline - 30 * SECOND, &[&running]);
    let report = handback::handback(&j, &opts(deadline - SECOND)).unwrap();
    assert_eq!(report.held_leases, 1);
    assert!((mirrored_lease_until(&report, &running) - (deadline + 180 * SECOND) as f64 / 1e6).abs() < 1e-3);
}
