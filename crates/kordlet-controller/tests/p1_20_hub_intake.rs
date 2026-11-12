//! P1-20: hub intake against a real controller and a real read-only launcher process.

mod p1_20_support;

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use kordlet_controller::hub_intake::{HubIntake, MAX_BYTES, PollOutcome, SERVICE, STATUS_KEY};
use kordlet_controller::session_history::HandlePort;
use kordlet_domain::View;
use kordlet_domain::entities::{card, run, step};
use kordlet_proc::run::SystemRunner;
use p1_20_support::*;
use serde_json::{Value, json};

const CANARY: &str = "fixture-private-diagnostic-hunter2";

fn hub_config(launcher: &Path, extra: Value) -> Value {
    let mut hub = json!({"enabled": true, "command": [python(), launcher.to_string_lossy()],
        "project_map": {"/original/source": "approved"}, "since": "2026-01-01T00:00:00Z",
        "interval_s": 30, "timeout_s": 20});
    hub.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    json!({"projects": {
        "approved": {"managed": true, "authorization": "Observe approved existing external work", "completion_action": "verify"},
        "fixture": {"authorization": "Separate operator fixture"}},
        "hub_intake": hub})
}

fn task(note: &str, updated: &str) -> Value {
    json!({"id": "task-approved-1", "title": "Approved external feature", "description": "Human-authorized existing work",
        "project": "/original/source", "created_by": "direct-codex", "owner": "direct-codex",
        "created_at": "2026-01-01T00:00:05+00:00", "updated_at": updated, "status": "active", "note": note,
        "claim": {"machine": "original-machine"}})
}

fn agent() -> Value {
    json!({"id": "direct-codex", "machine": "original-machine", "tool": "codex", "thread": "original-chat-123",
        "heartbeat_at": "2026-01-01T00:00:05+00:00"})
}

struct World {
    dir: tempfile::TempDir,
    handle: kordlet_controller::Handle,
    fixture: std::path::PathBuf,
    launcher: std::path::PathBuf,
}

