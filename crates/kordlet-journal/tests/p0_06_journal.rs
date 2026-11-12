//! P0-06: the journal and store, end to end through the public API.

mod p0_06_support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kordlet_journal::cas::Sha256;
use kordlet_journal::chain::{Checkpoint, HeadMac};
use kordlet_journal::db::{self, Mode, Pragmas};
use kordlet_journal::migrate::SCHEMA_VERSION;
use kordlet_journal::transcript::{TranscriptRow, TranscriptStore};
use kordlet_journal::{Journal, JournalError, Projection, Timer, Tx, TxError};
use kordlet_proc::FsKind;
use kordlet_types::event::is_tombstone;
use kordlet_types::{EntityDoc, EntityKind, Envelope, Event, IndexArg, IndexSpec, LeaseState, TsUs};
use p0_06_support::*;
use proptest::prelude::*;
use serde_json::{Value, json};

const RUN: EntityKind = EntityKind::new("run");

fn raw(dir: &Path) -> rusqlite::Connection {
    db::open(
        &dir.join("journal.db"),
        Mode::ReadWrite,
        Pragmas {
            fs_check: local,
            ..Pragmas::default()
        },
    )
    .unwrap()
}

#[test]
fn append_assigns_sequence_revisions_cursors_and_chain() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let a = commit(&j, vec![v1("run-1", "run.created"), toy("run:run-1", json!({"a": 1}))]);
    let b = commit(&j, vec![v1("run-2", "run.created"), v1("run-1", "run.blocked")]);
    let seqs: Vec<i64> = a.iter().chain(&b).map(|e| e.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4]);
    assert_eq!(a[0].v1_cursor, Some(1));
    assert_eq!(a[1].v1_cursor, None, "an opaque event is not v1-visible");
    assert_eq!(b[0].v1_cursor, Some(2));
    assert_eq!(b[1].v1_cursor, Some(3));
    assert_eq!(
        (a[0].stream_rev, a[1].stream_rev, b[0].stream_rev, b[1].stream_rev),
        (1, 2, 1, 3)
    );
    assert_eq!(a[1].prev_hash, a[0].hash);
    assert_eq!(b[0].prev_hash, a[1].hash);
    for e in a.iter().chain(&b) {
        assert!(kordlet_types::ids::is_new_id(&e.id), "{}", e.id);
        assert!(e.id.starts_with("evt-"));
        assert!(e.hash_ok());
        assert!(e.payload_ok());
        assert_eq!(e.ts, TsUs(T0));
    }
    let back = j.readers().events_after(0, 100).unwrap();
    assert_eq!(back, a.iter().chain(&b).cloned().collect::<Vec<_>>());
    let v1_view = j.readers().events_after_v1(1, 100).unwrap();
    assert_eq!(v1_view.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 4]);
    assert!(matches!(back[0].event().unwrap(), Event::V1(_)));
    assert!(matches!(back[1].event().unwrap(), Event::Opaque(_)));
    let report = j
        .verify_chain(Some(Checkpoint {
            seq: 2,
            hash: a[1].hash,
        }))
        .unwrap();
    assert_eq!(report.rows, 4);
    assert_eq!(
        report.head,
        Some(Checkpoint {
            seq: 4,
            hash: b[1].hash
        })
    );
}

#[test]
fn empty_and_malformed_events_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    assert!(commit(&j, vec![]).is_empty());
    let mut bad = toy("s", json!({}));
    bad.stream.clear();
    let r = j.writer().submit(move |tx| tx.append(vec![bad], TsUs(1))).wait();
    assert!(matches!(r, Err(TxError::Invalid(_))));
    assert_eq!(j.verify_chain(None).unwrap().rows, 0);
}

#[test]
fn group_commit_serves_many_concurrent_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let j = Journal::open(dir.path(), fast_opts(ManualClock::at(T0))).unwrap();
    let tickets: Vec<_> = (0..300)
        .map(|i| {
            j.writer()
                .submit(move |tx| tx.append(vec![toy(&format!("s:{}", i % 7), json!({"i": i}))], TsUs(T0)))
        })
        .collect();
    let mut seqs: Vec<i64> = tickets.into_iter().map(|t| t.wait().unwrap().events[0].seq).collect();
    seqs.sort();
    assert_eq!(seqs, (1..=300).collect::<Vec<_>>());
    assert_eq!(j.verify_chain(None).unwrap().rows, 300);
}

#[test]
fn a_failing_job_rolls_back_alone() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let w = j.writer();
    let a = w.submit(|tx| tx.append(vec![toy("s", json!({"n": "a"}))], TsUs(T0)));
    let b = w.submit(|tx| {
        tx.append(vec![toy("s", json!({"n": "b"}))], TsUs(T0))?;
        tx.put_setting("from_b", &json!(true))?;
        Err::<(), _>(TxError::Conflict("refused".into()))
    });
    let c = w.submit(|tx| tx.append(vec![toy("s", json!({"n": "c"}))], TsUs(T0)));
    assert_eq!(a.wait().unwrap().events.len(), 1);
    assert_eq!(b.wait().unwrap_err(), TxError::Conflict("refused".into()));
    let c = c.wait().unwrap();
    assert_eq!(c.events[0].stream_rev, 2, "b's event was rolled back");
    let all = j.readers().events_after(0, 10).unwrap();
    let names: Vec<_> = all
        .iter()
        .map(|e| e.payload["n"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["a", "c"]);
    assert_eq!(j.readers().setting("from_b").unwrap(), None);
    j.verify_chain(None).unwrap();
}

#[test]
fn a_panicking_job_leaves_the_writer_working() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let before = commit(&j, vec![toy("s", json!({"n": 1}))]);
    let r = j
        .writer()
        .submit(|tx| -> Result<(), TxError> {
            tx.append(vec![toy("s", json!({"n": 2}))], TsUs(T0))?;
            panic!("a decider bug");
        })
        .wait();
    assert_eq!(r.unwrap_err(), TxError::Internal);
    let after = commit(&j, vec![toy("s", json!({"n": 3}))]);
    let all = j.readers().events_after(0, 10).unwrap();
    let kinds: Vec<_> = all.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, vec!["toy.set", "system.invariant_violation", "toy.set"]);
    assert_eq!(all[1].payload["invariant"], "writer_job_panicked");
    assert_eq!(after[0].seq, before[0].seq + 2);
    j.verify_chain(None).unwrap();
}

