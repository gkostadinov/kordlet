//! P9-03: the controller holding the hub (stage H4). Verbs are served from the journal, a lock is a Kordlet lease,
//! the share is mirrored as a hub-v1 tree the file backend reads back, and a legacy write found on the share is
//! imported exactly once.

mod p1_20_support;

use std::path::Path;
use std::sync::Arc;

use kordlet_controller::hub_svc::{HubAuthority, VerbRequest};
use kordlet_domain::View;
use kordlet_domain::command::hub::{hub_state, lock_lease, revision};
use kordlet_domain::engine::{Actor, Command, Submission};
use kordlet_hub::cli::{HubConfig, run};
use p1_20_support::*;
use serde_json::json;

const CHANNEL: &str = "example-v1";

fn share(root: &Path) {
    for d in ["registry", "tasks", "messages", "acks", "resources"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("channel.json"),
        format!("{{\"channel_id\": \"{CHANNEL}\"}}\n"),
    )
    .unwrap();
    std::fs::write(root.join("machines.json"), "{\"m1\": {\"hostname\": \"host-m1\"}}\n").unwrap();
    std::fs::write(root.join("AGENTS.md"), "# Example hub protocol\n").unwrap();
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_controller_serves_the_verbs_mirrors_the_share_and_imports_legacy_writes_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("hub");
    share(&root);
    let clock = ManualClock::at(T0);
    let journal = open_journal(&dir.path().join("journal"), clock.clone());
    let handle = start(journal, clock, json!({}));
    let authority = Arc::new(HubAuthority::new(
        handle.clone(),
        root.clone(),
        CHANNEL.into(),
        dir.path().join("state"),
    ));
    let root_text = root.to_string_lossy().into_owned();
    let call = |machine: &str, args: &[&str]| VerbRequest {
        machine: machine.into(),
        root: root_text.clone(),
        host: "client-host".into(),
        argv: argv(args),
    };

    // The share's own files are read first, so `protocol` answers from the journal.
    let first = authority.sync_once().await;
    assert_eq!(first.error, None, "{first:?}");
    let protocol = authority.verb(call("m1", &["protocol"]), "worker:w1").await;
    assert_eq!(protocol.code, 0, "{protocol:?}");
    assert!(protocol.stdout.contains("Example hub protocol"));

    for (machine, agent) in [("m1", "a1"), ("m2", "b2")] {
        let r = authority
            .verb(
                call(machine, &["register", "--agent", agent, "--tool", "codex"]),
                "worker:w1",
            )
            .await;
        assert_eq!(r.code, 0, "{r:?}");
    }
    let created = authority
        .verb(
            call(
                "m1",
                &[
                    "task-create",
                    "--agent",
                    "a1",
                    "--title",
                    "T",
                    "--project",
                    "demo",
                    "--authorization",
                    "owner",
                ],
            ),
            "worker:w1",
        )
        .await;
    assert_eq!(created.code, 0, "{created:?}");
    let task = serde_json::from_str::<serde_json::Value>(&created.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        authority
            .verb(call("m2", &["claim", "--agent", "b2", "--task", &task]), "worker:w2")
            .await
            .code,
        0
    );
    let again = authority
        .verb(call("m1", &["claim", "--agent", "a1", "--task", &task]), "worker:w1")
        .await;
    assert_eq!(again.code, 2);
    assert!(again.stderr.contains("Task is not queued"), "{again:?}");

    // A hub lock is a Kordlet lease.
    let lock = authority
        .verb(
            call("m1", &["resource-acquire", "--agent", "a1", "--resource", "demo:main"]),
            "worker:w1",
        )
        .await;
    assert_eq!(lock.code, 0, "{lock:?}");
    assert!(lock_lease(&*handle.live(), "demo:main").is_some());
    // A resource a Kordlet run holds is refused to a hub session, as a held lock with Kordlet as the holder.
    let held = format!("hub.{}", kordlet_types::api::hub::lock_key("demo:run"));
    let resource = |cmd| handle.submit(Submission::new(Command::Resource(cmd), Actor::new("system")));
    resource(kordlet_domain::command::resource::Cmd::Define {
        id: held.clone(),
        kind: "exclusive".into(),
        capacity: 1.0,
    })
    .await
    .unwrap();
    resource(kordlet_domain::command::resource::Cmd::Acquire(Box::new(
        kordlet_domain::command::resource::AcquireArgs {
            resource: held,
            holder: "kordlet:step-1:1".into(),
            mode: "exclusive".into(),
            amount: 1.0,
            ttl_s: 600,
            proof_sha256: None,
            epoch: 1,
            by: "system".into(),
        },
    )))
    .await
    .unwrap();
    let before = revision(&*handle.live());
    let refused = authority
        .verb(
            call("m1", &["resource-acquire", "--agent", "a1", "--resource", "demo:run"]),
            "worker:w1",
        )
        .await;
    assert_eq!(refused.code, 2, "{refused:?}");
    assert!(refused.stderr.contains("\"holder\": \"kordlet\""), "{refused:?}");
    assert_eq!(
        revision(&*handle.live()),
        before + 1,
        "the caller's refreshed registration is kept"
    );
    let records = hub_state(&*handle.live());
    assert_eq!(records.locks.len(), 1, "the refused lock is not recorded");
    assert_eq!(records.registrations.len(), 2);

    // The mirror: the share is a hub-v1 tree the file backend reads back.
    let pass = authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert!(pass.mirrored > 0);
    let config = HubConfig {
        channel_id: Some(CHANNEL.into()),
        ..HubConfig::default()
    };
    let tasks = run(&config, Some(&root_text), Some("m1"), &argv(&["tasks"]));
    assert_eq!(tasks.code, 0, "{tasks:?}");
    let tasks: serde_json::Value = serde_json::from_str(&tasks.stdout).unwrap();
    assert_eq!(
        (tasks[0]["status"].clone(), tasks[0]["owner"].clone()),
        (json!("active"), json!("b2"))
    );

    // A legacy session writes behind the controller's back: its message is imported once.
    let sent = run(
        &config,
        Some(&root_text),
        Some("m1"),
        &argv(&["send", "--agent", "a1", "--to", "b2", "--text", "from the share"]),
    );
    assert_eq!(sent.code, 0, "{sent:?}");
    let rev = revision(&*handle.live());
    let pass = authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert!(pass.imported >= 1, "{pass:?}");
    assert!(revision(&*handle.live()) > rev);
    let inbox = authority
        .verb(call("m2", &["inbox", "--agent", "b2"]), "worker:w2")
        .await;
    assert!(inbox.stdout.contains("from the share"), "{inbox:?}");
    let pass = authority.sync_once().await;
    assert_eq!(
        (pass.imported, pass.error.clone()),
        (0, None),
        "imported once: {pass:?}"
    );
    let messages = hub_state(&*handle.live()).messages;
    assert_eq!(messages.len(), 1);
    // A share file that cannot be read never replaces the kept copy.
    std::fs::remove_file(root.join("AGENTS.md")).unwrap();
    let pass = authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    let protocol = authority.verb(call("m1", &["protocol"]), "worker:w1").await;
    assert!(protocol.stdout.contains("Example hub protocol"), "{protocol:?}");
    // The import is attributed to the system; a verb to the machine that sent it.
    assert!(
        handle
            .live()
            .entity(kordlet_domain::command::hub::KIND, "authority")
            .is_some()
    );
}
