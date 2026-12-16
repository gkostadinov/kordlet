//! STEER-ATTACH-01: the files a steer carries over the v1 API against a real controller: the steer route's checks of
//! the ids it names, the reply and the heartbeat that show them, the worker's fetch of a pending steer's file, and the
//! unpinned upload that keeps a steer's file out of later stages' pinned cut.

#[path = "p1_16_support/mod.rs"]
mod support;

use axum::http::{Method, StatusCode};
use kordlet_domain::View as _;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::run::Run;
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use kordlet_net::client::Response;
use kordlet_net::{Client, NetPolicy, Request};
use serde_json::{Value, json};
use support::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nthe picture";
const TOKEN: &str = "lease-token-1";

/// The card's own files (never pinned: the steer composer uploads them unpinned).
fn card_file(n: u8) -> String {
    format!("attachment-{n:032x}")
}
/// A file of another card of the project, and one of a card of another project.
const OTHER_CARD_FILE: &str = "attachment-000000000000000000000000000000a1";
const OTHER_PROJECT_FILE: &str = "attachment-000000000000000000000000000000a2";

fn hex_of(bytes: &[u8]) -> String {
    hex::encode(kordlet_types::sha256(bytes))
}

fn reference(id: &str) -> Value {
    json!({"id": id, "name": "shot.png", "type": "image/png", "kind": "image", "size": PNG.len(),
        "sha256": hex_of(PNG)})
}

fn record(id: &str, card: &str, project: &str) -> kordlet_types::EntityDoc {
    let mut doc = reference(id);
    doc["card_id"] = json!(card);
    doc["project"] = json!(project);
    doc["uploaded_by"] = json!("operator");
    doc["created_at"] = json!("2027-01-15T07:00:00+00:00");
    kordlet_types::EntityDoc {
        kind: kordlet_domain::brainstorm::ATTACHMENT_KIND,
        id: id.to_string(),
        rev: 1,
        status: None,
        doc,
    }
}

fn entry(id: &str) -> Value {
    let mut e = reference(id);
    e["pinned"] = json!(false);
    e["source"] = json!("card");
    e["added_at"] = json!("2027-01-15T07:00:00+00:00");
    e
}

fn card(id: &str, project: &str, run: Option<&str>, files: Vec<Value>) -> kordlet_types::EntityDoc {
    doc::<Card>(
        json!({"id": id, "project": project, "title": "A card", "description": "Do it", "lane": "implement",
        "assignee": {"harness": "codex"}, "run_id": run, "revision": 0, "completion_action": "verify",
        "created_at": "2027-01-15T07:00:00+00:00", "updated_at": "2027-01-15T07:00:00+00:00",
        "attachments": files}),
    )
}

/// A running step of `worker` in stage `stage`, with the steering items it holds.
fn step(id: &str, stage: &str, worker: &str, steering: Value) -> kordlet_types::EntityDoc {
    doc::<Step>(json!({
        "id": id, "run_id": "run-1", "project": "demo", "stage": stage, "status": "running", "attempt": 1,
        "max_attempts": 2, "worker_id": worker, "started_at": "2027-01-15T07:59:30+00:00", "depends_on": [],
        "lease_until": (NOW_S + 90) as f64, "result": {}, "harness": "codex", "steering": steering,
        "attachments": []}))
}

fn pending(id: &str, file: &str) -> Value {
    json!({"id": id, "text": "Look at this", "mode": "queue", "status": "pending",
        "created_at": "2027-01-15T07:59:40+00:00", "attachments": [reference(file)]})
}

fn base() -> Vec<kordlet_types::EntityDoc> {
    let mut docs = vec![
        demo_project(),
        doc::<Worker>(
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1, "registered_at": "2027-01-15T06:00:00+00:00"}),
        ),
        doc::<Worker>(
            json!({"id": "worker-2", "machine": "host-b", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1, "registered_at": "2027-01-15T06:00:00+00:00"}),
        ),
        doc::<Run>(
            json!({"id": "run-1", "project": "demo", "status": "running", "cycle": 1, "kind": "task",
            "card_id": "card-1", "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
        ),
    ];
    let mine: Vec<u8> = (1..=5).collect();
    docs.push(card(
        "card-1",
        "demo",
        Some("run-1"),
        mine.iter().map(|n| entry(&card_file(*n))).collect(),
    ));
    docs.push(card("card-2", "demo", None, vec![entry(OTHER_CARD_FILE)]));
    docs.push(card("card-9", "elsewhere", None, vec![entry(OTHER_PROJECT_FILE)]));
    for n in &mine {
        docs.push(record(&card_file(*n), "card-1", "demo"));
    }
    docs.push(record(OTHER_CARD_FILE, "card-2", "demo"));
    docs.push(record(OTHER_PROJECT_FILE, "card-9", "elsewhere"));
    docs
}