#[test]
fn tickets_are_futures() {
    use std::future::Future;
    use std::task::{Context, Poll, Wake, Waker};
    struct Flag(std::sync::Mutex<bool>, std::sync::Condvar);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            *self.0.lock().unwrap() = true;
            self.1.notify_all();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let flag = Arc::new(Flag(std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let waker = Waker::from(flag.clone());
    let mut cx = Context::from_waker(&waker);
    let mut ticket = Box::pin(j.writer().submit(|_tx| Ok(7u32)));
    loop {
        match ticket.as_mut().poll(&mut cx) {
            Poll::Ready(r) => {
                assert_eq!(r.unwrap().value, 7);
                break;
            }
            Poll::Pending => {
                let mut woke = flag.0.lock().unwrap();
                while !*woke {
                    woke = flag.1.wait(woke).unwrap();
                }
                *woke = false;
            }
        }
    }
}

#[test]
fn a_closed_writer_answers_writer_gone() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let w = j.writer();
    j.close();
    assert_eq!(w.submit(|_| Ok(())).wait().unwrap_err(), TxError::WriterGone);
}

#[test]
fn update_and_delete_on_events_abort() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(&j, vec![toy("s", json!({"secret": "x"}))]);
    let c = raw(dir.path());
    let e = c
        .execute("UPDATE events SET payload = '{}' WHERE seq = 1", [])
        .unwrap_err();
    assert!(e.to_string().contains("append-only"), "{e}");
    let e = c
        .execute(
            "UPDATE events SET payload = '{\"at\":\"x\",\"by\":\"y\",\"reason\":\"z\",\"redacted\":true}' WHERE seq = 1",
            [],
        )
        .unwrap_err();
    assert!(
        e.to_string().contains("append-only"),
        "a tombstone without the gate: {e}"
    );
    let e = c
        .execute("UPDATE events SET actor = 'eve' WHERE seq = 1", [])
        .unwrap_err();
    assert!(e.to_string().contains("append-only"), "{e}");
    let e = c.execute("DELETE FROM events", []).unwrap_err();
    assert!(e.to_string().contains("append-only"), "{e}");
    j.verify_chain(None).unwrap();
}

#[test]
fn redaction_keeps_the_chain_and_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let first = commit(
        &j,
        vec![toy("s", json!({"token": "planted-canary"})), toy("s", json!({"n": 2}))],
    );
    let audit = j
        .writer()
        .submit(|tx| tx.redact_event(1, "a secret slipped past redaction", "owner", TsUs(T0 + 5)))
        .wait()
        .unwrap();
    assert_eq!(audit.events.len(), 1);
    assert_eq!(audit.value.kind, "system.event_redacted");
    assert_eq!(audit.value.payload["seq"], 1);
    assert_eq!(
        audit.value.payload["payload_sha256"],
        kordlet_types::hash::to_hex(&first[0].payload_sha256)
    );
    let row = j.readers().event(1).unwrap().unwrap();
    assert!(is_tombstone(&row.payload));
    assert_eq!(row.hash, first[0].hash, "the chain hash is unchanged");
    assert!(!row.payload.to_string().contains("planted-canary"));
    let report = j.verify_chain(None).unwrap();
    assert_eq!((report.rows, report.redacted), (3, 1));
    let again = j
        .writer()
        .submit(|tx| tx.redact_event(1, "again", "owner", TsUs(T0)))
        .wait();
    assert!(matches!(again, Err(TxError::Conflict(_))));
    let audit_seq = audit.value.seq;
    let r = j
        .writer()
        .submit(move |tx| tx.redact_event(audit_seq, "x", "owner", TsUs(T0)))
        .wait();
    assert!(matches!(r, Err(TxError::Invalid(_))));
    let r = j
        .writer()
        .submit(|tx| tx.redact_event(99, "x", "owner", TsUs(T0)))
        .wait();
    assert!(matches!(r, Err(TxError::NotFound(_))));
}

#[test]
fn tampering_fails_verify_chain() {
    // A changed payload.
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(
        &j,
        vec![
            toy("s", json!({"n": 1})),
            toy("s", json!({"n": 2})),
            toy("s", json!({"n": 3})),
        ],
    );
    let c = raw(dir.path());
    c.execute_batch("DROP TRIGGER events_no_update; UPDATE events SET payload = '{\"n\":9}' WHERE seq = 2;")
        .unwrap();
    let err = j.verify_chain(None).unwrap_err();
    assert!(matches!(err, JournalError::ChainBroken { seq: 2, .. }), "{err}");

    // A fake tombstone with no audit event.
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(&j, vec![toy("s", json!({"n": 1})), toy("s", json!({"n": 2}))]);
    let c = raw(dir.path());
    c.execute_batch(
        "DROP TRIGGER events_no_update; UPDATE events SET payload = \
         '{\"at\":\"x\",\"by\":\"y\",\"reason\":\"z\",\"redacted\":true}' WHERE seq = 1;",
    )
    .unwrap();
    assert!(matches!(
        j.verify_chain(None),
        Err(JournalError::ChainBroken { seq: 1, .. })
    ));

    // A changed header field.
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(&j, vec![toy("s", json!({"n": 1})), toy("s", json!({"n": 2}))]);
    raw(dir.path())
        .execute_batch("DROP TRIGGER events_no_update; UPDATE events SET actor = 'eve' WHERE seq = 1;")
        .unwrap();
    assert!(matches!(
        j.verify_chain(None),
        Err(JournalError::ChainBroken { seq: 1, .. })
    ));

    // A removed tail row.
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(&j, vec![toy("s", json!({"n": 1})), toy("s", json!({"n": 2}))]);
    raw(dir.path())
        .execute_batch("DROP TRIGGER events_no_delete; DELETE FROM events WHERE seq = 2;")
        .unwrap();
    assert!(matches!(j.verify_chain(None), Err(JournalError::ChainBroken { .. })));

    // A removed middle row.
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(
        &j,
        vec![
            toy("s", json!({"n": 1})),
            toy("s", json!({"n": 2})),
            toy("s", json!({"n": 3})),
        ],
    );
    raw(dir.path())
        .execute_batch("DROP TRIGGER events_no_delete; DELETE FROM events WHERE seq = 2;")
        .unwrap();
    assert!(matches!(
        j.verify_chain(None),
        Err(JournalError::ChainBroken { seq: 3, .. })
    ));
}

