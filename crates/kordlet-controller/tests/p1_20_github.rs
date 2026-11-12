//! P1-20: forge metadata against the test kit's fake forge and a recording loopback server.
//!
//! The direct reads go over a real loopback connection through the network boundary's client; the `gh` reads run the
//! test kit's `gh` command (a script, so they run where a POSIX shebang does).

mod p1_20_support;

use std::sync::Arc;

use kordlet_controller::github::{ForgeErrorKind, ForgeIo, GitHubApi, GitHubService, NetHttp, SERVICE};
use kordlet_domain::Rejection;
use kordlet_domain::config::Config as DomainConfig;
use kordlet_domain::view::MemView;
use kordlet_net::NetPolicy;
use kordlet_proc::run::SystemRunner;
use kordlet_testkit::fake_endpoint::{ForgeServer, basic_spec};
use p1_20_support::*;
use serde_json::{Value, json};

const H0: &str = "1111111111111111111111111111111111111111";
const H1: &str = "2222222222222222222222222222222222222222";
const H2: &str = "3333333333333333333333333333333333333333";

fn spec() -> Value {
    let mut spec = basic_spec("acme/demo", "main", H0);
    let repo = &mut spec["repos"]["acme/demo"];
    repo["branches"]["release/1"] = json!({"sha": H1, "protected": false});
    repo["branches"]["codex/kordlet/run-1"] = json!({"sha": H2, "protected": false});
    repo["commits"][H1] = json!({"parents": [H0], "tree": "t1"});
    repo["commits"][H2] = json!({"parents": [H0], "tree": "t2"});
    spec
}

fn forge(dir: &std::path::Path) -> Option<ForgeServer> {
    if !have_python() {
        eprintln!("python is not available; skipping");
        return None;
    }
    match ForgeServer::start(dir, &spec()) {
        Ok(forge) => Some(forge),
        Err(error) => {
            eprintln!("the fake forge did not start ({error}); skipping");
            None
        }
    }
}

