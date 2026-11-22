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
    HubAckRecord, HubClaim, HubMessageRecord, HubRecordChange, HubRegistration, HubResourceLock, HubState,
    HubTaskEvent, HubTaskRecord,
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

fn t3() -> String {
    format!("task-20260102T000000000002Z-{}", "3".repeat(32))
}

fn t4() -> String {
    format!("task-20260102T000000000003Z-{}", "4".repeat(32))
}

fn apply_all(records: &mut HubState, changes: &[HubRecordChange]) {
    for c in changes {
        records.apply(c);
    }
    records.sort();
}

/// A hub-v1 tree someone else wrote: an active task with its claim, a finished one that keeps its claim folder, a
/// queued one, an active one whose claim cannot be read, a fresh and a stale lock, a message and an ack.
fn legacy_tree(dir: &Path) -> PathBuf {
    let root = share(dir, CHANNEL);
    let mut theirs = state();
    theirs.tasks.push(task(&t3(), "queued", None, None));
    theirs.tasks.push(task(&t4(), "active", Some("a1"), None));
    theirs.locks.push(HubResourceLock {
        resource: "example:old".into(),
        agent: "c3".into(),
        machine: "m1".into(),
        at: "2025-01-01T00:00:00+00:00".into(),
        task: Some(t1()),
    });
    mirror::mirror(&root, CHANNEL, &theirs, 1, &dir.join("their-state")).unwrap();
    let finished_claim = root.join("tasks").join(t2()).join("claim");
    std::fs::create_dir_all(&finished_claim).unwrap();
    std::fs::write(
        finished_claim.join("owner.json"),
        "{\n  \"agent\": \"a1\",\n  \"machine\": \"m1\",\n  \"claimed_at\": \"2026-01-02T00:30:00+00:00\",\n  \"heartbeat_at\": \"2026-01-02T00:30:00+00:00\"\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("tasks").join(t4()).join("claim/owner.json"), "{\"agent\": ").unwrap();
    root
}

#[test]
fn cutover_adoption_takes_the_shares_exclusive_state_as_it_is_and_the_mirror_takes_over_its_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = legacy_tree(tmp.path());
    let st = tmp.path().join("state");
    let none = HubState::default();
    // The ordinary scan calls the exclusive state a conflict.
    let before = reverse_sync::scan(&root, CHANNEL, &none, &written(&st)).unwrap();
    assert!(before.conflicts.contains(&format!("tasks/{}", t1())), "{before:?}");
    // Adoption takes it as it is.
    let adoption = reverse_sync::adopt(&root, CHANNEL, &none, &written(&st)).unwrap();
    let mut records = HubState::default();
    apply_all(&mut records, &adoption.all_changes(&none));
    let ids: Vec<String> = records.tasks.iter().map(|t| t.id.clone()).collect();
    assert_eq!(
        ids,
        [t1(), t2(), t3()],
        "the task with an unreadable claim is not adopted"
    );
    let active = &records.tasks[0];
    assert_eq!(
        (active.status.as_str(), active.claim.as_ref().map(|c| c.agent.as_str())),
        ("active", Some("b2"))
    );
    assert_eq!(active.events.len(), 1);
    assert!(
        records.tasks[1].claim.is_none(),
        "a finished task's claim folder holds nothing"
    );
    let locks: Vec<(&str, &str, &str)> = records
        .locks
        .iter()
        .map(|l| (l.resource.as_str(), l.agent.as_str(), l.at.as_str()))
        .collect();
    assert!(
        locks.contains(&("example:old", "c3", "2025-01-01T00:00:00+00:00")),
        "{locks:?}"
    );
    assert!(
        locks.contains(&("example:checkout", "b2", "2026-01-03T00:00:00+00:00")),
        "{locks:?}"
    );
    assert_eq!(
        reverse_sync::stale_locks(&records, kordlet_hub::fs::layout::now_us()),
        2,
        "stale locks stay held"
    );
    assert_eq!(
        (records.registrations.len(), records.messages.len(), records.acks.len()),
        (2, 1, 1)
    );
    let conflicts = &adoption.imports.conflicts;
    assert!(conflicts.contains(&format!("tasks/{}/claim", t4())), "{conflicts:?}");
    assert!(
        !conflicts
            .iter()
            .any(|c| c.contains(&t1()) || c.starts_with("resources/")),
        "{conflicts:?}"
    );
    // The mirror takes over exactly what the records hold.
    let owned = adoption.owned(&records);
    assert!(owned.dirs.contains(&format!("tasks/{}/claim", t1())));
    assert!(
        owned
            .dirs
            .contains(&format!("resources/{}", resource_dir("example:old")))
    );
    assert!(
        !owned.dirs.iter().any(|d| d.contains(&t2()) || d.contains(&t4())),
        "{owned:?}"
    );
    assert!(
        owned
            .files
            .iter()
            .any(|(p, _)| p == &format!("tasks/{}/state.json", t1()))
    );
    assert!(mirror::adopt(&st, CHANNEL, &owned).unwrap() > 0);
    assert_eq!(
        mirror::adopt(&st, CHANNEL, &owned).unwrap(),
        0,
        "taking over twice is a no-op"
    );
    // A second scan has nothing new; a mirror pass writes nothing and finds no conflict.
    let again = reverse_sync::adopt(&root, CHANNEL, &records, &written(&st)).unwrap();
    assert!(again.all_changes(&records).is_empty(), "{again:?}");
    let pass = mirror::mirror(&root, CHANNEL, &records, 2, &st).unwrap();
    assert_eq!((pass.written, pass.conflicts.len()), (0, 0), "{pass:?}");
    // The owner's change is mirrored over the adopted state.json, and the file backend reads it back.
    let t1_dir = root.join("tasks").join(t1());
    records.tasks[0].status = "blocked".into();
    records.tasks[0].note = Some("waiting".into());
    records.tasks[0].updated_at = "2026-02-01T00:00:00+00:00".into();
    let pass = mirror::mirror(&root, CHANNEL, &records, 3, &st).unwrap();
    assert_eq!((pass.written, pass.conflicts.len()), (1, 0), "{pass:?}");
    let shown = hub(&root, CHANNEL, &["task-show", "--task", &t1()]);
    assert!(
        shown.stdout.contains("\"blocked\"") && shown.stdout.contains("waiting"),
        "{shown:?}"
    );
    // A release removes the adopted claim folder; the holder's release of the stale lock removes its folder.
    records.tasks[0].claim = None;
    records.tasks[0].owner = None;
    records.tasks[0].status = "queued".into();
    records.locks.retain(|l| l.resource != "example:old");
    let pass = mirror::mirror(&root, CHANNEL, &records, 4, &st).unwrap();
    assert_eq!((pass.removed, pass.conflicts.len()), (2, 0), "{pass:?}");
    assert!(!t1_dir.join("claim").exists());
    assert!(!root.join("resources").join(resource_dir("example:old")).exists());
    // The finished task's claim folder and the unreadable claim are left as they are.
    assert!(root.join("tasks").join(t2()).join("claim/owner.json").is_file());
    assert_eq!(
        std::fs::read_to_string(root.join("tasks").join(t4()).join("claim/owner.json")).unwrap(),
        "{\"agent\": "
    );
    // After the window, a lock a legacy client takes on the share is a conflict, never imported.
    assert_eq!(
        hub(
            &root,
            CHANNEL,
            &["resource-acquire", "--agent", "a1", "--resource", "example:late"]
        )
        .code,
        0
    );
    let after = reverse_sync::scan(&root, CHANNEL, &records, &written(&st)).unwrap();
    assert!(
        after
            .conflicts
            .contains(&format!("resources/{}", resource_dir("example:late"))),
        "{after:?}"
    );
    let imported = kordlet_hub::controller_backend::imported_changes(&records, &after);
    assert!(
        !imported.iter().any(|c| matches!(c, HubRecordChange::Lock(_))),
        "{imported:?}"
    );
}