#[test]
fn the_head_is_signed_with_a_key_the_database_does_not_hold() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(ManualClock::at(T0));
    o.head_key = Some(b"test-head-key-not-in-the-db".to_vec());
    let j = Journal::open(dir.path(), o.clone()).unwrap();
    let e = commit(&j, vec![toy("s", json!({"n": 1}))]);
    let r = j.verify_chain(None).unwrap();
    assert_eq!(r.head_mac, HeadMac::Valid);
    // A wrong expected checkpoint is reported.
    let wrong = Checkpoint { seq: 1, hash: [0; 32] };
    assert!(j.verify_chain(Some(wrong)).is_err());
    let beyond = Checkpoint {
        seq: 5,
        hash: e[0].hash,
    };
    assert!(j.verify_chain(Some(beyond)).is_err());
    j.close();
    // The same file under another key fails.
    o.head_key = Some(b"another-key".to_vec());
    let j = Journal::open(dir.path(), o).unwrap();
    assert!(matches!(j.verify_chain(None), Err(JournalError::ChainBroken { .. })));
    // Without a key the HMAC is not checked.
    j.close();
    let j = open(dir.path());
    assert_eq!(j.verify_chain(None).unwrap().head_mac, HeadMac::NotChecked);
    let db_bytes = std::fs::read(dir.path().join("journal.db")).unwrap();
    assert!(
        !db_bytes.windows(10).any(|w| w == b"test-head-"),
        "the key is not stored"
    );
}

fn network(_: &Path) -> std::io::Result<FsKind> {
    Ok(FsKind::Network)
}
fn fuse(_: &Path) -> std::io::Result<FsKind> {
    Ok(FsKind::Fuse)
}

#[test]
fn network_and_fuse_filesystems_are_refused() {
    for (check, kind) in [(network as db::FsCheck, FsKind::Network), (fuse, FsKind::Fuse)] {
        let dir = tempfile::tempdir().unwrap();
        let mut o = opts(ManualClock::at(T0));
        o.pragmas.fs_check = check;
        let err = Journal::open(&dir.path().join("data"), o).unwrap_err();
        assert!(matches!(err, JournalError::NotLocal(k) if k == kind), "{err}");
        assert!(
            !dir.path().join("data").exists(),
            "nothing is created on a refused filesystem"
        );
        let pragmas = Pragmas {
            fs_check: check,
            ..Pragmas::transcript()
        };
        assert!(TranscriptStore::open(&dir.path().join("t"), pragmas).is_err());
    }
}

#[test]
fn files_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let j = Journal::open(&data, opts(ManualClock::at(T0))).unwrap();
    commit(&j, vec![toy("s", json!({}))]);
    let blob = j.cas().put(b"x").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&data.join("journal.db")), 0o600);
        assert_eq!(mode(&data.join("journal.db-wal")), 0o600);
        assert_eq!(mode(&j.cas().path_of(&blob)), 0o600);
        assert_eq!(mode(&data.join("cas")), 0o700);
    }
    let _ = blob;
}

#[test]
fn idempotency_reuse_with_another_digest_is_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let w = j.writer();
    w.submit(|tx| {
        tx.put_idem(
            "ingress",
            "key-1",
            b"digest-a",
            "{\"run\":\"run-1\"}",
            Some(TsUs(T0 + 10)),
        )
    })
    .wait()
    .unwrap();
    // The same digest replays.
    w.submit(|tx| tx.put_idem("ingress", "key-1", b"digest-a", "{\"other\":1}", None))
        .wait()
        .unwrap();
    let r = j.readers().idem("ingress", "key-1").unwrap().unwrap();
    assert_eq!(r.response, "{\"run\":\"run-1\"}");
    assert_eq!(r.expires, Some(TsUs(T0 + 10)));
    assert_eq!(r.digest, b"digest-a");
    let e = w
        .submit(|tx| tx.put_idem("ingress", "key-1", b"digest-b", "{}", None))
        .wait()
        .unwrap_err();
    assert_eq!(e, TxError::Conflict(kordlet_journal::idempotency::CONFLICT_TEXT.into()));
    // Another scope is independent.
    w.submit(|tx| tx.put_idem("publication", "key-1", b"digest-b", "{}", None))
        .wait()
        .unwrap();
    assert!(j.readers().idem("ingress", "key-2").unwrap().is_none());
    // The key is stored hashed, never as text.
    let c = raw(dir.path());
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM idempotency WHERE CAST(key_hash AS TEXT) LIKE '%key-1%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 0);
}

#[test]
fn cas_put_link_verifies_the_hash() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(&dir.path().join("data"));
    let cas = j.cas();
    let src = dir.path().join("bundle.bin");
    std::fs::write(&src, b"bundle bytes").unwrap();
    let d = cas.put_link(&src).unwrap();
    assert_eq!(d, Sha256::of(b"bundle bytes"));
    assert_eq!(cas.get(&d).unwrap().unwrap(), b"bundle bytes");
    let other = dir.path().join("other.bin");
    std::fs::write(&other, b"different bytes").unwrap();
    let err = cas
        .put_link_verified(&other, &Sha256::of(b"expected bytes"))
        .unwrap_err();
    assert!(matches!(err, JournalError::Invalid(_)), "{err}");
    assert!(!cas.contains(&Sha256::of(b"different bytes")).unwrap());
    assert!(!cas.contains(&Sha256::of(b"expected bytes")).unwrap());
    assert_eq!(
        cas.put_link_verified(&other, &Sha256::of(b"different bytes")).unwrap(),
        Sha256::of(b"different bytes")
    );
}

#[test]
fn cas_refuses_blobs_over_64_mib() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let big = vec![0u8; (kordlet_journal::cas::MAX_BLOB + 1) as usize];
    assert!(matches!(j.cas().put(&big), Err(JournalError::Invalid(_))));
}

fn toy_fold(tx: &mut Tx<'_>, e: &Envelope) -> Result<(), TxError> {
    if e.kind != "toy.set" {
        return Ok(());
    }
    let id = e.payload["entity"].as_str().unwrap_or("none").to_string();
    let mut doc = tx.entity(RUN, &id)?.unwrap_or(EntityDoc {
        kind: RUN,
        id: id.clone(),
        rev: 0,
        status: None,
        doc: json!({"id": id}),
    });
    let key = e.payload["key"].as_str().unwrap_or("k").to_string();
    doc.doc[key.as_str()] = e.payload["value"].clone();
    doc.status = doc.doc.get("status").and_then(Value::as_str).map(str::to_string);
    doc.rev += 1;
    tx.put_entity(&doc)
}

fn by_status(doc: &Value) -> Vec<IndexArg> {
    doc.get("status")
        .and_then(Value::as_str)
        .map(|s| vec![s.into()])
        .unwrap_or_default()
}

