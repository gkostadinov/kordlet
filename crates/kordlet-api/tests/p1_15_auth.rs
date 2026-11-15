//! Passkeys and sessions: the behaviours of v1's `tests/test_auth.py`, driven with the software authenticator of
//! the test kit for all three algorithms, plus the counter, replay and import rules of the work package.

mod p1_15_support;

use kordlet_api::auth::identity::{AuthError, token_hash};
use kordlet_api::auth::passkey::{Completed, V1Credential, import_v1_credentials};
use kordlet_api::auth::session::{V1Session, import_v1_sessions};
use kordlet_testkit::soft_passkey::{Alg, Ceremony, Counter, SoftPasskey};
use p1_15_support::{ORIGIN, RP_ID, Rig, cookie, rig, rig_with};
use serde_json::{Value, json};

fn ceremony() -> Ceremony {
    Ceremony::new(RP_ID, ORIGIN)
}

fn invalid(text: &str) -> AuthError {
    AuthError::Invalid(text.to_string())
}

async fn enroll_with(rig: &Rig, key: &mut SoftPasskey, c: &Ceremony) -> Result<Completed, AuthError> {
    let begin = rig.auth.begin_registration(&json!({"name": "Test passkey"})).await?;
    let challenge = begin["publicKey"]["challenge"].as_str().unwrap().to_string();
    let credential = key.registration(&challenge, c);
    rig.auth
        .complete_registration(&json!({"challenge_id": begin["challenge_id"], "credential": credential}))
        .await
}

async fn enroll(rig: &Rig, key: &mut SoftPasskey) -> Completed {
    enroll_with(rig, key, &ceremony()).await.expect("enrolment succeeds")
}

/// Begins a sign-in and returns the body a browser would send back.
async fn login_body(rig: &Rig, key: &mut SoftPasskey, c: &Ceremony) -> Value {
    let begin = rig.auth.begin_login().await.expect("login begins");
    let challenge = begin["publicKey"]["challenge"].as_str().unwrap().to_string();
    json!({"challenge_id": begin["challenge_id"], "credential": key.assertion(&challenge, c)})
}

async fn login(rig: &Rig, key: &mut SoftPasskey, c: &Ceremony) -> Result<Completed, AuthError> {
    let body = login_body(rig, key, c).await;
    rig.auth.complete_login(&body).await
}