fn world(extra: Value, rows: Value) -> Option<World> {
    if !have_python() {
        eprintln!("python is not available; skipping");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("hub");
    std::fs::create_dir_all(&work).unwrap();
    let (launcher, fixture) = write_hub_launcher(&work, &rows);
    let clock = ManualClock::at(T0);
    let journal = open_journal(&dir.path().join("journal"), clock.clone());
    let handle = start(journal, clock, hub_config(&launcher, extra));
    Some(World {
        dir,
        handle,
        fixture,
        launcher,
    })
}

fn cards(world: &World) -> Vec<Value> {
    world
        .handle
        .live()
        .docs_of(&card::KIND)
        .into_iter()
        .map(|d| d.doc)
        .collect()
}

fn status(world: &World) -> Option<Value> {
    world.handle.live().setting(STATUS_KEY)
}

fn intake(world: &World) -> HubIntake {
    intake_with(world, json!({}))
}

fn intake_with(world: &World, extra: Value) -> HubIntake {
    let domain = kordlet_domain::config::Config::from_v1(&hub_config(&world.launcher, extra));
    HubIntake::new(
        Arc::new(HandlePort(world.handle.clone())),
        ManualClock::at(T0 + 60_000_000),
        domain,
        Arc::new(SystemRunner),
        world.dir.path().to_path_buf(),
    )
}

fn write_rows(world: &World, rows: &Value) {
    std::fs::write(&world.fixture, serde_json::to_vec(rows).unwrap()).unwrap();
}

fn all_journaled_text(world: &World) -> String {
    let readers = world.handle.journal().readers();
    let events = readers.events_after(0, 100_000).unwrap();
    events
        .iter()
        .map(|e| e.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_service_imports_a_read_only_card_and_never_launches_work() {
    let rows = json!({"tasks": [task("Stage: plan\nInspecting the approved source", "2026-01-01T00:00:10+00:00")], "agents": [agent()]});
    let Some(world) = world(json!({}), rows) else { return };
    assert!(world.handle.service_state(SERVICE).is_some());
    eventually("the first pass records its status", || status(&world).is_some()).await;
    let recorded = status(&world).unwrap();
    assert_eq!(recorded["availability"], json!("available"), "{recorded}");
    assert_eq!(recorded["imported"], json!(1));
    assert_eq!(recorded["enabled"], json!(true));
    let cards = cards(&world);
    assert_eq!(cards.len(), 1);
    let card = &cards[0];
    assert_eq!(
        (card["lane"].as_str(), card["status"].as_str()),
        (Some("plan"), Some("planning"))
    );
    assert_eq!(card["external_progress"], json!("Inspecting the approved source"));
    assert_eq!(card["assignee"], json!({"harness": "codex"}));
    assert_eq!(card["managed_externally"], json!(true));
    assert_eq!(card["read_only"], json!(true));
    assert_eq!(card["autopilot"], json!(false));
    assert!(card["run_id"].is_null());
    assert_eq!(card["origin"]["source"], json!("agent_hub"));
    assert_eq!(card["origin"]["task_id"], json!("task-approved-1"));
    assert_eq!(card["origin"]["thread_id"], json!("original-chat-123"));
    assert_eq!(card["terminal_permissions"], json!({"merge": false, "deploy": false}));
    let live = world.handle.live();
    assert!(live.docs_of(&run::KIND).is_empty(), "no run");
    assert!(live.docs_of(&step::KIND).is_empty(), "no job");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unchanged_snapshot_adds_nothing_and_a_change_follows_the_same_card() {
    let rows = json!({"tasks": [task("Stage: plan\nInspecting", "2026-01-01T00:00:10+00:00")], "agents": [agent()]});
    let Some(world) = world(json!({}), rows) else { return };
    eventually("the first pass records its status", || status(&world).is_some()).await;
    let original = cards(&world)[0]["id"].clone();
    let intake = intake(&world);
    let before = world.handle.live().last_seq();
    let unchanged = intake.refresh().await;
    assert_eq!(
        (unchanged["imported"].as_i64(), unchanged["updated"].as_i64()),
        (Some(0), Some(0)),
        "{unchanged}"
    );
    assert_eq!(
        world.handle.live().last_seq(),
        before + 1,
        "only the status was written"
    );
    write_rows(
        &world,
        &json!({"tasks": [task("Stage: implement\nImplementation underway", "2026-01-01T00:00:20+00:00")], "agents": [agent()]}),
    );
    let changed = intake.refresh().await;
    assert_eq!(changed["updated"], json!(1), "{changed}");
    let current = cards(&world);
    assert_eq!(current.len(), 1);
    assert_eq!(
        (
            current[0]["id"].clone(),
            current[0]["lane"].as_str(),
            current[0]["status"].as_str()
        ),
        (original, Some("implement"), Some("implementing"))
    );
    // A snapshot older than the card cannot move it backwards.
    write_rows(
        &world,
        &json!({"tasks": [task("Stage: plan\nStale view", "2026-01-01T00:00:12+00:00")], "agents": [agent()]}),
    );
    intake.refresh().await;
    assert_eq!(cards(&world)[0]["lane"], json!("implement"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unavailable_hub_keeps_the_cards_and_publishes_no_diagnostics() {
    let rows = json!({"tasks": [task("Stage: plan\nInspecting", "2026-01-01T00:00:10+00:00")], "agents": [agent()]});
    let Some(world) = world(json!({}), rows) else { return };
    eventually("the first pass records its status", || status(&world).is_some()).await;
    let first_card = cards(&world)[0].clone();
    let first_status = status(&world).unwrap();
    std::fs::write(
        &world.launcher,
        format!(
            "import sys\nprint('Bearer {CANARY}', file=sys.stderr)\nprint('password={CANARY}')\nraise SystemExit(3)\n"
        ),
    )
    .unwrap();
    let down = intake(&world).refresh().await;
    assert_eq!(down["availability"], json!("unavailable"));
    assert_eq!(down["reason"], json!("hub_unavailable"));
    assert_eq!(down["last_success_at"], first_status["last_success_at"]);
    assert_eq!(cards(&world)[0], first_card, "an unreachable hub changes no card");
    assert!(
        !all_journaled_text(&world).contains(CANARY),
        "no diagnostic reaches the journal"
    );
    assert!(!status(&world).unwrap().to_string().contains(CANARY));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launcher_that_hangs_is_stopped_at_its_timeout_and_never_asked_again_in_the_same_pass() {
    let Some(world) = world(json!({}), json!({"tasks": [], "agents": []})) else {
        return;
    };
    eventually("the first pass records its status", || status(&world).is_some()).await;
    let calls = world.dir.path().join("hub").join("calls.log");
    std::fs::write(
        &world.launcher,
        format!(
            "import sys, time\nopen({:?}, 'a').write(sys.argv[1] + '\\n')\ntime.sleep(60)\n",
            calls.to_string_lossy()
        ),
    )
    .unwrap();
    let started = Instant::now();
    let outcome = intake_with(&world, json!({"timeout_s": 1})).refresh().await;
    assert_eq!(outcome["reason"], json!("hub_unavailable"));
    assert!(
        started.elapsed().as_secs() < 30,
        "the launcher was stopped at its timeout, not left to sleep for a minute"
    );
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        "tasks\n",
        "one try, and agents is not asked for"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_poller_runs_one_pass_per_interval_whatever_happened() {
    let Some(world) = world(json!({}), json!({"tasks": [], "agents": []})) else {
        return;
    };
    eventually("the first pass records its status", || status(&world).is_some()).await;
    let clock = ManualClock::at(T0);
    let domain = kordlet_domain::config::Config::from_v1(&hub_config(&world.launcher, json!({})));
    let counter = world.dir.path().join("hub").join("passes.log");
    std::fs::write(
        &world.launcher,
        format!(
            "import sys\nopen({:?}, 'a').write(sys.argv[1] + '\\n')\nraise SystemExit(1)\n",
            counter.to_string_lossy()
        ),
    )
    .unwrap();
    let intake = HubIntake::new(
        Arc::new(HandlePort(world.handle.clone())),
        clock.clone(),
        domain,
        Arc::new(SystemRunner),
        world.dir.path().to_path_buf(),
    );
    assert!(matches!(intake.poll().await, PollOutcome::Ran(_)));
    for _ in 0..14 {
        clock.advance_s(2);
        assert_eq!(intake.poll().await, PollOutcome::Pending);
    }
    clock.advance_s(2);
    assert!(
        matches!(intake.poll().await, PollOutcome::Ran(_)),
        "thirty seconds after the first pass started"
    );
    let passes = std::fs::read_to_string(&counter).unwrap();
    assert_eq!(
        passes, "tasks\ntasks\n",
        "a failed read is not retried and does not move the interval"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_output_over_the_cap_is_unavailable_and_the_launcher_is_not_left_running() {
    let Some(world) = world(json!({}), json!({"tasks": [], "agents": []})) else {
        return;
    };
    eventually("the first pass records its status", || status(&world).is_some()).await;
    std::fs::write(
        &world.launcher,
        format!(
            "import sys\nsys.stdout.write('[' + ' ' * {})\nsys.stdout.flush()\n",
            MAX_BYTES + 10
        ),
    )
    .unwrap();
    let outcome = intake(&world).refresh().await;
    assert_eq!(outcome["reason"], json!("hub_unavailable"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intake_that_is_off_has_no_service_and_one_that_is_misconfigured_says_so_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let off = start(journal, clock, json!({"projects": {}}));
    assert!(off.service_state(SERVICE).is_none());
    drop(off);
    if !have_python() {
        return;
    }
    let Some(world) = world(json!({"command": [python(), "launcher.py", "transcripts"]}), json!({})) else {
        return;
    };
    eventually("the invalid configuration is recorded", || status(&world).is_some()).await;
    let recorded = status(&world).unwrap();
    assert_eq!(recorded["availability"], json!("unavailable"));
    assert_eq!(recorded["reason"], json!("invalid_configuration"));
    assert!(cards(&world).is_empty());
}
