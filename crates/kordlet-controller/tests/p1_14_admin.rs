//! P1-14: the admin socket. The controller here serves no HTTP listener at all: the admin socket stands alone.

mod p1_14_support;

use std::path::PathBuf;

use kordlet_controller::admin_sock;
use kordlet_controller::startup::Extensions;
use kordlet_domain::View;
use p1_14_support::*;
use serde_json::{Value, json};

async fn call(dir: PathBuf, req: Value) -> Value {
    tokio::task::spawn_blocking(move || admin_sock::call(&dir, &req))
        .await
        .unwrap()
        .expect("the admin socket answers")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_over_the_admin_socket_works_while_the_http_listener_is_down() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let readers = journal.readers();
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();

    let paused = call(dir.clone(), json!({"op": "pause"})).await;
    assert_eq!(paused, json!({"ok": true, "reply": {"ok": true, "paused": true}}));
    assert_eq!(h.live().setting("paused"), Some(json!(true)));
    let stored = readers
        .entity(kordlet_domain::entities::settings::KIND, "paused")
        .unwrap();
    assert_eq!(
        stored.map(|d| d.doc["data"].clone()),
        Some(json!(true)),
        "committed through the one writer"
    );

    let status = call(dir.clone(), json!({"op": "status"})).await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["paused"], true);
    assert_eq!(status["read_only"], false);
    assert_eq!(status["last_seq"], h.live().last_seq());

    let resumed = call(dir.clone(), json!({"op": "resume"})).await;
    assert_eq!(resumed["reply"]["paused"], false);
    assert_eq!(h.live().setting("paused"), Some(json!(false)));

    // Redaction replaces one payload and journals the redaction, and the chain still verifies.
    let redacted = call(
        dir.clone(),
        json!({"op": "redact-event", "seq": 1, "reason": "test purge"}),
    )
    .await;
    assert_eq!(redacted["ok"], true, "{redacted}");
    let tombstone = readers.event(1).unwrap().unwrap();
    assert!(kordlet_types::event::is_tombstone(&tombstone.payload));
    let audit = readers.event(redacted["seq"].as_i64().unwrap()).unwrap().unwrap();
    assert_eq!(audit.kind, "system.event_redacted");
    assert!(h.journal().verify_chain(None).is_ok());
    let twice = call(dir.clone(), json!({"op": "redact-event", "seq": 1, "reason": "again"})).await;
    assert_eq!(twice["ok"], false);

    for bad in [
        json!({"op": "redact-event", "seq": 1}),
        json!({"op": "redact-event", "reason": "x"}),
        json!({"op": "reboot"}),
        json!({}),
    ] {
        let answer = call(dir.clone(), bad.clone()).await;
        assert_eq!(answer["ok"], false, "{bad}");
        assert!(answer["error"].as_str().is_some_and(|e| !e.is_empty()));
    }
    h.shutdown().await;
    // After the shutdown nobody listens any more.
    let gone = tokio::task::spawn_blocking(move || admin_sock::call(&dir, &json!({"op": "status"})))
        .await
        .unwrap();
    assert!(gone.is_err());
}
