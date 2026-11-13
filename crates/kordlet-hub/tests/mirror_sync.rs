//! The write-behind mirror and reverse sync on temporary trees (`BUILD_PLAN` P9-03): the mirror tree reads back
//! through the hub-v1 verbs (and through the reference CLI when `KORDLET_HUB_V1_REFERENCE` is set), a repeat pass
//! changes nothing, a released claim the mirror wrote is removed while a legacy one is left as a conflict, and a
//! legacy write made behind the controller's back is offered for import exactly once.

use std::path::{Path, PathBuf};
use std::process::Command;

use kordlet_hub::cli::{HubConfig, Output, run};
use kordlet_hub::fs::layout::{Json, parse};
use kordlet_hub::{mirror, reverse_sync};
use kordlet_types::api::hub::{
    HubAckRecord, HubClaim, HubMessageRecord, HubRegistration, HubResourceLock, HubState, HubTaskEvent, HubTaskRecord,
};

const CHANNEL: &str = "example-hub-v1";

fn reg(id: &str, heartbeat: &str) -> HubRegistration {
    HubRegistration {
        id: id.into(),
        machine: "m1".into(),
        host: "host-m1".into(),
        channel_writer_host: "host-m1".into(),
        tool: "codex".into(),
        project: "example".into(),
        thread: format!("thread-{id}"),
        capabilities: vec!["code".into()],
        started_at: "2026-01-01T00:00:00+00:00".into(),
        heartbeat_at: heartbeat.into(),
        status: "active".into(),
    }
}

fn task(id: &str, status: &str, claim: Option<&str>, note: Option<&str>) -> HubTaskRecord {
    HubTaskRecord {
        id: id.into(),
        title: format!("Task {id}"),
        description: "Stage: implement\nwork".into(),
        project: "example".into(),
        created_by: "a1".into(),
        created_at: "2026-01-02T00:00:00+00:00".into(),
        capabilities: vec![],
        assigned_to: None,
        authorization: "The owner asked".into(),
        status: status.into(),
        owner: claim.map(str::to_string),
        updated_at: "2026-01-02T01:00:00+00:00".into(),
        note: note.map(str::to_string),
        claim: claim.map(|a| HubClaim {
            agent: a.into(),
            machine: "m1".into(),
            claimed_at: "2026-01-02T00:30:00+00:00".into(),
            heartbeat_at: "2026-01-02T00:40:00+00:00".into(),
        }),
        events: vec![HubTaskEvent {
            id: format!("20260102T000000000000Z-{}", "e".repeat(32)),
            at: "2026-01-02T00:00:00+00:00".into(),
            agent: "a1".into(),
            machine: "m1".into(),
            kind: "created".into(),
            text: "Stage: implement\nwork".into(),
        }],
    }
}

fn state() -> HubState {
    let t1 = format!("task-20260102T000000000000Z-{}", "1".repeat(32));
    let t2 = format!("task-20260102T000000000001Z-{}", "2".repeat(32));
    let m1 = format!("20260103T000000000000Z-{}", "6".repeat(32));
    HubState {
        registrations: vec![
            reg("a1", "2026-01-03T00:00:00+00:00"),
            reg("b2", "2026-01-03T00:00:00+00:00"),
        ],
        tasks: vec![
            task(&t1, "active", Some("b2"), None),
            task(&t2, "done", None, Some("finished")),
        ],
        messages: vec![HubMessageRecord {
            id: m1.clone(),
            at: "2026-01-03T00:00:00+00:00".into(),
            sender: "a1".into(),
            machine: "m1".into(),
            recipient: "b2".into(),
            topic: "general".into(),
            task: Some(t1),
            text: "Please look é".into(),
        }],
        acks: vec![HubAckRecord {
            agent: "a1".into(),
            message: m1,
            at: "2026-01-03T00:01:00+00:00".into(),
        }],
        locks: vec![HubResourceLock {
            resource: "example:checkout".into(),
            agent: "b2".into(),
            machine: "m1".into(),
            at: "2026-01-03T00:00:00+00:00".into(),
            task: None,
        }],
    }
}