fn by_project_status(doc: &Value) -> Vec<IndexArg> {
    match (
        doc.get("project").and_then(Value::as_str),
        doc.get("status").and_then(Value::as_str),
    ) {
        (Some(p), Some(s)) => vec![p.into(), s.into()],
        _ => vec![],
    }
}

fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: "run_status",
            kind: RUN,
            columns: &["status"],
            extract: by_status,
        },
        IndexSpec {
            name: "run_project_status",
            kind: RUN,
            columns: &["project", "status"],
            extract: by_project_status,
        },
    ]
}

fn index_rows(dir: &Path) -> BTreeMap<String, Vec<(String, String)>> {
    let c = raw(dir);
    let mut out = BTreeMap::new();
    for t in ["ix_run_status", "ix_run_project_status"] {
        let mut stmt = c.prepare(&format!("SELECT * FROM {t} ORDER BY id")).unwrap();
        let n = stmt.column_count();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| {
                let mut vals = Vec::new();
                for i in 1..n {
                    vals.push(format!("{:?}", r.get::<_, rusqlite::types::Value>(i)?));
                }
                Ok((r.get::<_, String>(0)?, vals.join(",")))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        out.insert(t.to_string(), rows);
    }
    out
}

fn toy_stream() -> impl Strategy<Value = Vec<(u8, u8, u8)>> {
    prop::collection::vec((0u8..6, 0u8..4, 0u8..5), 1..60)
}

fn toy_event((entity, key, value): (u8, u8, u8)) -> kordlet_types::NewEvent {
    let keys = ["status", "project", "title", "note"];
    let values = ["queued", "running", "demo", "acme/demo", "done"];
    toy(
        &format!("run:r{entity}"),
        json!({"entity": format!("r{entity}"), "key": keys[key as usize], "value": values[value as usize]}),
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 16, ..ProptestConfig::default() })]

    #[test]
    fn rebuild_from_events_equals_live(stream in toy_stream()) {
        let dir = tempfile::tempdir().unwrap();
        let mut o = fast_opts(ManualClock::at(T0));
        o.indexes = indexes();
        let j = Journal::open(dir.path(), o).unwrap();
        for item in stream {
            j.writer()
                .submit(move |tx| {
                    let envs = tx.append(vec![toy_event(item)], TsUs(T0))?;
                    for e in &envs {
                        toy_fold(tx, e)?;
                    }
                    Ok(())
                })
                .wait()
                .unwrap();
        }
        let live = j.readers().all_entities().unwrap();
        let live_ix = index_rows(dir.path());
        let head = j.readers().head().unwrap();
        let report = j.rebuild(toy_fold).unwrap();
        prop_assert_eq!(report.documents as usize, live.len());
        prop_assert_eq!(j.readers().all_entities().unwrap(), live);
        prop_assert_eq!(index_rows(dir.path()), live_ix);
        prop_assert_eq!(j.readers().head().unwrap(), head);
        j.verify_chain(None).unwrap();
    }
}

#[test]
fn rebuild_neither_reads_nor_changes_non_journaled_state() {
    let run = |with_side_state: bool| {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(dir.path(), fast_opts(ManualClock::at(T0))).unwrap();
        for i in 0..20u8 {
            j.writer()
                .submit(move |tx| {
                    let envs = tx.append(vec![toy_event((i % 3, i % 4, i % 5))], TsUs(T0 + i64::from(i)))?;
                    toy_fold(tx, &envs[0])?;
                    if with_side_state {
                        tx.lease_put(&LeaseState {
                            step: format!("step-{}", i % 3),
                            attempt: 1,
                            token_hash: vec![i; 32],
                            lease_until_us: 90_000_000 + u64::from(i),
                            last_beat_us: u64::from(i),
                        })?;
                        tx.seen_put("worker-1", TsUs(T0 + i64::from(i)), "{\"load\":1}")?;
                        tx.volatile_put(RUN, "r0", "poll_count", Some(&json!(i)))?;
                    }
                    Ok(())
                })
                .wait()
                .unwrap();
        }
        let leases = j.readers().leases().unwrap();
        let seen = j.readers().worker_seen("worker-1").unwrap();
        let vol = j.readers().volatile(RUN, "r0", "poll_count").unwrap();
        let live = j.readers().all_entities().unwrap();
        j.rebuild(toy_fold).unwrap();
        assert_eq!(j.readers().all_entities().unwrap(), live);
        assert_eq!(j.readers().leases().unwrap(), leases);
        assert_eq!(j.readers().worker_seen("worker-1").unwrap(), seen);
        assert_eq!(j.readers().volatile(RUN, "r0", "poll_count").unwrap(), vol);
        (j.verify_chain(None).unwrap().head, live, leases.len())
    };
    let (head_a, live_a, leases_a) = run(true);
    let (head_b, live_b, leases_b) = run(false);
    assert_eq!(
        head_a, head_b,
        "the chain is identical with and without non-journaled state"
    );
    assert_eq!(live_a, live_b);
    assert_eq!((leases_a, leases_b), (3, 0));
}

#[test]
fn a_file_that_needs_a_newer_reader_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    open(dir.path()).close();
    raw(dir.path())
        .execute(
            "UPDATE meta SET value = CAST('99' AS BLOB) WHERE key = 'min_reader'",
            [],
        )
        .unwrap();
    let err = Journal::open(dir.path(), opts(ManualClock::at(T0))).unwrap_err();
    assert!(
        matches!(err, JournalError::TooNew { min_reader: 99, ours } if ours == SCHEMA_VERSION),
        "{err}"
    );
}

