//! P4-01: a liveness violation is repaired, recorded and filed as a defect card on the self project, once per run and
//! within a daily bound.

mod p1_14_support;

use kordlet_controller::startup::Extensions;
use kordlet_controller::watchdog::{Sweep, defect_title, sweep_once};
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_types::{Flag, Flags, TsUs};
use p1_14_support::*;
use serde_json::{Value, json};

fn cards_titled(h: &kordlet_controller::Handle, title: &str) -> Vec<Value> {
    h.live()
        .docs_of(&kordlet_domain::entities::card::KIND)
        .into_iter()
        .map(|d| d.doc)
        .filter(|c| c["title"] == title)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_run_is_repaired_recorded_and_filed_once() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    // A run implementing with no step at all: nothing will move it (none of L1 to L4).
    let run = Run::from_v1(&json!({"id": "run-1", "status": "implementing", "project": "demo",
        "idea": "Stalled", "created_at": "2026-01-01T00:00:00+00:00", "summary": ""}))
    .unwrap();
    let doc = run.to_doc("run-1", 1);
    journal.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();
    let mut cfg = config();
    cfg.flags = Flags::from_iter([Flag::WaitsStops]);
    cfg.domain.v1.insert("self_project".into(), json!("kordlet"));
    let h = start(journal, clock.clone(), cfg, Extensions::default());
    ok(
        &h,
        cmd(
            "test:set:managed_projects",
            json!({"kordlet": {"managed": true, "name": "Kordlet"}, "demo": {"managed": true, "name": "Demo"}}),
        ),
    )
    .await;
    let mut sweep = Sweep::default();
    let now = TsUs(T0);
    sweep_once(&h, &mut sweep, Some("kordlet"), now).await;
    let title = defect_title("run-1");
    let filed = cards_titled(&h, &title);
    assert_eq!(filed.len(), 1, "one defect card");
    assert_eq!(filed[0]["project"], "kordlet");
    let description = filed[0]["description"].as_str().unwrap_or_default();
    assert!(description.contains("still stalled"), "{description}");
    let violations = h
        .journal()
        .readers()
        .events_after(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "system.invariant_violation")
        .count();
    assert_eq!(violations, 1);
    // Within the hour the same run is neither recorded nor filed again; after it, it is recorded but not filed
    // twice, and a restarted watchdog (fresh memory) does not file it again either.
    sweep_once(&h, &mut sweep, Some("kordlet"), TsUs(now.0 + 60 * TsUs::SECOND)).await;
    sweep_once(&h, &mut sweep, Some("kordlet"), TsUs(now.0 + 3601 * TsUs::SECOND)).await;
    sweep_once(
        &h,
        &mut Sweep::default(),
        Some("kordlet"),
        TsUs(now.0 + 3700 * TsUs::SECOND),
    )
    .await;
    assert_eq!(cards_titled(&h, &title).len(), 1, "one card per run");
    h.shutdown().await;
}