#[test]
fn during_the_cutover_window_adoption_follows_a_lock_released_or_taken_again_on_the_share() {
    let tmp = tempfile::tempdir().unwrap();
    let root = legacy_tree(tmp.path());
    let st = tmp.path().join("state");
    let none = HubState::default();
    let adoption = reverse_sync::adopt(&root, CHANNEL, &none, &written(&st)).unwrap();
    let mut records = HubState::default();
    apply_all(&mut records, &adoption.all_changes(&none));
    mirror::adopt(&st, CHANNEL, &adoption.owned(&records)).unwrap();
    // A legacy session releases the stale lock, and the other lock changes holder.
    std::fs::remove_dir_all(root.join("resources").join(resource_dir("example:old"))).unwrap();
    let checkout = root.join("resources").join(resource_dir("example:checkout"));
    std::fs::write(
        checkout.join("owner.json"),
        "{\n  \"resource\": \"example:checkout\",\n  \"agent\": \"a1\",\n  \"machine\": \"m1\",\n  \"at\": \"2026-01-04T00:00:00+00:00\",\n  \"task\": null\n}\n",
    )
    .unwrap();
    let next = reverse_sync::adopt(&root, CHANNEL, &records, &written(&st)).unwrap();
    let changes = next.all_changes(&records);
    apply_all(&mut records, &changes);
    let locks: Vec<(&str, &str)> = records
        .locks
        .iter()
        .map(|l| (l.resource.as_str(), l.agent.as_str()))
        .collect();
    assert_eq!(locks, [("example:checkout", "a1")]);
    assert!(
        next.imports.conflicts.iter().all(|c| !c.starts_with("resources/")),
        "{next:?}"
    );
    // Taken over again, the new holder's record is the mirror's: a pass leaves it as it is.
    mirror::adopt(&st, CHANNEL, &next.owned(&records)).unwrap();
    let pass = mirror::mirror(&root, CHANNEL, &records, 2, &st).unwrap();
    assert!(pass.conflicts.is_empty(), "{pass:?}");
    assert!(
        std::fs::read_to_string(checkout.join("owner.json"))
            .unwrap()
            .contains("\"a1\"")
    );
}

