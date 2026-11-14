//! The assembled server: roles, v1's origin check, security headers, the error mapping, the unrouted answer, the
//! embedded assets, and serving on a listener from `kordlet_net::listen`.

mod p1_15_support;

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::routing::get;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::auth::identity::{Identity, token_hash};
use kordlet_api::errors::ApiError;
use kordlet_api::server::{Listeners, V1Json, app, serve};
use kordlet_api::state::AppState;
use p1_15_support::{ADMIN, BRAIN, ORIGIN, WORKER, cookie, rig};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A test route that reports who called.
fn whoami() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/whoami",
            get(|caller: Identity| async move {
                axum::Json(json!({"role": caller.role.as_str(), "name": caller.name}))
            }),
        )
        .route(
            "/api/v1/echo",
            axum::routing::post(|_: Identity, V1Json(body): V1Json| async move { axum::Json(Value::Object(body)) }),
        )
        .route(
            "/api/v1/conflict",
            get(|| async { Err::<(), ApiError>(ApiError::Conflict("Run is busy".into())) }),
        )
}

struct Reply {
    status: StatusCode,
    headers: http::HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

async fn call(router: &Router, request: Request<Body>) -> Reply {
    let mut request = request;
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    Reply { status, headers, body }
}

fn get_req(path: &str) -> http::request::Builder {
    Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "localhost:8788")
}

