//! `kordlet-demo`: a Rust controller on loopback, seeded with made-up projects, cards, machines, transcripts and
//! approvals, for screenshots and the README's demo video (`cargo xtask demo`). Development only: every name in it
//! is invented, nothing reaches a real machine, the controller has no workers and its state lives in a temporary
//! directory that is removed on exit.
//!
//! ```text
//! kordlet-demo [--port <n>] [--info <file>]
//! ```
//!
//! It serves mission control at `http://localhost:<port>/app/` (port 8790 by default; 0 picks a free one), writes
//! `{"base_url", "session", "worker", "worker_token"}` to `--info` (an owner session for the `kordlet_session` cookie,
//! and the bearer token of the one machine a script may play over the worker API), prints the same on stdout and
//! serves until its standard input closes or it is interrupted.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
use kordlet_api::server::{Listeners, app, serve};
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_domain::command::approval::{Cmd, RequestArgs};
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use kordlet_domain::tier::Tier;
use kordlet_domain::{Actor, Command, Submission};
use kordlet_journal::db::Pragmas;
use kordlet_journal::transcript::TranscriptStore;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_secrets::Secret;
use kordlet_types::{Clock, FailureCode, GateResult, TsUs, rfc3339};
use serde_json::{Value, json};

/// The made-up projects of the demo, with what each is for.
const PROJECTS: [(&str, &str); 3] = [
    ("storefront", "Demo web shop"),
    ("billing-api", "Demo payments service"),
    ("field-app", "Demo mobile app"),
];

struct Args {
    port: u16,
    info: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut out = Args { port: 8790, info: None };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => {
                let v = args.next().ok_or("--port needs a value")?;
                out.port = v.parse().map_err(|_| format!("not a port: {v}"))?;
            }
            "--info" => out.info = Some(args.next().ok_or("--info needs a file")?.into()),
            "--help" | "-h" => return Err(String::new()),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(out)
}

fn put<T: V1Entity>(journal: &Journal, entity: &T) -> Result<(), String> {
    let id = entity.doc_id().ok_or("an entity without an id")?;
    let doc = entity.to_doc(&id, 1);
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&doc))
        .wait()
        .map(|_| ())
        .map_err(|e| format!("cannot store {id}: {e}"))
}

