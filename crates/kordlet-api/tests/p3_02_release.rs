//! P3-02: the release routes a worker's updater downloads from.

mod p1_15_support;

use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use kordlet_api::server::app;
use kordlet_controller::release;
use kordlet_secrets::sign::{self, Signer};
use kordlet_types::TsUs;
use kordlet_types::events::release::{ReleaseManifest, ReleaseTarget, SignedManifest};
use p1_15_support::{ADMIN, BRAIN, WORKER, rig};
use tower::ServiceExt;

async fn call(router: &Router, path: &str, token: &str) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "localhost:8788")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
}

#[tokio::test]
async fn a_worker_downloads_the_published_staging_manifest_and_binary_and_a_brain_cannot() {
    let rig = rig();
    let state = rig.state();
    let router = app(state, Vec::new());
    const TRIPLE: &str = "x86_64-unknown-linux-musl";

    let (status, _) = call(&router, "/api/v2/release/manifest?channel=staging", WORKER).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nothing is published yet");

    let binary = rig.dir.path().join("kordlet");
    std::fs::write(&binary, b"staging binary").unwrap();
    let manifest = ReleaseManifest {
        version: "2.1.0-rc1".into(),
        sequence: 3,
        targets: BTreeMap::from([(
            TRIPLE.to_string(),
            ReleaseTarget {
                sha256: kordlet_types::hash::sha256_hex(b"staging binary"),
                size: 14,
            },
        )]),
        min_launcher: "2.0.0".into(),
        protocols: vec![1],
    };
    let signer = Signer::from_seed(&[6; 32]);
    let signed = SignedManifest {
        signature: signer.sign(sign::RELEASE, &manifest.signing_bytes()).to_hex(),
        manifest,
    };
    let journal = rig.journal.clone();
    let published = signed.clone();
    tokio::task::spawn_blocking(move || {
        release::publish_staging(
            &journal,
            &published,
            &BTreeMap::from([(TRIPLE.to_string(), binary)]),
            "owner",
            TsUs(1_800_000_000 * TsUs::SECOND),
        )
    })
    .await
    .unwrap()
    .unwrap();

    let (status, body) = call(&router, "/api/v2/release/manifest?channel=staging", WORKER).await;
    assert_eq!(status, StatusCode::OK);
    let got: SignedManifest = serde_json::from_slice(&body).unwrap();
    assert_eq!(got, signed);
    let (status, body) = call(
        &router,
        &format!("/api/v2/release/artifact/{TRIPLE}?channel=staging"),
        ADMIN,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"staging binary");

    assert_eq!(
        call(&router, "/api/v2/release/manifest", WORKER).await.0,
        StatusCode::NOT_FOUND,
        "the fleet channel has nothing"
    );
    assert_eq!(
        call(&router, "/api/v2/release/manifest?channel=nightly", WORKER)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, "/api/v2/release/manifest?channel=staging", BRAIN).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &router,
            "/api/v2/release/artifact/aarch64-apple-darwin?channel=staging",
            WORKER
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (status, body) = call(&router, "/api/v2/release/rollbacks", WORKER).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"[]");
}

// The fleet key's public half, as the custody process answered it when the owner made it, is served to workers and
// the owner for pinning; before that there is none, and a brain reads nothing.
#[tokio::test]
async fn the_fleet_keys_public_half_is_served_for_pinning() {
    let rig = rig();
    let router = app(rig.state(), Vec::new());
    assert_eq!(
        call(&router, "/api/v2/release/key", WORKER).await.0,
        StatusCode::NOT_FOUND
    );
    let public = Signer::from_seed(&[9; 32]).public_key().to_hex();
    let key = serde_json::json!({"public_key": public, "fingerprint": "ab".repeat(16)});
    let journal = rig.journal.clone();
    let kept = key.clone();
    tokio::task::spawn_blocking(move || {
        journal
            .writer()
            .submit(move |tx| tx.put_setting(release::FLEET_KEY_KEY, &kept))
            .wait()
    })
    .await
    .unwrap()
    .unwrap();
    let (status, body) = call(&router, "/api/v2/release/key", WORKER).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), key);
    assert_eq!(
        call(&router, "/api/v2/release/key", BRAIN).await.0,
        StatusCode::FORBIDDEN
    );
}