#[tokio::test]
async fn roles_follow_v1() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    let who = |auth: Option<&str>| {
        let mut b = get_req("/api/v1/whoami");
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        b.body(Body::empty()).unwrap()
    };
    let r = call(&router, who(None)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json(), json!({"error": "Authentication required"}));
    assert_eq!(
        call(&router, who(Some(&format!("Bearer {ADMIN}")))).await.json()["role"],
        json!("admin")
    );
    let worker = call(&router, who(Some(&format!("Bearer {WORKER}")))).await.json();
    assert_eq!(worker, json!({"role": "worker", "name": "worker-1"}));
    let brain = call(&router, who(Some(&format!("Bearer {BRAIN}")))).await.json();
    assert_eq!(brain, json!({"role": "brain", "name": "planner"}));
    assert_eq!(rig.auth.brain("planner").unwrap().0, ["runs:read".to_string()]);
    for bad in [
        "Bearer wrong",
        "Basic abc",
        "bearer x",
        &format!("Bearer {}", "x".repeat(9000)),
    ] {
        assert_eq!(
            call(&router, who(Some(bad))).await.status,
            StatusCode::FORBIDDEN,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn nodes_authenticate_by_credential_hash_and_revocation_wins() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    let node_token = "node-token-for-api-tests-0123456789abcdef";
    rig.put_node("worker-2", &token_hash(node_token), false);
    rig.put_node("worker-3", &token_hash("revoked-node-token-0123456789abcdef"), true);
    let who = |token: &str| {
        get_req("/api/v1/whoami")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        call(&router, who(node_token)).await.json(),
        json!({"role": "worker", "name": "worker-2"})
    );
    let revoked = call(&router, who("revoked-node-token-0123456789abcdef")).await;
    assert_eq!(revoked.json(), json!({"error": "Authentication required"}));
    // A configured worker token stops working once its node is revoked.
    rig.put_node("worker-1", "", true);
    let r = call(&router, who(WORKER)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json(), json!({"error": "Node credential revoked"}));
}

#[tokio::test]
async fn session_cookie_counts_only_without_an_authorization_header() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    let token = rig.auth.open_session("key").await.unwrap();
    let r = call(
        &router,
        get_req("/api/v1/whoami")
            .header("cookie", cookie(&token))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.json()["role"], json!("admin"));
    let r = call(
        &router,
        get_req("/api/v1/whoami")
            .header("cookie", cookie(&token))
            .header("authorization", "Bearer wrong")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn origin_must_agree_with_host_and_with_the_workspace() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    let with_origin = |origin: &str, host: &str| {
        Request::builder()
            .uri("/api/v1/whoami")
            .header("host", host)
            .header("origin", origin)
            .header("authorization", format!("Bearer {ADMIN}"))
            .body(Body::empty())
            .unwrap()
    };
    let r = call(&router, with_origin("https://attacker.invalid", "localhost:8788")).await;
    assert_eq!(r.json(), json!({"error": "Cross-origin access denied"}));
    let r = call(&router, with_origin("https://localhost:8788", "localhost:8788")).await;
    assert_eq!(r.json(), json!({"error": "Origin does not match this workspace"}));
    assert_eq!(
        call(&router, with_origin(ORIGIN, "localhost:8788")).await.status,
        StatusCode::OK
    );
    // Even static files and unrouted paths are checked first.
    let r = call(&router, with_origin("https://attacker.invalid", "localhost:8788")).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Without passkeys, only the host rule applies.
    let off = p1_15_support::rig_with(kordlet_api::auth::identity::AuthSettings::disabled());
    let router = app(off.state(), vec![whoami()]);
    assert_eq!(
        call(&router, with_origin("http://anything:1", "anything:1"))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        call(&router, with_origin("http://other:1", "anything:1")).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn v2_state_changes_require_the_exact_origin() {
    let rig = rig();
    let mut headers = http::HeaderMap::new();
    headers.insert("host", "localhost:8788".parse().unwrap());
    assert!(rig.auth.require_exact_origin(&headers).is_err());
    headers.insert("origin", ORIGIN.parse().unwrap());
    rig.auth.require_exact_origin(&headers).unwrap();
    headers.insert("origin", "http://localhost:9999".parse().unwrap());
    assert!(rig.auth.require_exact_origin(&headers).is_err());
}

#[tokio::test]
async fn unrouted_paths_and_methods_need_authentication_then_say_unknown_route() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    let r = call(&router, get_req("/api/v1/nothing").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let admin = |method: &str, path: &str| {
        Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {ADMIN}"))
            .body(Body::empty())
            .unwrap()
    };
    for (method, path) in [
        ("GET", "/api/v1/nothing"),
        ("DELETE", "/api/v1/whoami"),
        ("GET", "/other"),
    ] {
        let r = call(&router, admin(method, path)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(r.json(), json!({"error": "Unknown route"}));
    }
    let r = call(&router, admin("GET", "/api/v1/conflict")).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(
        r.body, br#"{"error": "Run is busy"}"#,
        "bodies are written as Python writes them"
    );
}

#[tokio::test]
async fn every_reply_carries_v1s_security_headers() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    for request in [
        get_req("/").body(Body::empty()).unwrap(),
        get_req("/api/v1/nothing").body(Body::empty()).unwrap(),
        get_req("/api/v1/whoami")
            .header("authorization", format!("Bearer {ADMIN}"))
            .body(Body::empty())
            .unwrap(),
    ] {
        let r = call(&router, request).await;
        assert_eq!(r.headers["cache-control"], "no-store");
        assert_eq!(r.headers["x-content-type-options"], "nosniff");
        assert_eq!(r.headers["referrer-policy"], "no-referrer");
        assert_eq!(r.headers["content-security-policy"], kordlet_api::headers::CSP);
    }
}

#[tokio::test]
async fn request_bodies_follow_v1_rules() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    let post = |content_type: &str, body: &'static str| {
        Request::builder()
            .method("POST")
            .uri("/api/v1/echo")
            .header("authorization", format!("Bearer {ADMIN}"))
            .header("content-type", content_type)
            .header("content-length", body.len().to_string())
            .body(Body::from(body))
            .unwrap()
    };
    let r = call(&router, post("application/json", "{\"a\": 1}")).await;
    assert_eq!(r.json(), json!({"a": 1}));
    let r = call(&router, post("text/plain", "{}")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json(), json!({"error": "Content-Type must be application/json"}));
    let r = call(&router, post("application/json", "[1]")).await;
    assert_eq!(r.json(), json!({"error": "Body must be a JSON object"}));
}

#[tokio::test]
async fn static_assets_are_served_at_v1_paths_without_authentication() {
    let rig = rig();
    let router = app(rig.state(), Vec::new());
    let index = std::fs::read(repo_root().join("swarmhub/static/hub/index.html")).unwrap();
    for path in ["/", "/index.html", "/hub", "/hub/"] {
        let r = call(&router, get_req(path).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(r.headers["content-type"], "text/html; charset=utf-8");
        assert_eq!(r.body, index);
    }
    let r = call(&router, get_req("/hub/app.js").body(Body::empty()).unwrap()).await;
    assert_eq!(r.headers["content-type"], "text/javascript; charset=utf-8");
    assert_eq!(
        r.body,
        std::fs::read(repo_root().join("swarmhub/static/hub/app.js")).unwrap()
    );
    let r = call(
        &router,
        get_req("/fonts/InterVariable.woff2").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.headers["content-type"], "font/woff2");
    for path in ["/hub/missing.js", "/hub/../auth.py", "/hub/sub/app.js", "/hub/App.js"] {
        let r = call(&router, get_req(path).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(r.json(), json!({"error": "Unknown route"}));
    }
}

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // The same names build.rs leaves out: hidden files, installed packages and tests.
        if name.starts_with('.')
            || matches!(
                name.as_str(),
                "node_modules" | "tests" | "test-results" | "playwright-report"
            )
            || name.ends_with(".test.js")
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk(&path, root, out);
        } else {
            let rel = path.strip_prefix(root).unwrap();
            out.push(
                rel.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
}

#[test]
fn the_asset_list_equals_the_directory() {
    let root = repo_root().canonicalize().unwrap();
    let mut on_disk = Vec::new();
    for dir in ["swarmhub/static", "web"] {
        if root.join(dir).is_dir() {
            walk(&root.join(dir), &root, &mut on_disk);
        }
    }
    on_disk.sort();
    let listed: Vec<String> = kordlet_api::assets::ASSETS
        .iter()
        .map(|(p, _)| (*p).to_string())
        .collect();
    assert_eq!(listed, on_disk);
    for (path, bytes) in kordlet_api::assets::ASSETS {
        assert_eq!(*bytes, std::fs::read(root.join(path)).unwrap().as_slice(), "{path}");
    }
}

#[tokio::test]
async fn serves_on_a_listener_from_kordlet_net() {
    let rig = rig();
    let router = app(rig.state(), vec![whoami()]);
    let public =
        kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), kordlet_net::NetPolicy::new()).unwrap();
    let addr = public.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(router, Listeners { public, worker: None }, async move {
        let _ = stopped.await;
    }));
    let grant = kordlet_testkit::sut::test_grant();
    let client = kordlet_net::Client::new(kordlet_net::NetPolicy::new().allow_http("127.0.0.1", Some(addr.port())));
    let request = kordlet_net::client::Request::get(&format!("http://{addr}/api/v1/whoami"))
        .unwrap()
        .header("authorization", &format!("Bearer {ADMIN}"))
        .unwrap();
    let response = client.send(&grant, request).await.unwrap();
    let body: Value = response.json().unwrap();
    assert_eq!(body["role"], json!("admin"));
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}
