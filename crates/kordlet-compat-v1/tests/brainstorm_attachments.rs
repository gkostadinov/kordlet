//! Owner attachments over HTTP against a real controller: the upload checks, what is stored, the owner's detail and
//! file routes, and the worker's fetch under a brainstorm job's lease.

#[path = "p1_16_support/mod.rs"]
mod support;

use axum::http::{Method, StatusCode};
use kordlet_domain::View as _;
use kordlet_domain::entities::brainstorm::Brainstorm;
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use serde_json::{Value, json};
use support::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nthe picture";
const PDF: &[u8] = b"%PDF-1.4\n1 0 obj<</Author(Jane Doe)>>endobj\n%%EOF\n";
/// An attachment seeded for the worker tests, its bytes put in the store after the controller starts.
const SEEDED: &str = "attachment-00000000000000000000000000000001";

fn hex_of(bytes: &[u8]) -> String {
    hex::encode(kordlet_types::sha256(bytes))
}

fn jpeg_with_metadata() -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    out.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    let exif = b"Exif\0\0MM\0*GPS-LAT-48.8584";
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&(exif.len() as u16 + 2).to_be_bytes());
    out.extend_from_slice(exif);
    out.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x12, 0x34, 0xFF, 0xD9,
    ]);
    out
}

fn seed() -> Vec<kordlet_types::EntityDoc> {
    let draft = |id: &str| {
        doc::<Brainstorm>(
            json!({"id": id, "project": "demo", "title": "Plan it", "brain_harness": "codex",
            "status": "drafting", "revision": 1, "messages": [], "questions": [], "answers": {}, "plan": null,
            "autopilot": false, "created_at": "2027-01-15T07:00:00+00:00", "updated_at": "2027-01-15T07:00:00+00:00"}),
        )
    };
    let attachment = doc_of_kind(
        SEEDED,
        json!({"id": SEEDED, "draft_id": "brainstorm-1", "project": "demo", "sha256": hex_of(PNG),
            "type": "image/png", "kind": "image", "size": PNG.len(), "name": "seeded.png", "uploaded_by": "operator",
            "created_at": "2027-01-15T07:00:00+00:00"}),
    );
    // The round holds a lease past the support clock, which never moves: without one its deadline is 0, and the
    // controller's first tick (2 s after start) expires the round, so a fetch made after it is refused.
    let round = doc::<Step>(json!({
        "id": "job-b", "run_id": "run-1", "project": "demo", "stage": "brainstorm", "status": "running", "attempt": 1,
        "max_attempts": 2, "worker_id": "worker-1", "started_at": "2027-01-15T07:59:30+00:00", "depends_on": [],
        "lease_until": (NOW_S + 90) as f64, "result": {}, "harness": "codex",
        "attachments": [{"id": SEEDED, "name": "seeded.png", "type": "image/png", "kind": "image", "size": PNG.len(),
            "sha256": hex_of(PNG), "message_id": "message-1", "role": "user"}]}));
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
        draft("brainstorm-1"),
        draft("brainstorm-2"),
        attachment,
        round,
    ]
}

fn doc_of_kind(id: &str, value: Value) -> kordlet_types::EntityDoc {
    kordlet_types::EntityDoc {
        kind: kordlet_domain::brainstorm::ATTACHMENT_KIND,
        id: id.to_string(),
        rev: 1,
        status: None,
        doc: value,
    }
}