fn share(dir: &Path, channel: &str) -> PathBuf {
    let root = dir.join("hub");
    for d in ["registry", "tasks", "messages", "acks", "resources"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("channel.json"),
        format!("{{\"channel_id\": \"{channel}\", \"version\": 1}}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("machines.json"),
        "{\"m1\": {\"machine\": \"m1\", \"hostname\": \"host-m1\"}}\n",
    )
    .unwrap();
    std::fs::write(root.join("AGENTS.md"), "# Example hub protocol\n").unwrap();
    root
}

fn hub(root: &Path, channel: &str, args: &[&str]) -> Output {
    let config = HubConfig {
        channel_id: Some(channel.into()),
        ..HubConfig::default()
    };
    let argv: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    run(&config, Some(&root.to_string_lossy()), Some("m1"), &argv)
}

fn reference() -> Option<(PathBuf, String)> {
    let path = PathBuf::from(std::env::var_os("KORDLET_HUB_V1_REFERENCE")?);
    let text = std::fs::read_to_string(&path).ok()?;
    let marker = "get(\"channel_id\") != \"";
    let at = text.find(marker)? + marker.len();
    let end = text[at..].find('"')? + at;
    Some((path, text[at..end].to_string()))
}

fn no_age(text: &str) -> String {
    text.lines()
        .filter(|l| !l.contains("heartbeat_age_seconds"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_mirror_tree_reads_back_through_the_verbs_and_a_repeat_pass_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let reference = reference();
    let channel = reference.as_ref().map_or(CHANNEL.to_string(), |r| r.1.clone());
    let root = share(tmp.path(), &channel);
    let st = tmp.path().join("state");
    let s = state();
    let first = mirror::mirror(&root, &channel, &s, None, 7, &st).unwrap();
    assert!(first.written > 8 && first.conflicts.is_empty(), "{first:?}");
    assert_eq!(mirror::watermark(&root, &st), 7);
    let again = mirror::mirror(&root, &channel, &s, Some(&s), 8, &st).unwrap();
    assert_eq!(
        (again.written, again.removed),
        (0, 0),
        "nothing changed: nothing written"
    );
    // The tree reads back as the records say.
    let tasks = parse(&hub(&root, &channel, &["tasks"]).stdout).unwrap();
    let Json::Arr(list) = &tasks else { panic!("{tasks:?}") };
    assert_eq!(list.len(), 2);
    assert!(list[0]["claim"]["agent"].is("b2") && list[1]["note"].is("finished"));
    let shown = hub(&root, &channel, &["task-show", "--task", &s.tasks[0].id]);
    assert_eq!(shown.code, 0, "{shown:?}");
    let inbox = parse(&hub(&root, &channel, &["inbox", "--agent", "b2"]).stdout).unwrap();
    assert!(matches!(&inbox, Json::Arr(a) if a.len() == 1 && a[0]["text"].is("Please look é")));
    let held = hub(
        &root,
        &channel,
        &["resource-acquire", "--agent", "a1", "--resource", "example:checkout"],
    );
    assert_eq!(held.code, 2, "the mirrored lock holds: {held:?}");
    // The reference CLI reads the same tree the same way.
    if let Some((script, _)) = reference {
        for args in [&["tasks"][..], &["agents"], &["task-show", "--task", &s.tasks[0].id]] {
            let py = Command::new("python3")
                .arg("-I")
                .arg(&script)
                .args(["--root", &root.to_string_lossy(), "--machine", "m1"])
                .args(args)
                .output()
                .unwrap();
            let rs = hub(&root, &channel, args);
            assert_eq!(py.status.code(), Some(rs.code), "{args:?}");
            assert_eq!(
                no_age(&String::from_utf8_lossy(&py.stdout)),
                no_age(&rs.stdout),
                "{args:?}"
            );
        }
    }
}

#[test]
fn a_released_claim_the_mirror_wrote_is_removed_and_a_legacy_one_is_left_as_a_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let before = state();
    mirror::mirror(&root, CHANNEL, &before, None, 1, &st).unwrap();
    // The controller released the claim and the lock.
    let mut after = before.clone();
    after.tasks[0].claim = None;
    after.tasks[0].owner = None;
    after.tasks[0].status = "queued".into();
    after.locks.clear();
    // Meanwhile a legacy client claimed the other task behind the controller's back.
    let t2 = root.join("tasks").join(&before.tasks[1].id);
    std::fs::create_dir_all(t2.join("claim")).unwrap();
    std::fs::write(t2.join("claim/owner.json"), "{\"agent\": \"legacy\"}\n").unwrap();
    let report = mirror::mirror(&root, CHANNEL, &after, Some(&before), 2, &st).unwrap();
    assert_eq!(report.removed, 2, "{report:?}");
    assert!(!root.join("tasks").join(&before.tasks[0].id).join("claim").exists());
    assert!(
        t2.join("claim/owner.json").is_file(),
        "a claim the mirror did not write is never removed"
    );
    // A lock the mirror wrote but someone changed since is not removed either.
    let mut relocked = after.clone();
    relocked.locks = before.locks.clone();
    mirror::mirror(&root, CHANNEL, &relocked, Some(&after), 3, &st).unwrap();
    let lock = root
        .join("resources")
        .join(kordlet_hub::fs::layout::resource_dir("example:checkout"));
    std::fs::write(
        lock.join("owner.json"),
        "{\"resource\": \"example:checkout\", \"agent\": \"someone\"}\n",
    )
    .unwrap();
    let report = mirror::mirror(&root, CHANNEL, &after, Some(&relocked), 4, &st).unwrap();
    assert!(lock.join("owner.json").is_file());
    assert_eq!(report.conflicts.len(), 1, "{report:?}");
    // A tree that is not the channel is refused.
    assert!(mirror::mirror(&root, "another", &after, None, 5, &st).is_err());
}

#[test]
fn a_legacy_write_behind_the_controller_is_offered_for_import_exactly_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let mut known = state();
    mirror::mirror(&root, CHANNEL, &known, None, 1, &st).unwrap();
    assert!(
        reverse_sync::scan(&root, CHANNEL, &known).unwrap().is_empty(),
        "the mirror itself is not a legacy write"
    );
    // The controller is down: legacy writes land as hub-v1 files (degraded mode's append-only fallback).
    assert_eq!(hub(&root, CHANNEL, &["register", "--agent", "c3"]).code, 0);
    assert_eq!(
        hub(
            &root,
            CHANNEL,
            &["send", "--agent", "a1", "--to", "all", "--text", "while down"]
        )
        .code,
        0
    );
    assert_eq!(
        hub(
            &root,
            CHANNEL,
            &["ack", "--agent", "b2", "--message", &known.messages[0].id]
        )
        .code,
        0
    );
    let created = hub(
        &root,
        CHANNEL,
        &[
            "task-create",
            "--agent",
            "a1",
            "--title",
            "T",
            "--project",
            "p",
            "--authorization",
            "ok",
        ],
    );
    assert_eq!(created.code, 0);
    let imports = reverse_sync::scan(&root, CHANNEL, &known).unwrap();
    assert_eq!(imports.registrations.len(), 1);
    assert_eq!(imports.messages.len(), 1);
    assert_eq!(imports.messages[0].text, "while down");
    assert_eq!(imports.acks.len(), 1);
    assert_eq!(imports.tasks.len(), 1);
    assert_eq!(imports.tasks[0].events.len(), 1);
    assert!(
        imports.heartbeats.iter().any(|(a, _, _)| a == "a1"),
        "a1's registration was refreshed by its own verbs"
    );
    // Once the controller holds them, nothing is offered again.
    known.registrations.extend(imports.registrations.clone());
    known.messages.extend(imports.messages.clone());
    known.acks.extend(imports.acks.clone());
    known.tasks.extend(imports.tasks.clone());
    for (agent, heartbeat, _) in &imports.heartbeats {
        if let Some(r) = known.registrations.iter_mut().find(|r| &r.id == agent) {
            r.heartbeat_at = heartbeat.clone();
        }
    }
    let again = reverse_sync::scan(&root, CHANNEL, &known).unwrap();
    assert!(again.is_empty(), "{again:?}");
    // Exclusive state made behind the controller is a conflict, never an import.
    let task = imports.tasks[0].id.clone();
    assert_eq!(
        hub(&root, CHANNEL, &["claim", "--agent", "a1", "--task", &task]).code,
        0
    );
    let conflicts = reverse_sync::scan(&root, CHANNEL, &known).unwrap();
    assert_eq!(conflicts.conflicts, vec![format!("tasks/{task}/claim")]);
}