#[test]
fn a_task_with_a_leftover_mutation_lock_is_skipped_and_reported_busy_and_the_pass_goes_on() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let mut records = state();
    mirror::mirror(&root, CHANNEL, &records, 1, &st).unwrap();
    // A client left the task's lock behind; the controller changes that task and another one.
    let t1_dir = root.join("tasks").join(t1());
    std::fs::create_dir(t1_dir.join(".mutation")).unwrap();
    records.tasks[0].status = "blocked".into();
    records.tasks[1].note = Some("a later note".into());
    let mut cache = mirror::FileCache::default();
    let started = std::time::Instant::now();
    let pass = mirror::mirror_cached(&root, CHANNEL, &records, 2, &st, &mut cache).unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "a busy folder is not waited for"
    );
    assert_eq!(pass.busy, [format!("tasks/{}", t1())], "{pass:?}");
    assert!(t1_dir.join(".mutation").is_dir(), "never removed or taken over");
    assert!(
        std::fs::read_to_string(t1_dir.join("state.json"))
            .unwrap()
            .contains("\"active\""),
        "the busy task is left as it is"
    );
    assert!(
        std::fs::read_to_string(root.join("tasks").join(t2()).join("state.json"))
            .unwrap()
            .contains("a later note"),
        "the rest of the pass went on"
    );
    // A task that needs no write is not locked at all, so its leftover lock costs nothing.
    let t2_dir = root.join("tasks").join(t2());
    std::fs::create_dir(t2_dir.join(".mutation")).unwrap();
    let pass = mirror::mirror_cached(&root, CHANNEL, &records, 3, &st, &mut cache).unwrap();
    assert_eq!(pass.busy, [format!("tasks/{}", t1())], "{pass:?}");
    // Once the folder is free, the change is mirrored; an unchanged tree is read from the cache.
    std::fs::remove_dir(t1_dir.join(".mutation")).unwrap();
    let pass = mirror::mirror_cached(&root, CHANNEL, &records, 4, &st, &mut cache).unwrap();
    assert!(pass.busy.is_empty() && pass.written == 1, "{pass:?}");
    // A file written in the last seconds is read again; once it is older it comes from the cache.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    mirror::mirror_cached(&root, CHANNEL, &records, 5, &st, &mut cache).unwrap();
    let reads = cache.reads;
    let pass = mirror::mirror_cached(&root, CHANNEL, &records, 6, &st, &mut cache).unwrap();
    assert_eq!((pass.written, cache.reads), (0, reads), "{pass:?}");
}