/// A server whose implement step job-1 is held by worker-1 and has reported a live session.
async fn steerable() -> Server {
    let (mut running, lease) = running_step("job-1", "worker-1", TOKEN);
    running.doc["lease_token"] = json!(null);
    let mut docs = base();
    docs.push(running);
    Server::start_with_services(
        docs,
        vec![lease],
        kordlet_types::Flags::none(),
        |dir| {
            let store =
                kordlet_journal::transcript::TranscriptStore::open(dir, kordlet_journal::db::Pragmas::transcript())
                    .unwrap();
            store
                .upsert(
                    "job-1",
                    "run-1",
                    vec![json!({"id": "m1", "kind": "message", "text": "Working"})],
                )
                .unwrap();
        },
        Default::default(),
    )
    .await
}

async fn steer(server: &Server, key: &str, attachments: Value) -> Response {
    let mut body = json!({"text": "Look at this", "idempotency_key": key});
    if !attachments.is_null() {
        body["attachments"] = attachments;
    }
    server.post("/api/v1/jobs/job-1/steer", body, ADMIN).await
}

fn ids(list: &[u8]) -> Vec<String> {
    list.iter().map(|n| card_file(*n)).collect()
}

#[tokio::test]
async fn the_steer_route_takes_the_ids_of_the_steered_cards_files_and_shows_them_to_owner_and_worker() {
    for count in 1..=4u8 {
        let server = steerable().await;
        let named: Vec<u8> = (1..=count).collect();
        let r = steer(&server, "key-1", json!(ids(&named))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
        let answer = json_of(&r);
        let shown = answer["steer"]["attachments"].as_array().unwrap();
        assert_eq!(shown.len(), count as usize);
        assert_eq!(shown[0], reference(&card_file(1)));
        // The same key answers the same steer.
        let again = json_of(&steer(&server, "key-1", json!(ids(&named))).await);
        assert_eq!(again["steer"]["id"], answer["steer"]["id"]);
        // The worker's heartbeat hands the steer over with its files.
        let beat = server
            .post(
                "/api/v1/workers/worker-1/heartbeat",
                json!({"job_id": "job-1", "lease_token": TOKEN}),
                WORKER_1,
            )
            .await;
        assert_eq!(beat.status, StatusCode::OK, "{}", text(&beat));
        let handed = &json_of(&beat)["steer"];
        assert_eq!(handed[0]["id"], answer["steer"]["id"]);
        assert_eq!(handed[0]["attachments"].as_array().unwrap().len(), count as usize);
        // The job's own pinned cut does not change.
        let step = server.handle.live().step("job-1").unwrap().to_v1();
        assert!(
            step.get("attachments")
                .and_then(Value::as_array)
                .is_none_or(|a| a.is_empty())
        );
        server.stop().await;
    }
}

#[tokio::test]
async fn a_steer_without_files_has_no_attachments_key_anywhere() {
    let server = steerable().await;
    let r = steer(&server, "key-plain", Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    assert!(answer["steer"].get("attachments").is_none(), "{answer}");
    let empty = json_of(&steer(&server, "key-empty", json!([])).await);
    assert!(empty["steer"].get("attachments").is_none(), "{empty}");
    server.stop().await;
}

#[tokio::test]
async fn files_the_card_does_not_hold_duplicates_and_too_many_are_refused_with_a_reason() {
    let server = steerable().await;
    let unknown = "attachment-00000000000000000000000000000fff";
    for (id, why) in [
        (unknown, "unknown"),
        (OTHER_CARD_FILE, "another card's"),
        (OTHER_PROJECT_FILE, "another project's"),
    ] {
        let r = steer(&server, &format!("key-{why}"), json!([id])).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{why}: {}", text(&r));
        let message = error_of(&r);
        assert!(
            message.contains(id) && message.contains("is not a file of this card"),
            "{why}: {message}"
        );
    }
    let one = card_file(1);
    let r = steer(&server, "key-dup", json!([one, one])).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", text(&r));
    assert!(error_of(&r).contains("is listed twice"), "{}", error_of(&r));
    let r = steer(&server, "key-five", json!(ids(&[1, 2, 3, 4, 5]))).await;
    assert_eq!(
        (r.status, error_of(&r).as_str()),
        (StatusCode::BAD_REQUEST, "A steer can carry at most 4 attachments")
    );
    for bad in [json!("attachment-x"), json!([5]), json!({"a": 1})] {
        let r = steer(&server, "key-shape", bad).await;
        assert_eq!(
            (r.status, error_of(&r).as_str()),
            (
                StatusCode::BAD_REQUEST,
                "Steer attachments must be a list of attachment ids"
            )
        );
    }
    let step = server.handle.live().step("job-1").unwrap().to_v1();
    assert!(
        step.get("steering")
            .and_then(Value::as_array)
            .is_none_or(|s| s.is_empty()),
        "nothing was recorded"
    );
    server.stop().await;
}

fn artifact(id: &str) -> String {
    format!("/api/v1/artifacts/{id}")
}

#[tokio::test]
async fn a_worker_reads_a_pending_steers_file_for_its_own_steerable_job_only() {
    let refused = "Attachment is outside the worker's brainstorm job";
    let (f1, f2, f3, f4) = (card_file(1), card_file(2), card_file(3), card_file(4));
    let mut docs = base();
    docs.push(step("job-1", "implement", "worker-1", json!([pending("steer-1", &f1)])));
    // Another worker's job, a steer that was already applied, and a stage a steer cannot reach.
    docs.push(step("job-2", "implement", "worker-2", json!([pending("steer-2", &f2)])));
    let mut applied = pending("steer-3", &f3);
    applied["status"] = json!("applied");
    docs.push(step("job-3", "plan", "worker-1", json!([applied])));
    docs.push(step("job-4", "test", "worker-1", json!([pending("steer-4", &f4)])));
    let server = Server::start(docs).await;
    server.journal.cas().put(PNG).unwrap();
    let r = server.get(&artifact(&f1), WORKER_1).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    assert_eq!(
        (&answer["id"], &answer["job_id"], &answer["sha256"]),
        (&json!(f1), &json!("job-1"), &json!(hex_of(PNG)))
    );
    for (id, token, why) in [
        (&f1, WORKER_2, "another worker holds the job"),
        (&f1, BRAIN, "not a worker"),
        (&f2, WORKER_1, "the steer is on another worker's job"),
        (&f3, WORKER_1, "the steer was applied"),
        (&f4, WORKER_1, "a test job cannot be steered"),
        (&card_file(5), WORKER_1, "no steer names it"),
    ] {
        let r = server.get(&artifact(id), token).await;
        assert_eq!(
            (r.status, error_of(&r).as_str()),
            (StatusCode::FORBIDDEN, refused),
            "{why}"
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn a_changed_checksum_in_a_pending_steer_does_not_open_the_file() {
    let f1 = card_file(1);
    let mut item = pending("steer-1", &f1);
    item["attachments"][0]["sha256"] = json!(hex_of(b"other bytes"));
    let mut docs = base();
    docs.push(step("job-1", "implement", "worker-1", json!([item])));
    let server = Server::start(docs).await;
    server.journal.cas().put(PNG).unwrap();
    let r = server.get(&artifact(&f1), WORKER_1).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", text(&r));
    server.stop().await;
}

async fn upload(server: &Server, card: &str, query: &str) -> Response {
    let port = server.base.rsplit(':').next().unwrap().parse().unwrap();
    let client = Client::new(NetPolicy::new().allow_http("127.0.0.1", Some(port)));
    let request = Request::new(
        Method::POST,
        &format!("{}/api/v1/cards/{card}/attachments?{query}", server.base),
    )
    .unwrap()
    .header("authorization", &format!("Bearer {ADMIN}"))
    .unwrap()
    .header("content-type", "image/png")
    .unwrap();
    client
        .send(
            &kordlet_testkit::sut::test_grant(),
            request.body(PNG.to_vec()).max_body(32 * 1024 * 1024),
        )
        .await
        .unwrap()
}

fn pins(card: &Value) -> Vec<(String, bool)> {
    card["attachments"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|a| (a["id"].as_str().unwrap_or_default().to_string(), a["pinned"] == true))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn an_upload_with_pinned_false_is_kept_in_the_history_unpinned_and_without_it_pinned() {
    let server = Server::start(base()).await;
    let mut made = Vec::new();
    for (key, query, pinned) in [
        ("a", "pinned=false", false),
        ("c", "pinned=true", true),
        ("d", "name=x.png", true),
    ] {
        let r = upload(&server, "card-2", &format!("{query}&idempotency_key=up-{key}")).await;
        assert_eq!(r.status, StatusCode::OK, "{key}: {}", text(&r));
        let answer = json_of(&r);
        assert_eq!(answer["pinned"], json!(pinned), "{key}: {answer}");
        made.push((answer["id"].as_str().unwrap().to_string(), pinned));
    }
    // Only `true` and `false` are values, as in v2.
    for query in ["pinned=0", "pinned=FALSE", "pinned=no"] {
        let r = upload(&server, "card-2", &format!("{query}&idempotency_key=up-{query}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{query}: {}", text(&r));
        assert!(
            text(&r).contains("pinned must be true or false"),
            "{query}: {}",
            text(&r)
        );
    }
    // The card's history lists every upload, each with its own pin state, after the file it held.
    let shown = pins(&json_of(&server.get("/api/v1/cards/card-2", ADMIN).await));
    assert_eq!(&shown[1..], made.as_slice(), "{shown:?}");
    server.stop().await;
}
