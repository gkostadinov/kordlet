//! P10-07 (part 2) and the memory API of P6-05: participants registered by a registrar, the `kordlet` MCP profile
//! over HTTP under a participant's scope, and the owner's memory routes.

mod p1_15_support;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::auth::identity::{Auth, BrainToken, Tokens};
use kordlet_api::server::app;
use kordlet_api::state::{ApiConfig, AppState, MemoryStore, Services};
use kordlet_domain::View;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::run::V1Entity;
use kordlet_journal::Journal;
use kordlet_memory::acl::Scope;
use kordlet_memory::evidence::EvidenceLink;
use kordlet_memory::facts::{FactCandidate, Memory, Trust};
use kordlet_secrets::Secret;
use kordlet_types::{TsUs, rfc3339};
use p1_15_support::{ADMIN, ManualClock, open_journal, settings};
use serde_json::{Value, json};
use tower::ServiceExt;

const ORIGIN: &str = "http://localhost:8788";
const REGISTRAR: &str = "registrar-brain-token-0123456789abcdef";
const READER: &str = "reader-brain-token-0123456789abcdef0";

fn iso(seconds: i64) -> String {
    rfc3339(TsUs((1_800_000_000 - 3600 + seconds) * TsUs::SECOND))
}

fn put_card(journal: &Journal, id: &str, project: &str) {
    let card = Card::from_v1(&json!({"id": id, "project": project, "title": format!("Card {id}"),
        "lane": "backlog", "revision": 1, "run_history": [], "created_at": iso(0), "updated_at": iso(10)}))
    .unwrap();
    let doc = card.to_doc(id, 1);
    journal.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();
}

const VERIFIED: &str = "dddddddddddddddddddddddddddddddddddddddd";

/// A Done run whose work passed tests and review at `VERIFIED`.
fn put_run(journal: &Journal, id: &str, project: &str) {
    let run = kordlet_domain::entities::run::Run::from_v1(&json!({"id": id, "project": project, "idea": "Ship it",
        "status": "completed", "summary": "", "cycle": 1, "verified_commit": VERIFIED,
        "completion": {"action": "merge", "head": VERIFIED}, "created_at": iso(0), "updated_at": iso(10)}))
    .unwrap();
    let doc = run.to_doc(id, 1);
    journal.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();
}

/// A fact per project, with real evidence.
fn seeded_memory(dir: &std::path::Path) -> MemoryStore {
    let memory = Memory::new(kordlet_memory::schema::open(&dir.join("memory.db")).unwrap());
    for (project, statement) in [
        ("demo", "the exporter of demo writes CSV files"),
        ("other", "the exporter of other writes parquet files"),
    ] {
        let bytes = statement.as_bytes().to_vec();
        let link = EvidenceLink {
            locator: format!("file:{project}.md@abc"),
            sha256: kordlet_types::hash::sha256_hex(&bytes),
        };
        let candidate = FactCandidate {
            scope: Scope::Project(project.into()),
            subject: "exporter".into(),
            statement: statement.into(),
            trust: Trust::Verified,
            sensitivity: "normal".into(),
            world_from: None,
        };
        memory
            .assert(
                &candidate,
                &[link],
                &|_| Some(bytes.clone()),
                1_800_000_000 * TsUs::SECOND - 10,
            )
            .unwrap();
    }
    MemoryStore::new(memory)
}

struct Rig {
    _dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    state: AppState,
    router: Router,
    memory: MemoryStore,
}

fn rig(with_memory: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    put_card(&journal, "card-demo", "demo");
    put_card(&journal, "card-other", "other");
    put_run(&journal, "run-demo", "demo");
    put_run(&journal, "run-other", "other");
    for i in 2..=6 {
        put_run(&journal, &format!("run-demo-{i}"), "demo");
    }
    let memory = seeded_memory(dir.path());
    rig_on(dir, clock, journal, memory, with_memory)
}

/// The same journal under a new controller and API, as after a restart.
async fn restart(r: Rig) -> Rig {
    r.state.controller.shutdown().await;
    let Rig {
        _dir,
        clock,
        state,
        memory,
        ..
    } = r;
    let journal = state.journal.clone();
    drop(state);
    rig_on(_dir, clock, journal, memory, false)
}