/// The upgrade drill (R13): a newer release adds a table, a column and an event kind and raises `user_version`
/// without touching `min_reader`; this release must open the file after that work was committed and keep serving.
#[test]
fn upgrade_drill_a_newer_file_opens_and_serves() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(&j, vec![v1("run-1", "run.created")]);
    j.close();
    // What release N+1 does to the file.
    let c = raw(dir.path());
    c.execute_batch(&format!(
        "CREATE TABLE future_things (id TEXT PRIMARY KEY, data TEXT) STRICT; \
         INSERT INTO future_things VALUES ('a', '{{}}'); \
         ALTER TABLE entities ADD COLUMN future_col TEXT; \
         CREATE TABLE ix_future_index (id TEXT PRIMARY KEY, c_x ANY) STRICT; \
         INSERT INTO meta (key, value) VALUES ('index:future_index', CAST('run|x' AS BLOB)); \
         CREATE TABLE ix_not_an_index (id TEXT PRIMARY KEY) STRICT; \
         PRAGMA user_version = {};",
        SCHEMA_VERSION + 1
    ))
    .unwrap();
    drop(c);
    let j = open(dir.path());
    let future = kordlet_types::NewEvent {
        stream: "future:1".into(),
        event: Event::Opaque(kordlet_types::events::opaque::OpaqueEvent::new(
            "future.kind",
            3,
            json!({"shape": "unknown", "n": 1.5}),
        )),
        actor: "system".into(),
        cause: None,
        corr: None,
    };
    let known_newer = kordlet_types::NewEvent {
        stream: "system".into(),
        event: Event::decode(
            "system.started",
            9,
            &json!({"version": "9.9.9", "epoch": 1, "mode": "parity", "x": 1}),
        )
        .unwrap(),
        actor: "system".into(),
        cause: None,
        corr: None,
    };
    commit(&j, vec![future, known_newer]);
    j.close();
    // Release N reopens the file N+1 committed to.
    let j = open(dir.path());
    commit(&j, vec![toy("s", json!({"after": "revert"}))]);
    let all = j.readers().events_after(0, 10).unwrap();
    assert_eq!(all.len(), 4);
    assert!(matches!(all[1].event().unwrap(), Event::Opaque(ref o) if o.kind == "future.kind" && o.ver == 3));
    assert!(matches!(all[2].event().unwrap(), Event::Opaque(ref o) if o.kind == "system.started" && o.ver == 9));
    assert_eq!(all[1].payload["n"], json!(1.5));
    j.writer()
        .submit(|tx| {
            tx.put_entity(&EntityDoc {
                kind: RUN,
                id: "run-1".into(),
                rev: 1,
                status: Some("queued".into()),
                doc: json!({"status": "queued"}),
            })
        })
        .wait()
        .unwrap();
    assert!(j.readers().entity(RUN, "run-1").unwrap().is_some());
    j.verify_chain(None).unwrap();
    let c = raw(dir.path());
    let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION + 1, "an older binary never lowers user_version");
    let n: i64 = c
        .query_row("SELECT COUNT(*) FROM future_things", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1, "unknown tables are kept");
    let gone: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'ix_future_index'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        gone, 0,
        "an undeclared index table is dropped, to be rebuilt by its owner"
    );
    let kept: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'ix_not_an_index'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1, "a table no index declaration created is left alone");
}

#[test]
fn a_full_disk_releases_the_reserve_and_reports_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(ManualClock::at(T0));
    o.pragmas.max_page_count = Some(64);
    let j = Journal::open(dir.path(), o).unwrap();
    let first = commit(&j, vec![toy("s", json!({"n": 0}))]);
    assert!(j.reserve_present());
    let blob = "x".repeat(4000);
    let mut full = None;
    for i in 0..200 {
        let b = blob.clone();
        let r = j
            .writer()
            .submit(move |tx| tx.append(vec![toy("s", json!({"n": i, "b": b}))], TsUs(T0)))
            .wait();
        if let Err(e) = r {
            full = Some(e);
            break;
        }
    }
    assert_eq!(full, Some(TxError::DiskFull));
    assert!(j.disk_full());
    assert!(!j.reserve_present());
    assert!(!dir.path().join("reserve").exists());
    let r = j.verify_chain(None).unwrap();
    assert!(r.rows >= 1);
    assert_eq!(j.readers().event(1).unwrap().unwrap().hash, first[0].hash);
    j.restore_reserve().unwrap();
    assert!(j.reserve_present() && !j.disk_full());
}

fn low_space(_: &Path) -> std::io::Result<u64> {
    Ok(1024)
}

#[test]
fn the_pre_commit_check_refuses_when_free_space_is_low() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(ManualClock::at(T0));
    o.free_bytes = Some(low_space);
    o.min_free_bytes = 1024 * 1024 * 1024;
    let j = Journal::open(dir.path(), o).unwrap();
    let w = j.writer();
    let refused = w.submit(|tx| tx.append(vec![toy("s", json!({"new": "work"}))], TsUs(T0)));
    let degraded =
        w.submit_below_floor(|tx| tx.append(vec![toy("system", json!({"degraded": "disk_full"}))], TsUs(T0)));
    assert_eq!(
        refused.wait().unwrap_err(),
        TxError::LowDisk {
            free: 1024,
            floor: 1024 * 1024 * 1024
        },
        "the refusal carries the numbers"
    );
    let degraded = degraded.wait().unwrap();
    assert_eq!(degraded.events[0].payload["degraded"], "disk_full");
    assert_eq!(j.verify_chain(None).unwrap().rows, 1);
    assert!(!j.disk_full(), "below the floor is not a full disk");
    assert!(j.reserve_present(), "only a real full disk releases the reserve");
    let e: JournalError = TxError::LowDisk { free: 1, floor: 2 }.into();
    assert!(e.to_string().contains("1 bytes") && e.to_string().contains("2 bytes"));
}

fn no_space_for_the_reserve(_: &mut std::fs::File, _: u64) -> std::io::Result<()> {
    Err(std::io::Error::other("no space left on device"))
}

#[test]
fn a_journal_opens_read_only_degraded_when_the_reserve_cannot_be_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(ManualClock::at(T0));
    o.reserve_fill = no_space_for_the_reserve;
    let j = Journal::open(dir.path(), o).unwrap();
    assert!(!j.reserve_present());
    assert!(
        j.disk_full(),
        "the controller starts in its degraded mode instead of crash-looping"
    );
    assert!(!dir.path().join("reserve").exists(), "no partial reserve is left");
    assert!(j.restore_reserve().is_err(), "the disk is still full");
    assert!(j.disk_full());
    j.close();
    // Space returned: the next open has its reserve again.
    let j = open(dir.path());
    assert!(j.reserve_present() && !j.disk_full());
}

