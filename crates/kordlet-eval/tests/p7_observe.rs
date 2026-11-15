//! The eval role in `observe` on a synthetic journal (P7-02, P7-03, P7-08): it admits finished cards as cases,
//! records what it observed per scope, writes nothing outside `eval.db`, never proposes, and stops cleanly.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kordlet_eval::corpus::split::{Split, assign_split};
use kordlet_eval::isolation::IsolationLevel;
use kordlet_eval::modes::Custody;
use kordlet_eval::role::{JournalFile, Observer, serve};
use kordlet_eval::store::EvalStore;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_types::events::fields::FieldsSet;
use kordlet_types::events::v1::{V1Body, V1Event, V1Kind};
use kordlet_types::{Clock, EntityKind, Event, NewEvent, TsUs};
use serde_json::{Map, Value, json};

const DAY: i64 = 86_400_000_000;
/// "Now" for the role: 2026-11-15.
const NOW: i64 = 1_794_700_800_000_000;

#[derive(Debug)]
struct Fixed;

impl Clock for Fixed {
    fn now(&self) -> TsUs {
        TsUs(NOW)
    }
    fn monotonic_us(&self) -> u64 {
        0
    }
    fn continuous_us(&self) -> u64 {
        0
    }
}

fn journal(dir: &Path) -> Journal {
    let mut o = OpenOpts::new(Arc::new(Fixed));
    o.reserve_bytes = 64 * 1024;
    Journal::open(dir, o).expect("open the journal")
}

fn fields(kind: &str, id: &str, set: Value, imported: bool) -> NewEvent {
    NewEvent {
        stream: format!("{kind}:{id}"),
        event: Event::Fields(FieldsSet {
            kind: EntityKind::owned(kind.to_string()),
            id: id.to_string(),
            set: set.as_object().cloned().unwrap_or_default(),
            unset: Vec::new(),
        }),
        actor: "test".into(),
        cause: imported.then(|| "v1-import".to_string()),
        corr: None,
    }
}

fn append(j: &Journal, events: Vec<NewEvent>) {
    j.writer()
        .submit(move |tx| tx.append(events, TsUs(NOW)).map(|_| ()))
        .wait()
        .expect("append");
}

fn secs(us: i64) -> f64 {
    us as f64 / 1_000_000.0
}

/// A card id whose split at `NOW`, closed at `closed_us`, is `want`.
fn card_in(want: Split, closed_us: i64, prefix: &str) -> String {
    (0..10_000)
        .map(|n| format!("{prefix}-{n}"))
        .find(|id| assign_split(id, closed_us, NOW) == want)
        .unwrap()
}

/// One finished native card with accepted work and measured oracle checks.
fn native_card(id: &str, closed_us: i64, check: &str) -> Vec<NewEvent> {
    let run = json!({"project": "demo", "idea": format!("Build {id}"), "status": "completed",
        "created_at": secs(closed_us - 2 * 3_600_000_000), "completed_at": secs(closed_us),
        "oracle_checks": [{"name": check, "fail_to_pass": true, "accepted_runs": [true, true, true], "base_passed": false}]});
    let implement = json!({"run_id": id, "stage": "implement", "status": "succeeded", "cycle": 0,
        "started_at": secs(closed_us - 3_600_000_000), "completed_at": secs(closed_us - 1_800_000_000),
        "result": {"ok": true, "data": {"git": {"base_commit": "c".repeat(40), "head": "d".repeat(40),
            "changed_files": ["src/a.rs", "tests/a_test.rs"]}}}});
    vec![
        fields("run", id, run, false),
        fields("step", &format!("{id}-i"), implement, false),
    ]
}

