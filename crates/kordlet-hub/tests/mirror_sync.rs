//! The write-behind mirror and reverse sync on temporary trees (`BUILD_PLAN` P9-03).
//!
//! The mirror tree reads back through the hub-v1 verbs (and through the reference CLI when
//! `KORDLET_HUB_V1_REFERENCE` is set); a repeat pass writes nothing; the mirror touches only what it wrote (legacy
//! claims, locks, state changes and newer heartbeats are left in place and reported), keeps a registration's extra
//! keys, refuses ids that would leave their folder and a corrupt state of its own, and needs nothing in memory after
//! a restart; reverse sync offers each legacy write once, skips the mirror's own output, and never imports
//! exclusive state.

use std::path::{Path, PathBuf};
use std::process::Command;

use kordlet_hub::cli::{HubConfig, Output, run};
use kordlet_hub::fs::layout::{Json, parse, resource_dir};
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

fn claim(agent: &str, heartbeat: &str) -> HubClaim {
    HubClaim {
        agent: agent.into(),
        machine: "m1".into(),
        claimed_at: "2026-01-02T00:30:00+00:00".into(),
        heartbeat_at: heartbeat.into(),
    }
}

fn task(id: &str, status: &str, owner: Option<&str>, note: Option<&str>) -> HubTaskRecord {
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
        owner: owner.map(str::to_string),
        updated_at: "2026-01-02T01:00:00+00:00".into(),
        note: note.map(str::to_string),
        claim: owner.map(|a| claim(a, "2026-01-02T00:40:00+00:00")),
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

fn t1() -> String {
    format!("task-20260102T000000000000Z-{}", "1".repeat(32))
}

fn t2() -> String {
    format!("task-20260102T000000000001Z-{}", "2".repeat(32))
}

fn state() -> HubState {
    let m1 = format!("20260103T000000000000Z-{}", "6".repeat(32));
    HubState {
        registrations: vec![
            reg("a1", "2026-01-03T00:00:00+00:00"),
            reg("b2", "2026-01-03T00:00:00+00:00"),
        ],
        tasks: vec![
            task(&t1(), "active", Some("b2"), None),
            task(&t2(), "done", None, Some("finished")),
        ],
        messages: vec![HubMessageRecord {
            id: m1.clone(),
            at: "2026-01-03T00:00:00+00:00".into(),
            sender: "a1".into(),
            machine: "m1".into(),
            recipient: "b2".into(),
            topic: "general".into(),
            task: Some(t1()),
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

fn written(st: &Path) -> mirror::Written {
    mirror::written(st, CHANNEL).unwrap().1
}

#[test]
fn the_mirror_tree_reads_back_through_the_verbs_and_a_repeat_pass_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let reference = reference();
    let channel = reference.as_ref().map_or(CHANNEL.to_string(), |r| r.1.clone());
    let root = share(tmp.path(), &channel);
    let st = tmp.path().join("state");
    let s = state();
    let first = mirror::mirror(&root, &channel, &s, 7, &st).unwrap();
    assert!(first.written > 8 && first.conflicts.is_empty(), "{first:?}");
    assert_eq!(mirror::written(&st, &channel).unwrap().0, 7);
    let again = mirror::mirror(&root, &channel, &s, 8, &st).unwrap();
    assert_eq!(
        (again.written, again.removed, again.conflicts.len()),
        (0, 0, 0),
        "{again:?}"
    );
    let tasks = parse(&hub(&root, &channel, &["tasks"]).stdout).unwrap();
    let Json::Arr(list) = &tasks else { panic!("{tasks:?}") };
    assert_eq!(list.len(), 2);
    assert!(list[0]["claim"]["agent"].is("b2") && list[1]["note"].is("finished"));
    let inbox = parse(&hub(&root, &channel, &["inbox", "--agent", "b2"]).stdout).unwrap();
    assert!(matches!(&inbox, Json::Arr(a) if a.len() == 1 && a[0]["text"].is("Please look é")));
    let held = hub(
        &root,
        &channel,
        &["resource-acquire", "--agent", "a1", "--resource", "example:checkout"],
    );
    assert_eq!(held.code, 2, "the mirrored lock holds: {held:?}");
    if let Some((script, _)) = reference {
        for args in [
            &["tasks"][..],
            &["agents"],
            &["task-show", "--task", &t1()],
            &["inbox", "--agent", "b2", "--all"],
        ] {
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
fn the_mirror_never_overwrites_or_removes_what_someone_else_wrote() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let mut s = state();
    // The controller holds a claim on t2 and the lock, but before the mirror runs a legacy client takes both.
    s.tasks[1] = task(&t2(), "active", Some("a1"), None);
    let t2_dir = root.join("tasks").join(t2());
    std::fs::create_dir_all(t2_dir.join("claim")).unwrap();
    std::fs::write(t2_dir.join("claim/owner.json"), "{\"agent\": \"legacy\"}\n").unwrap();
    let lock = root.join("resources").join(resource_dir("example:checkout"));
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::write(
        lock.join("owner.json"),
        "{\"resource\": \"example:checkout\", \"agent\": \"legacy\"}\n",
    )
    .unwrap();
    let report = mirror::mirror(&root, CHANNEL, &s, 1, &st).unwrap();
    assert_eq!(
        std::fs::read_to_string(t2_dir.join("claim/owner.json")).unwrap(),
        "{\"agent\": \"legacy\"}\n"
    );
    assert!(
        std::fs::read_to_string(lock.join("owner.json"))
            .unwrap()
            .contains("legacy")
    );
    assert!(report.conflicts.iter().any(|c| c.ends_with("/claim")), "{report:?}");
    assert!(
        report.conflicts.iter().any(|c| c.starts_with("resources/")),
        "{report:?}"
    );
    // A legacy `complete` on a task the mirror wrote is not reverted, and reverse sync reports it.
    let t1_state = root.join("tasks").join(t1()).join("state.json");
    std::fs::write(
        &t1_state,
        "{\n  \"status\": \"done\",\n  \"owner\": \"b2\",\n  \"updated_at\": \"2026-02-01T00:00:00+00:00\"\n}\n",
    )
    .unwrap();
    let report = mirror::mirror(&root, CHANNEL, &s, 2, &st).unwrap();
    assert!(std::fs::read_to_string(&t1_state).unwrap().contains("\"done\""));
    assert!(report.conflicts.iter().any(|c| c.ends_with("state.json")), "{report:?}");
    let scan = reverse_sync::scan(&root, CHANNEL, &s, &written(&st)).unwrap();
    assert!(scan.conflicts.iter().any(|c| c.ends_with("state.json")), "{scan:?}");
    // Ids that would leave their folder are refused before anything is written.
    let mut bad = state();
    bad.tasks[0].id = "..".into();
    assert!(mirror::mirror(&root, CHANNEL, &bad, 3, &st).is_err());
    let mut bad = state();
    bad.acks[0].agent = "../x".into();
    assert!(mirror::mirror(&root, CHANNEL, &bad, 3, &st).is_err());
    // A corrupt state of the mirror's own fails the pass instead of starting from nothing.
    let saved = std::fs::read_dir(&st).unwrap().next().unwrap().unwrap().path();
    std::fs::write(&saved, "{not json").unwrap();
    assert!(mirror::mirror(&root, CHANNEL, &s, 4, &st).is_err());
    // A tree that is not the channel is refused.
    assert!(mirror::mirror(&root, "another", &s, 5, &tmp.path().join("other-state")).is_err());
}

#[test]
fn after_a_restart_a_released_claim_the_mirror_wrote_is_removed_even_with_the_owners_heartbeat_on_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let before = state();
    mirror::mirror(&root, CHANNEL, &before, 1, &st).unwrap();
    // The owner's legacy heartbeat rewrites the claim record with a newer heartbeat.
    let claim_file = root.join("tasks").join(t1()).join("claim/owner.json");
    let rewritten = std::fs::read_to_string(&claim_file)
        .unwrap()
        .replace("2026-01-02T00:40:00+00:00", "2026-01-05T00:00:00+00:00");
    std::fs::write(&claim_file, &rewritten).unwrap();
    let again = mirror::mirror(&root, CHANNEL, &before, 2, &st).unwrap();
    assert!(
        again.conflicts.is_empty(),
        "the owner's heartbeat is not a conflict: {again:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&claim_file).unwrap(),
        rewritten,
        "the newer heartbeat is kept"
    );
    let scan = reverse_sync::scan(&root, CHANNEL, &before, &written(&st)).unwrap();
    assert_eq!(
        scan.claim_heartbeats,
        vec![(t1(), "2026-01-05T00:00:00+00:00".to_string())]
    );
    // The controller released the claim and the lock; the next pass (a fresh process: nothing in memory) removes
    // what the mirror created, while an extra file left in the lock folder makes that one a conflict.
    let mut after = before.clone();
    after.tasks[0].claim = None;
    after.tasks[0].owner = None;
    after.tasks[0].status = "queued".into();
    after.locks.clear();
    let lock = root.join("resources").join(resource_dir("example:checkout"));
    std::fs::write(lock.join("stray.tmp"), "x").unwrap();
    let mut extra = after.clone();
    extra.messages[0].text = "edited".into();
    let report = mirror::mirror(&root, CHANNEL, &after, 3, &st).unwrap();
    assert!(!root.join("tasks").join(t1()).join("claim").exists(), "{report:?}");
    assert!(
        lock.join("owner.json").is_file(),
        "the record stays while the folder holds something else"
    );
    assert!(
        report.conflicts.iter().any(|c| c.starts_with("resources/")),
        "a stuck removal is a conflict: {report:?}"
    );
    assert!(report.removed >= 1);
}

#[test]
fn a_registration_keeps_its_extra_keys_and_a_newer_legacy_heartbeat_is_left_for_import() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let file = root.join("registry/a1.json");
    std::fs::write(
        &file,
        "{\n  \"id\": \"a1\",\n  \"machine\": \"m1\",\n  \"heartbeat_at\": \"2026-01-01T00:00:00+00:00\",\n  \"status\": \"active\",\n  \"account\": \"acct-1\"\n}\n",
    )
    .unwrap();
    let s = state();
    mirror::mirror(&root, CHANNEL, &s, 1, &st).unwrap();
    let doc = parse(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert!(
        doc["account"].is("acct-1") && doc["heartbeat_at"].is("2026-01-03T00:00:00+00:00"),
        "{doc:?}"
    );
    // A newer legacy heartbeat: the mirror leaves it, reverse sync offers it.
    let newer = std::fs::read_to_string(&file)
        .unwrap()
        .replace("2026-01-03T00:00:00+00:00", "2026-01-09T00:00:00+00:00");
    std::fs::write(&file, &newer).unwrap();
    mirror::mirror(&root, CHANNEL, &s, 2, &st).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), newer);
    let scan = reverse_sync::scan(&root, CHANNEL, &s, &written(&st)).unwrap();
    assert!(
        scan.heartbeats
            .iter()
            .any(|(a, hb, _)| a == "a1" && hb == "2026-01-09T00:00:00+00:00"),
        "{scan:?}"
    );
}

#[test]
fn a_legacy_write_behind_the_controller_is_offered_once_and_exclusive_state_never() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let mut known = state();
    mirror::mirror(&root, CHANNEL, &known, 1, &st).unwrap();
    assert!(
        reverse_sync::scan(&root, CHANNEL, &known, &written(&st))
            .unwrap()
            .is_empty(),
        "the mirror itself is not a legacy write"
    );
    // Mirror lag: a claim the controller released but the mirror has not removed yet is the mirror's, not a conflict.
    let mut released = known.clone();
    released.tasks[0].claim = None;
    let lagging = reverse_sync::scan(&root, CHANNEL, &released, &written(&st)).unwrap();
    assert!(!lagging.conflicts.iter().any(|c| c.ends_with("/claim")), "{lagging:?}");
    // The controller is down: legacy writes land as hub-v1 files.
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
    let new_task = parse(&created.stdout).unwrap()["id"].as_str().unwrap().to_string();
    // The task-create race: the scan saw the task before its event.
    let events = root.join("tasks").join(&new_task).join("events");
    let event_file = std::fs::read_dir(&events).unwrap().next().unwrap().unwrap().path();
    let event_text = std::fs::read(&event_file).unwrap();
    std::fs::remove_file(&event_file).unwrap();
    let imports = reverse_sync::scan(&root, CHANNEL, &known, &written(&st)).unwrap();
    assert_eq!(
        (imports.registrations.len(), imports.messages.len(), imports.acks.len()),
        (1, 1, 1)
    );
    assert_eq!(imports.tasks.len(), 1);
    assert!(imports.tasks[0].events.is_empty() && imports.tasks[0].claim.is_none());
    known.registrations.extend(imports.registrations.clone());
    known.messages.extend(imports.messages.clone());
    known.acks.extend(imports.acks.clone());
    known.tasks.extend(imports.tasks.clone());
    for (agent, heartbeat, _) in &imports.heartbeats {
        if let Some(r) = known.registrations.iter_mut().find(|r| &r.id == agent) {
            r.heartbeat_at = heartbeat.clone();
        }
    }
    // The event lands afterwards: offered for the known task, once.
    std::fs::write(&event_file, &event_text).unwrap();
    let late = reverse_sync::scan(&root, CHANNEL, &known, &written(&st)).unwrap();
    assert_eq!(late.task_events.len(), 1, "{late:?}");
    let task = known.tasks.iter_mut().find(|t| t.id == new_task).unwrap();
    task.events.push(late.task_events[0].1.clone());
    assert!(
        reverse_sync::scan(&root, CHANNEL, &known, &written(&st))
            .unwrap()
            .is_empty()
    );
    // Exclusive state made behind the controller is a conflict, never an import.
    assert_eq!(
        hub(&root, CHANNEL, &["claim", "--agent", "a1", "--task", &new_task]).code,
        0
    );
    let conflicts = reverse_sync::scan(&root, CHANNEL, &known, &written(&st)).unwrap();
    assert!(
        conflicts.conflicts.contains(&format!("tasks/{new_task}/claim")),
        "{conflicts:?}"
    );
    assert!(conflicts.tasks.is_empty());
    // An unknown task claimed behind the controller is not imported at all.
    let other = hub(
        &root,
        CHANNEL,
        &[
            "task-create",
            "--agent",
            "a1",
            "--title",
            "U",
            "--project",
            "p",
            "--authorization",
            "ok",
        ],
    );
    let other = parse(&other.stdout).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(
        hub(&root, CHANNEL, &["claim", "--agent", "a1", "--task", &other]).code,
        0
    );
    let scan = reverse_sync::scan(&root, CHANNEL, &known, &written(&st)).unwrap();
    assert!(scan.tasks.iter().all(|t| t.id != other) && scan.conflicts.contains(&format!("tasks/{other}")));
}
