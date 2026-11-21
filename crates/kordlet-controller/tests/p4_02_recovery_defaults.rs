//! P4-02 (F3): the watchdog takes the default of a recovery stop nobody answered by its time, with `recovery_ladders`
//! on; with it off the stop waits for the owner, as v1's blocked run does.

mod p1_14_support;

use kordlet_controller::startup::Extensions;
use kordlet_controller::watchdog::{Sweep, sweep_once};
use kordlet_domain::View;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_types::events::wait::{ClearingParty, Stop, StopAction, StopClass, StopDefault, WaitKind, WaitOpened};
use kordlet_types::{EntityDoc, Flag, Flags, TsUs};
use p1_14_support::*;
use serde_json::{Value, json};

const DUE_S: i64 = 3600;

/// A parked run whose implement step a ladder stopped on its owner decision, behind a stop whose default is due
/// `DUE_S` after `T0`.
fn seed(journal: &kordlet_journal::Journal) {
    let run = Run::from_v1(
        &json!({"id": "run-1", "status": "parked", "project": "demo", "idea": "Add a page",
        "created_at": "2026-01-01T00:00:00+00:00", "summary": "Automatic recovery stopped", "cycle": 0}),
    )
    .unwrap();
    let step = Step::from_v1(
        &json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement",
        "status": "failed", "attempt": 3, "cycle": 0, "depends_on": [], "harness": "codex", "worker_id": "worker-1",
        "result": {"ok": false, "summary": "The model refused the task",
            "data": {"failure_code": "model.refusal", "failure": {"category": "model"}}}}),
    )
    .unwrap();
    let (run, step) = (run.to_doc("run-1", 1), step.to_doc("job-1", 1));
    let action = |id: &str, label: &str| StopAction {
        id: id.into(),
        label: label.into(),
        tier: 0,
    };
    let opened = WaitOpened {
        wait_id: "wait-1".into(),
        run_id: "run-1".into(),
        step_id: Some("job-1".into()),
        kind: WaitKind::Owner,
        cause: "recovery_stopped".into(),
        clears_by: ClearingParty::Owner,
        deadline_us: Some(T0 + 900 * TsUs::SECOND),
        stop: Some(Stop {
            class: StopClass::Decision,
            code: "recovery_stopped".into(),
            headline: "Automatic recovery stopped".into(),
            because: "The model refused the task.".into(),
            tried: Vec::new(),
            kept: "All finished work is kept.".into(),
            primary: action("default", "Try another provider now"),
            secondary: vec![action("retry", "Retry the step"), action("cancel", "Cancel the run")],
            blocks: "This card".into(),
            does_not_block: "Other cards and projects".into(),
            default: Some(StopDefault {
                remedy: "other_provider".into(),
                label: "Try another provider".into(),
                at_us: T0 + DUE_S * TsUs::SECOND,
            }),
        }),
        resume_status: Some("implementing".into()),
        opened_us: Some(T0),
    };
    // The wait as `wait.opened` folds it.
    let mut doc = serde_json::to_value(&opened).unwrap();
    doc["id"] = json!("wait-1");
    doc["status"] = json!("open");
    doc["escalations"] = json!(0);
    doc.as_object_mut().unwrap().remove("wait_id");
    let wait = EntityDoc {
        kind: kordlet_domain::entities::wait::KIND,
        id: "wait-1".into(),
        rev: 1,
        status: Some("open".into()),
        doc,
    };
    journal
        .writer()
        .submit(move |tx| {
            tx.put_entity(&run)?;
            tx.put_entity(&step)?;
            tx.put_entity(&wait)
        })
        .wait()
        .unwrap();
}

fn wait_status(h: &kordlet_controller::Handle) -> Option<String> {
    h.live()
        .entity(kordlet_domain::entities::wait::KIND, "wait-1")
        .and_then(|d| d.get("status").and_then(Value::as_str).map(str::to_string))
}

async fn run(flags: &[Flag]) -> (Option<String>, Option<String>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    seed(&journal);
    let mut cfg = config();
    cfg.flags = Flags::from_iter(flags.iter().copied());
    let h = start(journal, clock.clone(), cfg, Extensions::default());
    ok(
        &h,
        cmd(
            "test:set:managed_projects",
            json!({"demo": {"managed": true, "name": "Demo"}}),
        ),
    )
    .await;
    let mut sweep = Sweep::default();
    sweep_once(&h, &mut sweep, None, TsUs(T0 + 60 * TsUs::SECOND)).await;
    let before = wait_status(&h);
    clock.advance(DUE_S * TsUs::SECOND);
    sweep_once(&h, &mut sweep, None, TsUs(T0 + DUE_S * TsUs::SECOND)).await;
    let after = wait_status(&h);
    let acted: Vec<String> = h
        .journal()
        .readers()
        .events_after(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "wait.acted")
        .map(|e| format!("{}", e.payload))
        .collect();
    h.shutdown().await;
    (before, after, acted)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_stop_takes_its_default_when_it_is_due() {
    let (before, after, acted) = run(&[Flag::WaitsStops, Flag::RecoveryLadders]).await;
    assert_eq!(before.as_deref(), Some("open"), "not before its time");
    assert_eq!(after.as_deref(), Some("cleared"), "taken when due");
    assert_eq!(acted.len(), 1, "{acted:?}");
    assert!(
        acted[0].contains("\"action\":\"default\"") && acted[0].contains("\"by\":\"policy\""),
        "{acted:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_ladders_the_stop_waits_for_the_owner() {
    let (before, after, acted) = run(&[Flag::WaitsStops]).await;
    assert_eq!(before.as_deref(), Some("open"));
    assert_eq!(after.as_deref(), Some("open"), "v1 waits for the owner");
    assert!(acted.is_empty(), "{acted:?}");
}
