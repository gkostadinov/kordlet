//! The owner's files on a card over the v1 API against a real controller: the upload checks (the brainstorm upload's),
//! pinning and removal, the files a card inherits from the brainstorm whose plan made it (still served after the
//! draft is deleted), and the worker's fetch under a card's stage job.

#[path = "p1_16_support/mod.rs"]
mod support;

use axum::http::{Method, StatusCode};
use kordlet_domain::View as _;
use kordlet_domain::entities::brainstorm::Brainstorm;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use kordlet_net::client::Response;
use kordlet_net::{Client, NetPolicy, Request};
use serde_json::{Value, json};
use support::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nthe picture";
const PDF: &[u8] = b"%PDF-1.4\n1 0 obj<</Author(Jane Doe)>>endobj\n%%EOF\n";
/// A file a draft's message carried, which the committed plan's cards inherit.
const DRAFT_FILE: &str = "attachment-00000000000000000000000000000001";
/// A file uploaded to card-1, named by its running implement job.
const CARD_FILE: &str = "attachment-00000000000000000000000000000002";
/// Files whose jobs must not let the worker read them: another project's job, a changed checksum, no job at all, and
/// a merge job.
const OTHER_PROJECT: &str = "attachment-00000000000000000000000000000003";
const WRONG_SHA: &str = "attachment-00000000000000000000000000000004";
const UNNAMED: &str = "attachment-00000000000000000000000000000005";
const MERGE_FILE: &str = "attachment-00000000000000000000000000000006";

fn hex_of(bytes: &[u8]) -> String {
    hex::encode(kordlet_types::sha256(bytes))
}

fn reference(id: &str, bytes: &[u8]) -> Value {
    json!({"id": id, "name": "shot.png", "type": "image/png", "kind": "image", "size": bytes.len(),
        "sha256": hex_of(bytes)})
}

fn record(id: &str, owner: (&str, &str), project: &str) -> kordlet_types::EntityDoc {
    let mut doc = reference(id, PNG);
    doc[owner.0] = json!(owner.1);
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

fn card(id: &str, attachments: Value) -> kordlet_types::EntityDoc {
    doc::<Card>(
        json!({"id": id, "project": "demo", "title": "A card", "description": "Do it", "lane": "backlog",
        "assignee": {"harness": "codex"}, "run_id": null, "revision": 0, "completion_action": "verify",
        "created_at": "2027-01-15T07:00:00+00:00", "updated_at": "2027-01-15T07:00:00+00:00",
        "attachments": attachments}),
    )
}

/// A running step of worker-1 naming `attachments`, with a lease past the support clock (which never moves).
fn running(id: &str, stage: &str, project: &str, attachments: Value) -> kordlet_types::EntityDoc {
    doc::<Step>(json!({
        "id": id, "run_id": "run-1", "project": project, "stage": stage, "status": "running", "attempt": 1,
        "max_attempts": 2, "worker_id": "worker-1", "started_at": "2027-01-15T07:59:30+00:00", "depends_on": [],
        "lease_until": (NOW_S + 90) as f64, "result": {}, "harness": "codex", "attachments": attachments}))
}

fn seed() -> Vec<kordlet_types::EntityDoc> {
    let entry = |id: &str| {
        let mut e = reference(id, PNG);
        e["pinned"] = json!(true);
        e["source"] = json!("card");
        e["added_at"] = json!("2027-01-15T07:00:00+00:00");
        e
    };
    let plan = json!({"summary": "One card", "tasks": [{"id": "only", "title": "Do the thing",
        "prompt": "Implement the thing", "depends_on": [], "acceptance_criteria": ["It works"]}]});
    let draft = doc::<Brainstorm>(json!({"id": "brainstorm-1", "project": "demo", "title": "Plan it",
        "brain_harness": "codex", "status": "ready", "revision": 1, "questions": [], "answers": {}, "plan": plan,
        "autopilot": false, "created_at": "2027-01-15T07:00:00+00:00", "updated_at": "2027-01-15T07:00:00+00:00",
        "messages": [{"id": "message-1", "role": "user", "text": "Like this", "answers": {},
            "attachments": [reference(DRAFT_FILE, PNG)]}]}));
    let mut wrong = reference(WRONG_SHA, PNG);
    wrong["sha256"] = json!(hex_of(b"other bytes"));
    vec![
        demo_project(),
        doc::<Worker>(
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1, "registered_at": "2027-01-15T06:00:00+00:00"}),
        ),
        doc::<Worker>(
            json!({"id": "worker-2", "machine": "host-b", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1, "registered_at": "2027-01-15T06:00:00+00:00"}),
        ),
        draft,
        record(DRAFT_FILE, ("draft_id", "brainstorm-1"), "demo"),
        record(CARD_FILE, ("card_id", "card-1"), "demo"),
        record(OTHER_PROJECT, ("card_id", "card-1"), "demo"),
        record(WRONG_SHA, ("card_id", "card-1"), "demo"),
        record(UNNAMED, ("card_id", "card-1"), "demo"),
        record(MERGE_FILE, ("card_id", "card-1"), "demo"),
        card("card-1", json!([entry(CARD_FILE), entry(UNNAMED)])),
        card("card-2", json!([entry(CARD_FILE)])),
        setting(
            "task_lifecycle:card-2",
            json!({"deleted_at": "2027-01-15T07:30:00+00:00"}),
        ),
        running(
            "job-impl",
            "implement",
            "demo",
            json!([reference(CARD_FILE, PNG), wrong]),
        ),
        running(
            "job-other",
            "review",
            "elsewhere",
            json!([reference(OTHER_PROJECT, PNG)]),
        ),
        running("job-merge", "merge", "demo", json!([reference(MERGE_FILE, PNG)])),
    ]
}

