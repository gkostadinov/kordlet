//! P6-03: consolidation reads a finished card from the controller's live state, and runs only with `MemoryBriefs`
//! on. Without a model (this build's controller holds no model transport) only the deterministic steps run.

mod p1_20_support;

use std::sync::Arc;
use std::time::Duration;

use kordlet_controller::Config;
use kordlet_controller::consolidator::{CardSource, Consolidator, LiveSource, model_for};
use kordlet_controller::memory_svc::SERVICE;
use kordlet_controller::startup::{Extensions, Handle, StartOptions, try_start_with};
use kordlet_domain::config::Config as DomainConfig;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::message::Message;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_exec::registry::Registry;
use kordlet_journal::Journal;
use kordlet_memory::acl::Principal;
use kordlet_memory::facts::Memory;
use kordlet_types::{Clock, Flag, Flags};
use p1_20_support::{ManualClock, T0, open_journal};
use serde_json::json;

fn plenty(_: &std::path::Path) -> std::io::Result<u64> {
    Ok(u64::MAX / 2)
}

fn start(journal: Journal, clock: Arc<ManualClock>, flags: Flags) -> Handle {
    let mut cfg = Config::new(DomainConfig::from_v1(&json!({})));
    cfg.flags = flags;
    cfg.limits.clock_driver = false;
    cfg.limits.disk_check_interval = Duration::ZERO;
    cfg.limits.free_bytes = plenty;
    try_start_with(
        cfg,
        journal,
        kordlet_kit::Kit::load_embedded(),
        clock,
        kordlet_testkit::sut::test_grant(),
        Extensions::default(),
        StartOptions::default(),
    )
    .expect("the controller starts")
}

fn seed(journal: &Journal) {
    let card = Card::from_v1(
        &json!({"id": "card-1", "project": "demo", "title": "Stream the CSV export",
        "lane": "done", "revision": 1, "run_history": ["run-1"]}),
    )
    .unwrap()
    .to_doc("card-1", 1);
    let run = Run::from_v1(
        &json!({"id": "run-1", "card_id": "card-1", "project": "demo", "idea": "Stream it",
        "status": "completed", "machine": "mac"}),
    )
    .unwrap()
    .to_doc("run-1", 1);
    let owner = Message::from_v1(&json!({"id": "msg-1", "run_id": "run-1", "role": "user",
        "text": "Looks right. Always keep the exporter streaming."}))
    .unwrap()
    .to_doc("msg-1", 1);
    let agent = Message::from_v1(&json!({"id": "msg-2", "run_id": "run-1", "role": "assistant",
        "text": "The exporter now streams rows to the CSV file."}))
    .unwrap()
    .to_doc("msg-2", 1);
    for doc in [card, run, owner, agent] {
        journal.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_card_is_read_from_live_state_and_consolidated_without_a_model() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    seed(&journal);
    let handle = start(journal, clock.clone(), Flags::from_iter([Flag::MemoryBriefs]));
    assert!(handle.service_state(SERVICE).is_some());
    let source = Arc::new(LiveSource(handle.live()));
    let (writer, sources) = source.card("card-1").expect("the card is in live state");
    assert!(matches!(&writer, Principal::Session { project, task, machine, .. }
        if project == "demo" && task == "card-1" && machine == "mac"));
    let roles: Vec<(&str, &str)> = sources.iter().map(|s| (s.locator.as_str(), s.role.as_str())).collect();
    assert_eq!(roles, [("message:msg-1", "owner"), ("message:msg-2", "assistant")]);
    assert_eq!(
        source.resolve("message:msg-2").unwrap(),
        b"The exporter now streams rows to the CSV file."
    );
    let memory = Memory::new(kordlet_memory::schema::open(&dir.path().join("memory.db")).unwrap());
    let c = Consolidator::new(
        memory,
        model_for(&Registry::builtin(), &|_| None),
        source,
        clock as Arc<dyn Clock>,
    );
    let report = c.on_card_finished("card-1").unwrap();
    assert!(report.skipped.is_some() && report.deltas.is_empty());
    assert_eq!(report.preferences.len(), 1);
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_flag_off_nothing_is_consolidated() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    seed(&journal);
    let handle = start(journal, clock, Flags::default());
    assert!(handle.service_state(SERVICE).is_none());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !dir.path().join("memory.db").exists(),
        "parity mode never opens memory.db"
    );
    handle.shutdown().await;
}