/// A made-up picture for the demo's attachments: a `w`×`h` PNG of horizontal bands in two colours, like a table.
fn demo_png(w: u32, h: u32, a: [u8; 3], b: [u8; 3]) -> Vec<u8> {
    use std::io::Write as _;
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    let chunk = |out: &mut Vec<u8>, kind: &[u8], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut raw = Vec::with_capacity(((w * 3 + 1) * h) as usize);
    for y in 0..h {
        raw.push(0);
        let band = if (y / 16) % 2 == 0 { a } else { b };
        for x in 0..w {
            let shade = (x * 40 / w.max(1)) as u8;
            raw.extend(band.iter().map(|c| c.saturating_sub(shade)));
        }
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = z.write_all(&raw);
    let idat = z.finish().unwrap_or_default();
    let mut header = Vec::new();
    header.extend_from_slice(&w.to_be_bytes());
    header.extend_from_slice(&h.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &idat);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// The CSV card's made-up owner files (`CARD-ATTACH-01`), in the content store and the journal: two inherited from the
/// brainstorm that planned the card and two uploaded to the card, one of each unpinned since. Returns the card's
/// `attachments` list and what its plan and implement steps received when they were queued.
fn seed_attachments(journal: &Journal, added_at: &str) -> Result<(Value, Value, Value), String> {
    let pdf = b"%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n".to_vec();
    let files = [
        (
            "attachment-0000000000000000000000000000c501",
            "invoice-mockup.png",
            demo_png(360, 220, [70, 110, 190], [225, 232, 245]),
            "brainstorm",
            true,
        ),
        (
            "attachment-0000000000000000000000000000c502",
            "csv-columns.pdf",
            pdf,
            "brainstorm",
            false,
        ),
        (
            "attachment-0000000000000000000000000000c503",
            "column-order.png",
            demo_png(360, 220, [60, 150, 110], [230, 244, 236]),
            "card",
            true,
        ),
        (
            "attachment-0000000000000000000000000000c504",
            "old-export.png",
            demo_png(360, 220, [190, 120, 60], [248, 236, 224]),
            "card",
            false,
        ),
    ];
    let mut entries = Vec::new();
    let mut refs = Vec::new();
    for (id, name, bytes, source, pinned) in files {
        let digest = journal
            .cas()
            .put(&bytes)
            .map_err(|e| format!("cannot store {name}: {e}"))?;
        let (mime, kind) = if name.ends_with(".pdf") {
            ("application/pdf", "pdf")
        } else {
            ("image/png", "image")
        };
        let reference = json!({"id": id, "name": name, "type": mime, "kind": kind, "size": bytes.len(),
            "sha256": digest.hex()});
        let mut record = reference.clone();
        record["project"] = json!("billing-api");
        record["uploaded_by"] = json!("operator");
        record["created_at"] = json!(added_at);
        if source == "brainstorm" {
            record["draft_id"] = json!("brainstorm-csv");
        } else {
            record["card_id"] = json!("card-csv");
        }
        let doc = kordlet_types::EntityDoc {
            kind: kordlet_domain::brainstorm::ATTACHMENT_KIND,
            id: id.to_string(),
            rev: 1,
            status: None,
            doc: record,
        };
        journal
            .writer()
            .submit(move |tx| tx.put_entity(&doc))
            .wait()
            .map_err(|e| format!("cannot store {id}: {e}"))?;
        let mut entry = reference.clone();
        entry["pinned"] = json!(pinned);
        entry["source"] = json!(source);
        entry["added_at"] = json!(added_at);
        if source == "brainstorm" {
            entry["draft_id"] = json!("brainstorm-csv");
        }
        entries.push(entry);
        let mut carried = reference;
        carried["source"] = json!(source);
        carried["card_id"] = json!("card-csv");
        refs.push(carried);
    }
    // The plan ran before the owner's uploads, with both inherited files pinned; the implementation after the PDF was
    // unpinned and the column order uploaded. Newest first.
    let plan = json!([refs[1], refs[0]]);
    let implement = json!([refs[2], refs[0]]);
    Ok((Value::Array(entries), plan, implement))
}
/// The reason the demo's machine `orion` gives for what it cannot do on the screen.
const SCREEN_REASON: &str = "Screen Recording is not granted to kordlet-worker";

/// The contrast card's made-up owner files, all unpinned card uploads, in the content store and the journal. Returns the
/// card's `attachments` list and the `{id, name, type, kind, size, sha256}` reference of each file, in the same order.
fn seed_contrast_files(journal: &Journal, added_at: &str) -> Result<(Value, Vec<Value>), String> {
    let pdf = b"%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n".to_vec();
    let files = [
        (
            "attachment-0000000000000000000000000000c601",
            "button.png",
            demo_png(160, 100, [40, 90, 200], [70, 120, 220]),
        ),
        ("attachment-0000000000000000000000000000c602", "spec.pdf", pdf),
        (
            "attachment-0000000000000000000000000000c603",
            "old-mockup.png",
            demo_png(160, 100, [190, 120, 60], [248, 236, 224]),
        ),
    ];
    let mut entries = Vec::new();
    let mut refs = Vec::new();
    for (id, name, bytes) in files {
        let digest = journal
            .cas()
            .put(&bytes)
            .map_err(|e| format!("cannot store {name}: {e}"))?;
        let (mime, kind) = if name.ends_with(".pdf") {
            ("application/pdf", "pdf")
        } else {
            ("image/png", "image")
        };
        let reference = json!({"id": id, "name": name, "type": mime, "kind": kind, "size": bytes.len(),
            "sha256": digest.hex()});
        let mut record = reference.clone();
        record["project"] = json!("storefront");
        record["uploaded_by"] = json!("operator");
        record["created_at"] = json!(added_at);
        record["card_id"] = json!("card-contrast");
        let doc = kordlet_types::EntityDoc {
            kind: kordlet_domain::brainstorm::ATTACHMENT_KIND,
            id: id.to_string(),
            rev: 1,
            status: None,
            doc: record,
        };
        journal
            .writer()
            .submit(move |tx| tx.put_entity(&doc))
            .wait()
            .map_err(|e| format!("cannot store {id}: {e}"))?;
        let mut entry = reference.clone();
        entry["pinned"] = json!(false);
        entry["source"] = json!("card");
        entry["added_at"] = json!(added_at);
        entries.push(entry);
        refs.push(reference);
    }
    Ok((Value::Array(entries), refs))
}

/// The steering of the contrast card's running step: one steer the worker applied, one it refused.
fn contrast_steering(refs: &[Value], iso: &dyn Fn(i64) -> String) -> Value {
    json!([
        {"id": "steer-demo-1", "text": "The button still looks like this \u{2014} make the text readable on the blue background.",
            "mode": "queue", "status": "applied", "created_at": iso(300), "applied_at": iso(290),
            "attachments": [refs[0], refs[1]]},
        {"id": "steer-demo-2", "text": "Compare with the old mockup too.", "mode": "queue", "status": "rejected",
            "reason": "Steering unavailable: attachment unavailable (old-mockup.png)", "created_at": iso(120),
            "attachments": [refs[2]]},
    ])
}

/// The live transcript of the running implement step of "Fix the Save button contrast", with its two steers.
fn contrast_transcript(at: &dyn Fn(i64) -> f64, refs: &[Value]) -> Vec<Value> {
    vec![
        json!({"id": "s1", "kind": "system", "ts": at(420), "text": "Session started \u{b7} claude on atlas \u{b7} worktree card-contrast"}),
        json!({"id": "t1", "kind": "tool", "ts": at(400), "status": "ok",
            "output": "src/components/Button.css:12:  .btn-save { background: #2f6fed; color: #5b8cf5; }",
            "tool": {"name": "Bash", "title": "rg 'btn-save' src", "input": "{\"command\": \"rg 'btn-save' src\"}"}}),
        json!({"id": "m1", "kind": "message", "ts": at(380), "text": "The Save button's label is a lighter blue than its background. I'll check the contrast ratio and pick a darker text colour."}),
        json!({"id": "steer-steer-demo-1", "kind": "user", "ts": at(300), "steer_id": "steer-demo-1",
            "text": "The button still looks like this \u{2014} make the text readable on the blue background.",
            "status": "applied", "mode": "queue", "attachments": [refs[0], refs[1]]}),
        json!({"id": "m2", "kind": "message", "ts": at(270), "text": "Understood. The mockup shows the label at about 1.6:1; white on that blue is 5.1:1, so I'll switch the label to white."}),
        json!({"id": "e1", "kind": "tool", "ts": at(250), "status": "ok",
            "files": [{"path": "src/components/Button.css", "change": "update"}],
            "tool": {"name": "Edit", "title": "src/components/Button.css", "input": serde_json::to_string(&json!({
                "file_path": "src/components/Button.css", "old_string": "color: #5b8cf5;", "new_string": "color: #ffffff;"})).unwrap_or_default()}}),
        json!({"id": "steer-steer-demo-2", "kind": "user", "ts": at(120), "steer_id": "steer-demo-2",
            "text": "Compare with the old mockup too.", "status": "rejected",
            "reason": "Steering unavailable: attachment unavailable (old-mockup.png)", "mode": "queue",
            "attachments": [refs[2]]}),
        json!({"id": "t2", "kind": "tool", "ts": at(90), "status": "ok",
            "output": "running 6 tests\n......\ntest result: ok. 6 passed; 0 failed",
            "tool": {"name": "Bash", "title": "npm test -- Button", "input": "{\"command\": \"npm test -- Button\"}"}}),
    ]
}

/// A fresh random token for the demo's one worker.
fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 24];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).map_err(|_| "no randomness")?;
    Ok(hex::encode(bytes))
}