#[test]
fn every_lock_folder_is_adopted_or_named_and_the_final_adoption_reads_only_exclusive_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = legacy_tree(tmp.path());
    let st = tmp.path().join("state");
    let folder = |name: &str| root.join("resources").join(resource_dir(name));
    std::fs::create_dir_all(folder("example:empty")).unwrap();
    std::fs::create_dir_all(folder("example:broken")).unwrap();
    std::fs::write(folder("example:broken").join("owner.json"), "{\"resource\": ").unwrap();
    std::fs::create_dir_all(folder("example:moved")).unwrap();
    std::fs::write(
        folder("example:moved").join("owner.json"),
        "{\"resource\": \"example:elsewhere\", \"agent\": \"a1\", \"at\": \"2026-01-01T00:00:00+00:00\"}\n",
    )
    .unwrap();
    let none = HubState::default();
    // Files written in the last seconds are read again on every pass; these are older.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let mut cache = mirror::FileCache::default();
    let full = reverse_sync::adopt_cached(
        &root,
        CHANNEL,
        &none,
        &written(&st),
        &reverse_sync::Scope::Full,
        &mut cache,
    )
    .unwrap();
    let mut left: Vec<(String, String)> = full.locks_left.clone();
    left.sort();
    let mut want = vec![
        (resource_dir("example:empty"), "no owner.json".to_string()),
        (resource_dir("example:broken"), "cannot be read".to_string()),
        (resource_dir("example:moved"), "another folder".to_string()),
    ];
    want.sort();
    assert_eq!(left.len(), 3, "{left:?}");
    for ((folder, why), (want_folder, want_why)) in left.iter().zip(&want) {
        assert_eq!(folder, want_folder);
        assert!(why.contains(want_why.as_str()), "{why}");
    }
    let mut records = HubState::default();
    apply_all(&mut records, &full.all_changes(&none));
    assert_eq!(records.locks.len(), 2, "the two readable locks are adopted");
    mirror::adopt(&st, CHANNEL, &full.owned(&records)).unwrap();

    // Before the first exclusive verb: two new registrations and a new lock land on the share.
    assert_eq!(hub(&root, CHANNEL, &["register", "--agent", "c3"]).code, 0);
    assert_eq!(hub(&root, CHANNEL, &["register", "--agent", "d4"]).code, 0);
    assert_eq!(
        hub(
            &root,
            CHANNEL,
            &["resource-acquire", "--agent", "c3", "--resource", "example:late"]
        )
        .code,
        0
    );
    let scope = reverse_sync::Scope::Exclusive {
        agents: vec!["c3".into()],
    };
    let reads = cache.reads;
    let last = reverse_sync::adopt_cached(&root, CHANNEL, &records, &written(&st), &scope, &mut cache).unwrap();
    assert!(
        cache.reads - reads < 10,
        "only what changed is read: {}",
        cache.reads - reads
    );
    let changes = last.all_changes(&records);
    apply_all(&mut records, &changes);
    assert!(
        records
            .locks
            .iter()
            .any(|l| l.resource == "example:late" && l.agent == "c3")
    );
    assert!(
        records.registrations.iter().any(|r| r.id == "c3"),
        "the caller's registration"
    );
    assert!(
        !records.registrations.iter().any(|r| r.id == "d4"),
        "other registrations wait for the ordinary import"
    );
    assert_eq!(last.locks_left.len(), 3, "still named: {:?}", last.locks_left);
}

/// A legacy tree adopted, with the mirror owning what it adopted: `(root, state dir, records)`.
fn adopted_tree(dir: &Path) -> (PathBuf, PathBuf, HubState) {
    let root = legacy_tree(dir);
    let st = dir.join("state");
    let none = HubState::default();
    let adoption = reverse_sync::adopt(&root, CHANNEL, &none, &written(&st)).unwrap();
    let mut records = HubState::default();
    apply_all(&mut records, &adoption.all_changes(&none));
    mirror::adopt(&st, CHANNEL, &adoption.owned(&records)).unwrap();
    (root, st, records)
}