/// The reads of `acme/demo` over HTTP, as a project with a token file makes them, with the forge as the API.
fn direct(forge_url: &str, dir: &std::path::Path) -> GitHubApi {
    let key = secret_file(dir, "github.key", "fixture-private-token-123456789");
    let io = Arc::new(ForgeIo::with(
        Arc::new(NetHttp::new(NetPolicy::new())),
        Arc::new(SystemRunner),
        dir.to_path_buf(),
        forge_url,
    ));
    GitHubApi::new(
        &json!({"github_repo": "acme/demo", "github_token_file": key.to_string_lossy()}),
        io,
        kordlet_testkit::sut::test_grant(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_direct_read_asks_with_a_bearer_credential_and_the_api_headers_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let Some(server) = PlannedServer::start(
        dir.path(),
        &json!([{"body": [{"name": "main", "protected": true}]}, {"body": {"default_branch": "main"}}]),
    ) else {
        return;
    };
    let api = direct(&server.url(), dir.path());
    let listing = api.branches().await;
    assert_eq!(listing["branches"], json!([{"name": "main", "protected": true}]));
    assert_eq!(listing["default_branch"], json!("main"));
    let seen = server.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0]["path"], json!("/repos/acme/demo/branches?per_page=100&page=1"));
    assert_eq!(seen[1]["path"], json!("/repos/acme/demo"));
    for request in &seen {
        assert_eq!(request["method"], json!("GET"));
        assert_eq!(
            request["authorization"],
            json!("Bearer fixture-private-token-123456789")
        );
        assert_eq!(request["accept"], json!("application/vnd.github+json"));
        assert_eq!(request["api_version"], json!("2022-11-28"));
        assert!(!request["path"].as_str().unwrap().contains("fixture-private-token"));
    }
    assert!(!listing.to_string().contains("fixture-private-token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_a_server_error_and_an_answer_over_a_megabyte_are_unavailable_and_a_404_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let Some(server) = PlannedServer::start(
        dir.path(),
        &json!([
            {"status": 302, "redirect": "http://127.0.0.1:1/elsewhere", "raw": "PRIVATE-BODY"},
            {"status": 500, "raw": "PRIVATE-BODY"},
            {"body": [], "pad_to": 1024 * 1024 + 10},
            {"status": 404, "body": {"message": "Not Found"}},
            {"raw": "not json"},
        ]),
    ) else {
        return;
    };
    let api = direct(&server.url(), dir.path());
    let kinds: Vec<(ForgeErrorKind, String)> = {
        let mut out = Vec::new();
        for _ in 0..5 {
            let error = api.read("").await.expect_err("an error");
            out.push((error.kind, error.to_string()));
        }
        out
    };
    let unavailable = ForgeErrorKind::Unavailable;
    assert_eq!(kinds[0].0, unavailable, "a redirect is never followed");
    assert_eq!(kinds[1].0, unavailable);
    assert_eq!(kinds[2].0, unavailable);
    assert_eq!(kinds[2].1, "GitHub metadata exceeded the response limit");
    assert_eq!(kinds[3].0, ForgeErrorKind::NotFound);
    assert_eq!(kinds[4].0, unavailable);
    for (_, text) in &kinds {
        assert!(!text.contains("PRIVATE-BODY") && !text.contains("127.0.0.1"), "{text}");
    }
    assert_eq!(server.requests().len(), 5, "nothing is retried");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_forge_lists_branches_proves_merges_and_is_never_written_to() {
    let dir = tempfile::tempdir().unwrap();
    let Some(forge) = forge(dir.path()) else { return };
    let api = direct(&forge.url(), dir.path());
    let listing = api.branches().await;
    assert_eq!(listing["available"], json!(true), "{listing}");
    assert_eq!(listing["default_branch"], json!("main"));
    let mut names: Vec<&str> = listing["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, vec!["codex/kordlet/run-1", "main", "release/1"]);
    let main = listing["branches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == json!("main"))
        .unwrap();
    assert_eq!(main["protected"], json!(true));
    // A commit GitHub never saw is not a lost login.
    let unseen = "9999999999999999999999999999999999999999";
    let error = api.read(&format!("/compare/{unseen}...main")).await.unwrap_err();
    assert_eq!(error.kind, ForgeErrorKind::NotFound);
    // A direct push is proven by a comparison that is ahead or identical and not behind.
    assert!(
        api.pushed_branch("release/1", H0).await.is_ok(),
        "the tested head is an ancestor of the destination"
    );
    assert_eq!(
        api.pushed_branch("release/1", H2).await.unwrap_err().kind,
        ForgeErrorKind::Unavailable
    );
    // A pull request is proven by what GitHub says about it.
    let created = forge.api(
        &[
            "--hostname",
            "github.com",
            "--method",
            "POST",
            "--input",
            "-",
            "repos/acme/demo/pulls",
        ],
        Some(&json!({"head": "codex/kordlet/run-1", "base": "main", "title": "Change"}).to_string()),
    );
    assert_eq!(created.code, 0, "{}", created.stdout);
    assert_eq!(
        api.merged_pull_request(1, "main", H2).await.unwrap_err().kind,
        ForgeErrorKind::Unavailable,
        "not merged yet"
    );
    let merged = forge.api(
        &[
            "--hostname",
            "github.com",
            "--method",
            "PUT",
            "--input",
            "-",
            "repos/acme/demo/pulls/1/merge",
        ],
        Some(&json!({"sha": H2}).to_string()),
    );
    assert_eq!(merged.code, 0, "{}", merged.stdout);
    let proof = api.merged_pull_request(1, "main", H2).await.unwrap();
    assert_eq!(proof["pr_url"], json!("https://github.com/acme/demo/pull/1"));
    assert_eq!(
        api.merged_pull_request(1, "main", H1).await.unwrap_err().kind,
        ForgeErrorKind::Unavailable,
        "another head"
    );
    assert_eq!(
        api.merged_pull_request(1, "release/1", H2).await.unwrap_err().kind,
        ForgeErrorKind::Unavailable,
        "another branch"
    );
    // Reading changed nothing: the only writes the forge saw are the two the test made itself.
    let writes: Vec<String> = forge
        .mutations()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        writes,
        vec!["POST /repos/acme/demo/pulls", "PUT /repos/acme/demo/pulls/1/merge"]
    );
}

fn service(forge_url: &str, dir: &std::path::Path, config: Value) -> GitHubService {
    let io = Arc::new(ForgeIo::with(
        Arc::new(NetHttp::new(NetPolicy::new())),
        Arc::new(SystemRunner),
        dir.to_path_buf(),
        forge_url,
    ));
    GitHubService::new(
        DomainConfig::from_v1(&config),
        ManualClock::at(T0),
        kordlet_testkit::sut::test_grant(),
        io,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_services_reads_for_the_facades_answer_what_the_domain_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let Some(forge) = forge(dir.path()) else { return };
    let key = secret_file(dir.path(), "github.key", "fixture-private-token-123456789");
    let config = json!({"projects": {"demo": {"managed": true, "github_repo": "acme/demo", "github_token_file": key.to_string_lossy()}}});
    let service = service(&forge.url(), dir.path(), config);
    let view = MemView::new();
    // The branch list of a project with a token file.
    let listing = service.branches(&view, "demo").await.unwrap();
    assert_eq!(listing["default_branch"], json!("main"));
    assert_eq!(listing["branches"].as_array().unwrap().len(), 3);
    assert_eq!(
        service.branches(&view, "elsewhere").await.unwrap_err(),
        Rejection::BadRequest("Project is not enrolled".into())
    );
    // The destination read of "bring this task up to date": branch, publication pulls, and a compare.
    let reads = json!({"checkpoint": {"job_id": "job-1", "attempt": 1, "base_commit": H0},
        "target_branch": "release/1", "base_commit": H0,
        "reads": {"branch": "/branches/release%2F1",
            "pulls": "/pulls?state=all&head=acme%3Acodex%2Fkordlet%2Frun-1&base=release%2F1",
            "compare": format!("/compare/{H2}...release%2F1")}});
    let observed = service.destination_observation(&view, "demo", &reads).await.unwrap();
    assert_eq!(observed["branch"]["commit"]["sha"], json!(H1));
    assert_eq!(observed["pulls"], json!([]));
    assert_eq!(observed["compare"]["status"], json!("diverged"));
    // A head GitHub never saw is marked as missing instead of failing the read.
    let unseen = json!({"checkpoint": {}, "target_branch": "main", "base_commit": H0,
        "reads": {"branch": "/branches/main", "pulls": "/pulls?state=all",
        "compare": "/compare/9999999999999999999999999999999999999999...main"}});
    let observed = service.destination_observation(&view, "demo", &unseen).await.unwrap();
    assert_eq!(observed["compare_missing"], json!(true));
    // The publication read: an open pull request is read together with its destination branch.
    let created = forge.api(
        &[
            "--hostname",
            "github.com",
            "--method",
            "POST",
            "--input",
            "-",
            "repos/acme/demo/pulls",
        ],
        Some(&json!({"head": "codex/kordlet/run-1", "base": "main", "title": "Change"}).to_string()),
    );
    assert_eq!(created.code, 0);
    let request = json!({"pull_path": "/pulls/1", "branch_path": "/branches/main", "expected": {"repo": "acme/demo"}});
    let observation = service.reconcile_observation(&view, "demo", &request).await.unwrap();
    assert_eq!(observation["pull"]["number"], json!(1));
    assert_eq!(observation["branch"]["name"], json!("main"));
    assert_eq!(observation["observed_at"], json!(1_767_225_600.0));
    assert!(
        forge.mutations().len() == 1,
        "only the pull request the test created: {:?}",
        forge.mutations()
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_read_goes_through_the_owners_gh_with_a_fixed_argv_and_the_setup_preview_works() {
    let dir = tempfile::tempdir().unwrap();
    let Some(forge) = forge(dir.path()) else { return };
    use kordlet_controller::github::setup_cli;
    let gh = forge.gh().to_string_lossy().to_string();
    let io = Arc::new(ForgeIo::new(dir.path().to_path_buf()));
    let api = GitHubApi::new(
        &json!({"github_repo": "acme/demo", "github_cli": gh}),
        io,
        kordlet_testkit::sut::test_grant(),
    );
    let listing = api.branches().await;
    assert_eq!(listing["available"], json!(true), "{listing}");
    assert_eq!(listing["default_branch"], json!("main"));
    assert_eq!(
        api.read(&format!("/compare/{}...main", "9".repeat(40)))
            .await
            .unwrap_err()
            .kind,
        ForgeErrorKind::NotFound
    );
    // Project setup reads the same repository through the configured command.
    let config = json!({"project_management": {"github_cli": gh}});
    assert_eq!(
        setup_cli(&DomainConfig::from_v1(&config)).map(|p| p.to_string_lossy().to_string()),
        Some(gh.clone())
    );
    let service = GitHubService::new(
        DomainConfig::from_v1(&config),
        ManualClock::at(T0),
        kordlet_testkit::sut::test_grant(),
        Arc::new(ForgeIo::new(dir.path().to_path_buf())),
    );
    let preview = service.preview_repo(&json!("acme/demo")).await.unwrap();
    assert_eq!(preview["available"], json!(true), "{preview}");
    assert_eq!(preview["github_repo"], json!("acme/demo"));
    assert_eq!(preview["default_branch"], json!("main"));
    assert_eq!(preview["source"], json!("github_cli"));
    assert_eq!(preview["branches"].as_array().unwrap().len(), 3);
    let unknown = service.preview_repo(&json!("acme/missing")).await.unwrap();
    assert_eq!(unknown["available"], json!(false));
    assert_eq!(forge.mutations().len(), 0, "a preview never writes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_service_is_registered_and_reads_nothing_until_a_facade_asks() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let handle = start(journal, clock, json!({"projects": {}}));
    let state = handle.service_state(SERVICE).expect("the forge service is registered");
    let service = state.downcast::<GitHubService>().expect("its state is the service");
    let unknown = service.branches(&MemView::new(), "unknown").await.unwrap_err();
    assert_eq!(unknown, Rejection::BadRequest("Project is not enrolled".into()));
}
