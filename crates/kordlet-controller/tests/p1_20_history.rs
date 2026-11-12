//! P1-20: the session-history poller and the private archive reader, against a real controller and a loopback archive.

mod p1_20_support;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use kordlet_controller::private_history::{
    ArchiveReader, ArchiveSettings, ArchiveSource, HistoryError, ListQuery, Page,
};
use kordlet_controller::session_history::{CURSOR_KEY, HandlePort, HistoryPoller, SERVICE, STATUS_KEY};
use kordlet_domain::View;
use kordlet_domain::entities::{card, run, step};
use kordlet_types::BoxFut;
use p1_20_support::*;
use serde_json::{Value, json};

/// An archive that lists pages from a script.
struct Scripted {
    pages: Mutex<VecDeque<Result<Page, HistoryError>>>,
}

impl ArchiveSource for Scripted {
    fn list_page<'a>(
        &'a self,
        _g: &'a kordlet_net::LiveGrant,
        _query: ListQuery,
    ) -> BoxFut<'a, Result<Page, HistoryError>> {
        let next = self.pages.lock().unwrap().pop_front();
        Box::pin(async move { next.unwrap_or(Err(HistoryError::unavailable())) })
    }
}

fn archive(pages: Vec<Result<Page, HistoryError>>) -> Arc<Scripted> {
    Arc::new(Scripted {
        pages: Mutex::new(pages.into()),
    })
}

fn page(items: Vec<Value>, next: Option<&str>) -> Page {
    Page {
        items,
        next_cursor: next.map(str::to_string),
        has_more: next.is_some(),
        total: Value::Null,
        limit: 100,
    }
}

fn domain() -> Value {
    json!({"projects": {"demo": {
        "authorization": "History questions only", "history_only": true,
        "allowed_harnesses": ["codex", "claude"], "completion_action": "verify",
        "history_directories": [{"machine": "host-a", "path": "/home/user/project", "subtree": false}]}}})
}

struct World {
    _dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    handle: kordlet_controller::Handle,
}

fn world(domain: Value) -> World {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let handle = start(journal, clock.clone(), domain);
    World {
        _dir: dir,
        clock,
        handle,
    }
}