fn classify(_result: &Value, _stage: &str) -> (Option<FailureCode>, Option<GateResult>) {
    (None, None)
}

/// One card with its run and the steps it has taken so far: `(stage, harness, worker, status)`.
struct Seed {
    id: &'static str,
    project: &'static str,
    title: &'static str,
    lane: &'static str,
    run_status: Option<&'static str>,
    summary: &'static str,
    steps: &'static [(&'static str, &'static str, &'static str, &'static str)],
    age_min: i64,
}

const SEEDS: &[Seed] = &[
    Seed {
        id: "card-dark-mode",
        project: "storefront",
        title: "Add a dark theme to checkout",
        lane: "backlog",
        run_status: None,
        summary: "",
        steps: &[],
        age_min: 50,
    },
    Seed {
        id: "card-webhooks",
        project: "billing-api",
        title: "Retry failed webhooks with backoff",
        lane: "backlog",
        run_status: None,
        summary: "",
        steps: &[],
        age_min: 35,
    },
    Seed {
        id: "card-offline",
        project: "field-app",
        title: "Queue edits while offline",
        lane: "plan",
        run_status: Some("planning"),
        summary: "",
        steps: &[("plan", "omp", "vega", "running")],
        age_min: 12,
    },
    Seed {
        id: "card-csv",
        project: "billing-api",
        title: "Export invoices as CSV",
        lane: "implement",
        run_status: Some("running"),
        summary: "",
        steps: &[
            ("plan", "claude", "atlas", "succeeded"),
            ("implement", "claude", "atlas", "running"),
        ],
        age_min: 40,
    },
    Seed {
        id: "card-contrast",
        project: "storefront",
        title: "Fix the Save button contrast",
        lane: "implement",
        run_status: Some("running"),
        summary: "",
        steps: &[
            ("plan", "claude", "atlas", "succeeded"),
            ("implement", "claude", "atlas", "running"),
        ],
        age_min: 30,
    },
    Seed {
        id: "card-login",
        project: "storefront",
        title: "Fix the session timeout on login",
        lane: "implement",
        run_status: Some("blocked"),
        summary: "The integration tests failed twice: the session cookie expires before the redirect.",
        steps: &[
            ("plan", "codex", "orion", "succeeded"),
            ("implement", "codex", "orion", "failed"),
        ],
        age_min: 90,
    },
    Seed {
        id: "card-search",
        project: "storefront",
        title: "Typo-tolerant product search",
        lane: "test",
        run_status: Some("testing"),
        summary: "",
        steps: &[
            ("plan", "claude", "atlas", "succeeded"),
            ("implement", "codex", "orion", "succeeded"),
            ("test", "codex", "vega", "running"),
        ],
        age_min: 70,
    },
    Seed {
        id: "card-push",
        project: "field-app",
        title: "Push notifications for new tasks",
        lane: "review",
        run_status: Some("reviewing"),
        summary: "",
        steps: &[
            ("plan", "codex", "orion", "succeeded"),
            ("implement", "claude", "atlas", "succeeded"),
            ("test", "codex", "vega", "succeeded"),
            ("review", "paseo", "atlas", "running"),
        ],
        age_min: 120,
    },
    Seed {
        id: "card-rates",
        project: "billing-api",
        title: "Cache exchange rates for an hour",
        lane: "done",
        run_status: Some("completed"),
        summary: "Merged after review: rates are cached per currency pair with a one-hour expiry.",
        steps: &[
            ("plan", "claude", "atlas", "succeeded"),
            ("implement", "claude", "atlas", "succeeded"),
            ("test", "codex", "vega", "succeeded"),
            ("review", "codex", "orion", "succeeded"),
        ],
        age_min: 300,
    },
    Seed {
        id: "card-a11y",
        project: "storefront",
        title: "Label every form field for screen readers",
        lane: "done",
        run_status: Some("completed"),
        summary: "Merged after review.",
        steps: &[
            ("plan", "codex", "orion", "succeeded"),
            ("implement", "codex", "orion", "succeeded"),
            ("test", "codex", "vega", "succeeded"),
            ("review", "claude", "atlas", "succeeded"),
        ],
        age_min: 420,
    },
];

