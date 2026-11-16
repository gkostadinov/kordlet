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
    let authority = Arc::new(
        HubAuthority::new(handle.clone(), root.clone(), CHANNEL.into(), dir.path().join("state"))
            .with_grace(std::time::Duration::ZERO),
    );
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

// ---- Cutover adoption -----------------------------------------------------------------------------------------

use kordlet_domain::command::hub::adoption_open;
use kordlet_hub::fs::layout::{now_iso, resource_dir};
use kordlet_types::api::hub::{
    HubClaim, HubMessageRecord, HubRegistration, HubResourceLock, HubState, HubTaskEvent, HubTaskRecord,
};

const T_ACTIVE: &str = "task-20260102T000000000000Z-11111111111111111111111111111111";
const T_BLOCKED: &str = "task-20260102T000000000001Z-22222222222222222222222222222222";
const T_QUEUED: &str = "task-20260102T000000000002Z-33333333333333333333333333333333";
const T_DONE: &str = "task-20260102T000000000003Z-44444444444444444444444444444444";

fn registration(id: &str, heartbeat: &str) -> HubRegistration {
    HubRegistration {
        id: id.into(),
        machine: "m1".into(),
        host: "host-m1".into(),
        channel_writer_host: "host-m1".into(),
        tool: "codex".into(),
        project: "demo".into(),
        thread: format!("thread-{id}"),
        capabilities: vec![],
        started_at: "2026-01-01T00:00:00+00:00".into(),
        heartbeat_at: heartbeat.into(),
        status: "active".into(),
    }
}

fn legacy_task(id: &str, status: &str, owner: Option<&str>) -> HubTaskRecord {
    HubTaskRecord {
        id: id.into(),
        title: format!("Task {id}"),
        description: "Stage: implement\nwork".into(),
        project: "demo".into(),
        created_by: "a1".into(),
        created_at: "2026-01-02T00:00:00+00:00".into(),
        capabilities: vec![],
        assigned_to: None,
        authorization: "The owner asked".into(),
        status: status.into(),
        owner: owner.map(str::to_string),
        updated_at: "2026-01-02T01:00:00+00:00".into(),
        note: None,
        claim: owner.map(|a| HubClaim {
            agent: a.into(),
            machine: "m1".into(),
            claimed_at: "2026-01-02T00:30:00+00:00".into(),
            heartbeat_at: now_iso(),
        }),
        events: vec![HubTaskEvent {
            id: format!("20260102T000000000000Z-{}", &id[id.len() - 32..]),
            at: "2026-01-02T00:00:00+00:00".into(),
            agent: "a1".into(),
            machine: "m1".into(),
            kind: "created".into(),
            text: "Stage: implement\nwork".into(),
        }],
    }
}

fn legacy_lock(resource: &str, agent: &str, at: &str) -> HubResourceLock {
    HubResourceLock {
        resource: resource.into(),
        agent: agent.into(),
        machine: "m1".into(),
        at: at.into(),
        task: None,
    }
}

/// What the live share holds before the cutover, written as hub-v1 files by someone else.
fn legacy_state() -> HubState {
    let now = now_iso();
    HubState {
        registrations: vec![
            registration("a1", &now),
            registration("b2", &now),
            registration("c3", "2026-01-01T00:00:00+00:00"),
        ],
        tasks: vec![
            legacy_task(T_ACTIVE, "active", Some("b2")),
            legacy_task(T_BLOCKED, "blocked", Some("a1")),
            legacy_task(T_QUEUED, "queued", None),
            legacy_task(T_DONE, "done", None),
        ],
        messages: vec![HubMessageRecord {
            id: format!("20260103T000000000000Z-{}", "6".repeat(32)),
            at: "2026-01-03T00:00:00+00:00".into(),
            sender: "a1".into(),
            machine: "m1".into(),
            recipient: "b2".into(),
            topic: "general".into(),
            task: None,
            text: "hello".into(),
        }],
        acks: vec![],
        locks: vec![
            legacy_lock("demo:main", "b2", &now),
            legacy_lock("demo:old", "c3", "2025-06-01T00:00:00+00:00"),
        ],
    }
}