#[test]
fn while_the_window_is_open_the_mirror_writes_no_exclusive_state_and_never_brings_back_a_release() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, st, mut records) = adopted_tree(tmp.path());
    let lock_dir = root.join("resources").join(resource_dir("example:checkout"));
    let t1_dir = root.join("tasks").join(t1());
    // File-mode clients release the lock and the claim (state.json says queued) before the next scan.
    std::fs::remove_dir_all(&lock_dir).unwrap();
    std::fs::remove_dir_all(t1_dir.join("claim")).unwrap();
    let released_state = "{\n  \"status\": \"queued\",\n  \"owner\": null,\n  \"updated_at\": \"2026-02-01T00:00:00+00:00\",\n  \"note\": \"released\"\n}\n";
    std::fs::write(t1_dir.join("state.json"), released_state).unwrap();
    // A task the controller created during the window is new to the share: it is written.
    let fresh = format!("task-20260105T000000000000Z-{}", "5".repeat(32));
    records.tasks.push(task(&fresh, "queued", None, None));
    records.sort();
    let mut cache = mirror::FileCache::default();
    let pass = mirror::mirror_with(&root, CHANNEL, &records, 2, &st, &mut cache, true).unwrap();
    assert!(!lock_dir.exists(), "a released lock is never brought back: {pass:?}");
    assert!(!t1_dir.join("claim").exists(), "nor a released claim");
    assert_eq!(
        std::fs::read_to_string(t1_dir.join("state.json")).unwrap(),
        released_state
    );
    assert!(root.join("tasks").join(&fresh).join("task.json").is_file());
    // The next adoption takes both releases in.
    let next = reverse_sync::adopt(&root, CHANNEL, &records, &written(&st)).unwrap();
    let changes = next.all_changes(&records);
    apply_all(&mut records, &changes);
    assert!(!records.locks.iter().any(|l| l.resource == "example:checkout"));
    let t1_record = records.tasks.iter().find(|t| t.id == t1()).unwrap();
    assert_eq!((t1_record.status.as_str(), t1_record.claim.is_none()), ("queued", true));
}

#[test]
fn after_the_window_a_folder_the_mirror_owned_that_is_gone_is_taken_in_as_released() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, st, mut records) = adopted_tree(tmp.path());
    let lock_dir = root.join("resources").join(resource_dir("example:old"));
    let t1_dir = root.join("tasks").join(t1());
    std::fs::remove_dir_all(&lock_dir).unwrap();
    std::fs::remove_dir_all(t1_dir.join("claim")).unwrap();
    // The mirror reports the folders as conflicts and does not create them again.
    let pass = mirror::mirror(&root, CHANNEL, &records, 2, &st).unwrap();
    assert!(!lock_dir.exists() && !t1_dir.join("claim").exists(), "{pass:?}");
    assert!(
        pass.conflicts
            .contains(&format!("resources/{}", resource_dir("example:old"))),
        "{pass:?}"
    );
    // Reverse sync takes the releases in; then the mirror has nothing left to say about them.
    let imports = reverse_sync::scan(&root, CHANNEL, &records, &written(&st)).unwrap();
    assert_eq!(imports.released_locks, ["example:old"]);
    assert_eq!(imports.released_tasks.len(), 1);
    let changes = kordlet_hub::controller_backend::imported_changes(&records, &imports);
    apply_all(&mut records, &changes);
    assert!(!records.locks.iter().any(|l| l.resource == "example:old"));
    assert!(records.tasks.iter().find(|t| t.id == t1()).unwrap().claim.is_none());
    let pass = mirror::mirror(&root, CHANNEL, &records, 3, &st).unwrap();
    assert!(pass.conflicts.is_empty(), "{pass:?}");
    // A folder recorded but never created (a crash between the two) is still created.
    let mut late = records.clone();
    late.locks.push(HubResourceLock {
        resource: "example:new".into(),
        agent: "a1".into(),
        machine: "m1".into(),
        at: "2026-02-02T00:00:00+00:00".into(),
        task: None,
    });
    mirror::mirror(&root, CHANNEL, &late, 4, &st).unwrap();
    assert!(
        root.join("resources")
            .join(resource_dir("example:new"))
            .join("owner.json")
            .is_file()
    );
}

#[test]
fn writes_in_progress_are_reported_with_their_age_and_finished_tasks_are_not() {
    let tmp = tempfile::tempdir().unwrap();
    let root = legacy_tree(tmp.path());
    let st = tmp.path().join("state");
    std::fs::create_dir(root.join("tasks").join(t1()).join(".mutation")).unwrap();
    std::fs::create_dir(root.join("tasks").join(t2()).join(".mutation")).unwrap();
    std::fs::create_dir(root.join("tasks").join(t3()).join("claim")).unwrap();
    std::fs::create_dir(root.join("resources").join(resource_dir("example:half"))).unwrap();
    let adoption = reverse_sync::adopt(&root, CHANNEL, &HubState::default(), &written(&st)).unwrap();
    let mut flux: Vec<&str> = adoption.in_flux.iter().map(|(p, _)| p.as_str()).collect();
    flux.sort_unstable();
    let mut want = [
        format!("tasks/{}/.mutation", t1()),
        format!("tasks/{}/claim", t3()),
        format!("tasks/{}/claim", t4()),
        format!("resources/{}", resource_dir("example:half")),
    ];
    want.sort();
    assert_eq!(
        flux,
        want.iter().map(String::as_str).collect::<Vec<_>>(),
        "the done task's lock is not one"
    );
    assert!(adoption.in_flux.iter().all(|(_, age)| *age < 60));
}

