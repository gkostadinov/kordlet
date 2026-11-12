//! Cross-check of the Rust WebAuthn verifier with py_webauthn, the library v1 uses.
//!
//! * A passkey enrolled through v1's own `AuthManager` (py_webauthn) is imported byte for byte and signs in to the
//!   Rust verifier.
//! * A passkey enrolled through the Rust verifier signs in under py_webauthn with the key the Rust side stored, so
//!   a handback to v1 keeps the owner's passkeys.
//!
//! Both directions run for ES256, EdDSA and RS256. They need the interpreter named by `KORDLET_PYTHON` (default
//! `python3`) to have v1's optional `passkeys` extra (`webauthn==3.0.1`); without it each test says so on standard
//! error and returns, as the passkey ceremonies of `kordlet-testkit` do:
//!
//! ```text
//! python3 -m venv .venv && .venv/bin/pip install 'webauthn==3.0.1'
//! KORDLET_PYTHON=$PWD/.venv/bin/python cargo test -p kordlet-api --test p1_15_py_webauthn
//! ```

mod p1_15_support;

use std::io::Write as _;
use std::process::{Command, Stdio};

use kordlet_api::auth::passkey::{V1Credential, import_v1_credentials};
use kordlet_api::auth::webauthn::{b64_decode, b64_encode};
use kordlet_testkit::soft_passkey::{Alg, Ceremony, SoftPasskey};
use p1_15_support::{ORIGIN, RP_ID, cookie, rig};
use serde_json::{Value, json};

const ORACLE: &str = r#"
import base64, json, sys
from swarmhub.store import Store
from swarmhub.auth import AuthManager

def b64(v):
    return base64.urlsafe_b64encode(v).rstrip(b"=").decode()

def unb64(s):
    return base64.urlsafe_b64decode(s + "=" * (-len(s) % 4))

data_dir, step = sys.argv[1], sys.argv[2]
config = {"auth": {"rp_id": "localhost", "origin": "http://localhost:8788"}}
if step == "begin":
    store = Store(data_dir)
    print(json.dumps(AuthManager(store, config).begin_registration({"name": "Oracle"})))
elif step == "complete":
    store = Store(data_dir)
    AuthManager(store, config).complete_registration(json.load(sys.stdin))
    row = store.db.execute("SELECT * FROM auth_credentials").fetchone()
    user = store.db.execute("SELECT value FROM auth_meta WHERE id='admin_user'").fetchone()[0]
    print(json.dumps({"id": row["id"], "public_key": b64(bytes(row["public_key"])),
                      "sign_count": row["sign_count"], "user": b64(bytes(user))}))
elif step == "verify":
    import webauthn
    body = json.load(sys.stdin)
    verified = webauthn.verify_authentication_response(
        credential=body["credential"], expected_challenge=unb64(body["challenge"]),
        expected_rp_id="localhost", expected_origin="http://localhost:8788",
        credential_public_key=unb64(body["public_key"]), credential_current_sign_count=body["sign_count"],
        require_user_verification=True)
    print(json.dumps({"new_sign_count": verified.new_sign_count}))
"#;

fn python() -> String {
    kordlet_testkit::scenario::python_executable()
}

fn oracle_ready() -> bool {
    let ok = Command::new(python())
        .args(["-c", "import webauthn, cbor2"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!(
            "skipped: `{}` lacks v1's optional passkeys extra (webauthn==3.0.1); set KORDLET_PYTHON to an \
             interpreter that has it",
            python()
        );
    }
    ok
}

fn oracle(data_dir: &std::path::Path, step: &str, input: Option<&Value>) -> Value {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = Command::new(python())
        .args(["-c", ORACLE])
        .arg(data_dir)
        .arg(step)
        .env("PYTHONPATH", repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python starts");
    let mut stdin = child.stdin.take().expect("stdin");
    if let Some(value) = input {
        stdin.write_all(value.to_string().as_bytes()).expect("write stdin");
    }
    drop(stdin);
    let out = child.wait_with_output().expect("python runs");
    assert!(
        out.status.success(),
        "oracle step {step} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("oracle prints JSON")
}

#[tokio::test]
async fn a_passkey_enrolled_through_v1_signs_in_to_the_rust_verifier() {
    if !oracle_ready() {
        return;
    }
    for alg in Alg::ALL {
        let v1_dir = tempfile::tempdir().unwrap();
        let mut key = SoftPasskey::new(alg, &format!("v1-{}", alg.name()));
        let begin = oracle(v1_dir.path(), "begin", None);
        let credential = key.registration(
            begin["publicKey"]["challenge"].as_str().unwrap(),
            &Ceremony::new(RP_ID, ORIGIN),
        );
        let row = oracle(
            v1_dir.path(),
            "complete",
            Some(&json!({"challenge_id": begin["challenge_id"], "credential": credential})),
        );
        let rig = rig();
        let imported = V1Credential {
            id: row["id"].as_str().unwrap().to_string(),
            name: "Oracle".into(),
            public_key: b64_decode(row["public_key"].as_str().unwrap()).unwrap(),
            sign_count: row["sign_count"].as_i64().unwrap(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
            last_used_at: None,
        };
        let user = b64_decode(row["user"].as_str().unwrap()).unwrap();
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
async fn a_passkey_enrolled_through_the_rust_verifier_signs_in_under_py_webauthn() {
    if !oracle_ready() {
        return;
    }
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
        let challenge = b64_encode(b"a challenge chosen by the v1 controller, 64 bytes long..........");
        let assertion = key.assertion(&challenge, &Ceremony::new(RP_ID, ORIGIN));
        let dir = tempfile::tempdir().unwrap();
        let verified = oracle(
            dir.path(),
            "verify",
            Some(&json!({"credential": assertion, "challenge": challenge,
                "public_key": stored["public_key"], "sign_count": stored["sign_count"]})),
        );
        assert_eq!(verified["new_sign_count"], json!(key.sign_count()), "{}", alg.name());
    }
}
