//! P10-01: the stream's viewer is checked while the stream runs, not only when it opens. A session revoked, logged
//! out or expired since gets `session.ended` and the stream ends; a live one keeps receiving patches.

mod p1_15_support;

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use kordlet_api::state::AppState;
use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::{Actor, Command, Submission};
use p1_15_support::{Rig, cookie, rig};
use serde_json::json;

async fn open(router: &Router, cookie: &str) -> http::Response<Body> {
    let mut request = Request::builder()
        .method("GET")
        .uri("/api/v2/stream")
        .header("host", "localhost:8788")
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    router.clone().oneshot_ok(request).await
}

trait Oneshot {
    async fn oneshot_ok(self, request: Request<Body>) -> http::Response<Body>;
}

impl Oneshot for Router {
    async fn oneshot_ok(self, request: Request<Body>) -> http::Response<Body> {
        use tower::ServiceExt as _;
        self.oneshot(request).await.unwrap()
    }
}

/// Commits one event on the controller.
async fn commit(state: &AppState, n: u32) {
    state
        .controller
        .submit(Submission::new(
            Command::System(SystemCmd::PollerSetting {
                key: format!("github:viewer-test-{n}"),
                data: json!(n),
            }),
            Actor::new("owner"),
        ))
        .await
        .unwrap();
}

/// What the stream sends until it ends or `stop` holds (at most 10 s).
async fn read_until(body: &mut Body, stop: impl Fn(&str) -> bool) -> (String, bool) {
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !stop(&text) {
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(chunk))) => {
                if let Some(bytes) = chunk.data_ref() {
                    text.push_str(&String::from_utf8_lossy(bytes));
                }
            }
            Ok(None) | Ok(Some(Err(_))) => return (text, true),
            Err(_) => return (text, false),
        }
    }
    (text, false)
}

async fn session(r: &Rig) -> String {
    cookie(&r.auth.open_session("test-key").await.unwrap())
}

async fn stream_ends_after(r: &Rig, end: impl AsyncFnOnce(&Rig, &str)) {
    let state = r.state();
    let router = app(state.clone(), Vec::new());
    let cookie = session(r).await;
    let response = open(&router, &cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    // While the session lives, patches arrive: every event of the commit, up to the journal's head.
    commit(&state, 1).await;
    let head = state
        .controller
        .journal()
        .readers()
        .head()
        .unwrap()
        .map_or(0, |c| c.seq);
    let last = format!("id: {head}\n");
    let (text, ended) = read_until(&mut body, |t| t.contains(&last)).await;
    assert!(!ended && text.contains(&last), "{text}");
    end(r, &cookie).await;
    // Idle, with no patch to send, the stream still notices within its look interval: it says why and ends, and a
    // patch committed after that is never sent.
    let (text, ended) = read_until(&mut body, |_| false).await;
    commit(&state, 2).await;
    assert!(ended, "the stream ended: {text}");
    assert!(text.contains("event: session.ended"), "{text}");
    assert!(text.contains("\"code\":\"session_ended\""), "{text}");
    assert_eq!(
        text.matches("id: ").count(),
        0,
        "no patch after the session ended: {text}"
    );
    // A reconnect is refused.
    assert_eq!(open(&router, &cookie).await.status(), StatusCode::FORBIDDEN);
}

// The stream's looks read the stored session without refreshing it: a session idle for minutes keeps the last_seen
// of its last request, however long its stream stays open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_streams_looks_never_refresh_last_seen() {
    let r = rig();
    let state = r.state();
    let router = app(state.clone(), Vec::new());
    let cookie = session(&r).await;
    let seen = || async { r.auth.devices(&cookie).await.unwrap()["sessions"][0]["last_seen"].clone() };
    let before = seen().await;
    let response = open(&router, &cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    r.clock.advance_secs(120);
    // Several looks (one a second), and a patch.
    tokio::time::sleep(kordlet_api::v2::stream::RECHECK * 3).await;
    commit(&state, 1).await;
    let (text, ended) = read_until(&mut body, |t| t.contains("id: ")).await;
    assert!(!ended && text.contains("id: "), "the session lives: {text}");
    assert_eq!(seen().await, before, "the stream refreshed nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_logged_out_session_ends_its_stream() {
    let r = rig();
    stream_ends_after(&r, async |r, cookie| {
        r.auth.logout(cookie).await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_session_ends_its_stream() {
    let r = rig();
    stream_ends_after(&r, async |r, _| {
        r.clock.advance_secs(r.auth.session_seconds() + 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_session_ends_its_stream_without_any_patch() {
    let r = rig();
    stream_ends_after(&r, async |r, cookie| {
        let devices = r.auth.devices(cookie).await.unwrap();
        let id = devices["sessions"][0]["id"].as_str().unwrap().to_string();
        r.auth.revoke_session(&id).await.unwrap();
    })
    .await;
}