/// Imported v1 history: three finished runs in 2023, two rejected reviews, one approved, a retry.
fn v1_history() -> (Vec<NewEvent>, usize) {
    let t = 1_700_000_000.0;
    let mut out = vec![
        fields(
            "run",
            "run_a",
            json!({"project": "demo", "idea": "Add CSV export", "status": "completed",
            "created_at": t, "completed_at": t + 3600.0}),
            true,
        ),
        fields(
            "run",
            "run_b",
            json!({"project": "demo", "idea": "Fix login", "status": "failed",
            "created_at": t, "completed_at": t + 7200.0}),
            true,
        ),
        fields(
            "run",
            "run_c",
            json!({"project": "demo", "idea": "Tidy", "status": "completed",
            "created_at": t, "completed_at": t + 9000.0}),
            true,
        ),
    ];
    let job = |run: &str, stage: &str, status: &str, cycle: u64, result: Value| {
        json!({"run_id": run, "stage": stage, "status": status, "cycle": cycle, "result": result,
            "started_at": t + 60.0, "completed_at": t + 1260.0})
    };
    let jobs = [
        (
            "ja1",
            job(
                "run_a",
                "implement",
                "failed",
                0,
                json!({"ok": false, "error": "tests_failed"}),
            ),
        ),
        ("ja2", job("run_a", "implement", "succeeded", 1, json!({"ok": true}))),
        (
            "ja3",
            job(
                "run_a",
                "review",
                "failed",
                1,
                json!({"ok": false, "summary": "Missing tests"}),
            ),
        ),
        (
            "jb1",
            job(
                "run_b",
                "implement",
                "failed",
                0,
                json!({"ok": false, "error": "tests_failed"}),
            ),
        ),
        (
            "jb2",
            job(
                "run_b",
                "review",
                "failed",
                0,
                json!({"ok": false, "data": {"approved": false}}),
            ),
        ),
        ("jc1", job("run_c", "implement", "succeeded", 0, json!({"ok": true}))),
        (
            "jc2",
            job("run_c", "review", "succeeded", 0, json!({"ok": true, "approved": true})),
        ),
    ];
    for (id, doc) in jobs {
        out.push(fields("step", id, doc, true));
    }
    let mut data = Map::new();
    data.insert("reason".into(), json!("owner retry"));
    out.push(NewEvent {
        stream: "run:run_b".into(),
        event: Event::V1(V1Event::new(
            V1Kind::RunRetryRequested,
            V1Body::new(Some("run_b"), data),
        )),
        actor: "test".into(),
        cause: Some("v1-import".into()),
        corr: None,
    });
    (out, 2)
}

fn files_under(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn head(dir: &Path) -> i64 {
    let mut src = JournalFile::open(dir).unwrap();
    let mut last = 0;
    loop {
        let rows = kordlet_eval::role::JournalSource::after(&mut src, last, 1000).unwrap();
        match rows.last() {
            Some(r) => last = r.seq,
            None => return last,
        }
    }
}

#[test]
fn the_role_observes_a_synthetic_journal_and_stops_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let jdir = tmp.path().join("journal");
    let edir = tmp.path().join("eval");
    let j = journal(&jdir);
    let (history, rejected) = v1_history();
    append(&j, history);
    let dev_card = card_in(Split::Dev, NOW - 60 * DAY, "dev");
    let gate_card = card_in(Split::Gate, NOW - 3 * DAY, "gate");
    append(&j, native_card(&dev_card, NOW - 60 * DAY, "t_dev_visible"));
    append(&j, native_card(&gate_card, NOW - 3 * DAY, "t_gate_hidden_7f3a"));
    let before = head(&jdir);
    assert!(before > 0);

    let store = EvalStore::open(&edir, Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
    let mut observer = Observer::new(store, Custody::SharedUser);
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let flag = stop.clone();
    let jd = jdir.clone();
    let worker = std::thread::spawn(move || {
        let mut source = JournalFile::open(&jd).unwrap();
        let r = serve(&mut observer, &mut source, &|| NOW, Duration::from_millis(50), &flag);
        tx.send(()).unwrap();
        r
    });
    // Wait until the role has read up to the journal's head.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let seen = EvalStore::open_read_only(&edir)
            .ok()
            .and_then(|s| s.meta("loop:journal_seq"))
            .and_then(|v| v.parse::<i64>().ok());
        if seen == Some(before) {
            break;
        }
        assert!(Instant::now() < deadline, "the role never caught up");
        std::thread::sleep(Duration::from_millis(20));
    }
    // A card finishing while the role runs is admitted on the next pass.
    let late = card_in(Split::Dev, NOW - 40 * DAY, "late");
    append(&j, native_card(&late, NOW - 40 * DAY, "t_late"));
    let after_late = head(&jdir);
    loop {
        let seen = EvalStore::open_read_only(&edir)
            .ok()
            .and_then(|s| s.meta("loop:journal_seq"))
            .and_then(|v| v.parse::<i64>().ok());
        if seen == Some(after_late) {
            break;
        }
        assert!(Instant::now() < deadline, "the role never saw the late card");
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::SeqCst);
    rx.recv_timeout(Duration::from_secs(5))
        .expect("the role stops within a poll");
    let report = worker.join().unwrap().expect("a clean stop");
    assert!(report.passes >= 2 && report.failed_passes == 0, "{report:?}");

    let store = EvalStore::open_read_only(&edir).unwrap();
    assert!(store.meta("loop:stopped_us").is_some(), "the stop is recorded");
    let cases = store.cases("project:demo", kordlet_eval::store::ALL_SPLITS).unwrap();
    // Imported: run_a (recovery, review), run_b (recovery, review), run_c (review). Native: one replay case each.
    let findings = cases
        .iter()
        .filter(|c| c.kind == "review.hindsight" && c.doc["labels"]["outcome"] == "findings")
        .count();
    assert_eq!(findings, rejected, "findings cases equal the rejected v1 reviews");
    assert!(
        cases
            .iter()
            .filter(|c| c.card.starts_with("run_"))
            .all(|c| c.kit == "v1-builtin")
    );
    assert!(
        cases
            .iter()
            .filter(|c| !c.card.starts_with("run_"))
            .all(|c| c.kit == "unknown")
    );
    for card in [&dev_card, &gate_card, &late] {
        let c = cases
            .iter()
            .find(|c| &c.card == card)
            .expect("the finished card is a case");
        assert_eq!((c.kind.as_str(), c.state.as_str()), ("replay.implement", "admitted"));
    }
    let gate_case = cases.iter().find(|c| c.card == gate_card).unwrap();
    assert_eq!(gate_case.split, "gate");
    let dev_case = cases.iter().find(|c| c.card == dev_card).unwrap();
    assert_eq!(dev_case.split, "dev");
    // No leakage: the dev oracle is readable, the gate oracle exists nowhere on a shared_user host.
    let dev_oracle = store.dev_oracle(&dev_case.id).expect("a dev oracle");
    assert_eq!(dev_oracle["test_files"], json!(["tests/a_test.rs"]));
    assert!(dev_oracle.to_string().contains("t_dev_visible"));
    assert!(store.dev_oracle(&gate_case.id).is_none());
    let mut bytes = Vec::new();
    for f in files_under(&edir) {
        bytes.extend(std::fs::read(edir.join(&f)).unwrap());
    }
    assert!(
        !bytes.windows(18).any(|w| w == b"t_gate_hidden_7f3a"),
        "the gate oracle never reaches eval.db"
    );

    // Observations per scope, as the Learning API reads them.
    let report = store.report().unwrap();
    let demo = report.iter().find(|r| r.scope == "project:demo").unwrap();
    let o = demo.observed.as_ref().expect("observed");
    assert_eq!(o.mode, "observe");
    assert_eq!(o.cases, cases.len() as u64);
    assert_eq!((o.dev + o.gate + o.sealed), o.cases);
    assert_eq!(o.v1_builtin, 5);
    assert_eq!(o.min_cases, 12);
    assert!(o.replay_per_window > 0.0 && o.replay_per_window < 12.0);
    assert_eq!(
        o.est_days_to_decision, None,
        "three cards a quarter never fill the gate"
    );
    let weak = store.weaknesses("project:demo").unwrap();
    assert_eq!(weak[0].key, "failure:implement.tests_failed", "{weak:?}");
    assert!(
        o.weaknesses > 0 && o.skipped_model_steps == o.weaknesses,
        "no model: skipped and counted"
    );
    assert_eq!((demo.proposed, demo.decided), (0, 0));

    // Observe never proposes and never writes outside eval.db: the journal is unchanged, no gate or kit.
    assert_eq!(store.proposal_count().unwrap(), 0);
    assert_eq!(head(&jdir), after_late, "the role appended nothing to the journal");
    let files = files_under(&edir);
    assert!(
        files
            .iter()
            .all(|f| f.starts_with("eval.db") || f == ".isolation-probe"),
        "{files:?}"
    );
    assert_eq!(store.meta("isolation").as_deref(), Some("sandbox_only"));
    assert_eq!(store.meta("custody").as_deref(), Some("shared_user"));
    drop(j);
}

