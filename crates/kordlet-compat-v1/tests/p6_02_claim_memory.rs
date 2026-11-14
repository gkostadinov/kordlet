//! P6-02 at the wire: with `MemoryBriefs` on, a job a worker claims through the v1 claim route carries its memory
//! brief, scope-checked for the job's project; with the flag off the claimed job has no memory at all.

mod p1_16_support;

use axum::http::StatusCode;
use kordlet_domain::entities::{run::Run, step::Step};
use kordlet_types::{Flag, Flags};
use p1_16_support::*;
use serde_json::{Value, json};

fn registration() -> Value {
    json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
           "capacity": 1, "version": "release-a"})
}

fn seed() -> Vec<kordlet_types::EntityDoc> {
    vec![
        demo_project(),
        doc::<Run>(
            json!({"id": "run-1", "project": "demo", "status": "planning", "cycle": 0, "kind": "task",
            "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "make the build faster"}),
        ),
        doc::<Step>(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan", "status": "queued",
            "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": null, "worker_id": null,
            "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}}),
        ),
    ]
}

fn memory(dir: &std::path::Path) {
    kordlet_testkit::sut::seed_memory(
        dir,
        &[
            ("demo", "build", "the demo build runs with cargo xtask ci"),
            ("other", "build", "the other project's build uses a private script"),
        ],
    );
}

async fn claimed_job(flags: Flags) -> Value {
    let server = Server::start_prepared(seed(), Vec::new(), flags, memory).await;
    let registered = server.post("/api/v1/workers/register", registration(), WORKER_1).await;
    assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
    let claimed = server.post("/api/v1/workers/worker-1/claim", json!({}), WORKER_1).await;
    assert_eq!(claimed.status, StatusCode::OK, "{}", text(&claimed));
    let job = json_of(&claimed)["job"].clone();
    server.stop().await;
    job
}

#[tokio::test]
async fn a_claimed_job_carries_its_projects_memory_only_with_the_flag_on() {
    let job = claimed_job(Flags::none()).await;
    assert_eq!(job["id"], "job-1", "{job}");
    assert!(job.get("memory").is_none(), "no memory without the flag: {job}");

    let job = claimed_job(Flags::from_iter([Flag::MemoryBriefs])).await;
    let brief = job["memory"]["text"].as_str().unwrap_or_default();
    assert!(brief.contains("the demo build runs with cargo xtask ci"), "{job}");
    assert!(
        !brief.contains("private script"),
        "another project's fact reached the brief: {brief}"
    );
    assert!(
        job["memory"]["retrieval_id"].as_str().is_some_and(|id| !id.is_empty()),
        "{job}"
    );
}