/// The live transcript of the running implement step of "Export invoices as CSV".
fn csv_transcript(at: &dyn Fn(i64) -> f64) -> Vec<Value> {
    let edit = |path: &str, old: &str, new: &str| {
        serde_json::to_string(&json!({"file_path": path, "old_string": old, "new_string": new})).unwrap_or_default()
    };
    vec![
        json!({"id": "s1", "kind": "system", "ts": at(420), "text": "Session started · claude on atlas · worktree card-csv"}),
        json!({"id": "r1", "kind": "reasoning", "ts": at(415), "text": "The plan asks for a CSV export of invoices. The invoice list already has a JSON serializer; a CSV writer next to it can reuse the same row type, and the route only needs a format parameter."}),
        json!({"id": "td1", "kind": "todo", "ts": at(410), "items": [
            {"text": "Add a CSV writer for invoice rows", "done": true},
            {"text": "Serve ?format=csv on GET /invoices", "done": true},
            {"text": "Escape commas and quotes in customer names", "done": false},
            {"text": "Run the test suite", "done": false}]}),
        json!({"id": "t1", "kind": "tool", "ts": at(400), "status": "ok",
            "output": "src/invoices/mod.rs\nsrc/invoices/json.rs\nsrc/routes/invoices.rs\ntests/invoices.rs",
            "tool": {"name": "Bash", "title": "git ls-files src/invoices src/routes tests", "input": "{\"command\": \"git ls-files src/invoices src/routes tests\"}"}}),
        json!({"id": "e1", "kind": "tool", "ts": at(380), "status": "ok",
            "files": [{"path": "src/invoices/csv.rs", "change": "add"}],
            "tool": {"name": "Write", "title": "src/invoices/csv.rs", "input": serde_json::to_string(&json!({
                "file_path": "src/invoices/csv.rs",
                "content": "pub fn write(rows: &[Invoice], out: &mut impl Write) -> io::Result<()> {\n    writeln!(out, \"number,customer,total,currency,issued\")?;\n    for r in rows {\n        writeln!(out, \"{},{},{},{},{}\", r.number, r.customer, r.total, r.currency, r.issued)?;\n    }\n    Ok(())\n}\n"})).unwrap_or_default()}}),
        json!({"id": "e2", "kind": "tool", "ts": at(360), "status": "ok",
            "files": [{"path": "src/routes/invoices.rs", "change": "update"}],
            "tool": {"name": "Edit", "title": "src/routes/invoices.rs", "input": edit("src/routes/invoices.rs",
                "Ok(Json(rows))", "match q.format.as_deref() {\n        Some(\"csv\") => Ok(csv_response(&rows)?),\n        _ => Ok(Json(rows).into_response()),\n    }")}}),
        json!({"id": "t2", "kind": "tool", "ts": at(330), "status": "error",
            "output": "running 14 tests\n...\ntest invoices::csv_escapes_quotes ... FAILED\n\nfailures:\n    left: \"Acme, Inc.\"\n   right: \"\\\"Acme, Inc.\\\"\"\n\ntest result: FAILED. 13 passed; 1 failed",
            "tool": {"name": "Bash", "title": "cargo test invoices", "input": "{\"command\": \"cargo test invoices\"}"}}),
        json!({"id": "r2", "kind": "reasoning", "ts": at(320), "text": "A customer name with a comma breaks the row. Quote every field that holds a comma, a quote or a newline, and double the quotes inside it."}),
        json!({"id": "e3", "kind": "tool", "ts": at(300), "status": "ok",
            "files": [{"path": "src/invoices/csv.rs", "change": "update"}],
            "tool": {"name": "Edit", "title": "src/invoices/csv.rs", "input": edit("src/invoices/csv.rs",
                "r.customer", "field(&r.customer)")}}),
        json!({"id": "t3", "kind": "tool", "ts": at(270), "status": "ok",
            "output": "running 14 tests\n..............\ntest result: ok. 14 passed; 0 failed; finished in 1.84s",
            "tool": {"name": "Bash", "title": "cargo test invoices", "input": "{\"command\": \"cargo test invoices\"}"}}),
        json!({"id": "m1", "kind": "message", "ts": at(260), "text": "The export works: `GET /invoices?format=csv` streams one row per invoice, and fields with commas or quotes are quoted. **14 tests pass.** Next: a header row option for spreadsheets."}),
    ]
}

