//! The handback and the landing train (`LandingTrain`, P4-05 with P3-01): an entry of the controller-side form holds a
//! v1 merge step. While that step runs, the merge is in its publication critical section, which the handback always
//! waits for instead of carrying it across; once the step is no longer running (queued, or queued again to wait for
//! its checks), v1 claims and finishes it and the handback goes through.

mod p1_13_support;

use kordlet_compat_v1::handback::{self, HandbackError, HandbackOpts};
use kordlet_compat_v1::manifest;
use kordlet_compat_v1::mirror::MirrorOpts;
use kordlet_domain::entities::{landing, step};
use kordlet_journal::Journal;
use kordlet_types::{EntityDoc, Flag, Flags, TsUs};
use serde_json::json;

use p1_13_support::*;

fn opts(now: i64) -> HandbackOpts {
    let mut flags = Flags::none();
    flags.set(Flag::LandingTrain, true);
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

/// A journal imported from v1 that holds authority, with a landing entry in `state` that holds merge step `step_id`;
/// answers v1's running job and its lease deadline.
fn with_entry(state: &str, step_id: Option<&str>) -> (V1Data, tempfile::TempDir, Journal, String, i64) {
    let v1 = V1Data::build(&[]);
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    manifest::import(&v1.db(), &j, &import_opts()).unwrap();
    let running = v1.info["running_job"].as_str().unwrap().to_string();
    let step_id = step_id.map(|s| if s == "running" { running.clone() } else { s.to_string() });
    let mut doc = json!({"id": "land-1", "card_id": "card-1", "target": "acme/demo#main", "state": state,
        "base": "a".repeat(40), "head": "b".repeat(40), "queued_at": T0});
    if let Some(id) = step_id {
        doc["merge_step_id"] = json!(id);
    }
    let entry = EntityDoc {
        kind: landing::KIND,
        id: "land-1".into(),
        rev: 1,
        status: Some(state.into()),
        doc,
    };
    j.writer()
        .submit(move |tx| {
            tx.authority_acquire("rust-controller", TsUs(T0))?;
            tx.put_entity(&entry)
        })
        .wait()
        .unwrap();
    let lease = j.readers().lease(&running).unwrap().expect("the running job's lease");
    let deadline = i64::try_from(lease.lease_until_us).unwrap();
    (v1, dir, j, running, deadline)
}

#[test]
fn a_handback_waits_for_a_merge_step_running_in_the_landing_critical_section_and_carries_a_queued_one() {
    // The entry's merge step is v1's running job: a merge in flight, which the handback waits for.
    let (_v1, _dir, j, running, deadline) = with_entry("pushing", Some("running"));
    assert_eq!(
        j.readers().entity(step::KIND, &running).unwrap().unwrap().doc["status"],
        "running"
    );
    let head = j.readers().head().unwrap().unwrap().seq;
    match handback::handback(&j, &opts(deadline - 1_000_000)) {
        Err(HandbackError::LandingInFlight(ids)) => assert_eq!(ids, "land-1"),
        other => panic!(
            "expected a refusal for the landing entry, got {:?}",
            other.map(|r| r.released_epoch)
        ),
    }
    assert_eq!(j.readers().head().unwrap().unwrap().seq, head, "nothing journaled");

    // The same entry whose merge step is not running (queued, or gone) is carried: v1 claims and finishes it.
    let (_v1, _dir, j, _running, deadline) = with_entry("pushing", Some("job-queued-merge"));
    let report = handback::handback(&j, &opts(deadline - 1_000_000)).unwrap();
    assert!(report.released_epoch.is_some());

    // An entry outside the critical section never holds the handback, whatever its step does.
    let (_v1, _dir, j, _running, deadline) = with_entry("queued", Some("running"));
    assert!(handback::handback(&j, &opts(deadline - 1_000_000)).is_ok());

    // An entry the landing service drives holds it for as long as it is in the section.
    let (_v1, _dir, j, _running, deadline) = with_entry("waiting_checks", None);
    assert!(matches!(
        handback::handback(&j, &opts(deadline - 1_000_000)),
        Err(HandbackError::LandingInFlight(_))
    ));
}