/// A hub-v1 tree at `root` holding `legacy_state`, written by another writer than the controller's mirror.
fn legacy_share(root: &Path, scratch: &Path, legacy: &HubState) {
    share(root);
    kordlet_hub::mirror::mirror(root, CHANNEL, legacy, 1, scratch).unwrap();
}

fn file_backend(root: &Path, args: &[&str]) -> kordlet_hub::cli::Output {
    let config = HubConfig {
        channel_id: Some(CHANNEL.into()),
        ..HubConfig::default()
    };
    run(&config, Some(&root.to_string_lossy()), Some("m1"), &argv(args))
}

/// `holder`, `since` and `stale` of a held error.
fn held(stderr: &str) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    let v: serde_json::Value = serde_json::from_str(stderr.trim()).unwrap_or_default();
    (v["holder"].clone(), v["since"].clone(), v["stale"].clone())
}

struct Cutover {
    dir: tempfile::TempDir,
    root: std::path::PathBuf,
    handle: kordlet_controller::Handle,
    authority: Arc<HubAuthority>,
    legacy: HubState,
}

impl Cutover {
    fn start() -> Cutover {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("hub");
        let legacy = legacy_state();
        legacy_share(&root, &dir.path().join("legacy-writer"), &legacy);
        let (handle, authority) = Cutover::open(dir.path(), &root);
        Cutover {
            dir,
            root,
            handle,
            authority,
            legacy,
        }
    }

    fn open(dir: &Path, root: &Path) -> (kordlet_controller::Handle, Arc<HubAuthority>) {
        let clock = ManualClock::at(T0);
        let journal = open_journal(&dir.join("journal"), clock.clone());
        let handle = start(journal, clock, json!({}));
        let authority = Arc::new(
            HubAuthority::new(handle.clone(), root.to_path_buf(), CHANNEL.into(), dir.join("state"))
                .with_grace(std::time::Duration::ZERO),
        );
        (handle, authority)
    }

    async fn restart(&mut self) {
        self.handle.shutdown().await;
        let (handle, authority) = Cutover::open(self.dir.path(), &self.root);
        self.handle = handle;
        self.authority = authority;
    }

    async fn verb(&self, args: &[&str]) -> VerbRequestAnswer {
        let req = VerbRequest {
            machine: "m1".into(),
            root: self.root.to_string_lossy().into_owned(),
            host: "client-host".into(),
            argv: argv(args),
        };
        self.authority.verb(req, "worker:w1").await
    }
}

