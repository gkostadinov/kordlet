//! v1's `/api/v1/auth/*` routes over HTTP: owner-only enrolment, the session cookie that never appears in a body,
//! login and logout, device management, the throttle and the unknown-route answer (`tests/test_auth.py`'s HTTP
//! test, extended to every route).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::http::Method;
use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_net::client::{Request, Response};
use kordlet_net::{Client, NetPolicy};
use kordlet_secrets::Secret;
use kordlet_testkit::soft_passkey::{Alg, Ceremony, SoftPasskey};
use kordlet_types::{Clock, TsUs};
use serde_json::{Value, json};

const RP_ID: &str = "example.com";
const ORIGIN: &str = "https://app.example.com";
const ADMIN: &str = "admin-token-for-route-tests-0123456789abcdef";

struct Fixed(AtomicI64);

impl Clock for Fixed {
    fn now(&self) -> TsUs {
        TsUs(self.0.load(Ordering::SeqCst))
    }
    fn monotonic_us(&self) -> u64 {
        u64::try_from(self.0.load(Ordering::SeqCst)).unwrap_or(0)
    }
    fn continuous_us(&self) -> u64 {
        self.monotonic_us()
    }
}

struct Server {
    _dir: tempfile::TempDir,
    _controller_dir: tempfile::TempDir,
    base: String,
    client: Client,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(Fixed(AtomicI64::new(1_800_000_000 * TsUs::SECOND)));
        let mut opts = OpenOpts::new(clock.clone());
        opts.reserve_bytes = 4096;
        opts.indexes = kordlet_domain::indexes();
        let journal = Journal::open(dir.path(), opts).unwrap();
        let settings = AuthSettings::new(&AuthConfig {
            rp_id: RP_ID.into(),
            origin: ORIGIN.into(),
            ..AuthConfig::default()
        })
        .unwrap();
        let tokens = Tokens {
            admin: Some(Secret::from_string(ADMIN.into())),
            ..Tokens::default()
        };
        let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
        // The auth routes never reach the controller; it runs on a journal of its own so the events of the
        // authentication tests stay the only ones in theirs.
        let controller_dir = tempfile::tempdir().unwrap();
        let mut controller_opts = OpenOpts::new(clock.clone());
        controller_opts.reserve_bytes = 4096;
        controller_opts.indexes = kordlet_domain::indexes();
        let controller_journal = Journal::open(controller_dir.path(), controller_opts).unwrap();
        let state = AppState {
            controller: kordlet_testkit::sut::start_controller(controller_journal, clock),
            journal,
            auth,
            cfg: Arc::new(ApiConfig::default()),
            v1_classify: None,
            services: Default::default(),
        };
        let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::auth::routes()]);
        let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
        let addr = public.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let listeners = kordlet_api::server::Listeners { public, worker: None };
        let task = tokio::spawn(kordlet_api::server::serve(app, listeners, async move {
            let _ = stopped.await;
        }));
        Server {
            _dir: dir,
            _controller_dir: controller_dir,
            base: format!("http://{addr}"),
            client: Client::new(NetPolicy::new().allow_http("127.0.0.1", Some(addr.port()))),
            stop: Some(stop),
            task: Some(task),
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>, auth: Cred) -> Response {
        let mut request = Request::new(method, &format!("{}{path}", self.base)).unwrap();
        match auth {
            Cred::None => {}
            Cred::Bearer(token) => request = request.header("authorization", &format!("Bearer {token}")).unwrap(),
            Cred::Cookie(cookie) => request = request.header("cookie", &cookie).unwrap(),
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.client
            .send(&kordlet_testkit::sut::test_grant(), request)
            .await
            .unwrap()
    }

    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.unwrap().unwrap();
        }
    }
}

#[derive(Clone)]
enum Cred {
    None,
    Bearer(&'static str),
    Cookie(String),
}

fn body(r: &Response) -> Value {
    r.json().unwrap()
}

fn set_cookie(r: &Response) -> String {
    r.headers["set-cookie"].to_str().unwrap().to_string()
}

#[tokio::test]
async fn enrolment_is_owner_only_and_the_cookie_secret_stays_out_of_json() {
    let server = Server::start().await;
    let status = server.call(Method::GET, "/api/v1/auth/status", None, Cred::None).await;
    assert_eq!(
        body(&status),
        json!({"passkeys_enabled": true, "passkeys_registered": 0, "authenticated": false})
    );
    let denied = server
        .call(
            Method::POST,
            "/api/v1/auth/register/begin",
            Some(json!({"name": "Denied"})),
            Cred::None,
        )
        .await;
    assert_eq!(denied.status.as_u16(), 403);
    let begin = server
        .call(
            Method::POST,
            "/api/v1/auth/register/begin",
            Some(json!({"name": "HTTP test"})),
            Cred::Bearer(ADMIN),
        )
        .await;
    let begin = body(&begin);
    let mut key = SoftPasskey::new(Alg::Es256, "http");
    let credential = key.registration(
        begin["publicKey"]["challenge"].as_str().unwrap(),
        &Ceremony::new(RP_ID, ORIGIN),
    );
    let done = server
        .call(
            Method::POST,
            "/api/v1/auth/register/complete",
            Some(json!({"challenge_id": begin["challenge_id"], "credential": credential})),
            Cred::Bearer(ADMIN),
        )
        .await;
    assert_eq!(done.status.as_u16(), 200);
    let data = body(&done);
    assert_eq!(data, json!({"ok": true, "authenticated": true}));
    let set = set_cookie(&done);
    for attribute in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/", "Max-Age=2592000"] {
        assert!(set.contains(attribute), "{set}");
    }
    let cookie = set.split(';').next().unwrap().to_string();
    let token = cookie.split_once('=').unwrap().1;
    assert!(!String::from_utf8_lossy(&done.body).contains(token));