/// A request with a raw body and its own `Content-Type` (an upload).
async fn call_raw(
    server: &Server,
    method: Method,
    path: &str,
    body: Vec<u8>,
    content_type: &str,
    token: &str,
) -> Response {
    let port = server.base.rsplit(':').next().unwrap().parse().unwrap();
    let client = Client::new(NetPolicy::new().allow_http("127.0.0.1", Some(port)));
    let mut request = Request::new(method, &format!("{}{path}", server.base)).unwrap();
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

async fn upload(server: &Server, draft: &str, name: &str, declared: &str, bytes: Vec<u8>, token: &str) -> Response {
    call_raw(
        server,
        Method::POST,
        &format!("/api/v1/brainstorms/{draft}/attachments?name={name}"),
        bytes,
        declared,
        token,
    )
    .await
}

use kordlet_net::client::Response;
use kordlet_net::{Client, NetPolicy, Request};

#[tokio::test]
async fn an_image_is_stored_and_served_back_with_its_details() {
    let server = Server::start(seed()).await;
    let r = upload(
        &server,
        "brainstorm-1",
        "shot%20one.png",
        "image/png",
        PNG.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    let id = answer["id"].as_str().unwrap().to_string();
    assert!(kordlet_types::api::common::attachment::is_attachment_id(&id), "{id}");
    assert_eq!(answer["name"], "shot one.png");
    assert_eq!(answer["type"], "image/png");
    assert_eq!(answer["kind"], "image");
    assert_eq!(answer["size"], PNG.len());
    assert_eq!(answer["sha256"], hex_of(PNG));
    assert_eq!(answer["draft_id"], "brainstorm-1");
    assert_eq!(answer["project"], "demo");
    assert_eq!(answer["uploaded_by"], "operator");
    assert_eq!(answer["pdf_metadata_kept"], false);
    // The journal holds the record, and the store the bytes under their own checksum.
    let live = server.handle.live();
    let recorded = live.entity(kordlet_domain::brainstorm::ATTACHMENT_KIND, &id);
    assert!(recorded.is_some());
    let digest = kordlet_journal::cas::Sha256::from_hex(&hex_of(PNG)).unwrap();
    assert_eq!(server.journal.cas().get(&digest).unwrap().unwrap(), PNG);
    let details = json_of(
        &server
            .get(&format!("/api/v1/brainstorms/brainstorm-1/attachments/{id}"), ADMIN)
            .await,
    );
    assert_eq!(details, answer);
    let file = server
        .get(
            &format!("/api/v1/brainstorms/brainstorm-1/attachments/{id}/file"),
            ADMIN,
        )
        .await;
    assert_eq!((file.status, file.body.to_vec()), (StatusCode::OK, PNG.to_vec()));
    assert_eq!(file.headers.get("content-type").unwrap(), "image/png");
    assert_eq!(file.headers.get("x-content-type-options").unwrap(), "nosniff");
    // The same details are not served under another draft.
    let other = server
        .get(&format!("/api/v1/brainstorms/brainstorm-2/attachments/{id}"), ADMIN)
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    let other = server
        .get(
            &format!("/api/v1/brainstorms/brainstorm-2/attachments/{id}/file"),
            ADMIN,
        )
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    server.stop().await;
}

#[tokio::test]
async fn a_jpeg_is_stored_without_exif_and_a_pdf_byte_for_byte() {
    let server = Server::start(seed()).await;
    let r = upload(
        &server,
        "brainstorm-1",
        "photo.jpg",
        "image/jpeg",
        jpeg_with_metadata(),
        ADMIN,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    let id = answer["id"].as_str().unwrap();
    assert_eq!(answer["note"], "Location and camera metadata were removed.");
    let stored = server
        .get(
            &format!("/api/v1/brainstorms/brainstorm-1/attachments/{id}/file"),
            ADMIN,
        )
        .await
        .body
        .to_vec();
    let shown = String::from_utf8_lossy(&stored).into_owned();
    assert!(!shown.contains("Exif") && !shown.contains("GPS"), "{shown}");
    assert!(stored.len() < jpeg_with_metadata().len());
    assert_eq!(
        answer["sha256"],
        hex_of(&stored),
        "the checksum is that of the stored bytes"
    );
    assert_eq!(answer["size"], stored.len());

    let r = upload(
        &server,
        "brainstorm-1",
        "spec.pdf",
        "application/pdf",
        PDF.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    assert_eq!(answer["pdf_metadata_kept"], true);
    assert_eq!(answer["note"], "PDF metadata was kept as uploaded.");
    assert_eq!(answer["sha256"], hex_of(PDF));
    let id = answer["id"].as_str().unwrap();
    let stored = server
        .get(
            &format!("/api/v1/brainstorms/brainstorm-1/attachments/{id}/file"),
            ADMIN,
        )
        .await;
    assert_eq!(stored.body.to_vec(), PDF, "byte for byte, metadata included");
    assert_eq!(stored.headers.get("content-type").unwrap(), "application/pdf");
    server.stop().await;
}

#[tokio::test]
async fn a_mismatched_empty_oversized_or_unsupported_file_is_refused_with_a_clear_error() {
    let server = Server::start(seed()).await;
    let mut big = PNG.to_vec();
    big.resize(10 * 1024 * 1024 + 1, 0);
    for (declared, bytes, message) in [
        (
            "image/jpeg",
            PNG.to_vec(),
            "The file is image/png, not the declared image/jpeg",
        ),
        (
            "application/pdf",
            PNG.to_vec(),
            "The file is image/png, not the declared application/pdf",
        ),
        (
            "image/png",
            PDF.to_vec(),
            "The file is application/pdf, not the declared image/png",
        ),
        ("image/png", Vec::new(), "The file is empty"),
        ("image/png", big, "The file is larger than 10 MB"),
        (
            "image/svg+xml",
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            "Only PNG, JPEG, WebP, GIF images and PDF files can be attached",
        ),
        (
            "text/plain",
            b"hello".to_vec(),
            "Only PNG, JPEG, WebP, GIF images and PDF files can be attached",
        ),
        (
            "application/pdf",
            b"not a pdf at all".to_vec(),
            "Only PNG, JPEG, WebP, GIF images and PDF files can be attached",
        ),
        (
            "application/pdf",
            b" %PDF-1.4".to_vec(),
            "Only PNG, JPEG, WebP, GIF images and PDF files can be attached",
        ),
        (
            "image/jpeg",
            b"\xff\xd8\xff\xe1\x00".to_vec(),
            "The JPEG is damaged or cut off",
        ),
    ] {
        let r = upload(&server, "brainstorm-1", "x", declared, bytes, ADMIN).await;
        assert_eq!(
            (r.status, error_of(&r).as_str()),
            (StatusCode::BAD_REQUEST, message),
            "{declared}"
        );
    }
    // Nothing was recorded by any of them.
    let recorded = server
        .handle
        .live()
        .docs_of(&kordlet_domain::brainstorm::ATTACHMENT_KIND)
        .len();
    assert_eq!(recorded, 1, "only the seeded attachment");
    server.stop().await;
}

#[tokio::test]
async fn only_the_owner_uploads_and_reads_and_an_unknown_draft_is_not_found() {
    let server = Server::start(seed()).await;
    for token in [BRAIN, WORKER_1] {
        let r = upload(&server, "brainstorm-1", "a.png", "image/png", PNG.to_vec(), token).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{token}: {}", text(&r));
        let r = server
            .get(&format!("/api/v1/brainstorms/brainstorm-1/attachments/{SEEDED}"), token)
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = server
            .get(
                &format!("/api/v1/brainstorms/brainstorm-1/attachments/{SEEDED}/file"),
                token,
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let r = upload(&server, "brainstorm-9", "a.png", "image/png", PNG.to_vec(), ADMIN).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = upload(&server, ".bad", "a.png", "image/png", PNG.to_vec(), ADMIN).await;
    assert_eq!(
        (r.status, error_of(&r).as_str()),
        (StatusCode::BAD_REQUEST, "Invalid brainstorm id")
    );
    let r = server
        .get("/api/v1/brainstorms/brainstorm-1/attachments/attachment-nothing", ADMIN)
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // A brain may message but not attach.
    let body = json!({"text": "hi", "revision": 1, "attachments": [SEEDED], "idempotency_key": "k1"});
    let r = server
        .post("/api/v1/brainstorms/brainstorm-1/messages", body, BRAIN)
        .await;
    assert_eq!(
        (r.status, error_of(&r).as_str()),
        (StatusCode::FORBIDDEN, "Only the owner can attach files to a brainstorm")
    );
    server.stop().await;
}

#[tokio::test]
async fn names_are_plain_and_redacted_and_a_missing_name_gets_one() {
    let server = Server::start(seed()).await;
    let secret = ["token=sk", "-ant-api03-", &"A".repeat(32)].concat();
    let r = upload(
        &server,
        "brainstorm-1",
        &format!("..%2F..%2F{secret}.png"),
        "image/png",
        PNG.to_vec(),
        ADMIN,
    )
    .await;
    let name = json_of(&r)["name"].as_str().unwrap().to_string();
    assert!(!name.contains("AAAAAAAAAAAAAAAA") && !name.contains('/'), "{name}");
    assert!(name.chars().count() <= 160);
    let r = call_raw(
        &server,
        Method::POST,
        "/api/v1/brainstorms/brainstorm-1/attachments",
        PDF.to_vec(),
        "application/pdf",
        ADMIN,
    )
    .await;
    assert_eq!(json_of(&r)["name"], "attachment.pdf");
    let long = "n".repeat(400);
    let r = upload(
        &server,
        "brainstorm-1",
        &format!("{long}.png"),
        "image/png",
        PNG.to_vec(),
        ADMIN,
    )
    .await;
    assert_eq!(json_of(&r)["name"].as_str().unwrap().chars().count(), 160);
    server.stop().await;
}

#[tokio::test]
async fn the_worker_holding_the_brainstorm_job_fetches_the_attachment_and_nobody_else_does() {
    let server = Server::start(seed()).await;
    let digest = server.journal.cas().put(PNG).unwrap();
    assert_eq!(digest.hex(), hex_of(PNG));
    let path = format!("/api/v1/artifacts/{SEEDED}");
    let r = server.get(&path, WORKER_1).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    assert_eq!(answer["id"], SEEDED);
    assert_eq!(answer["sha256"], hex_of(PNG));
    assert_eq!(answer["type"], "image/png");
    assert_eq!(answer["size"], PNG.len());
    assert_eq!(answer["run_id"], "run-1");
    assert_eq!(answer["project"], "demo");
    assert_eq!(answer["job_id"], "job-b");
    let data = answer["data"].as_str().unwrap();
    assert!(!data.is_empty());
    // A worker that does not hold the job, a brain, and the file route of the artifact path are refused.
    let r = server.get(&path, WORKER_2).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", text(&r));
    let r = server.get(&path, BRAIN).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = server.get(&format!("{path}/file"), WORKER_1).await;
    assert_ne!(r.status, StatusCode::OK);
    // The owner reads an attachment through its brainstorm's routes, not the worker's artifact path.
    let r = server.get(&path, ADMIN).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "the owner's route is the brainstorm's");
    server.stop().await;
}

#[tokio::test]
async fn a_changed_stored_attachment_is_a_conflict_and_never_served() {
    let server = Server::start(seed()).await;
    let digest = server.journal.cas().put(PNG).unwrap();
    std::fs::write(server.journal.cas().path_of(&digest), b"tampered").unwrap();
    let r = server.get(&format!("/api/v1/artifacts/{SEEDED}"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", text(&r));
    let r = server
        .get(
            &format!("/api/v1/brainstorms/brainstorm-1/attachments/{SEEDED}/file"),
            ADMIN,
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    server.stop().await;
}