fn rig_on(
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    journal: Journal,
    memory: MemoryStore,
    with_memory: bool,
) -> Rig {
    let mut config = kordlet_controller::Config::default();
    for project in ["demo", "other"] {
        // Staging deploys on its own for the owner (no approval), which a participant's request must not.
        config.domain.projects.insert(
            project.into(),
            json!({"authorization": "Test project", "allowed_harnesses": ["claude", "codex"],
                "environments": {"staging": {"auto": true, "deploy_commands": [["@python", "deploy.py"]],
                    "health_url": "https://staging.example.com/health", "health_commit_field": "revision"}}}),
        );
    }
    let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
    let tokens = Tokens {
        admin: Some(Secret::from_string(ADMIN.into())),
        workers: Vec::new(),
        brains: vec![
            BrainToken {
                name: "registrar".into(),
                token: Secret::from_string(REGISTRAR.into()),
                scopes: vec!["participants:register".into()],
                projects: vec!["demo".into()],
            },
            BrainToken {
                name: "reader".into(),
                token: Secret::from_string(READER.into()),
                scopes: vec!["runs:read".into()],
                projects: vec!["demo".into()],
            },
        ],
    };
    let auth = Auth::new(
        journal.clone(),
        clock.clone(),
        settings("localhost", ORIGIN),
        tokens,
        vec!["127.0.0.1".parse().unwrap()],
    );
    let state = AppState {
        controller: handle,
        journal,
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: None,
        services: Arc::new(Services {
            memory: with_memory.then(|| memory.clone()),
            ..Default::default()
        }),
    };
    let router = app(state.clone(), Vec::new());
    Rig {
        _dir: dir,
        clock,
        state,
        router,
        memory,
    }
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    token: &str,
    session: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value, Option<String>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8788")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"));
    if let Some(s) = session {
        builder = builder.header("mcp-session-id", s);
    }
    let mut request = builder
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let header = response
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), header)
}

/// An MCP client of the HTTP transport.
struct Mcp<'a> {
    router: &'a Router,
    token: String,
    session: String,
    next: i64,
}