#[test]
fn authority_epochs_are_acquired_released_and_stamped_on_events() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let before = commit(&j, vec![toy("s", json!({"n": 0}))]);
    assert_eq!(before[0].epoch, 0);
    assert_eq!(j.readers().epoch().unwrap(), 0);
    let (epoch, events) = j
        .writer()
        .submit(|tx| {
            assert_eq!(tx.current_epoch()?, 0);
            let e = tx.authority_acquire("controller-a", TsUs(T0))?;
            let ev = tx.append(vec![toy("system", json!({"authority": "acquired"}))], TsUs(T0))?;
            Ok((e, ev))
        })
        .wait()
        .unwrap()
        .value;
    assert_eq!(epoch, 1);
    assert_eq!(
        events[0].epoch, 1,
        "events appended after the acquire carry the new epoch"
    );
    assert_eq!(commit(&j, vec![toy("s", json!({"n": 1}))])[0].epoch, 1);
    assert_eq!(j.readers().epoch().unwrap(), 1);
    let second = j
        .writer()
        .submit(|tx| tx.authority_acquire("controller-b", TsUs(T0 + 1)))
        .wait()
        .unwrap()
        .value;
    assert_eq!(second, 2);
    let w = j.writer();
    assert!(
        matches!(
            w.submit(|tx| tx.authority_release(1, "handback", TsUs(T0 + 2))).wait(),
            Err(TxError::Conflict(_))
        ),
        "epoch 1 was superseded"
    );
    assert!(matches!(
        w.submit(|tx| tx.authority_release(9, "handback", TsUs(T0 + 2))).wait(),
        Err(TxError::NotFound(_))
    ));
    w.submit(|tx| tx.authority_release(2, "handback", TsUs(T0 + 2)))
        .wait()
        .unwrap();
    assert!(matches!(
        w.submit(|tx| tx.authority_acquire("", TsUs(T0))).wait(),
        Err(TxError::Invalid(_))
    ));
    assert_eq!(commit(&j, vec![toy("s", json!({"n": 2}))])[0].epoch, 2);
    j.verify_chain(None).unwrap();
}

#[test]
fn expired_idempotency_receipts_are_purged_only_outside_the_compat_window() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let w = j.writer();
    w.submit(|tx| {
        tx.put_idem("ingress", "old", b"d", "{}", Some(TsUs(T0 + 10)))?;
        tx.put_idem("ingress", "new", b"d", "{}", Some(TsUs(T0 + 1000)))?;
        tx.put_idem("publication", "forever", b"d", "{}", None)?;
        tx.put_setting("compat_window_open", &json!(true))
    })
    .wait()
    .unwrap();
    let n = w
        .submit(|tx| tx.purge_idempotency(TsUs(T0 + 500)))
        .wait()
        .unwrap()
        .value;
    assert_eq!(n, 0, "nothing is pruned while the compat window is open");
    assert!(
        j.readers().idem("ingress", "old").unwrap().is_some(),
        "an unpurged receipt still replays"
    );
    w.submit(|tx| tx.put_setting("compat_window_open", &json!(false)))
        .wait()
        .unwrap();
    let n = w
        .submit(|tx| tx.purge_idempotency(TsUs(T0 + 500)))
        .wait()
        .unwrap()
        .value;
    assert_eq!(n, 1);
    assert!(j.readers().idem("ingress", "old").unwrap().is_none());
    assert!(j.readers().idem("ingress", "new").unwrap().is_some());
    assert!(j.readers().idem("publication", "forever").unwrap().is_some());
}

#[test]
fn a_journal_dropped_by_its_own_writer_job_does_not_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let w = j.writer();
    let held = j.clone();
    // The job holds the last clone of the journal and drops it on the writer thread.
    let t = w.submit(move |_tx| {
        drop(held);
        Ok(())
    });
    j.close();
    t.wait().unwrap();
    let late = w.submit(|tx| tx.append(vec![toy("s", json!({}))], TsUs(T0))).wait();
    assert_eq!(late.unwrap_err(), TxError::WriterGone);
}

#[test]
fn timers_are_durable_and_fire_once() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let t = |id: &str, due: i64| Timer {
        id: id.into(),
        due: TsUs(due),
        stream: "step:s1".into(),
        kind: "lease.expiry".into(),
        payload: json!({"step": "s1"}),
    };
    let (a, b, c) = (t("t-a", T0 + 10), t("t-b", T0 + 5), t("t-c", T0 + 50));
    j.writer()
        .submit(move |tx| {
            tx.timer_set(a)?;
            tx.timer_set(b)?;
            tx.timer_set(c)?;
            tx.timer_cancel("t-c")?;
            tx.timer_cancel("unknown")
        })
        .wait()
        .unwrap();
    j.close();
    let j = open(dir.path());
    let due: Vec<_> = j
        .readers()
        .due_timers(TsUs(T0 + 10))
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(due, vec!["t-b", "t-a"]);
    assert_eq!(j.readers().next_timer().unwrap(), Some(TsUs(T0 + 5)));
    j.writer()
        .submit(|tx| {
            let fired = tx.append(vec![toy("step:s1", json!({"expired": true}))], TsUs(T0 + 10))?;
            tx.timer_fired("t-b", fired[0].seq)
        })
        .wait()
        .unwrap();
    let due: Vec<_> = j
        .readers()
        .due_timers(TsUs(T0 + 100))
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(due, vec!["t-a"]);
    assert_eq!(
        j.writer().submit(|tx| tx.timer_fired("nope", 1)).wait().unwrap_err(),
        TxError::NotFound("timer nope".into())
    );
}

#[test]
fn settings_leases_liveness_and_volatile_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let j = Journal::open(dir.path(), opts(clock.clone())).unwrap();
    let lease = LeaseState {
        step: "step-1".into(),
        attempt: 2,
        token_hash: vec![9; 32],
        lease_until_us: 90_000_000,
        last_beat_us: 5,
    };
    let l2 = lease.clone();
    j.writer()
        .submit(move |tx| {
            tx.put_setting("paused", &json!({"by": "owner"}))?;
            tx.lease_put(&LeaseState {
                attempt: 1,
                ..l2.clone()
            })?;
            tx.lease_put(&l2)?;
            tx.seen_put("worker-1", TsUs(T0 + 1), "{\"disk\":1}")?;
            tx.volatile_put(RUN, "run-1", "last_poll", Some(&json!(T0)))?;
            tx.volatile_put(RUN, "run-1", "gone", Some(&json!(1)))?;
            tx.volatile_put(RUN, "run-1", "gone", None)
        })
        .wait()
        .unwrap();
    let r = j.readers();
    assert_eq!(r.setting("paused").unwrap(), Some(json!({"by": "owner"})));
    assert_eq!(r.lease("step-1").unwrap(), Some(lease.clone()), "the newest attempt");
    assert_eq!(r.leases().unwrap().len(), 2);
    assert_eq!(
        r.worker_seen("worker-1").unwrap(),
        Some((TsUs(T0 + 1), "{\"disk\":1}".into()))
    );
    assert_eq!(r.volatile(RUN, "run-1", "last_poll").unwrap(), Some(json!(T0)));
    assert_eq!(r.volatile(RUN, "run-1", "gone").unwrap(), None);
    assert_eq!(
        r.last_alive().unwrap(),
        Some(TsUs(T0)),
        "the writer stamps last_alive_us with every commit"
    );
    clock.advance(7_000_000);
    j.writer()
        .submit(|tx| {
            tx.lease_drop("step-1", 2)?;
            tx.lease_drop("step-1", 1)
        })
        .wait()
        .unwrap();
    assert_eq!(r.lease("step-1").unwrap(), None);
    assert_eq!(r.last_alive().unwrap(), Some(TsUs(T0 + 7_000_000)));
    assert_eq!(j.verify_chain(None).unwrap().rows, 0, "none of this is journaled");
    let in_tx = j
        .writer()
        .submit(|tx| {
            Ok((
                tx.setting("paused")?,
                tx.seen("worker-1")?,
                tx.volatile(RUN, "run-1", "last_poll")?,
            ))
        })
        .wait()
        .unwrap()
        .value;
    assert_eq!(in_tx.0, Some(json!({"by": "owner"})));
    assert!(in_tx.1.is_some() && in_tx.2.is_some());
}

