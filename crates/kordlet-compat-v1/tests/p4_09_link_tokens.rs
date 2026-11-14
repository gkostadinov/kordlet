//! P4-09: a worker on link v2 keeps its attempt across a handback. It accepts an offer on the link and takes the
//! attempt through the v1 claim route, which puts the plaintext lease token in the vault before it answers; the
//! handback's mirror gives the token back to the running job (and passes its own self-check, which used to fail on
//! it), carries the lease's renewal and the worker's last contact from the controller's tables, and the worker's
//! beat on link v2 puts it at capacity 1.

mod p1_16_support;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use kordlet_compat_v1::handback::{self, HandbackOpts};
use kordlet_compat_v1::mirror::MirrorOpts;
use kordlet_compat_v1::tokens::TokenVault;
use kordlet_domain::entities::run::Run;
use kordlet_domain::entities::step::Step;
use kordlet_journal::db::{self, Mode};
use kordlet_types::{Flag, Flags, TsUs};
use serde_json::{Value, json};

use p1_16_support::*;

fn link_v2() -> Flags {
    let mut flags = Flags::none();
    flags.set(Flag::LinkV2, true);
    flags
}

fn seed() -> Vec<kordlet_types::EntityDoc> {
    vec![
        demo_project(),
        doc::<Run>(
            json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 1, "kind": "task",
            "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
        ),
        doc::<Step>(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement",
            "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex",
            "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}}),
        ),
    ]
}

/// Beats on the link until an offer comes down, and answers its id.
async fn offer(server: &Server) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sequence = 0;
    let mut after = 0;
    while Instant::now() < deadline {
        sequence += 1;
        let beat = server
            .post(
                "/api/v2/workers/worker-1/beat",
                json!({"boot": 1, "sequence": sequence, "free_slots": 1, "telemetry": null, "held": []}),
                WORKER_1,
            )
            .await;
        assert_eq!(beat.status, StatusCode::OK, "{}", text(&beat));
        let polled = server
            .get(&format!("/api/v2/workers/worker-1/link?after={after}&wait=1"), WORKER_1)
            .await;
        assert_eq!(polled.status, StatusCode::OK, "{}", text(&polled));
        for frame in json_of(&polled)["frames"].as_array().cloned().unwrap_or_default() {
            after = frame["id"].as_u64().unwrap_or(after);
            if frame["kind"] == "offer"
                && let Some(id) = frame["data"]["offer_id"].as_str()
            {
                return id.to_string();
            }
        }
    }
    panic!("no offer came down the link");
}

#[tokio::test]
async fn an_attempt_taken_over_link_v2_has_its_token_in_the_vault_and_keeps_it_across_the_handback() {
    let server = Server::start_flagged(seed(), Vec::new(), link_v2()).await;
    let registered = server
        .post(
            "/api/v1/workers/register",
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
                   "capacity": 3, "version": "release-a"}),
            WORKER_1,
        )
        .await;
    assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));

    let offer_id = offer(&server).await;
    let accepted = server
        .post(
            "/api/v2/workers/worker-1/accept",
            json!({"offer_id": offer_id}),
            WORKER_1,
        )
        .await;
    assert_eq!(accepted.status, StatusCode::OK, "{}", text(&accepted));
    let claim_path = json_of(&accepted)["claim"].as_str().unwrap().to_string();
    assert_eq!(claim_path, "/api/v1/workers/worker-1/claim");
    let claimed = server.post(&claim_path, json!({}), WORKER_1).await;
    assert_eq!(claimed.status, StatusCode::OK, "{}", text(&claimed));
    let job = json_of(&claimed)["job"].clone();
    assert_eq!(job["id"], "job-1", "{job}");
    let token = job["lease_token"].as_str().unwrap().to_string();
    let attempt = job["attempt"].as_i64().unwrap();
    let vault = TokenVault::open(&TokenVault::default_path(server.journal.dir()), Default::default()).unwrap();
    assert_eq!(vault.get("job-1", attempt).unwrap(), Some(token.clone()));
    drop(vault);

    // The worker renews its attempt on the link with that token.
    let beat = server
        .post(
            "/api/v2/workers/worker-1/beat",
            json!({"boot": 2, "sequence": 1, "free_slots": 2, "telemetry": null,
                   "held": [{"job_id": "job-1", "lease_token": token}]}),
            WORKER_1,
        )
        .await;
    assert_eq!(json_of(&beat)["renewed"], json!(["job-1"]), "{}", text(&beat));

    // The worker's documents hold neither its contact nor a later renewal: the controller keeps both in its own
    // tables (`worker_seen`, the lease table), as after a later beat.
    let journal = server.journal.clone();
    let rows = kordlet_compat_v1::manifest::journal_rows(&journal, &Default::default()).unwrap();
    assert!(
        rows["workers"]
            .values()
            .all(|(_, w)| w["data"].get("last_seen").is_none())
    );
    let mut renewed = journal.readers().lease("job-1").unwrap().unwrap();
    renewed.lease_until_us = u64::try_from((NOW_S + 600) * TsUs::SECOND).unwrap();

    // Handed back with link v2 on: the running job keeps its plaintext token and its renewed lease, the worker drains
    // at capacity 1 and v1 sees when it was last in contact.
    let report = tokio::task::spawn_blocking(move || {
        journal
            .writer()
            .submit(move |tx| {
                tx.lease_put(&renewed)?;
                tx.authority_acquire("rust-controller", TsUs(NOW_S * TsUs::SECOND))
            })
            .wait()
            .unwrap();
        handback::handback(
            &journal,
            &HandbackOpts {
                mirror: MirrorOpts::default(),
                flags: link_v2(),
                now: TsUs((NOW_S + 5) * TsUs::SECOND),
                ..HandbackOpts::default()
            },
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert!(report.released_epoch.is_some());
    assert_eq!(report.mapped_events, 1, "worker-1's capacity");
    assert_eq!(report.mirror.tokens_restored, 1);
    assert!(report.mirror.tokens_missing.is_empty());
    let conn = db::open(&report.mirror.path, Mode::ReadOnly, Default::default()).unwrap();
    let data = |sql: &str| -> Value {
        let text: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let row = data("SELECT data FROM jobs WHERE id = 'job-1'");
    assert_eq!(row["status"], "running");
    assert_eq!(row["worker_id"], "worker-1");
    assert_eq!(
        row["lease_token"],
        json!(token),
        "the worker's next v1 heartbeat is accepted"
    );
    assert_eq!(
        row["lease_until"],
        json!((NOW_S + 600) as f64),
        "the lease table's renewal"
    );
    let worker = data("SELECT data FROM workers WHERE id = 'worker-1'");
    assert_eq!(worker["capacity"], json!(1));
    assert_eq!(worker["last_seen"], json!(NOW_S as f64), "its last beat");
    drop(conn);
    server.stop().await;
}
