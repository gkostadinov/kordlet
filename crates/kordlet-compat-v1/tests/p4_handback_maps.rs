//! The handback with `ActiveTimeBudget` (P4-02), `LinkV2` (P4-09) and `QuotaDispatch` (P5-02) on, end to end on a
//! journal imported from a v1 database in the v1 data shape, written by the test builder from a recorded v1 schema
//! (P3-01): the handback runs each mapping's `at_handback`, journals its events before `system.authority_released` in
//! the same transaction, and the mirror holds the mapped rows.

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
fn a_handback_with_every_flag_on_ends_lead_sessions_releases_held_cards_and_parks_template_runs() {
    let (_v1, _dir, j, epoch) = flagged();
    let card = |id: &str, lane: &str| EntityDoc {
        kind: kordlet_domain::entities::card::KIND,
        id: id.into(),
        rev: 1,
        status: None,
        doc: json!({"id": id, "project": "demo", "title": "Add CSV export", "description": "Add CSV export",
            "lane": lane, "assignee": {"harness": "claude"}, "autopilot": true, "run_id": null, "revision": 0,
            "created_at": "2026-01-01T00:00:00+00:00", "updated_at": "2026-01-01T00:00:00+00:00"}),
    };
    let run = |id: &str, extra: Value| {
        let mut doc = json!({"id": id, "project": "demo", "idea": "Add a feature", "source": "owner",
            "status": "implementing", "summary": "", "cycle": 1, "created_at": "2026-01-01T00:00:00+00:00",
            "updated_at": "2026-01-01T00:00:00+00:00"});
        for (k, v) in extra.as_object().unwrap() {
            doc[k] = v.clone();
        }
        kordlet_domain::entities::run::Run::from_v1(&doc).unwrap().to_doc(id, 1)
    };
    let session = |id: &str, status: &str| EntityDoc {
        kind: kordlet_domain::entities::session::KIND,
        id: id.into(),
        rev: 1,
        status: Some(status.into()),
        doc: json!({"id": id, "card_id": "card-lead", "run_id": "run-lead", "read_only": false, "status": status,
            "turns": [{"turn": "implement", "step_id": null}], "resume_ref": "slot:sess"}),
    };
    let docs = vec![
        card("card-lead", "implement"),
        card("card-held", "held"),
        run("run-lead", json!({"card_id": "card-lead"})),
        run("run-ops", json!({"template": "ops-change"})),
        session("sess-open", "open"),
        session("sess-ended", "ended"),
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
    let before = j.readers().head().unwrap().unwrap().seq;
    let mut all = Flags::none();
    for f in Flag::ALL {
        all.set(f, true);
    }
    let report = handback::handback(&j, &HandbackOpts { flags: all, ..opts() }).unwrap();
    assert_eq!(report.released_epoch, Some(epoch));
    let written = j.readers().events_after(before, 100).unwrap();
    let ended: Vec<&str> = written
        .iter()
        .filter(|e| e.kind == "session.ended")
        .map(|e| e.stream.as_str())
        .collect();
    assert_eq!(
        ended,
        ["session:sess-open"],
        "only the open session of the unfinished card"
    );
    assert!(written.iter().all(|e| e.actor == ACTOR));
    let sessions = j
        .readers()
        .entities_of(kordlet_domain::entities::session::KIND)
        .unwrap();
    assert!(sessions.iter().all(|s| s.doc["status"] == "ended"), "{sessions:?}");

    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let held = data_of(&conn, "SELECT data FROM board_cards WHERE id = ?1", "card-held");
    assert_eq!(
        (held["lane"].as_str(), held["autopilot"].as_bool()),
        (Some("backlog"), Some(false))
    );
    let lead = data_of(&conn, "SELECT data FROM board_cards WHERE id = ?1", "card-lead");
    assert_eq!(lead["lane"], "implement");
    let ops = data_of(&conn, "SELECT data FROM runs WHERE id = ?1", "run-ops");
    assert_eq!(
        (ops["status"].as_str(), ops["template"].as_str()),
        (Some("blocked"), Some("ops-change"))
    );
    let status: String = conn
        .query_row("SELECT status FROM runs WHERE id = ?1", ["run-ops"], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "blocked", "the column v1 filters on agrees with the document");
    let lead_run = data_of(&conn, "SELECT data FROM runs WHERE id = ?1", "run-lead");
    assert_eq!(
        lead_run["status"], "implementing",
        "the lead session's run carries on in v1"
    );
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

#[test]
fn a_handback_with_role_routing_keeps_the_reviewer_independent_of_a_routed_implementation() {
    let (_v1, _dir, j, epoch) = flagged();
    // An Auto card assigned to codex whose implementation was routed to claude, handed back before its review.
    let card = EntityDoc {
        kind: kordlet_domain::entities::card::KIND,
        id: "card-routed".into(),
        rev: 1,
        status: None,
        doc: json!({"id": "card-routed", "project": "demo", "title": "Route me", "description": "Route me",
            "lane": "implement", "assignee": {"harness": "codex"}, "autopilot": true, "run_id": "run-routed",
            "revision": 0, "route_draw": 0.5, "created_at": "2026-01-01T00:00:00+00:00",
            "updated_at": "2026-01-01T00:00:00+00:00"}),
    };
    let run = kordlet_domain::entities::run::Run::from_v1(&json!({"id": "run-routed", "project": "demo",
        "idea": "Route me", "source": "kanban:card-routed", "status": "implementing", "summary": "", "cycle": 0,
        "execution_mode": "lane", "card_id": "card-routed", "created_at": "2026-01-01T00:00:00+00:00",
        "updated_at": "2026-01-01T00:00:00+00:00"}))
    .unwrap()
    .to_doc("run-routed", 1);
    let step = kordlet_domain::entities::step::Step::from_v1(&json!({"id": "job-routed", "run_id": "run-routed",
        "project": "demo", "stage": "implement", "title": "Feature", "prompt": "p", "harness": "claude",
        "status": "succeeded", "depends_on": [], "attempt": 1, "max_attempts": 1, "cycle": 0,
        "created_at": "2026-01-01T00:00:00+00:00", "role_route": {"role": "lead", "v1_harness": "codex",
        "harness": "claude"}}))
    .unwrap()
    .to_doc("job-routed", 1);
    j.writer()
        .submit(move |tx| {
            tx.put_entity(&card)?;
            tx.put_entity(&run)?;
            tx.put_entity(&step)
        })
        .wait()
        .unwrap();
    let before = j.readers().head().unwrap().unwrap().seq;
    let mut flags = flags();
    flags.set(Flag::RoleRouting, true);
    let report = handback::handback(&j, &HandbackOpts { flags, ..opts() }).unwrap();
    assert_eq!(report.released_epoch, Some(epoch));
    let written = j.readers().events_after(before, 100).unwrap();
    let aligned: Vec<&str> = written
        .iter()
        .filter(|e| e.stream == "card:card-routed")
        .map(|e| e.actor.as_str())
        .collect();
    assert_eq!(
        aligned,
        [ACTOR],
        "one change, journaled by the handback before the release"
    );
    assert_eq!(written.last().unwrap().kind, "system.authority_released");
    // v1 reviews against the card's assignee (`board.py` `_review`): it is now the implementer's harness, so v1's
    // review takes codex, not the implementer's claude.
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let card = data_of(&conn, "SELECT data FROM board_cards WHERE id = ?1", "card-routed");
    assert_eq!(card["assignee"], json!({"harness": "claude"}));
}

#[test]
fn a_handback_writes_back_the_dedupe_rows_the_rust_controller_wrote() {
    // Under Rust authority: a hub task imported as a card, an archive session imported as a history card (the
    // document keyed by its run, without the run column), and a brainstorm request answered.
    let (_v1, _dir, j, epoch) = flagged();
    let origin = EntityDoc {
        kind: kordlet_domain::hub_intake::ORIGIN_KIND,
        id: "task-77".into(),
        rev: 1,
        status: None,
        doc: json!({"task_id": "task-77", "card_id": "card-hub", "project": "demo",
            "source_updated_at": "2026-01-02T00:00:00+00:00", "fingerprint": "abc",
            "imported_at": "2026-01-02T00:00:01+00:00"}),
    };
    let session = EntityDoc {
        kind: kordlet_domain::session_history::IMPORT_KIND,
        id: "run-history".into(),
        rev: 1,
        status: None,
        doc: json!({"session_key": "codex:s-1", "project": "demo", "card_id": "card-history",
            "updated_at": "2026-01-02T00:00:00+00:00", "source_identity": "codex|mac|thread-1"}),
    };
    let request_row = serde_json::Map::from_iter([
        ("id".to_string(), json!("r".repeat(64))),
        ("digest".to_string(), json!("d".repeat(64))),
        ("data".to_string(), json!({"draft": {"id": "draft-1"}})),
    ]);
    let receipt = kordlet_domain::view::v1_row_event("brainstorm_requests", &"r".repeat(64), request_row);
    let kordlet_types::Event::Fields(fields) = &receipt.event else {
        panic!("a field change")
    };
    let request = EntityDoc {
        kind: kordlet_domain::view::V1_PASSTHROUGH,
        id: fields.id.clone(),
        rev: 1,
        status: None,
        doc: serde_json::Value::Object(fields.set.clone()),
    };
    j.writer()
        .submit(move |tx| {
            tx.put_entity(&origin)?;
            tx.put_entity(&session)?;
            tx.put_entity(&request)
        })
        .wait()
        .unwrap();
    let report = handback::handback(&j, &opts()).unwrap();
    assert_eq!(report.released_epoch, Some(epoch));
    // v1 finds each: the hub task and the session are not imported again, the request is replayed.
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let origin: (String, String, String) = conn
        .query_row(
            "SELECT card_id, project, fingerprint FROM hub_intake_origins WHERE task_id = ?1",
            ["task-77"],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(origin, ("card-hub".into(), "demo".into(), "abc".into()));
    let session: (String, String, String) = conn
        .query_row(
            "SELECT run_id, card_id, source_identity FROM session_history_imports WHERE session_key = ?1",
            ["codex:s-1"],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        session,
        ("run-history".into(), "card-history".into(), "codex|mac|thread-1".into())
    );
    let (digest, data): (String, String) = conn
        .query_row(
            "SELECT digest, data FROM brainstorm_requests WHERE id = ?1",
            [&"r".repeat(64)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(digest, "d".repeat(64));
    assert_eq!(
        serde_json::from_str::<Value>(&data).unwrap(),
        json!({"draft": {"id": "draft-1"}})
    );
}

#[test]
fn a_handback_writes_back_a_waiting_merges_poll_counters() {
    // Under Rust authority a merge step answered `publication_pending`: the deciders keep its poll counters and
    // deadline in the volatile table, not in the document.
    let (_v1, _dir, j, epoch) = flagged();
    let step = kordlet_domain::entities::step::Step::from_v1(&json!({"id": "job-merge", "run_id": "run-merge",
        "project": "demo", "stage": "merge", "title": "Merge", "prompt": "", "harness": null, "status": "queued",
        "depends_on": [], "attempt": 1, "max_attempts": 2, "cycle": 0,
        "created_at": "2026-01-01T00:00:00+00:00", "publication_not_before": 1_767_225_720.5,
        "publication_pending": {"pending": true, "pr_number": 17, "head": "d".repeat(40),
            "target_branch": "release", "phase": "waiting_checks"}}))
    .unwrap()
    .to_doc("job-merge", 1);
    let polling = json!({"first_pending_at": 1_767_225_600.5, "deadline": 1_767_236_400.5, "polls": 1});
    let kept = polling.clone();
    j.writer()
        .submit(move |tx| {
            tx.put_entity(&step)?;
            tx.volatile_put(
                kordlet_domain::entities::step::KIND,
                "job-merge",
                kordlet_domain::publication::state::POLLING_KEY,
                Some(&kept),
            )
        })
        .wait()
        .unwrap();
    let report = handback::handback(&j, &opts()).unwrap();
    assert_eq!(report.released_epoch, Some(epoch));
    // v1 reads the deadline from the job (`controller.py` 962-968): without it a pending merge stops at once, as if
    // its poll limit were reached.
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let job = data_of(&conn, "SELECT data FROM jobs WHERE id = ?1", "job-merge");
    assert_eq!(job["publication_polling"], polling);
    assert_eq!(job["publication_pending"]["pr_number"], json!(17));
}

#[test]
fn a_handback_writes_rows_in_the_order_they_were_written() {
    // v1 reads messages and jobs without `ORDER BY` (rowid order) and takes the last message or the first stopped
    // step from it: the mirror must keep the order the rows were written in, whatever their ids sort as.
    let (_v1, _dir, j, _epoch) = flagged();
    let message = |id: &str, text: &str| {
        kordlet_domain::entities::message::Message::from_v1(&json!({"id": id, "run_id": "run-order",
            "role": "user", "text": text, "created_at": "2026-01-01T00:00:00+00:00"}))
        .unwrap()
        .to_doc(id, 1)
    };
    let job = |id: &str, stage: &str| {
        kordlet_domain::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-order", "project": "demo",
            "stage": stage, "title": stage, "prompt": "p", "status": "failed", "depends_on": [], "attempt": 1,
            "max_attempts": 1, "created_at": "2026-01-01T00:00:00+00:00"}))
        .unwrap()
        .to_doc(id, 1)
    };
    let run = kordlet_domain::entities::run::Run::from_v1(&json!({"id": "run-order", "project": "demo",
        "idea": "Order", "source": "owner", "status": "failed", "summary": "", "cycle": 0,
        "created_at": "2026-01-01T00:00:00+00:00", "updated_at": "2026-01-01T00:00:00+00:00"}))
    .unwrap()
    .to_doc("run-order", 1);
    let docs = vec![
        run,
        message("msg-z", "first"),
        message("msg-a", "second"),
        message("msg-m", "third"),
        job("job-z", "plan"),
        job("job-a", "implement"),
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
    let report = handback::handback(&j, &opts()).unwrap();
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let ids = |sql: &str| -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map(["run-order"], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    // v1's own reads: `SELECT data FROM messages WHERE run_id=?` and `... FROM jobs WHERE run_id=?`.
    assert_eq!(
        ids("SELECT id FROM messages WHERE run_id = ?1"),
        ["msg-z", "msg-a", "msg-m"]
    );
    assert_eq!(ids("SELECT id FROM jobs WHERE run_id = ?1"), ["job-z", "job-a"]);
}

#[test]
fn a_handback_drops_the_routing_ticket_of_a_claim_it_cut_short() {
    // Under Rust authority a worker's claim asked the router: the queued step holds the ticket and its answer, and
    // the handback ends the claim before the worker asks again.
    let (_v1, _dir, j, epoch) = flagged();
    let routing = json!({"route": {"worker_id": "worker-1", "harness": "claude"}, "candidates": ["worker-1"],
        "at": 1_767_225_600.5});
    let step = kordlet_domain::entities::step::Step::from_v1(&json!({"id": "job-ticket", "run_id": "run-ticket",
        "project": "demo", "stage": "implement", "title": "Write alpha", "prompt": "p", "harness": "claude",
        "status": "queued", "depends_on": [], "attempt": 0, "max_attempts": 1, "cycle": 0,
        "created_at": "2026-01-01T00:00:00+00:00", "routing": routing,
        "routing_pending": {"id": "1a1a3aeac209944a7b302d1c5eb0cf42", "until": 4_102_444_800.0,
            "candidates": ["worker-1"], "answer": {"worker_id": "worker-1", "harness": "claude"}}}))
    .unwrap()
    .to_doc("job-ticket", 1);
    j.writer().submit(move |tx| tx.put_entity(&step)).wait().unwrap();
    let report = handback::handback(&j, &opts()).unwrap();
    assert_eq!(report.released_epoch, Some(epoch));
    // v1 skips a queued job whose unexpired ticket it does not hold (`controller.py` 762-764): without the ticket its
    // first claim takes the step. Everything else on the job, its route cache included, is as the journal holds it.
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let job = data_of(&conn, "SELECT data FROM jobs WHERE id = ?1", "job-ticket");
    assert!(job.get("routing_pending").is_none(), "{job}");
    assert_eq!(job["routing"], routing);
    assert_eq!(
        (job["status"].clone(), job["attempt"].clone()),
        (json!("queued"), json!(0))
    );
}

#[test]
fn a_parallel_review_started_while_the_flag_was_on_reaches_v1_cancelled_after_the_flag_is_turned_off() {
    // The rollback path: `ParallelGates` is turned off first and authority handed back after. The open parallel review
    // that has not started must not reach v1 as a queued review that v1 would run beside its own.
    let (v1, _dir, j, epoch) = flagged();
    let run_id = v1.info["run_id"].as_str().unwrap().to_string();
    let review = |id: &str, gate: Value| {
        let doc = json!({"id": id, "run_id": run_id, "project": "demo", "stage": "review", "title": "Review",
            "prompt": "p", "harness": "claude", "status": "queued", "depends_on": [], "attempt": 0, "max_attempts": 2,
            "cycle": 0, "created_at": "2026-01-01T00:00:00+00:00", "parallel_gate": gate});
        kordlet_domain::entities::step::Step::from_v1(&doc)
            .unwrap()
            .to_doc(id, 1)
    };
    let gate = json!({"test_job_id": "job-test-open", "head": "b".repeat(40), "bundle": null});
    let docs = vec![review("job-parallel", gate), review("job-plain", Value::Null)];
    j.writer()
        .submit(move |tx| {
            for d in &docs {
                tx.put_entity(d)?;
            }
            Ok(())
        })
        .wait()
        .unwrap();
    let mut off = flags();
    off.set(Flag::ParallelGates, false);
    let report = handback::handback(&j, &HandbackOpts { flags: off, ..opts() }).unwrap();
    assert_eq!(report.released_epoch, Some(epoch));
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    let status = |id: &str| -> (String, Value) {
        let column: String = conn
            .query_row("SELECT status FROM jobs WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        (
            column,
            data_of(&conn, "SELECT data FROM jobs WHERE id = ?1", id)["status"].clone(),
        )
    };
    assert_eq!(status("job-parallel"), ("cancelled".to_string(), json!("cancelled")));
    assert_eq!(
        status("job-plain"),
        ("queued".to_string(), json!("queued")),
        "a v1 review is left alone"
    );
}

// AUTO-TITLE-01: a card the Rust controller named after its plan reaches v1 with its title and where the title came
// from, which v1 keeps without knowing it, so a flip back brings both home and a later plan renames only that card.
#[test]
fn a_handback_keeps_where_a_cards_title_came_from() {
    let (_v1, _dir, j, _epoch) = flagged();
    let cards: Vec<EntityDoc> = [
        ("card-named", "plan"),
        ("card-placeholder", "derived"),
        ("card-owned", "owner"),
    ]
    .iter()
    .map(|(id, source)| EntityDoc {
        kind: kordlet_domain::entities::card::KIND,
        id: (*id).into(),
        rev: 1,
        status: None,
        doc: json!({"id": id, "project": "demo", "title": "CSV export", "title_source": source,
                "description": "Add a CSV export to the reports page", "lane": "backlog", "autopilot": false,
                "run_id": null, "revision": 0, "created_at": "2026-01-01T00:00:00+00:00",
                "updated_at": "2026-01-01T00:00:00+00:00"}),
    })
    .collect();
    j.writer()
        .submit(move |tx| {
            for card in &cards {
                tx.put_entity(card)?;
            }
            Ok(())
        })
        .wait()
        .unwrap();
    let report = handback::handback(&j, &opts()).unwrap();
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, pragmas()).unwrap();
    for (id, source) in [
        ("card-named", "plan"),
        ("card-placeholder", "derived"),
        ("card-owned", "owner"),
    ] {
        let card = data_of(&conn, "SELECT data FROM board_cards WHERE id = ?1", id);
        assert_eq!(
            (&card["title"], &card["title_source"]),
            (&json!("CSV export"), &json!(source)),
            "{id}"
        );
    }
}