#[test]
fn the_writer_stamps_last_alive_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let mut o = opts(clock.clone());
    // The real idle timeout never fires in this test; the idle stamp is triggered by hand.
    o.group.alive_interval = std::time::Duration::from_secs(3600);
    let j = Journal::open(dir.path(), o).unwrap();
    assert_eq!(j.readers().last_alive().unwrap(), None);
    clock.advance(42);
    j.writer().stamp_alive().wait().unwrap();
    assert_eq!(j.readers().last_alive().unwrap(), Some(TsUs(T0 + 42)));
    clock.advance(8);
    j.writer().stamp_alive().wait().unwrap();
    assert_eq!(j.readers().last_alive().unwrap(), Some(TsUs(T0 + 50)));
    assert_eq!(j.verify_chain(None).unwrap().rows, 0, "an idle stamp journals nothing");
}

#[test]
fn indexes_serve_prefix_queries_in_insertion_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(ManualClock::at(T0));
    o.indexes = indexes();
    let j = Journal::open(dir.path(), o.clone()).unwrap();
    let doc = |id: &str, project: &str, status: &str| EntityDoc {
        kind: RUN,
        id: id.into(),
        rev: 1,
        status: Some(status.into()),
        doc: json!({"project": project, "status": status}),
    };
    let docs = vec![
        doc("run-b", "demo", "queued"),
        doc("run-a", "demo", "running"),
        doc("run-c", "acme/demo", "queued"),
        doc("run-d", "demo", "queued"),
    ];
    j.writer()
        .submit(move |tx| {
            for d in &docs {
                tx.put_entity(d)?;
            }
            Ok(())
        })
        .wait()
        .unwrap();
    let ids = |v: Vec<EntityDoc>| v.into_iter().map(|d| d.id).collect::<Vec<_>>();
    let r = j.readers();
    assert_eq!(
        ids(r.by_index("run_status", &["queued".into()]).unwrap()),
        vec!["run-b", "run-c", "run-d"]
    );
    assert_eq!(
        ids(r
            .by_index("run_project_status", &["demo".into(), "queued".into()])
            .unwrap()),
        vec!["run-b", "run-d"]
    );
    assert_eq!(
        ids(r.by_index("run_project_status", &["demo".into()]).unwrap()),
        vec!["run-b", "run-a", "run-d"]
    );
    assert!(r.by_index("nope", &[]).is_err());
    assert!(r.by_index("run_status", &["a".into(), "b".into()]).is_err());
    // Moving a document between keys, and out of the index.
    j.writer()
        .submit(move |tx| {
            tx.put_entity(&doc("run-b", "demo", "done"))?;
            tx.put_entity(&EntityDoc {
                kind: RUN,
                id: "run-d".into(),
                rev: 2,
                status: None,
                doc: json!({"project": "demo"}),
            })?;
            Ok(ids(tx.by_index("run_status", &["queued".into()])?))
        })
        .wait()
        .map(|c| assert_eq!(c.value, vec!["run-c"]))
        .unwrap();
    j.close();
    // A changed declaration is recreated and refilled at open.
    fn by_project(doc: &Value) -> Vec<IndexArg> {
        doc.get("project")
            .and_then(Value::as_str)
            .map(|s| vec![s.into()])
            .unwrap_or_default()
    }
    o.indexes = vec![IndexSpec {
        name: "run_status",
        kind: RUN,
        columns: &["project"],
        extract: by_project,
    }];
    let j = Journal::open(dir.path(), o).unwrap();
    assert_eq!(
        ids(j.readers().by_index("run_status", &["demo".into()]).unwrap()),
        vec!["run-b", "run-a", "run-d"]
    );
    let c = raw(dir.path());
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'ix_run_project_status'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 0);
}

struct Counter(Arc<AtomicUsize>);

impl Projection for Counter {
    fn name(&self) -> &'static str {
        "counter"
    }
    fn apply(&mut self, tx: &mut Tx<'_>, e: &Envelope) -> Result<(), TxError> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        tx.put_setting("projected", &json!({"n": n, "last": e.seq}))
    }
}

#[test]
fn projections_write_inside_the_job_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let count = Arc::new(AtomicUsize::new(0));
    j.writer()
        .register_projection(Box::new(Counter(count.clone())))
        .unwrap();
    commit(&j, vec![toy("s", json!({})), toy("s", json!({}))]);
    assert_eq!(
        j.readers().setting("projected").unwrap(),
        Some(json!({"n": 2, "last": 2}))
    );
    let r = j
        .writer()
        .submit(|tx| {
            tx.append(vec![toy("s", json!({}))], TsUs(T0))?;
            Err::<(), _>(TxError::Invalid("no".into()))
        })
        .wait();
    assert!(r.is_err());
    assert_eq!(
        j.readers().setting("projected").unwrap(),
        Some(json!({"n": 2, "last": 2})),
        "rolled back with the job"
    );
}