/// Every entry under `dir`, relative to it (empty when it does not exist).
fn listing(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            out.push(e.path().strip_prefix(base).unwrap().to_string_lossy().into_owned());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                walk(base, &e.path(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn a_share_that_is_down_is_never_taken_for_releases_and_a_real_release_still_is() {
    let tmp = tempfile::tempdir().unwrap();
    let root = share(tmp.path(), CHANNEL);
    let st = tmp.path().join("state");
    let s = state();
    mirror::mirror(&root, CHANNEL, &s, 1, &st).unwrap();
    let lock = root.join("resources").join(resource_dir("example:checkout"));
    assert!(lock.is_dir() && root.join("tasks").join(t1()).join("claim").is_dir());

    // The whole share away (an unmount): every scan and adoption fails; nothing is released.
    let away = tmp.path().join("away");
    std::fs::rename(&root, &away).unwrap();
    assert!(reverse_sync::scan(&root, CHANNEL, &s, &written(&st)).is_err());
    assert!(reverse_sync::adopt(&root, CHANNEL, &s, &written(&st)).is_err());
    std::fs::rename(&away, &root).unwrap();

    // The marker is there but the folder that held the locks is not (a share half there): no release either.
    std::fs::rename(root.join("resources"), tmp.path().join("resources-away")).unwrap();
    let scanned = reverse_sync::scan(&root, CHANNEL, &s, &written(&st));
    assert!(scanned.is_err(), "{scanned:?}");
    assert!(reverse_sync::adopt(&root, CHANNEL, &s, &written(&st)).is_err());
    std::fs::rename(tmp.path().join("resources-away"), root.join("resources")).unwrap();
    let back = reverse_sync::scan(&root, CHANNEL, &s, &written(&st)).unwrap();
    assert!(
        back.released_locks.is_empty() && back.released_tasks.is_empty(),
        "{back:?}"
    );

    // A lock folder removed on the share while the share is there is a release, as before.
    std::fs::remove_file(lock.join("owner.json")).unwrap();
    std::fs::remove_dir(&lock).unwrap();
    let released = reverse_sync::scan(&root, CHANNEL, &s, &written(&st)).unwrap();
    assert_eq!(released.released_locks, vec!["example:checkout".to_string()]);
}

#[test]
fn a_mirror_pass_never_builds_a_tree_where_the_share_was() {
    let tmp = tempfile::tempdir().unwrap();
    let st = tmp.path().join("state");
    let s = state();
    // Unmounted: the root is gone, or an empty mount point is left where it was.
    let gone = tmp.path().join("gone").join("hub");
    assert!(mirror::mirror(&gone, CHANNEL, &s, 1, &st).is_err());
    assert!(!tmp.path().join("gone").exists(), "nothing was created");
    let mount = tmp.path().join("mount");
    std::fs::create_dir(&mount).unwrap();
    assert!(mirror::mirror(&mount, CHANNEL, &s, 1, &st).is_err());
    assert!(listing(&mount).is_empty(), "the mount point is left empty");
    assert_eq!(
        mirror::written(&st, CHANNEL).unwrap().0,
        0,
        "the watermark did not move"
    );

    // A share that is there but lost folders gets them back one level at a time, inside the tree only.
    let root = share(tmp.path(), CHANNEL);
    for d in ["registry", "tasks", "acks"] {
        std::fs::remove_dir(root.join(d)).unwrap();
    }
    let pass = mirror::mirror(&root, CHANNEL, &s, 2, &st).unwrap();
    assert!(pass.conflicts.is_empty(), "{pass:?}");
    assert!(root.join("registry/a1.json").is_file() && root.join("acks/a1").is_dir());
    assert!(root.join("tasks").join(t1()).join("claim/owner.json").is_file());
    assert_eq!(mirror::written(&st, CHANNEL).unwrap().0, 2);
}