fn stored_count(rig: &Rig, key: &mut SoftPasskey) -> u64 {
    let id = key.credential_id_b64();
    rig.stored("credentials")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == json!(id))
        .unwrap()["sign_count"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn disabled_passkeys_are_optional_and_never_authenticate() {
    let rig = rig_with(kordlet_api::auth::identity::AuthSettings::disabled());
    let status = rig.auth.status("invalid cookie").await.unwrap();
    assert_eq!(
        status,
        json!({"passkeys_enabled": false, "passkeys_registered": 0, "authenticated": false})
    );
    assert!(!rig.auth.session_identity("invalid cookie").await.unwrap());
    assert_eq!(
        rig.auth.begin_login().await.unwrap_err(),
        invalid("Passkeys are not configured")
    );
    assert_eq!(
        rig.auth.begin_registration(&json!({})).await.unwrap_err(),
        invalid("Passkeys are not configured")
    );
}

#[tokio::test]
async fn sessions_are_hashed_persistent_expiring_and_revocable() {
    let rig = rig();
    let token = rig.auth.open_session("test-key").await.unwrap();
    assert_eq!(token.len(), 64);
    let stored = rig.stored("sessions").unwrap().to_string();
    assert!(!stored.contains(&token), "the token is stored only as a hash");
    assert!(stored.contains(&token_hash(&token)));
    assert!(rig.auth.session_identity(&cookie(&token)).await.unwrap());
    // A restarted authenticator over the same journal honours the cookie.
    let restarted = p1_15_support::auth_for(&rig.journal, &rig.clock, p1_15_support::settings(RP_ID, ORIGIN));
    assert!(restarted.session_identity(&cookie(&token)).await.unwrap());
    let devices = restarted.devices(&cookie(&token)).await.unwrap();
    assert_eq!(devices["sessions"][0]["current"], json!(true));
    assert!(!devices.to_string().contains(&token));
    assert!(!devices.to_string().contains(&token_hash(&token)));
    let id = devices["sessions"][0]["id"].as_str().unwrap().to_string();
    restarted.revoke_session(&id).await.unwrap();
    assert!(!restarted.session_identity(&cookie(&token)).await.unwrap());
}

#[tokio::test]
async fn expired_and_malformed_cookies_never_authenticate() {
    let rig = rig();
    let token = rig.auth.open_session("test-key").await.unwrap();
    rig.clock.advance_secs(30 * 86_400 - 1);
    assert!(rig.auth.session_identity(&cookie(&token)).await.unwrap());
    rig.clock.advance_secs(1);
    assert!(!rig.auth.session_identity(&cookie(&token)).await.unwrap());
    for bad in [
        String::new(),
        "kordlet_session=short".to_string(),
        format!("kordlet_session={}", "x".repeat(10_000)),
        "invalid[=cookie".to_string(),
        cookie(&"a".repeat(64)),
    ] {
        assert!(!rig.auth.session_identity(&bad).await.unwrap(), "{bad}");
    }
}

#[tokio::test]
async fn last_seen_is_refreshed_at_most_once_a_minute() {
    let rig = rig();
    let token = rig.auth.open_session("test-key").await.unwrap();
    let seen = |rig: &Rig| rig.stored("sessions").unwrap()[0]["last_seen_us"].as_i64().unwrap();
    let first = seen(&rig);
    rig.clock.advance_secs(30);
    assert!(rig.auth.session_identity(&cookie(&token)).await.unwrap());
    assert_eq!(seen(&rig), first);
    rig.clock.advance_secs(31);
    assert!(rig.auth.session_identity(&cookie(&token)).await.unwrap());
    assert_eq!(seen(&rig), first + 61_000_000);
}

#[tokio::test]
async fn expired_sessions_are_dropped_a_day_after_expiry() {
    let rig = rig();
    rig.auth.open_session("old").await.unwrap();
    rig.clock.advance_secs(31 * 86_400 + 1);
    rig.auth.open_session("new").await.unwrap();
    let sessions = rig.stored("sessions").unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    assert_eq!(sessions[0]["credential_id"], json!("new"));
}

#[tokio::test]
async fn challenge_is_consumed_on_invalid_response_and_on_expiry() {
    let rig = rig();
    let begin = rig.auth.begin_registration(&json!({"name": "Key"})).await.unwrap();
    assert_eq!(rig.stored("challenges").unwrap().as_array().unwrap().len(), 1);
    let body = json!({"challenge_id": begin["challenge_id"], "credential": {}});
    assert_eq!(
        rig.auth.complete_registration(&body).await.unwrap_err(),
        invalid("Invalid credential response")
    );
    assert_eq!(rig.stored("challenges").unwrap(), json!([]));
    assert_eq!(
        rig.auth.complete_registration(&body).await.unwrap_err(),
        invalid("Invalid or expired authentication challenge")
    );
    let begin = rig.auth.begin_registration(&json!({"name": "Key"})).await.unwrap();
    rig.clock.advance_secs(120);
    let body = json!({"challenge_id": begin["challenge_id"]});
    assert_eq!(
        rig.auth.complete_registration(&body).await.unwrap_err(),
        invalid("Invalid or expired authentication challenge")
    );
    assert_eq!(rig.stored("challenges").unwrap(), json!([]));
    for bad in [json!({}), json!({"challenge_id": "short"}), json!({"challenge_id": 5})] {
        assert_eq!(
            rig.auth.complete_login(&bad).await.unwrap_err(),
            invalid("Invalid or expired authentication challenge")
        );
    }
}

#[tokio::test]
async fn a_challenge_serves_only_its_own_purpose() {
    let rig = rig();
    let mut key = SoftPasskey::new(Alg::Es256, "purpose");
    enroll(&rig, &mut key).await;
    let begin = rig.auth.begin_registration(&json!({"name": "Second"})).await.unwrap();
    let challenge = begin["publicKey"]["challenge"].as_str().unwrap().to_string();
    let body = json!({"challenge_id": begin["challenge_id"], "credential": key.assertion(&challenge, &ceremony())});
    assert_eq!(
        rig.auth.complete_login(&body).await.unwrap_err(),
        invalid("Invalid or expired authentication challenge")
    );
}

#[tokio::test]
async fn pending_challenges_are_bounded() {
    let rig = rig();
    for _ in 0..256 {
        rig.auth.begin_registration(&json!({})).await.unwrap();
    }
    assert_eq!(
        rig.auth.begin_registration(&json!({})).await.unwrap_err(),
        AuthError::RateLimited("Too many pending authentication requests".into())
    );
    rig.clock.advance_secs(121);
    rig.auth.begin_registration(&json!({})).await.unwrap();
    assert_eq!(rig.stored("challenges").unwrap().as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn rate_limit_is_bounded_per_address_and_action() {
    let rig = rig();
    for _ in 0..12 {
        rig.auth.throttle("127.0.0.1", "login").unwrap();
    }
    assert_eq!(
        rig.auth.throttle("127.0.0.1", "login").unwrap_err(),
        AuthError::RateLimited("Too many authentication attempts; retry later".into())
    );
    rig.auth.throttle("127.0.0.2", "login").unwrap();
    rig.clock.advance_secs(61);
    rig.auth.throttle("127.0.0.1", "login").unwrap();
}

#[tokio::test]
async fn real_registration_login_logout_and_key_revocation_for_every_algorithm() {
    for alg in Alg::ALL {
        let rig = rig();
        let mut key = SoftPasskey::new(alg, alg.name());
        let enrolled = enroll(&rig, &mut key).await;
        assert_eq!(enrolled.body, json!({"ok": true}));
        assert_eq!(rig.auth.status("").await.unwrap()["passkeys_registered"], json!(1));
        assert!(
            rig.auth
                .session_identity(&cookie(&enrolled.session_token))
                .await
                .unwrap()
        );
        let stored = rig.stored("credentials").unwrap();
        assert_eq!(stored[0]["name"], json!("Test passkey"));
        assert_eq!(
            kordlet_api::auth::webauthn::b64_decode(stored[0]["public_key"].as_str().unwrap()).unwrap(),
            key.cose_public_key(),
            "{}: the COSE key is stored as sent",
            alg.name()
        );
        let session = login(&rig, &mut key, &ceremony()).await.expect("login succeeds");
        assert!(
            rig.auth
                .session_identity(&cookie(&session.session_token))
                .await
                .unwrap()
        );
        assert_eq!(stored_count(&rig, &mut key), 2);
        assert!(rig.stored("credentials").unwrap()[0]["last_used_at"].is_string());
        rig.auth.logout(&cookie(&session.session_token)).await.unwrap();
        assert!(
            !rig.auth
                .session_identity(&cookie(&session.session_token))
                .await
                .unwrap()
        );
        rig.auth.revoke_passkey(&key.credential_id_b64()).await.unwrap();
        assert!(
            !rig.auth
                .session_identity(&cookie(&enrolled.session_token))
                .await
                .unwrap()
        );
        assert_eq!(rig.auth.status("").await.unwrap()["passkeys_registered"], json!(0));
        let kinds = rig.event_kinds();
        assert_eq!(
            kinds,
            ["auth.passkey_registered", "auth.passkey_revoked"],
            "{}",
            alg.name()
        );
    }
}

#[tokio::test]
async fn signature_origin_rp_presence_and_verification_fail_closed_and_never_replay() {
    for alg in Alg::ALL {
        let rig = rig();
        let mut key = SoftPasskey::new(alg, alg.name());
        enroll(&rig, &mut key).await;
        let mut wrong_key = key.other_key("wrong").with_credential_id(key.credential_id());
        for (label, c, signer) in [
            ("tampered", ceremony().tampered(), false),
            ("origin", ceremony().origin("https://attacker.invalid"), false),
            ("rp", ceremony().scoped_to("attacker.invalid"), false),
            ("uv", ceremony().without_user_verification(), false),
            ("up", ceremony().without_user_presence(), false),
            ("cross-origin", ceremony().cross_origin(), false),
            ("type", ceremony().client_data_type("webauthn.create"), false),
            ("wrong key", ceremony(), true),
        ] {
            let signer = if signer { &mut wrong_key } else { &mut key };
            let body = login_body(&rig, signer, &c).await;
            let first = rig.auth.complete_login(&body).await.unwrap_err();
            assert!(
                first == invalid("Passkey authentication failed") || first == invalid("Invalid credential response"),
                "{} {label}: {first:?}",
                alg.name()
            );
            assert_eq!(
                rig.auth.complete_login(&body).await.unwrap_err(),
                invalid("Invalid or expired authentication challenge"),
                "{} {label}: a challenge never replays",
                alg.name()
            );
        }
    }
}

#[tokio::test]
async fn registration_requires_expected_origin_presence_and_verification() {
    let rig = rig();
    for c in [
        ceremony().origin("https://attacker.invalid"),
        ceremony().without_user_verification(),
        ceremony().without_user_presence(),
        ceremony().scoped_to("attacker.invalid"),
        ceremony().client_data_type("webauthn.get"),
    ] {
        let mut key = SoftPasskey::new(Alg::Es256, "invalid");
        assert_eq!(
            enroll_with(&rig, &mut key, &c).await.unwrap_err(),
            invalid("Passkey registration verification failed")
        );
    }
    let mut key = SoftPasskey::new(Alg::Es256, "cross");
    assert_eq!(
        enroll_with(&rig, &mut key, &ceremony().cross_origin())
            .await
            .unwrap_err(),
        invalid("Invalid credential response")
    );
    assert_eq!(rig.auth.status("").await.unwrap()["passkeys_registered"], json!(0));
}

#[tokio::test]
async fn counter_rule_is_py_webauthns() {
    let rig = rig();
    let mut key = SoftPasskey::new(Alg::Es256, "counter");
    enroll(&rig, &mut key).await;
    login(&rig, &mut key, &ceremony().counter(Counter::Fixed(5)))
        .await
        .unwrap();
    assert_eq!(stored_count(&rig, &mut key), 5);
    for repeat in [5, 3] {
        assert_eq!(
            login(&rig, &mut key, &ceremony().counter(Counter::Fixed(repeat)))
                .await
                .unwrap_err(),
            invalid("Passkey authentication failed"),
            "counter {repeat} after 5"
        );
    }
    // 0 after a non-zero counter is a lower counter.
    assert!(
        login(&rig, &mut key, &ceremony().counter(Counter::Fixed(0)))
            .await
            .is_err()
    );
    login(&rig, &mut key, &ceremony().counter(Counter::Fixed(6)))
        .await
        .unwrap();

    // A synced passkey that never counts: 0 after 0 is accepted.
    let rig = rig_with(p1_15_support::settings(RP_ID, ORIGIN));
    let mut synced = SoftPasskey::new(Alg::EdDsa, "synced");
    enroll_with(&rig, &mut synced, &ceremony().synced().counter(Counter::Fixed(0)))
        .await
        .unwrap();
    for _ in 0..2 {
        login(&rig, &mut synced, &ceremony().synced().counter(Counter::Fixed(0)))
            .await
            .unwrap();
    }
    assert_eq!(stored_count(&rig, &mut synced), 0);
}

#[tokio::test]
async fn wrong_user_handle_is_rejected_and_the_right_one_accepted() {
    let rig = rig();
    let mut key = SoftPasskey::new(Alg::Es256, "handle");
    enroll(&rig, &mut key).await;
    assert_eq!(
        login(&rig, &mut key, &ceremony().user_handle(b"wrong user"))
            .await
            .unwrap_err(),
        invalid("Passkey authentication failed")
    );
    let handle = kordlet_api::auth::webauthn::b64_decode(rig.stored("admin_user").unwrap().as_str().unwrap()).unwrap();
    assert_eq!(handle.len(), 32);
    login(&rig, &mut key, &ceremony().user_handle(&handle)).await.unwrap();
}

#[tokio::test]
async fn login_requires_an_enrolled_passkey_and_a_known_credential() {
    let rig = rig();
    assert_eq!(
        rig.auth.begin_login().await.unwrap_err(),
        invalid("No passkey has been enrolled by an administrator")
    );
    let mut key = SoftPasskey::new(Alg::Es256, "known");
    enroll(&rig, &mut key).await;
    let mut stranger = SoftPasskey::new(Alg::Es256, "stranger");
    assert_eq!(
        login(&rig, &mut stranger, &ceremony()).await.unwrap_err(),
        invalid("Passkey authentication failed")
    );
}

#[tokio::test]
async fn passkey_names_limits_and_duplicates() {
    let rig = rig();
    for name in [json!(""), json!("   "), json!("x".repeat(101)), json!(5), Value::Null] {
        assert_eq!(
            rig.auth.begin_registration(&json!({"name": name})).await.unwrap_err(),
            invalid("Passkey name must contain 1–100 characters")
        );
    }
    let begin = rig.auth.begin_registration(&json!({})).await.unwrap();
    assert_eq!(begin["publicKey"]["user"]["name"], json!("administrator"));
    let mut key = SoftPasskey::new(Alg::Es256, "dup");
    enroll(&rig, &mut key).await;
    let begin = rig.auth.begin_registration(&json!({"name": "Again"})).await.unwrap();
    assert_eq!(
        begin["publicKey"]["excludeCredentials"][0]["id"],
        json!(key.credential_id_b64())
    );
    let mut same = SoftPasskey::new(Alg::Es256, "dup");
    assert_eq!(
        enroll_with(&rig, &mut same, &ceremony()).await.unwrap_err(),
        invalid("Passkey is already registered")
    );
    for i in 1..32 {
        enroll(&rig, &mut SoftPasskey::new(Alg::EdDsa, &format!("many-{i}"))).await;
    }
    assert_eq!(
        rig.auth.begin_registration(&json!({})).await.unwrap_err(),
        invalid("Passkey limit reached")
    );
}

#[tokio::test]
async fn revoking_a_passkey_revokes_only_its_sessions() {
    let rig = rig();
    let mut a = SoftPasskey::new(Alg::Es256, "a");
    let mut b = SoftPasskey::new(Alg::Rs256, "b");
    let sa = enroll(&rig, &mut a).await.session_token;
    let sb = enroll(&rig, &mut b).await.session_token;
    rig.auth.revoke_passkey(&a.credential_id_b64()).await.unwrap();
    assert!(!rig.auth.session_identity(&cookie(&sa)).await.unwrap());
    assert!(rig.auth.session_identity(&cookie(&sb)).await.unwrap());
    let devices = rig.auth.devices(&cookie(&sb)).await.unwrap();
    assert_eq!(devices["passkeys"].as_array().unwrap().len(), 1);
    assert_eq!(devices["sessions"].as_array().unwrap().len(), 1);
}

// The flip keeps v1's sign-in rows verbatim in the passthrough table; the controller's start moves them into the
// identity store once: the passkey signs in, the live cookie works, an expired or revoked session does not, and a
// second run adds nothing.
#[tokio::test]
async fn v1_passthrough_sign_in_rows_are_carried_once() {
    use base64::Engine as _;
    let rig = rig();
    let mut key = SoftPasskey::new(Alg::Es256, "imported");
    let token = "v1SessionTokenAbcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFGHIJKL";
    let now = kordlet_types::Clock::now(rig.clock.as_ref());
    let now_s = now.0 as f64 / 1e6;
    let b64 = |b: &[u8]| serde_json::json!({"$base64": base64::engine::general_purpose::STANDARD.encode(b)});
    let handle = b"v1-admin-user-handle-32-bytes-xx".to_vec();
    let session = |id: &str, tok: &str, expires: f64, revoked: i64| {
        (
            "auth_sessions".to_string(),
            serde_json::json!({"id": id, "token_hash": token_hash(tok),
            "credential_id": key.credential_id_b64(), "created": now_s - 60.0, "last_seen": now_s - 30.0,
            "expires": expires, "revoked": revoked}),
        )
    };
    let rows = vec![
        (
            "auth_meta".to_string(),
            serde_json::json!({"id": "admin_user", "value": b64(&handle)}),
        ),
        (
            "auth_credentials".to_string(),
            serde_json::json!({"id": key.credential_id_b64(), "name": "My Mac",
            "public_key": b64(&key.cose_public_key()), "sign_count": 0,
            "created_at": "2026-01-01T00:00:00+00:00", "last_used_at": null}),
        ),
        session("live", token, now_s + 86_400.0, 0),
        session(
            "old",
            "anotherTokenAbcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFGHIJKLM",
            now_s - 1.0,
            0,
        ),
        session(
            "gone",
            "thirdTokenAbcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFGHIJKLMNOP",
            now_s + 86_400.0,
            1,
        ),
    ];
    let first = rows.clone();
    let added = rig
        .journal
        .writer()
        .submit(move |tx| kordlet_api::auth::passkey::import_v1_passthrough(tx, &first, now))
        .wait()
        .unwrap()
        .value;
    assert_eq!(added, 1);
    assert!(
        rig.auth.session_identity(&cookie(token)).await.unwrap(),
        "the live v1 cookie works"
    );
    assert!(
        !rig.auth
            .session_identity(&cookie(
                "anotherTokenAbcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFGHIJKLM"
            ))
            .await
            .unwrap()
    );
    assert!(
        !rig.auth
            .session_identity(&cookie(
                "thirdTokenAbcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFGHIJKLMNOP"
            ))
            .await
            .unwrap()
    );
    let again = rig
        .journal
        .writer()
        .submit(move |tx| kordlet_api::auth::passkey::import_v1_passthrough(tx, &rows, now))
        .wait()
        .unwrap()
        .value;
    assert_eq!(again, 0, "a second run adds nothing");
    login(&rig, &mut key, &ceremony().user_handle(&handle))
        .await
        .expect("the carried passkey signs in");
    // Removed here afterwards, the passkey does not come back from the v1 rows on the next start.
    rig.auth.revoke_passkey(&key.credential_id_b64()).await.unwrap();
    let rows3 = vec![(
        "auth_credentials".to_string(),
        serde_json::json!({"id": key.credential_id_b64(),
        "name": "My Mac", "public_key": b64(&key.cose_public_key()), "sign_count": 0,
        "created_at": "2026-01-01T00:00:00+00:00"}),
    )];
    let third = rig
        .journal
        .writer()
        .submit(move |tx| kordlet_api::auth::passkey::import_v1_passthrough(tx, &rows3, now))
        .wait()
        .unwrap()
        .value;
    assert_eq!(third, 0, "a removed passkey stays removed");
    assert!(rig.auth.credentials().await.unwrap().is_empty());
}

#[tokio::test]
async fn imported_v1_sessions_and_passkeys_keep_working() {
    let rig = rig();
    let mut key = SoftPasskey::new(Alg::Es256, "imported");
    // A v1 session cookie token and its stored hash, as v1's `auth_sessions` holds them.
    let token = "v1SessionTokenAbcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFGHIJKL";
    let now = rig.clock.as_ref();
    let now_s = kordlet_types::Clock::now(now).0 as f64 / 1e6;
    let session = V1Session {
        id: "v1-session".into(),
        token_hash: token_hash(token),
        credential_id: key.credential_id_b64(),
        created: now_s - 3600.0,
        last_seen: now_s - 60.5,
        expires: now_s + 86_400.0,
        revoked: false,
    };
    let credential = V1Credential {
        id: key.credential_id_b64(),
        name: "Imported".into(),
        public_key: key.cose_public_key(),
        sign_count: 0,
        created_at: "2026-01-01T00:00:00+00:00".into(),
        last_used_at: None,
    };
    let handle = b"v1-admin-user-handle-32-bytes-xx".to_vec();
    rig.journal
        .writer()
        .submit(move |tx| {
            import_v1_credentials(tx, &handle, &[credential])?;
            import_v1_sessions(tx, &[session])
        })
        .wait()
        .unwrap();
    assert!(
        rig.auth.session_identity(&cookie(token)).await.unwrap(),
        "the imported cookie is honoured"
    );
    let session = login(
        &rig,
        &mut key,
        &ceremony().user_handle(b"v1-admin-user-handle-32-bytes-xx"),
    )
    .await
    .expect("an imported passkey signs in");
    assert!(
        rig.auth
            .session_identity(&cookie(&session.session_token))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_rebuild_of_entity_documents_keeps_passkeys_and_sessions() {
    let rig = rig();
    let mut key = SoftPasskey::new(Alg::Es256, "rebuild");
    let session = enroll(&rig, &mut key).await.session_token;
    rig.journal.rebuild(|_, _| Ok(())).unwrap();
    assert!(rig.auth.session_identity(&cookie(&session)).await.unwrap());
    assert_eq!(rig.auth.status("").await.unwrap()["passkeys_registered"], json!(1));
}
