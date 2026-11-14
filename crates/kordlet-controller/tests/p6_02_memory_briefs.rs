//! P6-02: the memory service runs only with `MemoryBriefs` on. With the flag off a claimed job, and so the prompt the
//! worker builds from it, is byte for byte what it was; with the flag on it carries the scope-checked brief.

mod p1_20_support;

use std::time::Duration;

use kordlet_controller::Config;
use kordlet_controller::memory_svc::{SERVICE, attach_brief};
use kordlet_controller::startup::{Extensions, Handle, StartOptions, try_start_with};
use kordlet_domain::config::Config as DomainConfig;
use kordlet_memory::acl::Scope;
use kordlet_memory::evidence::EvidenceLink;
use kordlet_memory::facts::{FactCandidate, Memory, Trust};
use kordlet_types::{Flag, Flags};
use p1_20_support::{ManualClock, T0, open_journal};
use serde_json::{Value, json};

fn plenty(_: &std::path::Path) -> std::io::Result<u64> {
    Ok(u64::MAX / 2)
}

fn start(dir: &std::path::Path, flags: Flags) -> Handle {
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir, clock.clone());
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

fn seed(dir: &std::path::Path) {
    let memory = Memory::new(kordlet_memory::schema::open(&dir.join("memory.db")).unwrap());
    let ev = vec![EvidenceLink {
        locator: "l".into(),
        sha256: kordlet_types::hash::sha256_hex(b"x"),
    }];
    for (project, subject, statement) in [
        ("demo", "build", "the demo builds with cargo xtask ci"),
        ("other", "build", "the other project builds with a secret script"),
    ] {
        memory
            .assert(
                &FactCandidate {
                    scope: Scope::Project(project.into()),
                    subject: subject.into(),
                    statement: statement.into(),
                    trust: Trust::Verified,
                    sensitivity: "normal".into(),
                    world_from: Some(0),
                },
                &ev,
                &|_: &str| Some(b"x".to_vec()),
                1,
            )
            .unwrap();
    }
}

fn job() -> Value {
    json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement", "title": "Speed up the build",
           "prompt": "Make the build faster", "attempt": 1, "machine": "mac", "context": []})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_flag_off_nothing_runs_and_the_job_is_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let handle = start(dir.path(), Flags::default());
    assert!(handle.service_state(SERVICE).is_none());
    let mut j = job();
    attach_brief(&handle, &mut j).await;
    assert_eq!(serde_json::to_vec(&j).unwrap(), serde_json::to_vec(&job()).unwrap());
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_flag_on_a_claimed_job_carries_its_scoped_brief() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let handle = start(dir.path(), Flags::from_iter([Flag::MemoryBriefs]));
    assert!(handle.service_state(SERVICE).is_some());
    let mut j = job();
    attach_brief(&handle, &mut j).await;
    let text = j["memory"]["text"].as_str().unwrap();
    assert!(text.contains("cargo xtask ci"), "{text}");
    assert!(
        !text.contains("secret script"),
        "another project never reaches the prompt"
    );
    assert!(j["memory"]["retrieval_id"].as_str().unwrap().starts_with("R-"));
    let mut rest = j.as_object().unwrap().clone();
    rest.remove("memory");
    assert_eq!(Value::Object(rest), job(), "nothing else changes");
    handle.shutdown().await;
}