#[test]
fn an_isolated_host_hides_gate_oracles_and_a_restart_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let jdir = tmp.path().join("journal");
    let edir = tmp.path().join("eval");
    let j = journal(&jdir);
    let gate_card = card_in(Split::Gate, NOW - 3 * DAY, "gate");
    append(&j, native_card(&gate_card, NOW - 3 * DAY, "t_gate_hidden"));
    let run = |level| {
        let store = EvalStore::open(&edir, Custody::Isolated, level).unwrap();
        let mut o = Observer::new(store, Custody::Isolated);
        let mut source = JournalFile::open(&jdir).unwrap();
        o.pass(&mut source, NOW).unwrap()
    };
    let first = run(IsolationLevel::OsUser);
    assert_eq!((first.cards, first.cases), (1, 1));
    let store = EvalStore::open_read_only(&edir).unwrap();
    let case = store
        .cases("project:demo", kordlet_eval::store::ALL_SPLITS)
        .unwrap()
        .remove(0);
    let hidden = edir.join("gate").join(format!("{}.json", case.id));
    let text = std::fs::read_to_string(&hidden).expect("the gate oracle is in the hidden directory");
    assert!(text.contains("t_gate_hidden"));
    assert!(store.dev_oracle(&case.id).is_none());
    drop(store);
    // A restart re-reads the journal and records the same cases.
    run(IsolationLevel::OsUser);
    let store = EvalStore::open_read_only(&edir).unwrap();
    assert_eq!(
        store.cases("project:demo", kordlet_eval::store::ALL_SPLITS).unwrap(),
        vec![case]
    );
    drop(j);
}
