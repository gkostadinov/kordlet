//! Passkeys across the move from v1, whose controller enrolled them with py_webauthn.
//!
//! v1 stored a passkey as py_webauthn returned it (`auth_credentials`: the credential id in unpadded base64url, the
//! COSE_Key bytes of the attestation's authenticator data, and the signature counter it reported), with a random
//! 32-byte user handle of its own. So:
//!
//! * a credential row in v1's format is imported byte for byte and signs in to the Rust verifier;
//! * a passkey enrolled through the Rust verifier is stored in that same format, so v1 (or a handback to it) reads it:
//!   the stored key is the attestation's COSE_Key, and an assertion verifies against it with an implementation
//!   independent of the verifier under test.
//!
//! Both run for ES256, EdDSA and RS256.

mod p1_15_support;

use kordlet_api::auth::passkey::{V1Credential, import_v1_credentials};
use kordlet_api::auth::webauthn::{b64_decode, b64_encode};
use kordlet_testkit::soft_passkey::{Alg, Ceremony, SoftPasskey, verify_assertion_signature};
use p1_15_support::{ORIGIN, RP_ID, cookie, rig};
use serde_json::json;

#[tokio::test]
async fn a_passkey_enrolled_through_v1_signs_in_to_the_rust_verifier() {
    for alg in Alg::ALL {
        let mut key = SoftPasskey::new(alg, &format!("v1-{}", alg.name()));
        // The registration v1 verified: its row holds what py_webauthn read from this attestation.
        let v1_challenge = b64_encode(b"a challenge chosen by the v1 controller, 64 bytes long..........");
        key.registration(&v1_challenge, &Ceremony::new(RP_ID, ORIGIN));
        let imported = V1Credential {
            id: key.credential_id_b64(),
            name: "Oracle".into(),
            public_key: key.cose_public_key(),
            sign_count: i64::from(key.sign_count()),
            created_at: "2026-01-01T00:00:00+00:00".into(),
            last_used_at: None,
        };
        let user = b"v1's admin user handle, 32 bytes".to_vec();
        let rig = rig();
        let handle = user.clone();
        rig.journal
            .writer()
            .submit(move |tx| import_v1_credentials(tx, &handle, &[imported]))
            .wait()
            .unwrap();
        let begin = rig.auth.begin_login().await.unwrap();
        let assertion = key.assertion(
            begin["publicKey"]["challenge"].as_str().unwrap(),
            &Ceremony::new(RP_ID, ORIGIN).user_handle(&user),
        );
        let done = rig
            .auth
            .complete_login(&json!({"challenge_id": begin["challenge_id"], "credential": assertion}))
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", alg.name()));
        assert!(rig.auth.session_identity(&cookie(&done.session_token)).await.unwrap());
    }
}

#[tokio::test]
async fn a_passkey_enrolled_through_the_rust_verifier_is_stored_as_v1_reads_it() {
    for alg in Alg::ALL {
        let rig = rig();
        let mut key = SoftPasskey::new(alg, &format!("rust-{}", alg.name()));
        let begin = rig.auth.begin_registration(&json!({"name": "Rust"})).await.unwrap();
        let credential = key.registration(
            begin["publicKey"]["challenge"].as_str().unwrap(),
            &Ceremony::new(RP_ID, ORIGIN),
        );
        rig.auth
            .complete_registration(&json!({"challenge_id": begin["challenge_id"], "credential": credential}))
            .await
            .unwrap();
        let stored = rig.stored("credentials").unwrap()[0].clone();
        let public_key = b64_decode(stored["public_key"].as_str().unwrap()).unwrap();
        assert_eq!(
            public_key,
            key.cose_public_key(),
            "{}: the attestation's COSE_Key",
            alg.name()
        );
        assert_eq!(stored["sign_count"], json!(key.sign_count()), "{}", alg.name());
        let challenge = b64_encode(b"a challenge chosen by the v1 controller, 64 bytes long..........");
        let assertion = key.assertion(&challenge, &Ceremony::new(RP_ID, ORIGIN));
        let part = |name: &str| b64_decode(assertion["response"][name].as_str().unwrap()).unwrap();
        let authenticator_data = part("authenticatorData");
        assert!(
            verify_assertion_signature(
                &public_key,
                &authenticator_data,
                &part("clientDataJSON"),
                &part("signature")
            ),
            "{}: the stored key verifies the passkey's signature",
            alg.name()
        );
        let counter = u32::from_be_bytes(authenticator_data[33..37].try_into().unwrap());
        assert!(
            i64::from(counter) > stored["sign_count"].as_i64().unwrap() || counter == 0,
            "{}: the counter moves on from the stored one, as py_webauthn requires",
            alg.name()
        );
    }
}