    let devices = server
        .call(Method::GET, "/api/v1/auth/devices", None, Cred::Cookie(cookie.clone()))
        .await;
    assert_eq!(devices.status.as_u16(), 200);
    let devices = body(&devices);
    assert_eq!(devices["passkeys"][0]["name"], json!("HTTP test"));
    assert_eq!(devices["sessions"][0]["current"], json!(true));

    let logout = server
        .call(
            Method::POST,
            "/api/v1/auth/logout",
            Some(json!({})),
            Cred::Cookie(cookie.clone()),
        )
        .await;
    assert!(set_cookie(&logout).contains("Max-Age=0"));
    let after = server
        .call(Method::GET, "/api/v1/auth/devices", None, Cred::Cookie(cookie))
        .await;
    assert_eq!(after.status.as_u16(), 403);

    // Sign in again with the passkey, then revoke it as the owner.
    let begin = body(
        &server
            .call(Method::POST, "/api/v1/auth/login/begin", Some(json!({})), Cred::None)
            .await,
    );
    let assertion = key.assertion(
        begin["publicKey"]["challenge"].as_str().unwrap(),
        &Ceremony::new(RP_ID, ORIGIN),
    );
    let login = server
        .call(
            Method::POST,
            "/api/v1/auth/login/complete",
            Some(json!({"challenge_id": begin["challenge_id"], "credential": assertion})),
            Cred::None,
        )
        .await;
    assert_eq!(body(&login), json!({"ok": true, "authenticated": true}));
    let cookie = set_cookie(&login).split(';').next().unwrap().to_string();
    let status = body(
        &server
            .call(Method::GET, "/api/v1/auth/status", None, Cred::Cookie(cookie.clone()))
            .await,
    );
    assert_eq!(status["authenticated"], json!(true));
    let path = format!("/api/v1/auth/passkeys/{}", key.credential_id_b64());
    let revoked = server
        .call(Method::DELETE, &path, None, Cred::Cookie(cookie.clone()))
        .await;
    assert_eq!(body(&revoked), json!({"ok": true}));
    let status = body(
        &server
            .call(Method::GET, "/api/v1/auth/status", None, Cred::Cookie(cookie))
            .await,
    );
    assert_eq!(
        status,
        json!({"passkeys_enabled": true, "passkeys_registered": 0, "authenticated": false})
    );
    server.stop().await;
}

#[tokio::test]
async fn errors_follow_v1() {
    let server = Server::start().await;
    let r = server
        .call(Method::POST, "/api/v1/auth/login/begin", Some(json!({})), Cred::None)
        .await;
    assert_eq!(r.status.as_u16(), 400);
    assert_eq!(
        body(&r),
        json!({"error": "No passkey has been enrolled by an administrator"})
    );
    let r = server
        .call(Method::GET, "/api/v1/auth/nothing", None, Cred::Bearer(ADMIN))
        .await;
    assert_eq!(r.status.as_u16(), 404);
    assert_eq!(body(&r), json!({"error": "Unknown authentication route"}));
    let r = server.call(Method::GET, "/api/v1/auth/nothing", None, Cred::None).await;
    assert_eq!(r.status.as_u16(), 403);
    assert_eq!(body(&r), json!({"error": "Authentication required"}));
    let r = server
        .call(
            Method::DELETE,
            "/api/v1/auth/sessions/unknown",
            None,
            Cred::Bearer(ADMIN),
        )
        .await;
    assert_eq!(body(&r), json!({"ok": true}));
    server.stop().await;
}

#[tokio::test]
async fn attempts_are_throttled_per_address_and_action_but_status_is_not() {
    let server = Server::start().await;
    for _ in 0..12 {
        let r = server
            .call(Method::POST, "/api/v1/auth/login/begin", Some(json!({})), Cred::None)
            .await;
        assert_eq!(r.status.as_u16(), 400);
    }
    let r = server
        .call(Method::POST, "/api/v1/auth/login/begin", Some(json!({})), Cred::None)
        .await;
    assert_eq!(r.status.as_u16(), 429);
    assert_eq!(r.headers["retry-after"], "60");
    assert_eq!(
        body(&r),
        json!({"error": "Too many authentication attempts; retry later"})
    );
    // Another action has its own budget, and status is never throttled.
    let r = server
        .call(Method::POST, "/api/v1/auth/logout", Some(json!({})), Cred::None)
        .await;
    assert_eq!(r.status.as_u16(), 200);
    for _ in 0..20 {
        let r = server.call(Method::GET, "/api/v1/auth/status", None, Cred::None).await;
        assert_eq!(r.status.as_u16(), 200);
    }
    server.stop().await;
}