/// A request with a raw body and its own `Content-Type` (an upload).
async fn call_raw(server: &Server, path: &str, body: Vec<u8>, content_type: &str, token: &str) -> Response {
    let port = server.base.rsplit(':').next().unwrap().parse().unwrap();
    let client = Client::new(NetPolicy::new().allow_http("127.0.0.1", Some(port)));
    let mut request = Request::new(Method::POST, &format!("{}{path}", server.base)).unwrap();
    request = request.header("authorization", &format!("Bearer {token}")).unwrap();
    request = request.header("content-type", content_type).unwrap();
    client
        .send(
            &kordlet_testkit::sut::test_grant(),
            request.body(body).max_body(32 * 1024 * 1024),
        )
        .await
        .unwrap()
}

async fn upload(server: &Server, card: &str, query: &str, declared: &str, bytes: Vec<u8>, token: &str) -> Response {
    call_raw(
        server,
        &format!("/api/v1/cards/{card}/attachments?{query}"),
        bytes,
        declared,
        token,
    )
    .await
}

fn ids(card: &Value) -> Vec<(String, bool)> {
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
async fn an_accepted_upload_replays_even_after_the_card_reaches_its_file_limit() {
    let server = Server::start(seed()).await;
    // card-1 starts with two references. Every upload shares one content-store blob but has its own record/key.
    let mut first = Value::Null;
    for n in 0..kordlet_domain::board::card::MAX_CARD_ATTACHMENTS - 2 {
        let r = upload(
            &server,
            "card-1",
            &format!("name=shot.png&idempotency_key=capacity-{n}"),
            "image/png",
            PNG.to_vec(),
            ADMIN,
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{n}: {}", text(&r));
        if n == 0 {
            first = json_of(&r);
        }
    }
    let replay = upload(
        &server,
        "card-1",
        "name=shot.png&idempotency_key=capacity-0",
        "image/png",
        PNG.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(replay.status, StatusCode::OK, "{}", text(&replay));
    assert_eq!(json_of(&replay)["id"], first["id"]);
    let refusal = upload(
        &server,
        "card-1",
        "name=shot.png&idempotency_key=capacity-new",
        "image/png",
        PNG.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(refusal.status, StatusCode::CONFLICT, "{}", text(&refusal));
    assert!(text(&refusal).contains("file limit"));
    server.stop().await;
}

#[tokio::test]
async fn the_owner_attaches_a_file_to_a_card_and_reads_it_back_and_a_repeat_is_answered_once() {
    let server = Server::start(seed()).await;
    let r = upload(
        &server,
        "card-1",
        "name=spec.pdf&idempotency_key=up-1",
        "application/pdf",
        PDF.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    let id = answer["id"].as_str().unwrap().to_string();
    for (key, value) in [
        ("card_id", json!("card-1")),
        ("project", json!("demo")),
        ("name", json!("spec.pdf")),
        ("type", json!("application/pdf")),
        ("kind", json!("pdf")),
        ("sha256", json!(hex_of(PDF))),
        ("pinned", json!(true)),
        ("source", json!("card")),
        ("pdf_metadata_kept", json!(true)),
        ("note", json!("PDF metadata was kept as uploaded.")),
    ] {
        assert_eq!(answer[key], value, "{key}");
    }
    // The card lists it, pinned, after its two seeded files; details and bytes are served under the card.
    let card = json_of(&server.get("/api/v1/cards/card-1", ADMIN).await);
    assert_eq!(ids(&card).last(), Some(&(id.clone(), true)));
    let details = json_of(
        &server
            .get(&format!("/api/v1/cards/card-1/attachments/{id}"), ADMIN)
            .await,
    );
    assert_eq!(details, answer);
    let file = server
        .get(&format!("/api/v1/cards/card-1/attachments/{id}/file"), ADMIN)
        .await;
    assert_eq!((file.status, file.body.to_vec()), (StatusCode::OK, PDF.to_vec()));
    assert_eq!(file.headers.get("content-type").unwrap(), "application/pdf");
    assert_eq!(file.headers.get("x-content-type-options").unwrap(), "nosniff");
    // The same upload under its key answers the same file and adds nothing.
    let again = upload(
        &server,
        "card-1",
        "name=spec.pdf&idempotency_key=up-1",
        "application/pdf",
        PDF.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(
        (again.status, json_of(&again)["id"].clone()),
        (StatusCode::OK, json!(id))
    );
    assert_eq!(ids(&json_of(&server.get("/api/v1/cards/card-1", ADMIN).await)).len(), 3);
    // Another file under the same key is another request.
    let other = upload(
        &server,
        "card-1",
        "idempotency_key=up-1",
        "image/png",
        PNG.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(
        (other.status, error_of(&other).as_str()),
        (StatusCode::CONFLICT, "Attachment key was used for another request")
    );
    // A file of another card is not served under this one.
    let r = server
        .get(&format!("/api/v1/cards/card-2/attachments/{id}/file"), ADMIN)
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    server.stop().await;
}

#[tokio::test]
async fn a_card_refuses_what_a_brainstorm_refuses_and_only_the_owner_may_touch_its_files() {
    let server = Server::start(seed()).await;
    let mut big = PNG.to_vec();
    big.resize(10 * 1024 * 1024 + 1, 0);
    for (declared, bytes, message) in [
        (
            "image/jpeg",
            PNG.to_vec(),
            "The file is image/png, not the declared image/jpeg",
        ),
        ("image/png", Vec::new(), "The file is empty"),
        ("image/png", big, "The file is larger than 10 MB"),
        (
            "image/svg+xml",
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            "Only PNG, JPEG, WebP, GIF images and PDF files can be attached",
        ),
    ] {
        let r = upload(&server, "card-1", "name=x", declared, bytes, ADMIN).await;
        assert_eq!(
            (r.status, error_of(&r).as_str()),
            (StatusCode::BAD_REQUEST, message),
            "{declared}"
        );
    }
    let recorded = server
        .handle
        .live()
        .docs_of(&kordlet_domain::brainstorm::ATTACHMENT_KIND)
        .len();
    assert_eq!(recorded, 6, "only the seeded attachments");
    // Not the owner: refused before the body is read, for every route.
    for token in [BRAIN, WORKER_1] {
        let r = upload(&server, "card-1", "name=a.png", "image/png", PNG.to_vec(), token).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{token}: {}", text(&r));
        for path in [
            format!("/api/v1/cards/card-1/attachments/{CARD_FILE}"),
            format!("/api/v1/cards/card-1/attachments/{CARD_FILE}/file"),
        ] {
            assert_eq!(server.get(&path, token).await.status, StatusCode::FORBIDDEN, "{path}");
        }
        let r = server
            .post(
                &format!("/api/v1/cards/card-1/attachments/{CARD_FILE}/pin"),
                json!({"pinned": false, "idempotency_key": "p"}),
                token,
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = server
            .post(
                &format!("/api/v1/cards/card-1/attachments/{CARD_FILE}/remove"),
                json!({"idempotency_key": "r"}),
                token,
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    // An unknown card or file is not found; a card in Trash takes no change.
    let r = upload(&server, "card-9", "name=a.png", "image/png", PNG.to_vec(), ADMIN).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = server
        .get("/api/v1/cards/card-1/attachments/attachment-nothing", ADMIN)
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let in_trash = "This card is in Trash; restore it first";
    let r = upload(&server, "card-2", "name=a.png", "image/png", PNG.to_vec(), ADMIN).await;
    assert_eq!((r.status, error_of(&r).as_str()), (StatusCode::CONFLICT, in_trash));
    let r = server
        .post(
            &format!("/api/v1/cards/card-2/attachments/{CARD_FILE}/pin"),
            json!({"pinned": false, "idempotency_key": "trash-pin"}),
            ADMIN,
        )
        .await;
    assert_eq!((r.status, error_of(&r).as_str()), (StatusCode::CONFLICT, in_trash));
    let r = server
        .post(
            &format!("/api/v1/cards/card-2/attachments/{CARD_FILE}/remove"),
            json!({"idempotency_key": "trash-rm"}),
            ADMIN,
        )
        .await;
    assert_eq!((r.status, error_of(&r).as_str()), (StatusCode::CONFLICT, in_trash));
    server.stop().await;
}

#[tokio::test]
async fn the_owner_unpins_pins_and_removes_a_file_and_a_repeat_changes_nothing() {
    let server = Server::start(seed()).await;
    let pin = |pinned: bool, key: &str| {
        (
            format!("/api/v1/cards/card-1/attachments/{CARD_FILE}/pin"),
            json!({"pinned": pinned, "idempotency_key": key}),
        )
    };
    let (path, body) = pin(false, "pin-1");
    let r = server.post(&path, body.clone(), ADMIN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    assert_eq!(json_of(&r)["id"], "card-1");
    assert_eq!(ids(&json_of(&r))[0], (CARD_FILE.to_string(), false));
    let replay = server.post(&path, body, ADMIN).await;
    assert_eq!(replay.status, StatusCode::OK);
    let (path, body) = pin(true, "pin-1");
    let r = server.post(&path, body, ADMIN).await;
    assert_eq!(
        (r.status, error_of(&r).as_str()),
        (StatusCode::CONFLICT, "Attachment key was used for another request")
    );
    let (path, body) = pin(true, "pin-2");
    let r = server.post(&path, body, ADMIN).await;
    assert_eq!(ids(&json_of(&r))[0], (CARD_FILE.to_string(), true));
    let r = server
        .post(&path, json!({"pinned": "no", "idempotency_key": "pin-3"}), ADMIN)
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // Removal: the card no longer holds it nor serves it, and its record stays in the journal.
    let remove = format!("/api/v1/cards/card-1/attachments/{CARD_FILE}/remove");
    let r = server.post(&remove, json!({"idempotency_key": "rm-1"}), ADMIN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    assert_eq!(ids(&json_of(&r)), [(UNNAMED.to_string(), true)]);
    let r = server.post(&remove, json!({"idempotency_key": "rm-1"}), ADMIN).await;
    assert_eq!(r.status, StatusCode::OK, "a replay answers the card again");
    let r = server.post(&remove, json!({"idempotency_key": "rm-2"}), ADMIN).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = server
        .get(&format!("/api/v1/cards/card-1/attachments/{CARD_FILE}"), ADMIN)
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let live = server.handle.live();
    assert!(
        live.entity(kordlet_domain::brainstorm::ATTACHMENT_KIND, CARD_FILE)
            .is_some()
    );
    server.stop().await;
}

#[tokio::test]
async fn a_committed_plan_s_cards_hold_the_draft_s_files_and_serve_them_after_the_draft_is_deleted() {
    let server = Server::start(seed()).await;
    server.journal.cas().put(PNG).unwrap();
    let r = server
        .post(
            "/api/v1/brainstorms/brainstorm-1/commit",
            json!({"revision": 1, "idempotency_key": "approve"}),
            ADMIN,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let created = json_of(&r)["created_cards"].clone();
    let card_id = created[0]["id"].as_str().unwrap().to_string();
    let entry = &created[0]["attachments"][0];
    assert_eq!(entry["id"], DRAFT_FILE);
    assert_eq!(entry["sha256"], hex_of(PNG));
    assert_eq!(
        (entry["pinned"].clone(), entry["source"].clone()),
        (json!(true), json!("brainstorm"))
    );
    assert_eq!(entry["draft_id"], "brainstorm-1");
    // No new record or blob: the card points at the draft's own file.
    let live = server.handle.live();
    assert_eq!(live.docs_of(&kordlet_domain::brainstorm::ATTACHMENT_KIND).len(), 6);
    drop(live);
    let r = server
        .post(
            "/api/v1/brainstorms/brainstorm-1/delete",
            json!({"idempotency_key": "bin"}),
            ADMIN,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let details = json_of(
        &server
            .get(&format!("/api/v1/cards/{card_id}/attachments/{DRAFT_FILE}"), ADMIN)
            .await,
    );
    assert_eq!(
        (details["card_id"].clone(), details["source"].clone()),
        (json!(card_id), json!("brainstorm"))
    );
    let file = server
        .get(&format!("/api/v1/cards/{card_id}/attachments/{DRAFT_FILE}/file"), ADMIN)
        .await;
    assert_eq!((file.status, file.body.to_vec()), (StatusCode::OK, PNG.to_vec()));
    server.stop().await;
}

#[tokio::test]
async fn the_worker_holding_a_card_s_stage_job_fetches_its_files_and_nothing_else() {
    for stage in ["plan", "implement", "test", "review"] {
        let mut docs = seed();
        docs.iter_mut().find(|doc| doc.id == "job-impl").unwrap().doc["stage"] = json!(stage);
        let server = Server::start(docs).await;
        server.journal.cas().put(PNG).unwrap();
        let path = |id: &str| format!("/api/v1/artifacts/{id}");
        let r = server.get(&path(CARD_FILE), WORKER_1).await;
        assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
        let answer = json_of(&r);
        assert_eq!(
            (answer["id"].clone(), answer["job_id"].clone(), answer["sha256"].clone()),
            (json!(CARD_FILE), json!("job-impl"), json!(hex_of(PNG)))
        );
        assert!(!answer["data"].as_str().unwrap().is_empty());
        let refused = "Attachment is outside the worker's brainstorm job";
        for (id, token, why) in [
            (CARD_FILE, WORKER_2, "another worker"),
            (CARD_FILE, BRAIN, "not a worker"),
            (OTHER_PROJECT, WORKER_1, "the job is another project's"),
            (WRONG_SHA, WORKER_1, "the job recorded another checksum"),
            (UNNAMED, WORKER_1, "no running job names it"),
            (MERGE_FILE, WORKER_1, "a merge job receives no files"),
        ] {
            let r = server.get(&path(id), token).await;
            assert_eq!(
                (r.status, error_of(&r).as_str()),
                (StatusCode::FORBIDDEN, refused),
                "{why}"
            );
        }
        server.stop().await;
    }
}

#[tokio::test]
async fn concurrent_card_jobs_share_a_reference_with_each_jobs_exact_binding() {
    let mut docs = seed();
    let mut concurrent = running("job-plan", "plan", "demo", json!([reference(CARD_FILE, PNG)]));
    concurrent.doc["run_id"] = json!("run-2");
    docs.push(concurrent);
    let server = Server::start(docs).await;
    server.journal.cas().put(PNG).unwrap();
    let response = server.get(&format!("/api/v1/artifacts/{CARD_FILE}"), WORKER_1).await;
    assert_eq!(response.status, StatusCode::OK, "{}", text(&response));
    let response = json_of(&response);
    let bindings = response["job_bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 2);
    for (job_id, run_id) in [("job-impl", "run-1"), ("job-plan", "run-2")] {
        assert!(bindings.contains(&json!({"project": "demo", "run_id": run_id, "job_id": job_id})));
    }
    server.stop().await;
}
