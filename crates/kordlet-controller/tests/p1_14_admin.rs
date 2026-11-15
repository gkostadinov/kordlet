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

async fn eval_call(dir: PathBuf, req: Value) -> Value {
    tokio::task::spawn_blocking(move || kordlet_net::ipc::call(&admin_sock::eval_endpoint(&dir), &req))
        .await
        .unwrap()
        .expect("the eval channel answers")
}

/// P7-07: the eval channel reads a scope's kit document and journals only the loop's own kit commands, as `eval`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_journals_only_the_loops_kit_commands_as_eval() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let readers = journal.readers();
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let scope = "project:demo";
    let candidate = "b".repeat(64);

    let empty = eval_call(dir.clone(), json!({"op": "kit-doc", "scope": scope})).await;
    assert_eq!(empty, json!({"ok": true, "doc": null}));

    // A promotion that claims to be the owner's is journaled as the eval plane's.
    let start_canary = json!({"op": "start_canary", "scope": scope, "candidate": candidate, "cause": null,
        "by": "owner", "expect_latest_us": null});
    let started = eval_call(dir.clone(), json!({"op": "kit-command", "command": start_canary})).await;
    assert_eq!(started, json!({"ok": true}));
    let last = readers.event(h.live().last_seq()).unwrap().unwrap();
    assert_eq!(last.actor, "eval");
    let doc = eval_call(dir.clone(), json!({"op": "kit-doc", "scope": scope})).await;
    assert_eq!(doc["doc"]["champion"], json!(candidate));
    assert_eq!(doc["doc"]["canary"]["phase"], "canary");

    let refused = [
        // Moving a pointer for any reason but a rollback, and lifting a pause, stay the owner's.
        json!({"op": "kit-command", "command": {"op": "set_champion", "scope": scope, "variant": null,
            "reason": "owner", "cause": null, "by": "eval", "expect_latest_us": null}}),
        json!({"op": "kit-command", "command": {"op": "set_promotions", "scope": scope, "paused": false,
            "needs_you": null, "audit": null, "by": "eval"}}),
        // A rollback goes back only to a kit the scope ran before.
        json!({"op": "kit-command", "command": {"op": "set_champion", "scope": scope, "variant": "c".repeat(64),
            "reason": "rolled_back", "cause": "x", "by": "eval", "expect_latest_us": null}}),
        // A field the domain would ignore is refused, not dropped.
        json!({"op": "kit-command", "command": {"op": "set_canary", "scope": scope, "candidate": candidate,
            "phase": "probation", "by": "eval", "force": true}}),
        // The admin ops are not served here.
        json!({"op": "pause"}),
        json!({"op": "redact-event", "seq": 1, "reason": "x"}),
        json!({"op": "kit-doc"}),
        json!({}),
    ];
    let before = h.live().last_seq();
    for bad in refused {
        let answer = eval_call(dir.clone(), bad.clone()).await;
        assert_eq!(answer["ok"], false, "{bad}");
        assert!(answer["error"].as_str().is_some_and(|e| !e.is_empty()));
    }
    assert_eq!(h.live().last_seq(), before, "nothing refused was journaled");
    assert_eq!(
        h.live().setting("paused"),
        None,
        "the eval channel cannot pause the controller"
    );

    // A rollback with its cause is the loop's to make.
    let rollback = json!({"op": "set_champion", "scope": scope, "variant": null, "reason": "rolled_back",
        "cause": "first-pass failures rose", "by": "eval", "expect_latest_us": null});
    let rolled = eval_call(dir.clone(), json!({"op": "kit-command", "command": rollback})).await;
    assert_eq!(rolled, json!({"ok": true}), "{rolled}");
    let doc = eval_call(dir.clone(), json!({"op": "kit-doc", "scope": scope})).await;
    assert_eq!(doc["doc"]["champion"], Value::Null);
    h.shutdown().await;
}