type VerbRequestAnswer = kordlet_controller::hub_svc::VerbAnswer;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_cutover_adopts_the_shares_exclusive_state_and_refuses_what_its_holders_hold() {
    let c = Cutover::start();
    // The file backend's answers on an untouched copy of the same tree, for comparison.
    let copy = c.dir.path().join("copy");
    legacy_share(&copy, &c.dir.path().join("copy-writer"), &c.legacy);

    let pass = c.authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    let adoption = pass.adoption.clone().expect("the window is open");
    assert_eq!(
        (
            adoption.tasks,
            adoption.active_tasks,
            adoption.claims,
            adoption.locks,
            adoption.registrations
        ),
        (4, 2, 2, 2, 3),
        "{adoption:?}"
    );
    assert!(adoption.stale_locks >= 1, "{adoption:?}");
    assert_eq!((adoption.conflicts, adoption.unreadable), (0, 0), "{adoption:?}");
    let mirror = pass.mirror.clone().expect("mirrored");
    assert_eq!(
        (mirror.written, mirror.conflicts.len()),
        (0, 0),
        "the adopted files are the mirror's and already right: {pass:?}"
    );
    assert!(adoption_open(&*c.handle.live()), "no exclusive verb yet");
    let records = hub_state(&*c.handle.live());
    let active = records.tasks.iter().find(|t| t.id == T_ACTIVE).unwrap();
    assert_eq!(active.claim.as_ref().map(|c| c.agent.as_str()), Some("b2"));
    assert!(
        lock_lease(&*c.handle.live(), "demo:old").is_some(),
        "a stale lock stays held"
    );
    assert_eq!(records.messages.len(), 1);
    // A pass again adopts nothing new.
    let again = c.authority.sync_once().await;
    assert_eq!(again.adoption.as_ref().map(|a| a.applied), Some(0), "{again:?}");

    // The first exclusive verb: a lock its holder holds is refused as the file backend refuses it.
    let rev = revision(&*c.handle.live());
    let refused = c
        .verb(&["resource-acquire", "--agent", "a1", "--resource", "demo:main"])
        .await;
    let theirs = file_backend(&copy, &["resource-acquire", "--agent", "a1", "--resource", "demo:main"]);
    assert_eq!((refused.code, theirs.code), (2, 2), "{refused:?} {theirs:?}");
    assert_eq!(held(&refused.stderr), held(&theirs.stderr), "{refused:?} {theirs:?}");
    assert_eq!(held(&refused.stderr).0, json!("b2"));
    let stale = c
        .verb(&["resource-acquire", "--agent", "a1", "--resource", "demo:old"])
        .await;
    let theirs = file_backend(&copy, &["resource-acquire", "--agent", "a1", "--resource", "demo:old"]);
    assert_eq!(held(&stale.stderr), held(&theirs.stderr), "{stale:?} {theirs:?}");
    assert_eq!(held(&stale.stderr).2, json!(true));
    assert!(!adoption_open(&*c.handle.live()), "the window closed");
    let authority_doc = c
        .handle
        .live()
        .entity(kordlet_domain::command::hub::KIND, "authority")
        .unwrap();
    assert_eq!(authority_doc["adoption"]["locks"], 2, "{authority_doc}");
    assert!(revision(&*c.handle.live()) > rev);
    assert_eq!(hub_state(&*c.handle.live()).locks.len(), 2, "nothing was taken over");

    // A claim of an adopted active task is refused, as the file backend refuses it.
    let claim = c.verb(&["claim", "--agent", "a1", "--task", T_ACTIVE]).await;
    let theirs = file_backend(&copy, &["claim", "--agent", "a1", "--task", T_ACTIVE]);
    assert_eq!((claim.code, theirs.code), (2, 2), "{claim:?} {theirs:?}");
    assert!(claim.stderr.contains("Task is not queued"), "{claim:?}");

    // The adopted owner's change is served and mirrored over the share's existing state.json.
    let update = c
        .verb(&[
            "task-update",
            "--agent",
            "b2",
            "--task",
            T_ACTIVE,
            "--status",
            "blocked",
            "--text",
            "waiting on review",
        ])
        .await;
    assert_eq!(update.code, 0, "{update:?}");
    let pass = c.authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert!(pass.adoption.is_none(), "closed for good");
    let state_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(c.root.join("tasks").join(T_ACTIVE).join("state.json")).unwrap())
            .unwrap();
    assert_eq!(
        (state_json["status"].clone(), state_json["note"].clone()),
        (json!("blocked"), json!("waiting on review"))
    );
    let shown = file_backend(&c.root, &["task-show", "--task", T_ACTIVE]);
    assert!(shown.stdout.contains("waiting on review"), "{shown:?}");

    // After the window, a lock a legacy client takes on the share is a conflict, never adopted.
    let legacy = file_backend(
        &c.root,
        &["resource-acquire", "--agent", "c3", "--resource", "demo:legacy"],
    );
    assert_eq!(legacy.code, 0, "{legacy:?}");
    let pass = c.authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert!(pass.conflicts >= 1, "{pass:?}");
    assert!(
        !hub_state(&*c.handle.live())
            .locks
            .iter()
            .any(|l| l.resource == "demo:legacy")
    );
    assert!(
        c.root
            .join("resources")
            .join(resource_dir("demo:legacy"))
            .join("owner.json")
            .is_file(),
        "left as it is"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_final_hub_adoption_takes_a_lock_made_since_the_last_pass() {
    let c = Cutover::start();
    assert_eq!(c.authority.sync_once().await.error, None);
    // Between the last pass and the first exclusive verb, a legacy session takes a lock.
    let late = file_backend(
        &c.root,
        &["resource-acquire", "--agent", "b2", "--resource", "demo:late"],
    );
    assert_eq!(late.code, 0, "{late:?}");
    let refused = c
        .verb(&["resource-acquire", "--agent", "a1", "--resource", "demo:late"])
        .await;
    assert_eq!(refused.code, 2, "{refused:?}");
    assert_eq!(held(&refused.stderr).0, json!("b2"), "{refused:?}");
    let records = hub_state(&*c.handle.live());
    assert!(
        records
            .locks
            .iter()
            .any(|l| l.resource == "demo:late" && l.agent == "b2")
    );
    assert!(!adoption_open(&*c.handle.live()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exclusive_hub_verb_is_unavailable_and_records_nothing_while_the_final_adoption_cannot_run() {
    let c = Cutover::start();
    let away = c.dir.path().join("hub-away");
    std::fs::rename(&c.root, &away).unwrap();
    let rev = revision(&*c.handle.live());
    let answer = c.verb(&["claim", "--agent", "a1", "--task", T_QUEUED]).await;
    assert_eq!(answer.code, 3, "{answer:?}");
    assert!(answer.stdout.is_empty());
    assert_eq!(revision(&*c.handle.live()), rev, "nothing recorded");
    assert!(hub_state(&*c.handle.live()).tasks.is_empty());
    assert!(adoption_open(&*c.handle.live()), "the window stays open");
    // The share is back: the final adoption runs and the verb is served.
    std::fs::rename(&away, &c.root).unwrap();
    let answer = c.verb(&["claim", "--agent", "a1", "--task", T_QUEUED]).await;
    assert_eq!(answer.code, 0, "{answer:?}");
    assert!(!adoption_open(&*c.handle.live()));
    assert_eq!(hub_state(&*c.handle.live()).tasks.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_restart_keeps_adopting_during_the_window_and_never_reopens_it() {
    let mut c = Cutover::start();
    assert_eq!(c.authority.sync_once().await.error, None);
    c.restart().await;
    assert!(adoption_open(&*c.handle.live()));
    // A lock taken while the controller was down is adopted by the next pass.
    let down = file_backend(
        &c.root,
        &["resource-acquire", "--agent", "a1", "--resource", "demo:down"],
    );
    assert_eq!(down.code, 0, "{down:?}");
    let pass = c.authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert_eq!(pass.adoption.as_ref().map(|a| a.locks), Some(3), "{pass:?}");
    let released = c
        .verb(&["resource-release", "--agent", "a1", "--resource", "demo:down"])
        .await;
    assert_eq!(released.code, 0, "{released:?}");
    assert!(!adoption_open(&*c.handle.live()));
    c.restart().await;
    assert!(!adoption_open(&*c.handle.live()), "closed for good");
    let pass = c.authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert!(pass.adoption.is_none());
    // The release the controller served was mirrored over the adopted lock folder.
    assert!(!c.root.join("resources").join(resource_dir("demo:down")).exists());
}

/// A synthetic hub-v1 tree of the live tree's size: 1700 registrations (42 more unreadable), 600 tasks (16 active
/// or blocked with claims, about five events each), 2700 messages, 1800 acks, 50 lock folders (40 locks, 5 without
/// owner.json, 3 unreadable, 2 naming another folder's resource), and 14 tasks with a leftover `.mutation`, whose
/// state.json was written in another format so the mirror has something to write there.
fn synthetic_tree(root: &Path, scratch: &Path) -> (String, std::path::PathBuf) {
    let channel = "synthetic-v1".to_string();
    std::fs::create_dir_all(root).unwrap();
    for d in ["registry", "tasks", "messages", "acks", "resources"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("channel.json"),
        format!("{{\"channel_id\": \"{channel}\"}}\n"),
    )
    .unwrap();
    std::fs::write(root.join("AGENTS.md"), "# Synthetic hub\n").unwrap();
    let now = now_iso();
    let mut s = HubState::default();
    for i in 0..1700 {
        let hb = if i % 10 == 0 {
            now.clone()
        } else {
            "2026-01-01T00:00:00+00:00".to_string()
        };
        s.registrations.push(registration(&format!("agent-{i:04}"), &hb));
    }
    for i in 0..600 {
        let id = format!("task-20260102T{i:012}Z-{i:032x}");
        let (status, owner) = match i {
            0..16 => (
                if i % 2 == 0 { "active" } else { "blocked" },
                Some(format!("agent-{:04}", i * 10)),
            ),
            16..300 => ("done", None),
            _ => ("queued", None),
        };
        let mut t = legacy_task(&id, status, owner.as_deref());
        for e in 1..5 {
            let mut ev = t.events[0].clone();
            ev.id = format!("2026010{e}T000000000000Z-{}", &id[id.len() - 32..]);
            t.events.push(ev);
        }
        s.tasks.push(t);
    }
    for i in 0..2700 {
        s.messages.push(HubMessageRecord {
            id: format!("20260103T{i:012}Z-{}", "6".repeat(32)),
            at: "2026-01-03T00:00:00+00:00".into(),
            sender: format!("agent-{:04}", i % 1700),
            machine: "m1".into(),
            recipient: "all".into(),
            topic: "general".into(),
            task: None,
            text: "hello".into(),
        });
    }
    for i in 0..1800 {
        s.acks.push(kordlet_types::api::hub::HubAckRecord {
            agent: format!("agent-{:04}", i % 1700),
            message: s.messages[i].id.clone(),
            at: "2026-01-03T00:01:00+00:00".into(),
        });
    }
    for i in 0..40 {
        let at = if i < 39 {
            "2025-06-01T00:00:00+00:00".to_string()
        } else {
            now.clone()
        };
        s.locks
            .push(legacy_lock(&format!("demo:lock-{i}"), &format!("agent-{:04}", i), &at));
    }
    kordlet_hub::mirror::mirror(root, &channel, &s, 1, scratch).unwrap();
    for i in 0..42 {
        std::fs::write(root.join("registry").join(format!("broken-{i}.json")), "{\"id\": ").unwrap();
    }
    for i in 0..5 {
        std::fs::create_dir_all(root.join("resources").join(resource_dir(&format!("demo:empty-{i}")))).unwrap();
    }
    for i in 0..3 {
        let dir = root.join("resources").join(resource_dir(&format!("demo:broken-{i}")));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("owner.json"), "{\"resource\": ").unwrap();
    }
    for i in 0..2 {
        let dir = root.join("resources").join(resource_dir(&format!("demo:moved-{i}")));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("owner.json"),
            "{\"resource\": \"demo:elsewhere\", \"agent\": \"agent-0001\", \"machine\": \"m1\", \"at\": \"2025-06-01T00:00:00+00:00\", \"task\": null}\n",
        )
        .unwrap();
    }
    for t in s.tasks.iter().skip(300).take(14) {
        let dir = root.join("tasks").join(&t.id);
        std::fs::create_dir_all(dir.join(".mutation")).unwrap();
        std::fs::write(
            dir.join("state.json"),
            format!(
                "{{\"status\": \"queued\", \"owner\": null, \"updated_at\": \"{}\"}}\n",
                t.updated_at
            ),
        )
        .unwrap();
    }
    // The leftovers are a month old, as on the live share (a copy must keep its times: `cp -a`, `rsync -a`).
    let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600);
    for t in s.tasks.iter().skip(300).take(14) {
        backdate(&root.join("tasks").join(&t.id).join(".mutation"), month_ago);
    }
    for i in 0..5 {
        backdate(
            &root.join("resources").join(resource_dir(&format!("demo:empty-{i}"))),
            month_ago,
        );
    }
    (channel, root.to_path_buf())
}

/// Sets a folder's modification time.
fn backdate(path: &Path, to: std::time::SystemTime) {
    std::fs::File::open(path).unwrap().set_modified(to).unwrap();
}

fn secs(ms: u64) -> String {
    format!("{:.2}s", ms as f64 / 1000.0)
}

/// A rehearsal of the cutover on a COPY of a hub tree: authority start, the adoption with one mirror pass, a second
/// (steady) pass, and the final adoption an exclusive verb runs. It writes only into the copy (and a temporary
/// journal). Run with `KORDLET_HUB_REHEARSE_ROOT=<copy> KORDLET_HUB_REHEARSE_CHANNEL=<channel id>`, or with
/// `KORDLET_HUB_REHEARSE_SYNTHETIC=1` on a generated tree of the live tree's size:
/// `cargo test --release -p kordlet-controller --test p9_03_hub_authority hub_rehearsal -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "rehearses the hub cutover on a copy named by KORDLET_HUB_REHEARSE_ROOT"]
async fn hub_rehearsal() {
    let dir = tempfile::tempdir().unwrap();
    let (channel, root) = if std::env::var_os("KORDLET_HUB_REHEARSE_SYNTHETIC").is_some() {
        let started = std::time::Instant::now();
        let made = synthetic_tree(&dir.path().join("hub"), &dir.path().join("writer"));
        println!("synthetic tree generated in {:.1}s", started.elapsed().as_secs_f64());
        made
    } else {
        let root =
            std::path::PathBuf::from(std::env::var("KORDLET_HUB_REHEARSE_ROOT").expect("KORDLET_HUB_REHEARSE_ROOT"));
        let channel = std::env::var("KORDLET_HUB_REHEARSE_CHANNEL").expect("KORDLET_HUB_REHEARSE_CHANNEL");
        (channel, root)
    };
    assert!(
        !(root.starts_with("/mnt") || root.starts_with("/Volumes")),
        "rehearse on a local copy, never on a mounted share"
    );
    assert!(root.join("channel.json").is_file(), "not a hub tree");
    println!("hub rehearsal on {}", root.display());

    // What the read-only indexer (H0) counts, by kind, for the reconciliation below.
    let mut index = kordlet_hub::fs::index::Index::open(&root, Some(&dir.path().join("index")));
    let now_us = kordlet_hub::fs::layout::now_us();
    let snap = kordlet_hub::participants::scan(&root, &channel, &mut index, now_us, None).unwrap();
    let kinds = ["resource", "claim", "mutation"];
    let count = |k: &str, stale: bool| snap.locks.iter().filter(|l| l.kind == k && (!stale || l.stale)).count();
    println!(
        "indexer locks: {} ({} stale): resource {} ({} stale), claim {} ({} stale), mutation {} ({} stale)",
        snap.locks.len(),
        snap.locks.iter().filter(|l| l.stale).count(),
        count(kinds[0], false),
        count(kinds[0], true),
        count(kinds[1], false),
        count(kinds[1], true),
        count(kinds[2], false),
        count(kinds[2], true),
    );

    let clock = ManualClock::at(T0);
    let handle = start(
        open_journal(&dir.path().join("journal"), clock.clone()),
        clock,
        json!({}),
    );
    let authority = HubAuthority::new(handle.clone(), root.clone(), channel, dir.path().join("state"))
        .with_grace(std::time::Duration::ZERO);
    let started = std::time::Instant::now();
    let pass = authority.sync_once().await;
    let total = started.elapsed().as_secs_f64();
    let records = hub_state(&*handle.live());
    println!("first pass: {total:.2}s");
    match &pass.adoption {
        Some(a) => {
            println!(
                "  phases: scan {} ({} files read), journal {}, mirror take-over {}, mirror pass {}",
                secs(a.scan_ms),
                a.reads,
                secs(a.journal_ms),
                secs(a.takeover_ms),
                secs(pass.mirror_ms)
            );
            println!("  adopted tasks: {} ({} active or blocked)", a.tasks, a.active_tasks);
            println!("  adopted claims: {}", a.claims);
            println!("  adopted locks: {} ({} stale, still held)", a.locks, a.stale_locks);
            println!("  adopted registrations: {}", a.registrations);
            println!("  records journaled: {}", a.applied);
            println!("  files and folders the mirror took over: {}", a.owned);
            println!("  adoption conflicts: {}", a.conflicts);
            for c in &a.conflict_paths {
                println!("    conflict: {c}");
            }
            println!("  unreadable: {}", a.unreadable);
            println!("  busy tasks (.mutation held): {}", a.busy_tasks.len());
            for t in &a.busy_tasks {
                println!("    busy: {t}");
            }
            // Every lock folder on the share is either held by the records or reported here by name.
            println!("  lock folders neither adopted nor held: {}", a.locks_left.len());
            for (folder, why) in &a.locks_left {
                println!("    resources/{folder}: {why}");
            }
            let held: std::collections::BTreeSet<String> =
                records.locks.iter().map(|l| resource_dir(&l.resource)).collect();
            let reported: std::collections::BTreeSet<&str> = a.locks_left.iter().map(|(f, _)| f.as_str()).collect();
            let (mut in_records, mut in_report, mut unaccounted) = (0, 0, Vec::new());
            let mut folders = 0;
            for entry in std::fs::read_dir(root.join("resources")).unwrap() {
                let folder = entry.unwrap().file_name().to_string_lossy().into_owned();
                folders += 1;
                if held.contains(&folder) {
                    in_records += 1;
                } else if reported.contains(folder.as_str()) {
                    in_report += 1;
                } else {
                    unaccounted.push(folder);
                }
            }
            println!(
                "  resources/ entries: {folders} = held by the records {in_records} + reported above {in_report} + \
                 unaccounted {}",
                unaccounted.len()
            );
            for folder in &unaccounted {
                println!("    UNACCOUNTED: resources/{folder}");
            }
        }
        None => println!("  no adoption ran"),
    }
    println!("  messages: {}, acks: {}", records.messages.len(), records.acks.len());
    match &pass.mirror {
        Some(m) => {
            println!(
                "  mirror pass: wrote {}, unchanged {}, removed {}, conflicts {}, busy {}",
                m.written,
                m.unchanged,
                m.removed,
                m.conflicts.len(),
                m.busy.len()
            );
            for c in m.conflicts.iter().take(20) {
                println!("    mirror conflict: {c}");
            }
            for b in &m.busy {
                println!("    mirror busy: {b}");
            }
        }
        None => println!("  no mirror pass"),
    }
    println!("  error: {}", pass.error.as_deref().unwrap_or("none"));

    let started = std::time::Instant::now();
    let steady = authority.sync_once().await;
    println!("steady pass (nothing changed): {:.2}s", started.elapsed().as_secs_f64());
    if let Some(a) = &steady.adoption {
        println!(
            "  phases: scan {} ({} files read), journal {} ({} records), mirror take-over {}, mirror pass {}",
            secs(a.scan_ms),
            a.reads,
            secs(a.journal_ms),
            a.applied,
            secs(a.takeover_ms),
            secs(steady.mirror_ms)
        );
    }
    println!("  error: {}", steady.error.as_deref().unwrap_or("none"));
    let in_flux = steady.adoption.as_ref().map(|a| a.in_flux.clone()).unwrap_or_default();
    println!(
        "  writes in progress (younger than {}s; they keep the window open): {}",
        kordlet_controller::hub_svc::FLUX_AGE.as_secs(),
        in_flux.len()
    );
    for (path, age) in &in_flux {
        println!("    in flux: {path} ({age}s old)");
    }
    let window = authority.window();
    println!(
        "window: open {}; grace in production {}s after the first exclusive verb (skipped here), started: {}",
        window.open,
        kordlet_controller::hub_svc::ADOPTION_GRACE.as_secs(),
        window
            .grace_elapsed
            .map_or_else(|| "no".to_string(), |e| format!("{:.1}s ago", e.as_secs_f64()))
    );

    // The final adoption: what the first exclusive verb waits for (the probe's claim itself is refused).
    let started = std::time::Instant::now();
    let probe = authority
        .verb(
            VerbRequest {
                machine: "m1".into(),
                root: root.to_string_lossy().into_owned(),
                host: "rehearsal".into(),
                argv: argv(&["claim", "--agent", "rehearsal-probe", "--task", "task-none"]),
            },
            "owner",
        )
        .await;
    println!(
        "final adoption before the first exclusive verb: {:.2}s (window closed: {}, verb exit {}{})",
        started.elapsed().as_secs_f64(),
        !kordlet_domain::command::hub::adoption_open(&*handle.live()),
        probe.code,
        if probe.code == 3 {
            "; stays open while a write is in progress"
        } else {
            ""
        }
    );
    handle.shutdown().await;
}

impl Cutover {
    /// The same controller under an authority with another grace period and flux age.
    fn reconfigure(&mut self, grace: std::time::Duration, flux: std::time::Duration) {
        self.authority = Arc::new(
            HubAuthority::new(
                self.handle.clone(),
                self.root.clone(),
                CHANNEL.into(),
                self.dir.path().join("state"),
            )
            .with_grace(grace)
            .with_flux_age(flux),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_window_closes_only_after_its_grace_period_and_exclusive_verbs_wait_until_then() {
    let mut c = Cutover::start();
    c.reconfigure(
        std::time::Duration::from_millis(400),
        kordlet_controller::hub_svc::FLUX_AGE,
    );
    assert_eq!(c.authority.sync_once().await.error, None);
    let early = c.verb(&["claim", "--agent", "a1", "--task", T_QUEUED]).await;
    assert_eq!(early.code, 3, "{early:?}");
    assert!(adoption_open(&*c.handle.live()));
    assert!(c.authority.window().grace_elapsed.is_some());
    // A file-mode call that lands during the grace period is adopted, not overruled.
    let legacy = file_backend(&c.root, &["claim", "--agent", "b2", "--task", T_QUEUED]);
    assert_eq!(legacy.code, 0, "{legacy:?}");
    assert_eq!(c.authority.sync_once().await.error, None);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let late = c.verb(&["claim", "--agent", "a1", "--task", T_QUEUED]).await;
    assert_eq!(late.code, 2, "the task is b2's now: {late:?}");
    assert!(late.stderr.contains("Task is not queued"), "{late:?}");
    assert!(!adoption_open(&*c.handle.live()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_window_stays_open_while_a_file_mode_write_is_young_and_old_leftovers_do_not_hold_it() {
    let mut c = Cutover::start();
    assert_eq!(c.authority.sync_once().await.error, None);
    // A client is in the middle of a change on an active task.
    let lock = c.root.join("tasks").join(T_ACTIVE).join(".mutation");
    std::fs::create_dir(&lock).unwrap();
    let rev = revision(&*c.handle.live());
    let held = c
        .verb(&["resource-acquire", "--agent", "a1", "--resource", "demo:free"])
        .await;
    assert_eq!(held.code, 3, "{held:?}");
    assert!(adoption_open(&*c.handle.live()));
    assert!(
        !hub_state(&*c.handle.live())
            .locks
            .iter()
            .any(|l| l.resource == "demo:free"),
        "nothing granted"
    );
    assert!(
        revision(&*c.handle.live()) <= rev + 1,
        "at most the adoption was journaled"
    );
    // A half-written lock folder holds it too.
    std::fs::remove_dir(&lock).unwrap();
    let half = c.root.join("resources").join(resource_dir("demo:half"));
    std::fs::create_dir(&half).unwrap();
    let held = c
        .verb(&["resource-acquire", "--agent", "a1", "--resource", "demo:free"])
        .await;
    assert_eq!(held.code, 3, "{held:?}");
    // Treated as old (a leftover of an interrupted client), it is reported and does not hold the window.
    c.reconfigure(std::time::Duration::ZERO, std::time::Duration::ZERO);
    std::fs::create_dir(&lock).unwrap();
    let served = c
        .verb(&["resource-acquire", "--agent", "a1", "--resource", "demo:free"])
        .await;
    assert_eq!(served.code, 0, "{served:?}");
    assert!(!adoption_open(&*c.handle.live()));
    assert!(lock.is_dir() && half.is_dir(), "never removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_release_in_file_mode_during_the_window_is_never_undone_by_the_mirror() {
    let c = Cutover::start();
    assert_eq!(c.authority.sync_once().await.error, None);
    let lock_dir = c.root.join("resources").join(resource_dir("demo:main"));
    let released = file_backend(
        &c.root,
        &["resource-release", "--agent", "b2", "--resource", "demo:main"],
    );
    assert_eq!(released.code, 0, "{released:?}");
    let pass = c.authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert!(!lock_dir.exists(), "the mirror did not bring the lock back");
    assert!(
        !hub_state(&*c.handle.live())
            .locks
            .iter()
            .any(|l| l.resource == "demo:main")
    );
    let again = c.authority.sync_once().await;
    assert_eq!(again.error, None);
    assert!(!lock_dir.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owner_reopens_the_hub_adoption_window() {
    let c = Cutover::start();
    assert_eq!(c.authority.sync_once().await.error, None);
    let served = c
        .verb(&["resource-acquire", "--agent", "a1", "--resource", "demo:free"])
        .await;
    assert_eq!(served.code, 0, "{served:?}");
    assert!(!adoption_open(&*c.handle.live()));
    let reopen = |by: &str| {
        Submission::new(
            Command::Hub(kordlet_domain::command::hub::Cmd::ReopenAdoption {
                reason: "rollback to H3".into(),
            }),
            Actor::new(by),
        )
    };
    assert!(c.handle.submit(reopen("system")).await.is_err(), "only the owner");
    assert!(!adoption_open(&*c.handle.live()));
    c.handle.submit(reopen("owner")).await.unwrap();
    assert!(adoption_open(&*c.handle.live()));
    // Adopting again takes the share as it is.
    let pass = c.authority.sync_once().await;
    assert_eq!(pass.error, None, "{pass:?}");
    assert!(pass.adoption.is_some());
}