impl<'a> Mcp<'a> {
    async fn open(router: &'a Router, token: &str) -> Mcp<'a> {
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "test"}}});
        let (status, answer, session) = send(router, "POST", "/api/v2/mcp", token, None, Some(init)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["result"]["serverInfo"]["name"], "kordlet");
        let session = session.expect("initialize names the session");
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let (status, _, _) = send(router, "POST", "/api/v2/mcp", token, Some(&session), Some(note)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        Mcp {
            router,
            token: token.into(),
            session,
            next: 2,
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let message = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        let (status, answer, _) = send(
            self.router,
            "POST",
            "/api/v2/mcp",
            &self.token,
            Some(&self.session),
            Some(message),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    /// A tool's answer: `Ok` with the parsed content, or `Err` with the refusal text.
    async fn tool(&mut self, name: &str, args: Value) -> Result<Value, String> {
        let answer = self.rpc("tools/call", json!({"name": name, "arguments": args})).await;
        if let Some(e) = answer.get("error") {
            return Err(format!("rpc {}: {}", e["code"], e["message"]));
        }
        let text = answer["result"]["content"][0]["text"].as_str().unwrap().to_string();
        if answer["result"]["isError"] == true {
            Err(text)
        } else {
            Ok(serde_json::from_str(&text).unwrap())
        }
    }
}

async fn register(router: &Router, token: &str, body: Value) -> (StatusCode, Value) {
    let (status, answer, _) = send(router, "POST", "/api/v2/participants", token, None, Some(body)).await;
    (status, answer)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_reads_memory_and_a_controller_without_memory_says_so() {
    let r = rig(true);
    let (status, found, _) = send(&r.router, "GET", "/api/v2/memory/search?q=exporter", ADMIN, None, None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(
        found["items"].as_array().unwrap().len(),
        2,
        "the owner reads every project"
    );
    let id = found["items"][0]["fact"]["id"].as_str().unwrap().to_string();
    let (status, fact, _) = send(
        &r.router,
        "GET",
        &format!("/api/v2/memory/facts/{id}"),
        ADMIN,
        None,
        None,
    )
    .await;
    assert_eq!((status, fact["id"].as_str()), (StatusCode::OK, Some(id.as_str())));
    let (status, disputes, _) = send(&r.router, "GET", "/api/v2/memory/disputes", ADMIN, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(disputes["items"].as_array().unwrap().is_empty());
    let (status, _, _) = send(&r.router, "GET", "/api/v2/memory/search?q=exporter", READER, None, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "memory routes are the owner's");
    let (status, _, _) = send(
        &r.router,
        "GET",
        "/api/v2/memory/search?q=exporter&limit=500",
        ADMIN,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let bare = rig(false);
    let (status, answer, _) = send(&bare.router, "GET", "/api/v2/memory/search?q=x1y", ADMIN, None, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"]["code"], "memory_unavailable");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registrar_hands_out_no_more_than_it_has_and_the_token_works_only_on_mcp() {
    let r = rig(true);
    let (status, refused) = register(&r.router, READER, json!({"label": "s", "machine": "mac"})).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a brain needs participants:register: {refused}"
    );
    let (status, refused) = register(
        &r.router,
        REGISTRAR,
        json!({"label": "s", "machine": "mac", "projects": ["other"]}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no project beyond the registrar's: {refused}"
    );
    let (status, refused) = register(&r.router, ADMIN, json!({"label": "s"})).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the owner names the machine: {refused}"
    );
    let (status, made) = register(
        &r.router,
        REGISTRAR,
        json!({"label": "Claude on the mac", "machine": "mac"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["participant"]["projects"], json!(["demo"]));
    assert_eq!(made["participant"]["registered_by"], "brain:registrar");
    assert_eq!(
        made["participant"]["machine"], "brain-registrar",
        "a brain is no machine: it cannot name one and read that machine's memory"
    );
    let token = made["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("kpt."));
    // The participant token is not a credential of the REST API: no approvals, nodes, cards or v1 routes.
    for (method, path) in [
        ("GET", "/api/v2/cards?project=demo"),
        ("GET", "/api/v2/approvals"),
        ("POST", "/api/v2/approvals/a1/decide"),
        ("GET", "/api/v1/board"),
        ("GET", "/api/v1/nodes"),
        ("POST", "/api/v2/participants"),
    ] {
        let (status, _, _) = send(&r.router, method, path, &token, None, Some(json!({"label": "x"}))).await;
        assert!(
            status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED,
            "{method} {path} answered {status}"
        );
    }
    // A participant's session is its own: another caller cannot use it.
    let mcp = Mcp::open(&r.router, &token).await;
    let ping = json!({"jsonrpc": "2.0", "id": 9, "method": "ping"});
    let (status, _, _) = send(&r.router, "POST", "/api/v2/mcp", ADMIN, Some(&mcp.session), Some(ping)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = send(
        &r.router,
        "POST",
        "/api/v2/mcp",
        "kpt.0123456789abcdef.wrong",
        None,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a forged participant token is refused"
    );
    // A participant expires.
    r.clock.advance_secs(13 * 3600);
    let ping = json!({"jsonrpc": "2.0", "id": 10, "method": "ping"});
    let (status, _, _) = send(&r.router, "POST", "/api/v2/mcp", &token, Some(&mcp.session), Some(ping)).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "an expired participant token is refused"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_participant_works_only_within_its_projects_and_cannot_publish_or_make_facts() {
    let r = rig(true);
    let (_, made) = register(
        &r.router,
        REGISTRAR,
        json!({"label": "Claude on the mac", "machine": "mac"}),
    )
    .await;
    let token = made["token"].as_str().unwrap().to_string();
    let mut mcp = Mcp::open(&r.router, &token).await;
    let listed = mcp.rpc("tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    // `effect_request` asks for a deploy; it never performs one (see the deploy test below). `card_computer_use` asks
    // for a card's computer use; the owner approves it (COMPUTER-USE-REQUEST-01).
    assert_eq!(names.len(), 16);
    for forbidden in ["approve", "publish", "merge", "deploy", "delete", "node"] {
        assert!(
            !names.iter().any(|n| n.contains(forbidden)),
            "no tool may {forbidden}: {names:?}"
        );
    }
    // Memory: its own project's facts only.
    let hits = mcp
        .tool("memory_search", json!({"question": "exporter files"}))
        .await
        .unwrap();
    let statements: Vec<&str> = hits["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["statement"].as_str().unwrap())
        .collect();
    assert_eq!(statements, ["the exporter of demo writes CSV files"]);
    assert!(
        mcp.tool("memory_search", json!({"question": "exporter", "project": "other"}))
            .await
            .is_err()
    );
    // A note is kept as a note; the number of facts does not change.
    let facts_before: i64 = r
        .memory
        .with(|m| {
            m.conn()
                .query_row("SELECT count(*) FROM facts", [], |row| row.get(0))
                .unwrap()
        })
        .await
        .unwrap();
    let noted = mcp
        .tool(
            "memory_note",
            json!({"subject": "exporter", "text": "the exporter also writes JSON since today"}),
        )
        .await
        .unwrap();
    assert_eq!(
        (noted["kept_as"].as_str(), noted["fact"].as_bool()),
        (Some("note"), Some(false))
    );
    let facts_after: i64 = r
        .memory
        .with(|m| {
            m.conn()
                .query_row("SELECT count(*) FROM facts", [], |row| row.get(0))
                .unwrap()
        })
        .await
        .unwrap();
    assert_eq!(facts_before, facts_after, "memory_note never creates a fact");
    let (_, notes, _) = send(&r.router, "GET", "/api/v2/memory/notes", ADMIN, None, None).await;
    assert_eq!(
        notes["items"][0]["author"],
        format!("participant:{}", made["participant"]["id"].as_str().unwrap())
    );
    // Cards: its project only; a card it creates may not merge or deploy.
    assert!(mcp.tool("card_get", json!({"card_id": "card-demo"})).await.is_ok());
    assert!(mcp.tool("card_get", json!({"card_id": "card-other"})).await.is_err());
    assert!(
        mcp.tool("card_get", json!({"card_id": "../card-demo"}))
            .await
            .unwrap_err()
            .starts_with("rpc -32602"),
        "an argument that is not an identifier never reaches a lookup"
    );
    assert!(
        mcp.tool(
            "atlas_lookup",
            json!({"path": "src/../../etc", "base_tree": "a".repeat(40)})
        )
        .await
        .unwrap_err()
        .starts_with("rpc -32602")
    );
    let created = mcp
        .tool(
            "card_create",
            json!({"title": "Add JSON export", "description": "Export JSON as well", "lane": "backlog",
                "idempotency_key": "participant-key-1"}),
        )
        .await
        .unwrap();
    assert_eq!(created["project"], "demo");
    let again = mcp
        .tool(
            "card_create",
            json!({"title": "Add JSON export", "description": "Export JSON as well", "lane": "backlog",
                "idempotency_key": "participant-key-1"}),
        )
        .await
        .unwrap();
    assert_eq!(created["id"], again["id"], "the same key never creates twice");
    // AUTO-TITLE-01: the title is optional; left out, the card gets the placeholder its plan may rename.
    let untitled = mcp
        .tool(
            "card_create",
            json!({"description": "Export **YAML** too. It is asked for.", "lane": "backlog",
                "idempotency_key": "participant-key-untitled"}),
        )
        .await
        .unwrap();
    let stored = r
        .state
        .controller
        .live()
        .card(untitled["id"].as_str().unwrap())
        .unwrap()
        .to_v1();
    assert_eq!(
        (&stored["title"], &stored["title_source"]),
        (&json!("Export YAML too"), &json!("derived"))
    );
    let titled = r
        .state
        .controller
        .live()
        .card(created["id"].as_str().unwrap())
        .unwrap()
        .to_v1();
    assert_eq!(titled["title_source"], "owner");
    let card = r
        .state
        .controller
        .live()
        .card(created["id"].as_str().unwrap())
        .unwrap()
        .to_v1();
    let permissions = &card["terminal_permissions"];
    assert_eq!(
        (permissions["merge"].as_bool(), permissions["deploy"].as_bool()),
        (Some(false), Some(false)),
        "{card}"
    );
    assert!(
        mcp.tool(
            "card_create",
            json!({"project": "other", "title": "t", "description": "d",
            "idempotency_key": "participant-key-2"})
        )
        .await
        .is_err()
    );
    // COMPUTER-USE-REQUEST-01: what it asks a card to use on the computer waits for the owner's approval; it grants
    // nothing, and a card of another project is refused.
    let asked = mcp
        .tool(
            "card_computer_use",
            json!({"card_id": created["id"], "level": "desktop", "apps": ["Safari"],
                "idempotency_key": "participant-key-3"}),
        )
        .await
        .unwrap();
    let cu = &asked["computer_use"];
    assert_eq!(
        (&cu["state"], &cu["request"], &cu["pending"]["apps"]),
        (&json!("pending"), &Value::Null, &json!(["Safari"])),
        "{asked}"
    );
    assert!(
        cu["pending"]["requested_by"]
            .as_str()
            .unwrap()
            .starts_with("participant:")
    );
    assert!(
        mcp.tool(
            "card_computer_use",
            json!({"card_id": "card-other", "level": "browser", "idempotency_key": "participant-key-4"})
        )
        .await
        .is_err()
    );
    // A controller that indexes no hub says so; an unknown listing is an argument error.
    assert!(
        mcp.tool("hub_view", json!({"which": "agents"}))
            .await
            .unwrap_err()
            .contains("does not index")
    );
    assert!(
        mcp.tool("hub_view", json!({"which": "report"}))
            .await
            .unwrap_err()
            .starts_with("rpc -32602")
    );
    assert!(
        mcp.tool("campaign_brief", json!({"campaign_id": "c1"}))
            .await
            .unwrap_err()
            .contains("owner registered")
    );
    // A participant the owner narrowed to one project reads no campaign either: a campaign spans every project.
    let (_, narrow) = register(
        &r.router,
        ADMIN,
        json!({"label": "narrow", "machine": "mac", "projects": ["demo"]}),
    )
    .await;
    let mut narrow = Mcp::open(&r.router, narrow["token"].as_str().unwrap()).await;
    assert!(
        narrow
            .tool("campaign_brief", json!({"campaign_id": "c1"}))
            .await
            .unwrap_err()
            .contains("every project")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registrar_session_registers_itself_once_and_keeps_its_participant() {
    let r = rig(true);
    let mut mcp = Mcp::open(&r.router, REGISTRAR).await;
    let me = mcp
        .tool(
            "participant_register",
            json!({"label": "Codex on the mac", "machine": "mac"}),
        )
        .await
        .unwrap();
    assert_eq!(me["projects"], json!(["demo"]));
    assert!(
        me.get("token").is_none(),
        "the session's token is never shown to the model"
    );
    assert!(
        mcp.tool("participant_register", json!({"label": "again"}))
            .await
            .unwrap_err()
            .contains("already")
    );
    assert!(mcp.tool("card_get", json!({"card_id": "card-demo"})).await.is_ok());
    // The owner's session registers with defaults on its first tool call.
    let mut owner = Mcp::open(&r.router, ADMIN).await;
    let cards = owner.tool("cards_list", json!({"project": "other"})).await.unwrap();
    assert_eq!(cards["items"][0]["id"], "card-other");
    assert!(
        owner
            .tool("cards_list", json!({}))
            .await
            .unwrap_err()
            .contains("project is required"),
        "an owner's participant holds every project, so it names one"
    );
    // A response from the client needs no answer.
    let response = json!({"jsonrpc": "2.0", "id": 77, "result": {}});
    let (status, _, _) = send(
        &r.router,
        "POST",
        "/api/v2/mcp",
        ADMIN,
        Some(&owner.session),
        Some(response),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let ended = send(&r.router, "DELETE", "/api/v2/mcp", ADMIN, Some(&owner.session), None).await;
    assert_eq!(ended.0, StatusCode::NO_CONTENT);
    let ping = json!({"jsonrpc": "2.0", "id": 9, "method": "ping"});
    let (status, _, _) = send(
        &r.router,
        "POST",
        "/api/v2/mcp",
        ADMIN,
        Some(&owner.session),
        Some(ping),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // An initialize that names a session the controller no longer has opens a new one.
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "test"}}});
    let (status, _, fresh) = send(
        &r.router,
        "POST",
        "/api/v2/mcp",
        ADMIN,
        Some(&owner.session),
        Some(init),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(fresh.is_some_and(|f| f != owner.session));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_caller_cannot_crowd_out_the_sessions_of_another() {
    let r = rig(true);
    let other = Mcp::open(&r.router, REGISTRAR).await;
    let first = Mcp::open(&r.router, ADMIN).await;
    for _ in 0..kordlet_api::mcp::server::MAX_SESSIONS_PER_CALLER {
        Mcp::open(&r.router, ADMIN).await;
    }
    let ping = json!({"jsonrpc": "2.0", "id": 9, "method": "ping"});
    let (status, _, _) = send(
        &r.router,
        "POST",
        "/api/v2/mcp",
        ADMIN,
        Some(&first.session),
        Some(ping.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a caller's oldest session goes when it opens one too many"
    );
    let (status, _, _) = send(
        &r.router,
        "POST",
        "/api/v2/mcp",
        REGISTRAR,
        Some(&other.session),
        Some(ping),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "another caller's session stays");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_participant_asks_the_owner_and_waits_for_the_decision_without_gaining_authority() {
    let r = rig(true);
    let (_, made) = register(&r.router, REGISTRAR, json!({"label": "asker", "machine": "mac"})).await;
    let mut mcp = Mcp::open(&r.router, made["token"].as_str().unwrap()).await;
    let asked = mcp
        .tool(
            "approvals_request",
            json!({"effect_type": "deploy.run", "targets": ["env:staging"], "subject": "Deploy the demo to staging",
                "note": "the tests passed"}),
        )
        .await
        .unwrap();
    assert_eq!(
        (asked["tier"].as_str(), asked["status"].as_str()),
        (Some("T2"), Some("pending"))
    );
    let id = asked["approval_id"].as_str().unwrap().to_string();
    // Not decided yet: the wait answers pending when its time is up.
    let waited = mcp
        .tool("approvals_wait", json!({"approval_id": id, "timeout_s": 0}))
        .await
        .unwrap();
    assert_eq!(waited["decided"], false);
    // The owner sees it like any approval, with the session as requester, and accepts it.
    let (_, one, _) = send(&r.router, "GET", &format!("/api/v2/approvals/{id}"), ADMIN, None, None).await;
    assert_eq!(
        one["requested_by"],
        format!("participant:{}", made["participant"]["id"].as_str().unwrap())
    );
    assert_eq!(one["kind"], "participant_request");
    let (status, _, _) = send(
        &r.router,
        "POST",
        &format!("/api/v2/approvals/{id}/decide"),
        ADMIN,
        None,
        Some(json!({"accepted": true, "channel": "web"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let waited = mcp
        .tool("approvals_wait", json!({"approval_id": id, "timeout_s": 5}))
        .await
        .unwrap();
    assert_eq!(
        (waited["status"].as_str(), waited["decided"].as_bool()),
        (Some("accepted"), Some(true))
    );
    // Another session cannot wait on it, and one session has at most five waiting.
    let (_, other) = register(&r.router, REGISTRAR, json!({"label": "other", "machine": "mac"})).await;
    let mut other = Mcp::open(&r.router, other["token"].as_str().unwrap()).await;
    assert!(
        other
            .tool("approvals_wait", json!({"approval_id": id, "timeout_s": 0}))
            .await
            .is_err()
    );
    // The payload carries the session: the same action asked by another session has another payload hash, so an
    // answer to one session authorizes nothing else, and no Kordlet effect, which carries no session.
    let same = other
        .tool(
            "approvals_request",
            json!({"effect_type": "deploy.run", "targets": ["env:staging"], "subject": "Deploy the demo to staging"}),
        )
        .await
        .unwrap();
    let same_path = format!("/api/v2/approvals/{}", same["approval_id"].as_str().unwrap());
    let (_, theirs, _) = send(&r.router, "GET", &same_path, ADMIN, None, None).await;
    assert_ne!(theirs["payload_sha256"], one["payload_sha256"]);
    // The same subject from another session supersedes nothing of the first's: subjects name their session.
    let (_, mine, _) = send(&r.router, "GET", &format!("/api/v2/approvals/{id}"), ADMIN, None, None).await;
    assert_eq!(mine["status"], "accepted");
    assert!(theirs["subject"].as_str().unwrap().starts_with("participant:"));
    // A kind the session names cannot lower the tier: below tier 2 it is raised, an undeclared one is tier 3.
    let read = other
        .tool(
            "approvals_request",
            json!({"effect_type": "ssh.exec", "targets": ["host:a"], "subject": "look"}),
        )
        .await
        .unwrap();
    assert_eq!(read["tier"], "T2");
    let made_up = other
        .tool(
            "approvals_request",
            json!({"effect_type": "made.up", "targets": ["x"], "subject": "x"}),
        )
        .await
        .unwrap();
    assert_eq!(made_up["tier"], "T3");
    for i in 3..kordlet_api::mcp::tools_v2::MAX_PENDING_PER_PARTICIPANT {
        other
            .tool(
                "approvals_request",
                json!({"effect_type": "git.push", "targets": [format!("branch-{i}")], "subject": format!("push {i}")}),
            )
            .await
            .unwrap();
    }
    assert!(
        other
            .tool(
                "approvals_request",
                json!({"effect_type": "git.push", "targets": ["one-more"], "subject": "push"})
            )
            .await
            .unwrap_err()
            .contains("already has")
    );
}

#[tokio::test]
async fn a_participant_asks_for_a_deploy_and_only_the_owner_can_start_it() {
    let r = rig(false);
    let (_, made) = register(&r.router, REGISTRAR, json!({"label": "shipper", "machine": "mac"})).await;
    let mut mcp = Mcp::open(&r.router, made["token"].as_str().unwrap()).await;
    let me = format!("participant:{}", made["participant"]["id"].as_str().unwrap());
    let asked = mcp
        .tool("effect_request", json!({"run_id": "run-demo", "environment": "stg"}))
        .await
        .unwrap();
    assert_eq!(
        (
            asked["environment"].as_str(),
            asked["status"].as_str(),
            asked["head"].as_str()
        ),
        (Some("staging"), Some("pending"), Some(VERIFIED))
    );
    // Nothing deploys: the run holds a pending approval in the participant's name and no deploy step.
    let live = r.state.controller.live();
    let run = live.run("run-demo").unwrap().to_v1();
    assert_eq!(run["approvals"].as_array().map(Vec::len), Some(1));
    assert_eq!(run["approvals"][0]["requested_by"], json!(me));
    assert!(
        live.steps_of_run("run-demo")
            .iter()
            .all(|s| s.to_v1()["stage"] != json!("deploy"))
    );
    drop(live);
    // Asking again answers the same approval.
    let again = mcp
        .tool(
            "effect_request",
            json!({"run_id": "run-demo", "environment": "staging"}),
        )
        .await
        .unwrap();
    assert_eq!(again["approval_id"], asked["approval_id"]);
    // Outside its projects there is no such run, and an environment the project does not enroll says so.
    let outside = mcp
        .tool(
            "effect_request",
            json!({"run_id": "run-other", "environment": "staging"}),
        )
        .await
        .unwrap_err();
    assert!(outside.contains("within this participant's projects"), "{outside}");
    let missing = mcp
        .tool(
            "effect_request",
            json!({"run_id": "run-demo", "environment": "production"}),
        )
        .await
        .unwrap_err();
    assert!(missing.contains("No production environment is enrolled"), "{missing}");
    // At most five deploys wait per session; asking again for one that waits still answers it.
    for i in 2..=5 {
        mcp.tool(
            "effect_request",
            json!({"run_id": format!("run-demo-{i}"), "environment": "staging"}),
        )
        .await
        .unwrap();
    }
    let sixth = mcp
        .tool(
            "effect_request",
            json!({"run_id": "run-demo-6", "environment": "staging"}),
        )
        .await
        .unwrap_err();
    assert!(sixth.contains("5 deploys waiting"), "{sixth}");
    let same = mcp
        .tool(
            "effect_request",
            json!({"run_id": "run-demo", "environment": "staging"}),
        )
        .await
        .unwrap();
    assert_eq!(same["approval_id"], asked["approval_id"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_registrar_cannot_take_the_participant_pool_from_the_owner() {
    use kordlet_api::mcp::participants::MAX_PER_REGISTRAR;
    let r = rig(false);
    for i in 0..MAX_PER_REGISTRAR {
        let (status, made) = register(
            &r.router,
            REGISTRAR,
            json!({"label": format!("s{i}"), "machine": "mac"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
    }
    let (status, refused) = register(&r.router, REGISTRAR, json!({"label": "one more", "machine": "mac"})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused["error"]["code"], "too_many_participants");
    let (status, made) = register(&r.router, ADMIN, json!({"label": "owner's", "machine": "mac"})).await;
    assert_eq!(status, StatusCode::CREATED, "the owner keeps its room: {made}");
    // When the registrar's participants expire, it has room again.
    r.clock.advance_secs(13 * 3600);
    let (status, made) = register(&r.router, REGISTRAR, json!({"label": "later", "machine": "mac"})).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_session_takes_its_own_participant_and_never_a_handed_out_one() {
    use kordlet_api::mcp::participants::load;
    let r = rig(false);
    let (_, made) = register(&r.router, REGISTRAR, json!({"label": "handed out", "machine": "mac"})).await;
    let handed = made["participant"]["id"].as_str().unwrap().to_string();
    let theirs = Mcp::open(&r.router, made["token"].as_str().unwrap()).await;
    let mut owner = Mcp::open(&r.router, ADMIN).await;
    let own = owner
        .tool("participant_register", json!({"label": "idle"}))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(load(&r.state, &own).await.unwrap().is_some());
    drop((theirs, owner));
    // Both sessions idle past the sweep: the next request forgets them, and only the registrar session's own
    // participant goes with its session.
    r.clock.advance_secs(3 * 3600);
    Mcp::open(&r.router, ADMIN).await;
    assert!(
        load(&r.state, &own).await.unwrap().is_none(),
        "a swept session's own participant is removed"
    );
    assert!(
        load(&r.state, &handed).await.unwrap().is_some(),
        "a handed-out participant stays"
    );
    // A caller's oldest session, dropped when it opens one too many, takes its own participant as well.
    let mut first = Mcp::open(&r.router, ADMIN).await;
    let first_own = first
        .tool("participant_register", json!({"label": "oldest"}))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    drop(first);
    for _ in 0..kordlet_api::mcp::server::MAX_SESSIONS_PER_CALLER {
        Mcp::open(&r.router, ADMIN).await;
    }
    assert!(
        load(&r.state, &first_own).await.unwrap().is_none(),
        "an evicted session's own participant is removed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_calls_of_one_participant_cannot_get_past_the_caps() {
    let r = rig(false);
    let (_, made) = register(&r.router, REGISTRAR, json!({"label": "eager", "machine": "mac"})).await;
    let token = made["token"].as_str().unwrap().to_string();
    let mut sessions = Vec::new();
    for _ in 0..8 {
        sessions.push(Mcp::open(&r.router, &token).await.session);
    }
    let calls: Vec<_> = sessions
        .into_iter()
        .enumerate()
        .map(|(i, session)| {
            let (router, token) = (r.router.clone(), token.clone());
            tokio::spawn(async move {
                let call = json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "approvals_request",
                    "arguments": {"effect_type": "git.push", "targets": [format!("branch-{i}")], "subject": format!("push {i}")}}});
                let (status, answer, _) = send(&router, "POST", "/api/v2/mcp", &token, Some(&session), Some(call)).await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                answer["result"]["isError"] == false
            })
        })
        .collect();
    let mut granted = 0;
    for call in calls {
        granted += usize::from(call.await.unwrap());
    }
    assert_eq!(granted, kordlet_api::mcp::tools_v2::MAX_PENDING_PER_PARTICIPANT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_remembers_the_deploys_a_participant_waits_for() {
    let r = rig(false);
    let (_, made) = register(&r.router, REGISTRAR, json!({"label": "shipper", "machine": "mac"})).await;
    let token = made["token"].as_str().unwrap().to_string();
    let first = {
        let mut mcp = Mcp::open(&r.router, &token).await;
        let first = mcp
            .tool(
                "effect_request",
                json!({"run_id": "run-demo", "environment": "staging"}),
            )
            .await
            .unwrap();
        for i in 2..=5 {
            mcp.tool(
                "effect_request",
                json!({"run_id": format!("run-demo-{i}"), "environment": "staging"}),
            )
            .await
            .unwrap();
        }
        first
    };
    let r = restart(r).await;
    let mut mcp = Mcp::open(&r.router, &token).await;
    let sixth = mcp
        .tool(
            "effect_request",
            json!({"run_id": "run-demo-6", "environment": "staging"}),
        )
        .await
        .unwrap_err();
    assert!(sixth.contains("5 deploys waiting"), "{sixth}");
    let same = mcp
        .tool(
            "effect_request",
            json!({"run_id": "run-demo", "environment": "staging"}),
        )
        .await
        .unwrap();
    assert_eq!(same["approval_id"], first["approval_id"]);
}