fn poller(world: &World, source: Arc<Scripted>) -> HistoryPoller {
    HistoryPoller::new(
        Arc::new(HandlePort(world.handle.clone())),
        world.clock.clone(),
        kordlet_testkit::sut::test_grant(),
        json!({"enabled": true}),
    )
    .with_source(source)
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

fn count(world: &World, kind: &kordlet_types::EntityKind) -> usize {
    world.handle.live().docs_of(kind).len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_becomes_read_only_cards_and_never_an_execution() {
    let world = world(domain());
    let poller = poller(
        &world,
        archive(vec![Ok(page(vec![archive_row(1), archive_row(2)], None))]),
    );
    let status = poller.refresh().await;
    assert_eq!(status["availability"], json!("available"), "{status}");
    assert_eq!(
        (
            status["imported"].as_i64(),
            status["observed"].as_i64(),
            status["unmatched"].as_i64()
        ),
        (Some(2), Some(2), Some(0))
    );
    let cards = cards(&world);
    assert_eq!(cards.len(), 2);
    for card in &cards {
        assert_eq!(
            (card["lane"].as_str(), card["status"].as_str()),
            (Some("done"), Some("imported_history"))
        );
        assert_eq!(card["completion"]["verified"], json!(false));
        assert_eq!(card["origin"]["source"], json!("session_history"));
        assert!(card["run_id"].is_null(), "an imported card has no live run");
    }
    let live = world.handle.live();
    assert_eq!(
        count(&world, &run::KIND),
        2,
        "one completed history run per conversation"
    );
    assert!(
        live.docs_of(&run::KIND)
            .iter()
            .all(|d| d.doc["kind"] == json!("session_history") && d.doc["status"] == json!("completed"))
    );
    assert_eq!(count(&world, &step::KIND), 0, "no job was created");
    assert_eq!(live.setting(STATUS_KEY), Some(status));
    assert_eq!(
        live.setting(CURSOR_KEY),
        None,
        "a finished listing leaves no cursor behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_pass_over_an_unchanged_archive_changes_nothing_but_its_status() {
    let world = world(domain());
    let rows = || Ok(page(vec![archive_row(1)], None));
    let poller = poller(&world, archive(vec![rows(), rows()]));
    poller.refresh().await;
    let before = world.handle.live().last_seq();
    let cards_before = cards(&world);
    let second = poller.refresh().await;
    assert_eq!(second["imported"], json!(0));
    assert_eq!(
        second["observed"],
        json!(1),
        "the session is still matched and observed"
    );
    assert_eq!(
        world.handle.live().last_seq(),
        before + 1,
        "only the status was written"
    );
    assert_eq!(cards(&world), cards_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_kordlet_ran_itself_and_a_session_no_project_claims_are_not_imported() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    // A finished step whose agent session the archive lists too.
    let own = kordlet_types::EntityDoc {
        kind: step::KIND,
        id: "job-own".to_string(),
        rev: 1,
        status: Some("succeeded".to_string()),
        doc: json!({"id": "job-own", "run_id": "run-own", "status": "succeeded", "stage": "plan", "harness": "codex",
            "result": {"session_id": "session-1"}}),
    };
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&own))
        .wait()
        .expect("the step is stored");
    let handle = start(journal, clock.clone(), domain());
    let world = World {
        _dir: dir,
        clock,
        handle,
    };
    let mut elsewhere = archive_row(3);
    elsewhere["project"] = json!("/home/user/other-project");
    let poller = poller(
        &world,
        archive(vec![Ok(page(vec![archive_row(1), archive_row(2), elsewhere], None))]),
    );
    let status = poller.refresh().await;
    assert_eq!(status["imported"], json!(1), "{status}");
    assert_eq!(status["unmatched"], json!(1));
    let origins: Vec<Value> = cards(&world).iter().map(|c| c["origin"]["thread_id"].clone()).collect();
    assert_eq!(origins, vec![json!("session-2")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cursor_is_stored_between_passes_and_an_outage_keeps_every_imported_card() {
    let world = world(domain());
    let poller = poller(
        &world,
        archive(vec![
            Ok(page(vec![archive_row(1)], Some("next-page"))),
            Ok(page(vec![archive_row(2)], Some("after-that"))),
            Err(HistoryError::unavailable()),
        ]),
    );
    let first = poller.refresh().await;
    assert_eq!(first["scanning"], json!(true));
    assert_eq!(world.handle.live().setting(CURSOR_KEY), Some(json!("after-that")));
    assert_eq!(cards(&world).len(), 2);
    world.clock.advance_s(60);
    let outage = poller.refresh().await;
    assert_eq!(outage["availability"], json!("unavailable"));
    assert_eq!(outage["reason"], json!("private_archive_unavailable"));
    assert_eq!(outage["last_success_at"], first["last_success_at"]);
    assert_eq!(cards(&world).len(), 2, "an outage never removes what was imported");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_service_runs_only_when_history_is_enabled_and_reports_a_missing_credential() {
    let off = world(domain());
    assert!(off.handle.service_state(SERVICE).is_none());
    let mut on = domain();
    on["session_history"] = json!({"enabled": true, "token_file": "/nonexistent/reader.key"});
    let running = world(on);
    assert!(
        running.handle.service_state(SERVICE).is_some(),
        "the poller is the service's state"
    );
    let live = running.handle.live();
    eventually("the first pass records its status", || {
        live.setting(STATUS_KEY).is_some()
    })
    .await;
    let status = live.setting(STATUS_KEY).unwrap();
    assert_eq!(status["availability"], json!("unavailable"));
    assert_eq!(status["reason"], json!("private_archive_unavailable"));
    assert!(!status.to_string().contains("nonexistent"), "no path in the status");
}

// --- the loopback reader ------------------------------------------------------------------------------------------

fn reader(dir: &std::path::Path, server: &PlannedServer) -> ArchiveReader {
    let key = secret_file(dir, "reader.key", "private-reader-fixture-credential-123456");
    let settings =
        ArchiveSettings::from_section(&json!({"enabled": true, "token_file": key.to_string_lossy()})).unwrap();
    ArchiveReader::connect(&kordlet_testkit::sut::test_grant(), &settings)
        .unwrap()
        .with_base_for_tests(&server.url())
}

fn query() -> ListQuery {
    ListQuery {
        node: Some("host-a".into()),
        provider: Some("codex".into()),
        cursor: Some("cursor-1".into()),
        limit: 3,
    }
}

fn row() -> Value {
    archive_row(1)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reader_asks_for_one_page_with_a_header_credential_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let Some(server) = PlannedServer::start(
        dir.path(),
        &json!([{"body": {"items": [row()], "next_cursor": null, "has_more": false, "total": 1}}]),
    ) else {
        return;
    };
    let reader = reader(dir.path(), &server);
    let page = reader
        .list_page(&kordlet_testkit::sut::test_grant(), query())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0]["project"], json!("/home/user/project"));
    assert_eq!(page.total, json!(1));
    let seen = server.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["method"], json!("GET"));
    assert_eq!(
        seen[0]["path"],
        json!("/v1/sessions?limit=3&node=host-a&provider=codex&cursor=cursor-1")
    );
    assert_eq!(
        seen[0]["authorization"],
        json!("Bearer private-reader-fixture-credential-123456")
    );
    assert!(
        !seen[0]["path"].as_str().unwrap().contains("private-reader"),
        "the credential is never in the URL"
    );
    assert_eq!(seen[0]["accept"], json!("application/json"));
    assert!(seen[0]["via"].is_null(), "no proxy is used");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_that_appears_in_a_title_is_redacted_before_it_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let mut titled = row();
    titled["title"] = json!("deploy with private-reader-fixture-credential-123456 now");
    let Some(server) = PlannedServer::start(dir.path(), &json!([{"body": {"items": [titled]}}])) else {
        return;
    };
    let page = reader(dir.path(), &server)
        .list_page(
            &kordlet_testkit::sut::test_grant(),
            ListQuery {
                limit: 5,
                ..ListQuery::default()
            },
        )
        .await
        .unwrap();
    assert!(
        !page.items[0].to_string().contains("private-reader-fixture"),
        "{}",
        page.items[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_an_error_status_an_oversize_answer_and_the_wrong_type_never_copy_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let plan = json!([
        {"status": 302, "redirect": "http://127.0.0.1:1/elsewhere", "raw": "PRIVATE_CONTEXT_SENTINEL"},
        {"status": 500, "raw": "PRIVATE_CONTEXT_SENTINEL"},
        {"body": {"items": []}, "pad_to": 512 * 1024 + 1},
        {"content_type": "text/html", "raw": "PRIVATE_CONTEXT_SENTINEL"},
        {"raw": "PRIVATE_CONTEXT_SENTINEL"},
        {"body": ["not", "an", "object"]},
        {"status": 204, "raw": ""},
    ]);
    let Some(server) = PlannedServer::start(dir.path(), &plan) else {
        return;
    };
    let reader = reader(dir.path(), &server);
    for n in 0..7 {
        let error = reader
            .list_page(
                &kordlet_testkit::sut::test_grant(),
                ListQuery {
                    limit: 5,
                    ..ListQuery::default()
                },
            )
            .await
            .expect_err(&format!("answer {n}"));
        let text = format!("{error} {error:?}");
        assert!(!text.contains("PRIVATE_CONTEXT_SENTINEL"), "{text}");
        assert!(!text.contains("private-reader"), "{text}");
    }
    assert_eq!(
        server.requests().len(),
        7,
        "a redirect is never followed and nothing is retried"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_that_does_not_validate_does_not_stop_its_neighbours_and_the_page_limit_is_checked_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut broken = row();
    broken["project"] = json!("");
    let Some(server) = PlannedServer::start(
        dir.path(),
        &json!([{"body": {"items": [broken, row()], "has_more": false}}]),
    ) else {
        return;
    };
    let reader = reader(dir.path(), &server);
    let g = kordlet_testkit::sut::test_grant();
    for limit in [0, 101] {
        assert!(
            reader
                .list_page(
                    &g,
                    ListQuery {
                        limit,
                        ..ListQuery::default()
                    }
                )
                .await
                .is_err()
        );
    }
    assert_eq!(
        server.requests().len(),
        0,
        "a bad query is refused before anything is sent"
    );
    let page = reader
        .list_page(
            &g,
            ListQuery {
                limit: 2,
                ..ListQuery::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
}

#[test]
fn a_credential_file_that_is_missing_or_readable_by_others_means_no_reader() {
    let dir = tempfile::tempdir().unwrap();
    let g = kordlet_testkit::sut::test_grant();
    let missing = ArchiveSettings::from_section(
        &json!({"enabled": true, "token_file": dir.path().join("absent.key").to_string_lossy()}),
    )
    .unwrap();
    assert!(ArchiveReader::connect(&g, &missing).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key = secret_file(dir.path(), "reader.key", "private-reader-fixture-credential-123456");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let loose =
            ArchiveSettings::from_section(&json!({"enabled": true, "token_file": key.to_string_lossy()})).unwrap();
        let error = ArchiveReader::connect(&g, &loose).unwrap_err();
        assert!(
            !format!("{error:?}").contains(&key.to_string_lossy().to_string()),
            "no path in the error"
        );
    }
}