/// The plan transcript of "Queue edits while offline", still running.
fn offline_transcript(at: &dyn Fn(i64) -> f64) -> Vec<Value> {
    vec![
        json!({"id": "s1", "kind": "system", "ts": at(200), "text": "Session started · omp on vega · read only"}),
        json!({"id": "t1", "kind": "tool", "ts": at(190), "status": "ok", "output": "src/sync/queue.ts\nsrc/sync/client.ts\nsrc/store/edits.ts",
            "tool": {"name": "Bash", "title": "rg -l 'saveEdit' src", "input": "{\"command\": \"rg -l 'saveEdit' src\"}"}}),
        json!({"id": "m1", "kind": "message", "ts": at(150), "text": "Edits go straight to the network today. I'll propose a persistent queue in `src/sync/queue.ts` that replays in order once the app is back online."}),
    ]
}

/// The review of "Push notifications for new tasks", running as a Paseo agent.
fn push_transcript(at: &dyn Fn(i64) -> f64) -> Vec<Value> {
    vec![
        json!({"id": "s1", "kind": "system", "ts": at(240), "text": "Session started · paseo (claude) on atlas · also open in the Paseo app"}),
        json!({"id": "t1", "kind": "tool", "ts": at(220), "status": "ok", "output": " src/push/register.ts | 48 ++++\n src/push/handler.ts  | 31 ++-\n 2 files changed",
            "tool": {"name": "Bash", "title": "git diff --stat main", "input": "{\"command\": \"git diff --stat main\"}"}}),
        json!({"id": "m1", "kind": "message", "ts": at(180), "text": "Reviewing the exact tested commit: the token is registered once per device and removed on sign-out."}),
    ]
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("kordlet-demo: {e}");
            }
            eprintln!("usage: kordlet-demo [--port <n>] [--info <file>]");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("kordlet-demo: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kordlet-demo: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What a demo machine's screen guard reports in its beats (SCREEN-GUARD-01): one state per machine.
fn demo_screen(id: &str) -> Value {
    let (state, idle_s, job, run) = match id {
        "atlas" => ("in_use", 2_400, Some("job-csv-implement"), Some("run-csv")),
        "orion" => ("owner_active", 4, None, None),
        "lyra" => ("locked", 3_600, None, None),
        _ => ("free", 1_800, None, None),
    };
    json!({"display": "main", "state": state, "idle_s": idle_s, "job_id": job, "run_id": run, "threshold_s": 600,
        "lent": false})
}

async fn run(args: Args) -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| format!("cannot make a state directory: {e}"))?;
    let clock: Arc<dyn Clock> = Arc::new(kordlet_proc::clock::SystemClock);
    let mut opts = OpenOpts::new(clock.clone());
    opts.indexes = kordlet_domain::indexes();
    let journal = Journal::open(dir.path(), opts).map_err(|e| format!("cannot open the journal: {e}"))?;
    let now = clock.now();
    let iso = |back_s: i64| rfc3339(TsUs(now.0 - back_s * TsUs::SECOND));
    let epoch = |back_s: i64| ((now.0 / TsUs::SECOND) - back_s) as f64;

    // Four made-up machines: one in bypass mode with Paseo beside Claude Code and Codex (Paseo runs only where
    // sessions are unconfined), three in system mode, one of them with an omp agent that writes only its workspace.
    // COMPUTER-USE-01: what each agent last reported it can do on the screen, as a worker's registration carries it
    // (Unix seconds): desktop, browser only with why, none with why, and one agent that reported nothing.
    let secs = |back_s: i64| (now.0 / TsUs::SECOND) - back_s;
    let screen = SCREEN_REASON;
    let computer_use: [(&str, Value); 3] = [
        (
            "atlas",
            json!({
                "codex": {"level": "desktop", "reason": null, "verified_at": secs(5_400), "checked_at": secs(240)},
                "claude": {"level": "none", "reason": "Chrome extension not connected", "verified_at": null, "checked_at": secs(240)},
            }),
        ),
        (
            "orion",
            json!({
                "codex": {"level": "browser", "reason": null, "verified_at": secs(7_200), "checked_at": secs(7_200)},
                "claude": {"level": "none", "reason": screen, "verified_at": null, "checked_at": secs(7_200)},
            }),
        ),
        (
            "vega",
            json!({"codex": {"level": "desktop", "reason": null, "verified_at": secs(600), "checked_at": secs(45)}}),
        ),
    ];
    for (id, machine, harnesses, mode, capacity) in [
        ("atlas", "atlas", vec!["claude", "codex", "paseo"], "bypass", 3),
        ("orion", "orion", vec!["codex", "claude"], "system", 2),
        ("vega", "vega", vec!["codex", "omp"], "system", 2),
        ("lyra", "lyra", vec!["claude"], "system", 1),
    ] {
        let worker = Worker::from_v1(&json!({"id": id, "machine": machine, "harnesses": harnesses,
            "projects": PROJECTS.iter().map(|p| p.0).collect::<Vec<_>>(), "capacity": capacity,
            "version": env!("CARGO_PKG_VERSION"), "run_mode": mode, "last_seen": epoch(5),
            "registered_at": iso(86_400),
            "local_harness_profiles": {"omp": {"permission_mode": "workspace_write"}},
            "computer_use": computer_use.iter().find(|(c, _)| *c == id).map(|(_, v)| v.clone()).unwrap_or(Value::Null)}))
        .map_err(|e| e.to_string())?;
        put(&journal, &worker)?;
    }

    let (csv_files, csv_plan_files, csv_implement_files) = seed_attachments(&journal, &iso(40 * 60))?;
    let (contrast_files, contrast_refs) = seed_contrast_files(&journal, &iso(25 * 60))?;
    for seed in SEEDS {
        let run_id = seed.run_status.map(|_| format!("run-{}", &seed.id[5..]));
        let created = seed.age_min * 60;
        let mut card = json!({"id": seed.id, "project": seed.project, "title": seed.title, "lane": seed.lane,
            "run_id": run_id, "revision": 1, "run_history": [], "description": seed.title,
            "completion_action": "verify", "target_branch": "main",
            "created_at": iso(created), "updated_at": iso(created / 4)});
        if seed.id == "card-csv" {
            card["attachments"] = csv_files.clone();
        }
        if seed.id == "card-contrast" {
            card["attachments"] = contrast_files.clone();
        }
        put(&journal, &Card::from_v1(&card).map_err(|e| e.to_string())?)?;
        let (Some(run_id), Some(status)) = (run_id, seed.run_status) else {
            continue;
        };
        put(
            &journal,
            &Run::from_v1(
                &json!({"id": run_id, "project": seed.project, "idea": seed.title, "status": status,
                "card_id": seed.id, "cycle": 1, "created_at": iso(created), "updated_at": iso(created / 4),
                "summary": seed.summary}),
            )
            .map_err(|e| e.to_string())?,
        )?;
        let n = seed.steps.len() as i64;
        for (i, (stage, harness, worker, step_status)) in seed.steps.iter().enumerate() {
            let i = i as i64;
            let started = created - (i * created / n.max(1));
            let mut step = json!({"id": format!("job-{}-{stage}", &seed.id[5..]), "run_id": run_id,
                "project": seed.project, "stage": stage, "title": seed.title, "harness": harness,
                "status": step_status, "worker_id": worker, "attempt": 1, "max_attempts": 2, "cycle": 1,
                "created_at": iso(started + 30), "started_at": iso(started)});
            if *step_status == "running" {
                // No worker renews a lease here: one that lasts as long as the demo keeps the step running.
                step["lease_until"] = json!(epoch(-30 * 86_400));
            }
            if *step_status == "succeeded" {
                step["finished_at"] = json!(iso(started - created / n.max(1) + 30));
                step["result"] = json!({"ok": true, "summary": format!("{stage} finished")});
            }
            if *step_status == "failed" {
                step["attempt"] = json!(2);
                step["result"] = json!({"ok": false, "summary": seed.summary});
            }
            match (seed.id, *stage) {
                ("card-csv", "plan") => step["attachments"] = csv_plan_files.clone(),
                ("card-csv", "implement") => step["attachments"] = csv_implement_files.clone(),
                ("card-contrast", "implement") => step["steering"] = contrast_steering(&contrast_refs, &iso),
                _ => {}
            }
            put(&journal, &Step::from_v1(&step).map_err(|e| e.to_string())?)?;
        }
    }

    let transcripts = TranscriptStore::open(dir.path(), Pragmas::transcript()).map_err(|e| e.to_string())?;
    transcripts
        .upsert("job-csv-implement", "run-csv", csv_transcript(&epoch))
        .map_err(|e| e.to_string())?;
    transcripts
        .upsert(
            "job-contrast-implement",
            "run-contrast",
            contrast_transcript(&epoch, &contrast_refs),
        )
        .map_err(|e| e.to_string())?;
    transcripts
        .upsert("job-offline-plan", "run-offline", offline_transcript(&epoch))
        .map_err(|e| e.to_string())?;
    transcripts
        .upsert("job-push-review", "run-push", push_transcript(&epoch))
        .map_err(|e| e.to_string())?;
    drop(transcripts);

    let mut config = kordlet_controller::Config::default();
    // The machines stay online for the whole demo without heartbeats of their own.
    config.domain.fresh_seconds = 30 * 86_400;
    // SCREEN-GUARD-01: the machines' screen reports arrive with link v2 beats, as from a real worker.
    config.flags.set(kordlet_types::Flag::LinkV2, true);
    for (name, what) in PROJECTS {
        config.domain.projects.insert(
            name.into(),
            json!({"authorization": what, "allowed_harnesses": ["claude", "codex", "paseo", "omp"],
                "test_commands": [["make", "test"]], "completion_action": "verify", "merge_policy": "never",
                "merge_enabled": false, "max_attempts": 2, "max_repairs": 0}),
        );
    }
    let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
    for (kind, tier, subject, preview, target, radius) in [
        (
            "deploy.run",
            Tier::T2,
            "Deploy storefront to staging",
            "+ image: storefront:2026.11.3\n- image: storefront:2026.11.2",
            "staging/storefront",
            "env",
        ),
        (
            "deploy.run",
            Tier::T3,
            "Deploy billing-api to production",
            "+ image: billing-api:1.42.0\n- image: billing-api:1.41.2",
            "production/billing-api",
            "env",
        ),
    ] {
        let request = RequestArgs {
            kind: kind.into(),
            tier,
            subject: subject.into(),
            payload: json!({"effect_type": kind, "targets": [target], "params": {"preview": preview}}),
            preview: preview.into(),
            targets: vec![target.into()],
            blast_radius: radius.into(),
            requested_by: "card-rates".into(),
            ttl_s: 86_400,
        };
        handle
            .submit(Submission::new(
                Command::Approval(Cmd::Request(Box::new(request))),
                Actor::new("system"),
            ))
            .await
            .map_err(|e| format!("the approval was not requested: {e:?}"))?;
    }

    // The owner has asked `orion` to check computer use again, and its worker has not answered yet.
    let _ = handle
        .submit(Submission::new(
            Command::System(kordlet_domain::command::system::Cmd::RequestComputerUseCheck {
                worker_id: "orion".into(),
            }),
            Actor::new(kordlet_domain::command::system::OWNER_ACTOR),
        ))
        .await
        .map_err(|e| format!("the computer-use check was not requested: {e:?}"))?;

    // The machines report in as a worker would, so every view (the Machines page, a status answer) has them online.
    // SCREEN-GUARD-01: each also beats with what its screen guard would see, one state per machine: atlas's screen is in
    // use by the CSV export's implementation, orion's owner is at the keyboard, vega's screen is free and lyra's is
    // locked. Lending one and taking it back go through the owner's route, as on a real controller.
    let beats = handle.clone();
    tokio::spawn(async move {
        let mut sequence = 0u64;
        loop {
            sequence += 1;
            for id in ["atlas", "orion", "vega", "lyra"] {
                let _ = beats
                    .submit(Submission::new(
                        Command::Worker(kordlet_domain::command::worker::Cmd::Heartbeat {
                            worker_id: id.into(),
                            body: serde_json::Map::new(),
                        }),
                        Actor::new(&format!("node:{id}")),
                    ))
                    .await;
                let _ = beats
                    .submit(Submission::new(
                        Command::Link(kordlet_domain::command::link::Cmd::Beat {
                            worker_id: id.into(),
                            boot: 1,
                            sequence,
                            telemetry: json!({"screen": demo_screen(id)}),
                            held: Vec::new(),
                        }),
                        Actor::new(&format!("node:{id}")),
                    ))
                    .await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        }
    });

    let public = kordlet_net::listen::tcp(
        SocketAddr::from(([127, 0, 0, 1], args.port)),
        kordlet_net::NetPolicy::new(),
    )
    .map_err(|e| format!("cannot listen on 127.0.0.1:{}: {e}", args.port))?;
    let port = public.local_addr().ok_or("the listener has no address")?.port();
    let origin = format!("http://localhost:{port}");
    let settings = AuthSettings::new(&AuthConfig {
        rp_id: "localhost".into(),
        origin: origin.clone(),
        ..AuthConfig::default()
    })
    .map_err(|e| format!("{e:?}"))?;
    // The capture script plays machine `atlas` over the worker API with this token, so a card moves through the lanes
    // the way a worker moves it: a claim, then a completion, stage by stage.
    let worker_token = random_token()?;
    let tokens = Tokens {
        admin: Some(Secret::from_string(random_token()?)),
        workers: vec![("atlas".into(), Secret::from_string(worker_token.clone()))],
        brains: Vec::new(),
    };
    let auth = Auth::new(
        journal.clone(),
        clock.clone(),
        settings,
        tokens,
        vec!["127.0.0.1".parse().map_err(|_| "loopback")?],
    );
    let session = auth
        .open_session("demo-passkey")
        .await
        .map_err(|e| format!("cannot open a session: {e:?}"))?;
    let state = AppState {
        controller: handle,
        journal,
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: Some(classify as kordlet_api::state::V1Classify),
        services: Default::default(),
    };
    let router = app(state, vec![kordlet_compat_v1::routes()]);
    let info = json!({"base_url": origin, "session": session, "worker": "atlas", "worker_token": worker_token});
    if let Some(path) = &args.info {
        std::fs::write(path, info.to_string()).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    println!("{info}");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(router, Listeners { public, worker: None }, async move {
        let _ = stopped.await;
    }));
    // Serve until standard input closes (the capture script's parent ends) or the process is interrupted.
    let _ = tokio::task::spawn_blocking(|| {
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
    })
    .await;
    let _ = stop.send(());
    let _ = server.await;
    drop(dir);
    Ok(())
}
