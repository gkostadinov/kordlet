//! The handback with `ActiveTimeBudget` (P4-02), `LinkV2` (P4-09) and `QuotaDispatch` (P5-02) on, end to end on a
//! journal imported from a v1 database built by v1's own code (P3-01): the handback runs each mapping's
//! `at_handback`, journals its events before `system.authority_released` in the same transaction, and the mirror holds
//! the mapped rows.

mod p1_13_support;

use kordlet_compat_v1::handback::{self, ACTOR, HandbackError, HandbackOpts};
use kordlet_compat_v1::manifest;
use kordlet_compat_v1::mirror::{self, MirrorOpts};
use kordlet_compat_v1::mirror_map::quota::NOT_BEFORE;
use kordlet_domain::command::link::LINK;
use kordlet_domain::entities::account;
use kordlet_domain::entities::run::V1Entity;
use kordlet_domain::entities::worker::Worker;
use kordlet_journal::Journal;
use kordlet_journal::db::{self, Mode};
use kordlet_types::{EntityDoc, EntityKind, Flag, Flags, TsUs};
use serde_json::{Value, json};

use p1_13_support::*;

/// The handback time: one second after the import.
const NOW: i64 = T0 + 1_000_000;
const NOW_S: i64 = NOW / 1_000_000;

fn flags() -> Flags {
    let mut flags = Flags::none();
    for f in [Flag::ActiveTimeBudget, Flag::LinkV2, Flag::QuotaDispatch] {
        flags.set(f, true);
    }
    flags
}

fn opts() -> HandbackOpts {
    HandbackOpts {
        mirror: MirrorOpts {
            pragmas: pragmas(),
            vault: None,
        },
        flags: flags(),
        now: TsUs(NOW),
        ..HandbackOpts::default()
    }
}

/// An imported journal that holds authority, with the state each flag leaves: `worker-1` (capacity 2, holding the
/// running job) beat on link v2, and an account that binds both codex workers has no headroom until 30 minutes after
/// the handback, so the queued codex review waits for it. The implementing run is the unfinished one.
fn flagged() -> (V1Data, tempfile::TempDir, Journal, i64) {
    let v1 = V1Data::build(&[]);
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    manifest::import(&v1.db(), &j, &import_opts()).unwrap();
    let epoch = j
        .writer()
        .submit(|tx| {
            let epoch = tx.authority_acquire("rust-controller", TsUs(T0))?;
            tx.volatile_put(
                LINK,
                "worker-1",
                "beat",
                Some(&json!({"boot": 1, "sequence": 7, "at": T0})),
            )?;
            tx.put_entity(&EntityDoc {
                kind: account::KIND,
                id: "max-1".into(),
                rev: 1,
                status: None,
                doc: json!({"id": "max-1", "harness": "codex", "owner_reserve_pct": 15.0,
                    "bindings": ["worker-1", "worker-2"],
                    "windows": {"five_hour": {"utilization_pct": 95.0, "reset_at": NOW_S + 1800, "reservations": {}}}}),
            })?;
            Ok(epoch)
        })
        .wait()
        .unwrap()
        .value;
    (v1, dir, j, epoch)
}

