//! The owner's learning mode over the v2 API (`POST /api/v2/learning/mode`, `GET /api/v2/learning/modes`): set by
//! the owner only, under the eval plane's rules, with the controller's own custody fact and the power test the eval
//! role reported, and each refusal naming what is missing.

mod p1_15_support;

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use kordlet_domain::command::kit::Cmd;
use kordlet_domain::{Actor, Command, Submission};
use p1_15_support::{ADMIN, WORKER, rig};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn send(router: &Router, method: &str, path: &str, token: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8788")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"));
    let mut request = request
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_sets_a_learning_mode_and_each_refusal_names_what_is_missing() {
    let r = rig();
    let state = r.state();
    let router = app(state.clone(), Vec::new());
    let scope = "project:demo";
    let set = |mode: &str| json!({"scope": scope, "mode": mode});
    let error = |answer: &Value| answer["error"]["message"].as_str().unwrap_or_default().to_string();

    let (status, modes) = send(&router, "GET", "/api/v2/learning/modes", ADMIN, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(modes, json!({"custody": null, "power_target": 0.8, "scopes": []}));

    // Not before the controller checked custody, and never for anyone but the owner.
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("shadow"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error(&answer).contains("has not checked custody"), "{answer}");
    let (status, _) = send(&router, "POST", "/api/v2/learning/mode", WORKER, Some(set("observe"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&router, "GET", "/api/v2/learning/modes", WORKER, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("fast"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let (status, _) = send(
        &router,
        "POST",
        "/api/v2/learning/mode",
        ADMIN,
        Some(json!({"scope": scope, "mode": "shadow", "custody": "isolated"})),
    )
    .await;
    assert!(
        status.is_client_error(),
        "the custody fact never comes from the request"
    );

    // A shared host refuses shadow and auto, naming why.
    let check = |isolation| kordlet_secrets::custody::CustodyCheck {
        isolation,
        reason: Some(kordlet_secrets::custody::SharedReason::AgentOwnsStore),
    };
    state
        .controller
        .record_custody(check(kordlet_secrets::custody::CustodyIsolation::SharedUser))
        .await;
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("auto"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error(&answer).contains("this host is shared_user"), "{answer}");

    // On an isolated host shadow is set; auto waits for a passing power test the eval role reported.
    state
        .controller
        .record_custody(check(kordlet_secrets::custody::CustodyIsolation::Isolated))
        .await;
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("shadow"))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"scope": scope, "mode": "shadow", "previous": "observe"}));
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("auto"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error(&answer).contains("no power curve"), "{answer}");
    let report = |points: Vec<(u64, f64)>| {
        Submission::new(
            Command::Kit(Cmd::RecordPower {
                scope: scope.into(),
                points,
                volume: 62.4,
                by: "eval".into(),
            }),
            Actor::new("eval"),
        )
    };
    state
        .controller
        .submit(report(vec![(12, 0.3), (60, 0.5)]))
        .await
        .unwrap();
    let (_, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("auto"))).await;
    assert!(error(&answer).contains("below 80%"), "{answer}");
    state
        .controller
        .submit(report(vec![(12, 0.3), (60, 0.85)]))
        .await
        .unwrap();
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("auto"))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("auto"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");

    let (_, modes) = send(&router, "GET", "/api/v2/learning/modes", ADMIN, None).await;
    assert_eq!(modes["custody"], "isolated");
    let row = &modes["scopes"][0];
    assert_eq!(
        (row["scope"].as_str(), row["mode"].as_str()),
        (Some(scope), Some("auto"))
    );
    assert_eq!(row["set"]["previous"], "shadow");
    assert_eq!(row["power"]["passes"], true);
    assert_eq!(row["power"]["at_volume"], 0.85);
    assert_eq!((row["effective"].as_str(), &row["why"]), (Some("auto"), &Value::Null));

    // Custody isolation is lost: auto goes back to observe, journaled with the reason, and the view says why.
    state
        .controller
        .record_custody(check(kordlet_secrets::custody::CustodyIsolation::SharedUser))
        .await;
    let (_, modes) = send(&router, "GET", "/api/v2/learning/modes", ADMIN, None).await;
    let row = &modes["scopes"][0];
    assert_eq!(
        (row["mode"].as_str(), row["effective"].as_str()),
        (Some("observe"), Some("observe"))
    );
    let why = row["why"].as_str().unwrap();
    assert!(why.contains("custody isolation was lost (agent owns store)"), "{why}");
    let last = state
        .controller
        .journal()
        .readers()
        .events_after(0, 10_000)
        .unwrap()
        .into_iter()
        .rfind(|e| e.kind == "eval.mode_set")
        .unwrap();
    assert_eq!(
        (last.actor.as_str(), last.payload["mode"].as_str()),
        ("controller", Some("observe"))
    );
    // Isolation back: the scope stays in observe until the owner sets auto again.
    state
        .controller
        .record_custody(check(kordlet_secrets::custody::CustodyIsolation::Isolated))
        .await;
    let (_, modes) = send(&router, "GET", "/api/v2/learning/modes", ADMIN, None).await;
    assert_eq!(modes["scopes"][0]["mode"], "observe");
    let (status, answer) = send(&router, "POST", "/api/v2/learning/mode", ADMIN, Some(set("auto"))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (_, modes) = send(&router, "GET", "/api/v2/learning/modes", ADMIN, None).await;
    assert_eq!(
        modes["scopes"][0]["why"],
        Value::Null,
        "the owner's setting clears the demotion"
    );
}

#[test]
fn the_effective_mode_says_why_it_differs() {
    use kordlet_api::v2::learning::effective_mode;
    assert_eq!(
        effective_mode("auto", Some("isolated"), Some(true), None),
        ("auto".into(), None)
    );
    let (m, why) = effective_mode("auto", Some("shared_user"), Some(true), None);
    assert_eq!(m, "observe");
    assert!(why.unwrap().contains("this host is shared_user"));
    let (m, why) = effective_mode("shadow", None, None, None);
    assert_eq!(m, "observe");
    assert!(why.unwrap().contains("not been checked"));
    let (m, why) = effective_mode("auto", Some("isolated"), Some(false), None);
    assert_eq!(m, "observe");
    assert!(why.unwrap().contains("passing power test"));
    assert_eq!(effective_mode("observe", None, None, None), ("observe".into(), None));
    let (m, why) = effective_mode("observe", Some("shared_user"), None, Some("custody isolation was lost"));
    assert_eq!(m, "observe");
    assert!(why.unwrap().starts_with("demoted to observe"));
}
