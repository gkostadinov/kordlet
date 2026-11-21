//! P8-01: the owner creates standing grants. "Always allow this on this target" is offered only from the second
//! identical tier 2 acceptance and covers that effect type on those targets; a grant authorizes a later identical
//! effect until it is revoked; a grant above T2 is refused; only the owner reaches the routes.

mod p1_15_support;

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use kordlet_domain::command::approval::{AuthorizeArgs, Cmd, Reply as ApprovalReply, RequestArgs};
use kordlet_domain::tier::Tier;
use kordlet_domain::{Actor, Command, Reply, Submission};
use p1_15_support::{ADMIN, BRAIN, rig};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn send(router: &Router, method: &str, path: &str, token: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8788")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn payload(head: &str) -> Value {
    json!({"effect_type": "vm.start", "targets": ["vm:lab/1"], "params": {"head": head}})
}

async fn request(h: &kordlet_controller::Handle, subject: &str, head: &str) -> String {
    let reply = h
        .submit(Submission::new(
            Command::Approval(Cmd::Request(Box::new(RequestArgs {
                kind: "effect".into(),
                tier: Tier::T2,
                subject: subject.into(),
                payload: payload(head),
                preview: "Start the lab VM".into(),
                targets: vec![],
                blast_radius: "one VM".into(),
                requested_by: "system".into(),
                ttl_s: 3600,
            }))),
            Actor::system(),
        ))
        .await
        .unwrap();
    match reply {
        Reply::Approval(ApprovalReply::Requested { id, .. }) => id,
        other => panic!("{other:?}"),
    }
}

async fn authorize(h: &kordlet_controller::Handle, head: &str) -> Result<String, kordlet_domain::Rejection> {
    let reply = h
        .submit(Submission::new(
            Command::Approval(Cmd::Authorize(Box::new(AuthorizeArgs {
                payload: payload(head),
                tier: Tier::T2,
                attempt: 1,
            }))),
            Actor::system(),
        ))
        .await?;
    match reply {
        Reply::Approval(ApprovalReply::Authorized { source, .. }) => Ok(source),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_second_identical_tap_offers_a_grant_that_authorizes_until_revoked() {
    let r = rig();
    let state = r.state();
    let router = app(state.clone(), Vec::new());
    let h = state.controller.clone();
    let cli = json!({"channel": "cli"});
    let decide = json!({"accepted": true, "channel": "cli"});

    let first = request(&h, "run:r1", "aaa").await;
    let (status, _) = send(
        &router,
        "POST",
        &format!("/api/v2/approvals/{first}/decide"),
        ADMIN,
        Some(decide.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &router,
        "POST",
        &format!("/api/v2/approvals/{first}/always"),
        ADMIN,
        Some(cli.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "one tap offers no grant");

    let second = request(&h, "run:r2", "bbb").await;
    let (status, _) = send(
        &router,
        "POST",
        &format!("/api/v2/approvals/{second}/decide"),
        ADMIN,
        Some(decide),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, one) = send(&router, "GET", &format!("/api/v2/approvals/{second}"), ADMIN, None).await;
    assert_eq!(one["offer_grant"], true);
    let (status, _) = send(
        &router,
        "POST",
        &format!("/api/v2/approvals/{second}/always"),
        BRAIN,
        Some(cli.clone()),
    )
    .await;
    assert!(
        status.is_client_error() && status != StatusCode::OK,
        "a brain token creates no grant: {status}"
    );
    let (status, made) = send(
        &router,
        "POST",
        &format!("/api/v2/approvals/{second}/always"),
        ADMIN,
        Some(cli.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let grant = made["id"].as_str().unwrap().to_string();

    let (_, list) = send(&router, "GET", "/api/v2/grants", ADMIN, None).await;
    let listed = &list["grants"][0];
    assert_eq!(
        (
            listed["id"].as_str(),
            listed["effect_types"].clone(),
            listed["targets"].clone(),
            listed["active"].clone()
        ),
        (
            Some(grant.as_str()),
            json!(["vm.start"]),
            json!(["vm:lab/1"]),
            json!(true)
        )
    );
    assert_eq!(listed["tier_ceiling"], "T2");

    // A third identical effect (another head) is authorized by the grant, with no approval of its own.
    assert_eq!(authorize(&h, "ccc").await.unwrap(), format!("grant:{grant}"));

    let (status, _) = send(
        &router,
        "POST",
        &format!("/api/v2/grants/{grant}/revoke"),
        ADMIN,
        Some(cli),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        authorize(&h, "ddd").await.is_err(),
        "a revoked grant authorizes nothing"
    );
    state.controller.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_grant_is_bounded_and_never_covers_t3() {
    let r = rig();
    let state = r.state();
    let router = app(state.clone(), Vec::new());
    let body = |effect: &str, ceiling: &str| {
        json!({"effect_types": [effect], "targets": ["vm:lab/1"], "tier_ceiling": ceiling, "rate": 5,
            "window_s": 3600, "ttl_s": 86400, "channel": "web"})
    };
    let (status, _) = send(&router, "POST", "/api/v2/grants", ADMIN, Some(body("vm.start", "T3"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "never T3");
    let (status, _) = send(
        &router,
        "POST",
        "/api/v2/grants",
        ADMIN,
        Some(body("host.reboot", "T2")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an effect type declared at T3");
    let mut long = body("vm.start", "T2");
    long["ttl_s"] = json!(365 * 86400);
    let (status, _) = send(&router, "POST", "/api/v2/grants", ADMIN, Some(long)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "bounded lifetime");
    let (status, _) = send(&router, "POST", "/api/v2/grants", BRAIN, Some(body("vm.start", "T2"))).await;
    assert!(status.is_client_error(), "{status}");
    let (status, made) = send(&router, "POST", "/api/v2/grants", ADMIN, Some(body("vm.start", "T2"))).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert!(made["id"].as_str().is_some_and(|id| id.starts_with("grant-")));
    state.controller.shutdown().await;
}