fn data_of(conn: &rusqlite::Connection, sql: &str, arg: &str) -> Value {
    let text: String = conn.query_row(sql, [arg], |r| r.get(0)).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn a_handback_with_budget_link_and_quota_on_journals_their_events_before_the_release_and_mirrors_them() {
    let (v1, _dir, j, epoch) = flagged();
    let before = j.readers().head().unwrap().unwrap().seq;

    // It used to be refused: no mapping was registered for the budget and quota flags.
    let report = handback::handback(&j, &opts()).unwrap();
    assert_eq!(report.released_epoch, Some(epoch));
    assert_eq!(
        report.mapped_events, 3,
        "the review's wait, worker-1's capacity, the run's clock"
    );

    // The mappings' events come first, then the release, which is the head the mirror reflects.
    let written = j.readers().events_after(before, 100).unwrap();
    let kinds: Vec<(&str, &str)> = written.iter().map(|e| (e.kind.as_str(), e.actor.as_str())).collect();
    assert_eq!(written.len(), 4, "{kinds:?}");
    assert!(
        written[..3]
            .iter()
            .all(|e| e.actor == ACTOR && e.kind != "system.authority_released")
    );
    let release = written.last().unwrap();
    assert_eq!(release.kind, "system.authority_released");
    assert_eq!(release.payload["epoch"], json!(epoch));
    assert!(
        written.iter().all(|e| e.ts == TsUs(NOW)),
        "one transaction at the handback time"
    );
    assert_eq!(report.mirror.watermark, release.seq);

    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    // Budget: the unfinished run's clock restarts at the handback; the finished one keeps none.
    let run_id = v1.info["run_id"].as_str().unwrap();
    let run = data_of(&conn, "SELECT data FROM runs WHERE id = ?1", run_id);
    assert_eq!(run["recovery_clock_at"], json!(NOW_S as f64));
    let finished = data_of(&conn, "SELECT data FROM runs WHERE status = ?1", "completed");
    assert!(finished.get("recovery_clock_at").is_none());
    // Link: the worker that beat on link v2 drains at capacity 1 and keeps its running job with the plaintext token.
    let worker = |id: &str| data_of(&conn, "SELECT data FROM workers WHERE id = ?1", id);
    assert_eq!(worker("worker-1")["capacity"], json!(1));
    assert_eq!(worker("worker-2")["capacity"], json!(1));
    let running = v1.info["running_job"].as_str().unwrap();
    let job = data_of(&conn, "SELECT data FROM jobs WHERE id = ?1", running);
    assert_eq!(job["worker_id"], "worker-1");
    assert!(job["lease_token"].is_string());
    assert_eq!(report.mirror.tokens_restored, 1);
    // Quota: the queued review is a queued job that v1 may dispatch only after the reset.
    let queued = data_of(&conn, "SELECT data FROM jobs WHERE status = ?1", "queued");
    assert_eq!(queued["harness"], "codex");
    assert_eq!(queued[NOT_BEFORE], json!((NOW_S + 1800) as f64));

    // A second handback has no epoch to release and journals nothing more.
    let head = j.readers().head().unwrap().unwrap().seq;
    let again = handback::handback(&j, &opts()).unwrap();
    assert_eq!((again.released_epoch, again.mapped_events), (None, 0));
    assert_eq!(j.readers().head().unwrap().unwrap().seq, head);
}

#[test]
fn a_refused_handback_with_the_flags_on_journals_none_of_the_mappings_events() {
    let (_v1, dir, j, _epoch) = flagged();
    j.writer()
        .submit(|tx| {
            tx.put_entity(&EntityDoc {
                kind: EntityKind::new("attempt"),
                id: "attempt-1".into(),
                rev: 1,
                status: Some("suspended".into()),
                doc: json!({"id": "attempt-1", "state": "suspended"}),
            })
        })
        .wait()
        .unwrap();
    let head = j.readers().head().unwrap().unwrap().seq;
    let refused = handback::handback(&j, &opts());
    assert!(matches!(refused, Err(HandbackError::OpenAttempts(ref ids)) if ids == "attempt-1"));
    assert_eq!(j.readers().head().unwrap().unwrap().seq, head, "nothing journaled");
    assert!(!mirror::mirror_dir(dir.path()).join(mirror::MIRROR_DB).exists());
}

#[test]
fn a_worker_without_any_recorded_contact_reaches_v1_with_the_handback_time_as_last_seen() {
    let (v1, _dir, j, _epoch) = flagged();
    // Registered under the Rust controller and never heard from: no `last_seen` in its document, no volatile value
    // and no `worker_seen` row.
    let worker = Worker::from_v1(&json!({"id": "worker-3", "machine": "host-c", "harnesses": ["claude"],
        "projects": ["demo"], "capacity": 1, "registered_at": "2026-01-01T00:00:00+00:00"}))
    .unwrap();
    let doc = worker.to_doc("worker-3", 1);
    j.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();
    let report = handback::handback(&j, &opts()).unwrap();
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let seen = |id: &str| data_of(&conn, "SELECT data FROM workers WHERE id = ?1", id)["last_seen"].clone();
    assert_eq!(seen("worker-3"), json!(NOW_S as f64), "the release's time");
    // An imported worker keeps the contact v1 recorded, exactly.
    let original = data_of(&v1.conn(), "SELECT data FROM workers WHERE id = ?1", "worker-2");
    assert_eq!(seen("worker-2"), original["last_seen"]);
}