#[test]
fn backup_runs_while_the_writer_commits() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let j = Journal::open(&data, fast_opts(ManualClock::at(T0))).unwrap();
    commit(&j, vec![toy("s", json!({"n": 1}))]);
    let blob = j.cas().put(b"evidence").unwrap();
    let ts = TranscriptStore::open(
        &data,
        Pragmas {
            fs_check: local,
            ..Pragmas::transcript()
        },
    )
    .unwrap();
    ts.upsert("job-1", "run-1", vec![json!({"id": "e1", "kind": "message"})])
        .unwrap();
    // Writers keep committing while the backup runs.
    let busy: Vec<_> = (0..200)
        .map(|i| {
            j.writer()
                .submit(move |tx| tx.append(vec![toy("busy", json!({"i": i}))], TsUs(T0)))
        })
        .collect();
    let dest = dir.path().join("backup-1");
    let m = j.backup(&dest).unwrap();
    for t in busy {
        t.wait().unwrap();
    }
    assert_eq!(m.format, "kordlet-backup/1");
    assert_eq!(m.schema_version, SCHEMA_VERSION);
    assert!(m.files.iter().any(|f| f.path == "journal.db"));
    assert!(m.files.iter().any(|f| f.path == "transcript.db"));
    assert!(m.files.iter().any(|f| f.path.ends_with(&blob.hex())));
    kordlet_journal::backup::verify_backup(&dest).unwrap();
    assert!(j.backup(&dest).is_err(), "an existing destination is refused");
    // The copy is a working journal whose chain verifies at the recorded head.
    let copy = Journal::open(&dest, opts(ManualClock::at(T0))).unwrap();
    let report = copy.verify_chain(None).unwrap();
    assert_eq!(report.head.map(|h| h.to_text()), m.head);
    assert_eq!(copy.cas().get(&blob).unwrap().unwrap(), b"evidence");
}

#[test]
fn reopening_keeps_the_schema_and_the_data() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let e = commit(&j, vec![v1("run-1", "run.created")]);
    j.close();
    let j = open(dir.path());
    assert_eq!(j.readers().events_after(0, 10).unwrap(), e);
    let more = commit(&j, vec![v1("run-1", "run.blocked")]);
    assert_eq!(
        (more[0].seq, more[0].v1_cursor, more[0].prev_hash),
        (2, Some(2), e[0].hash)
    );
    let c = raw(dir.path());
    let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(v, SCHEMA_VERSION);
    assert!(
        !dir.path().join("backups").exists(),
        "a fresh file needs no pre-migration backup"
    );
}

#[test]
fn a_full_transcript_disk_tells_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    assert!(j.reserve_present());
    let p = Pragmas {
        fs_check: local,
        max_page_count: Some(32),
        ..Pragmas::transcript()
    };
    let ts = TranscriptStore::open_with_hook(dir.path(), p, Some(j.disk_full_hook())).unwrap();
    let text = "x".repeat(4000);
    let mut err = None;
    for i in 0..200 {
        if let Err(e) = ts.upsert("job-1", "run-1", vec![json!({"id": format!("e{i}"), "text": text})]) {
            err = Some(e);
            break;
        }
    }
    assert!(matches!(err, Some(JournalError::DiskFull)), "{err:?}");
    assert!(j.disk_full());
    assert!(!j.reserve_present());
    // The store keeps serving reads.
    assert!(ts.entry("job-1", "e0").unwrap().is_some());
}

#[test]
fn transcript_keeps_v1_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let p = Pragmas {
        fs_check: local,
        ..Pragmas::transcript()
    };
    let ts = TranscriptStore::open(dir.path(), p.clone()).unwrap();
    let imported = ts
        .import(vec![
            TranscriptRow {
                job_id: "job-1".into(),
                entry_id: "e1".into(),
                run_id: "run-1".into(),
                seq: 0,
                v1_seq: 40,
                data: json!({"id": "e1", "kind": "message", "text": "hi"}),
            },
            TranscriptRow {
                job_id: "job-1".into(),
                entry_id: "e2".into(),
                run_id: "run-1".into(),
                seq: 0,
                v1_seq: 41,
                data: json!({"id": "e2", "kind": "tool", "status": "running"}),
            },
        ])
        .unwrap();
    assert_eq!(
        imported.iter().map(|r| (r.seq, r.v1_seq)).collect::<Vec<_>>(),
        vec![(1, 40), (2, 41)]
    );
    let new = ts
        .upsert(
            "job-1",
            "run-1",
            vec![
                json!({"id": "e3", "kind": "message"}),
                json!({"id": "e2", "kind": "tool", "status": "completed"}),
            ],
        )
        .unwrap();
    assert_eq!(
        new.iter().map(|r| (r.seq, r.v1_seq)).collect::<Vec<_>>(),
        vec![(3, 42), (4, 43)]
    );
    // A v1 client holding cursor 41 sees what changed after it, in order; the updated entry moved to the end.
    let after = ts.after_v1(41, None, None, 100).unwrap();
    assert_eq!(
        after.iter().map(|r| r.entry_id.as_str()).collect::<Vec<_>>(),
        vec!["e3", "e2"]
    );
    assert_eq!(ts.after(0, Some("job-1"), None, 1).unwrap().len(), 1);
    assert_eq!(ts.after(0, None, Some("run-2"), 100).unwrap().len(), 0);
    assert_eq!(ts.entry("job-1", "e2").unwrap().unwrap().data["status"], "completed");
    assert_eq!(
        ts.tail("job-1", 2)
            .unwrap()
            .iter()
            .map(|r| r.entry_id.as_str())
            .collect::<Vec<_>>(),
        vec!["e3", "e2"]
    );
    assert_eq!(ts.v1_seq().unwrap(), 43);
    assert!(ts.upsert("job-1", "run-1", vec![json!({"kind": "message"})]).is_err());
    drop(ts);
    let ts = TranscriptStore::open(dir.path(), p).unwrap();
    assert_eq!(ts.v1_seq().unwrap(), 43);
    let c = db::open(
        &dir.path().join("transcript.db"),
        Mode::ReadOnly,
        Pragmas {
            fs_check: local,
            ..Pragmas::transcript()
        },
    )
    .unwrap();
    let sync: i64 = c.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
    assert_eq!(sync, 1, "transcript.db uses synchronous=NORMAL");
}

#[test]
fn retention_never_prunes_while_the_compat_window_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    let may = |j: &Journal| {
        j.readers()
            .with(|c| Ok(kordlet_journal::retention::may_prune(c)?))
            .unwrap()
    };
    assert!(may(&j));
    j.writer()
        .submit(|tx| tx.put_setting(kordlet_journal::settings::COMPAT_WINDOW_OPEN, &json!(true)))
        .wait()
        .unwrap();
    assert!(!may(&j));
}

#[test]
fn readers_do_not_block_on_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let j = open(dir.path());
    commit(&j, vec![toy("s", json!({"n": 1}))]);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let held = j.writer().submit(move |tx| {
        tx.append(vec![toy("s", json!({"n": 2}))], TsUs(T0))?;
        started_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        Ok(())
    });
    started_rx.recv().unwrap();
    // The writer holds an open transaction with an uncommitted event; a reader sees the committed state at once.
    assert_eq!(j.readers().events_after(0, 10).unwrap().len(), 1);
    go_tx.send(()).unwrap();
    held.wait().unwrap();
    assert_eq!(j.readers().events_after(0, 10).unwrap().len(), 2);
}
