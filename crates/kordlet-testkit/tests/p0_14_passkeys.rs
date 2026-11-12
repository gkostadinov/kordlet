//! Passkey ceremonies against a system under test.
//!
//! The TOML scenarios of the `auth` area cover everything an HTTP client can do without a WebAuthn authenticator.
//! A ceremony needs one: the response must be signed over a challenge the controller chose a moment ago. These tests
//! drive the system named by `KORDLET_CONFORMANCE_SUT` with the software authenticator of `soft_passkey.rs` and pin
//! what every implementation of the passkey verifier has to do: all three algorithms, the sign-counter rule (0 then
//! 0 is accepted, a lower non-zero counter is not), user verification, origin, relying-party and client-data checks,
//! single-use and expiring challenges, the owner-only registration, and session lifetime and revocation as the owner
//! sees them through the device list.
//!
//! The system comes from [`make_sut`], the same factory shape as `p0_05_conformance`, so the Rust controller joins
//! by adding its arm there and these checks then run against its verifier unchanged. Against the Python oracle
//! (v1 installed with its optional `passkeys` extra, `webauthn==3.0.1`) they are the `auth` area's ceremonies.
//!
//! The tests run only when `KORDLET_CONFORMANCE_SUT` is set, and they are not run by anything else yet:
//! `cargo xtask conformance --sut python --area auth` runs the TOML scenarios of the area through
//! `p0_05_conformance` and does not know this file, so `cargo test --workspace` and `cargo xtask ci` skip every test
//! below (each says so on standard error) and the counter, user-verification and origin rules are checked only when
//! someone runs the command below. The change that closes this is `scenarios()` in `xtask/src/conformance.rs`
//! (work package P0-05), which has to run this file with `KORDLET_CONFORMANCE_SUT` and `KORDLET_PYTHON` set when the
//! area is `auth`; until it does, run the tests by hand. Against the oracle they fail loudly when the interpreter
//! named by `KORDLET_PYTHON` (default `python3`) lacks the extra, so a missing dependency can never pass for a green
//! run:
//!
//! ```text
//! python3 -m venv .venv && .venv/bin/pip install 'webauthn==3.0.1'
//! KORDLET_CONFORMANCE_SUT=python KORDLET_PYTHON=$PWD/.venv/bin/python \
//!     cargo test -p kordlet-testkit --test p0_14_passkeys
//! ```
//!
//! Not covered: that the session cookie authenticates later requests and that logout ends the session (v1's
//! `test_real_registration_login_logout_and_key_revocation` checks both). The oracle's HTTP relay returns no response
//! headers (`HttpResponse` carries the status, the body and the content type), so the `Set-Cookie` of a ceremony is
//! never seen. Session behaviour is read from the owner's device list instead. Closing the gap needs headers on
//! `HttpResponse` (work package P0-05); `conformance/inventory/auth.toml` lists what stays uncovered until then.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use kordlet_testkit::python_sut::PythonSut;
use kordlet_testkit::scenario::{Fixture, Runtime, python_executable};
use kordlet_testkit::soft_passkey::{Alg, Ceremony, Counter, SoftPasskey};
use kordlet_testkit::sut::{HttpRequest, Sut};
use serde_json::{Map, Value, json};

const RP_ID: &str = "example.com";
const HOST: &str = "app.example.com";
const ORIGIN: &str = "https://app.example.com";
const ADMIN: &str = "admin-credential-for-passkey-tests-0123456789";

/// The system under test named `name`, as `p0_05_conformance` makes it. A Rust system under test adds its arm here
/// when its package lands.
fn make_sut(name: &str) -> Box<dyn Sut + Send> {
    match name {
        "python" => Box::new(PythonSut::new(&kordlet_testkit::pyfunc::repo_root())),
        other => panic!("system under test `{other}` is not built yet"),
    }
}

/// Fails unless the interpreter of the Python oracle has the optional `passkeys` extra of v1.
fn require_the_oracles_passkey_extra() {
    let python = python_executable();
    let has_extra = std::process::Command::new(&python)
        .args(["-c", "import webauthn, cbor2"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        has_extra,
        "`{python}` lacks the optional passkeys extra of v1. Install `webauthn==3.0.1` into a virtual \
         environment and point KORDLET_PYTHON at its interpreter"
    );
}

/// A running controller with passkeys enabled, and the calls the ceremonies need.
struct Rig {
    sut: Box<dyn Sut + Send>,
    _dir: tempfile::TempDir,
}

/// Who makes a call.
#[derive(Clone, Copy, PartialEq)]
enum Who {
    Owner,
    Nobody,
}

impl Rig {
    /// Starts the system under test, or returns `None` when this run is not a conformance run.
    fn start() -> Option<Rig> {
        let Ok(name) = std::env::var("KORDLET_CONFORMANCE_SUT") else {
            eprintln!("KORDLET_CONFORMANCE_SUT is not set; the passkey ceremonies are skipped");
            return None;
        };
        if name == "python" {
            require_the_oracles_passkey_extra();
        }
        let mut sut = make_sut(&name);
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut controller = Map::new();
        controller.insert("auth".into(), json!({"rp_id": RP_ID, "origin": ORIGIN}));
        let fixture = Fixture {
            runtime: Runtime {
                workdir: dir.path().to_path_buf(),
                tokens: [("admin".to_string(), ADMIN.to_string())].into_iter().collect(),
                controller,
                ..Runtime::default()
            },
            ..Fixture::default()
        };
        sut.start(&fixture).expect("the system under test starts");
        Some(Rig { sut, _dir: dir })
    }

    fn call(&mut self, who: Who, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut request = HttpRequest::new(method, path);
        request.body = body;
        request.headers.push(("Host".into(), HOST.into()));
        request.headers.push(("Origin".into(), ORIGIN.into()));
        if who == Who::Owner {
            request
                .headers
                .push(("Authorization".into(), format!("Bearer {ADMIN}")));
        }
        let response = self.sut.http(&request).expect("the system under test answers");
        let doc = response.json().unwrap_or(Value::String(response.body_text));
        (response.status, doc)
    }

    /// Asks for registration options as the owner and returns the challenge id and the challenge.
    fn begin_registration(&mut self, name: &str) -> (String, String) {
        let (status, options) = self.call(
            Who::Owner,
            "POST",
            "/api/v1/auth/register/begin",
            Some(json!({"name": name})),
        );
        assert_eq!(status, 200, "{options}");
        (
            options["challenge_id"].as_str().expect("challenge id").to_string(),
            options["publicKey"]["challenge"]
                .as_str()
                .expect("challenge")
                .to_string(),
        )
    }

    fn complete_registration(&mut self, id: &str, credential: Value) -> (u16, Value) {
        self.call(
            Who::Owner,
            "POST",
            "/api/v1/auth/register/complete",
            Some(json!({"challenge_id": id, "credential": credential})),
        )
    }

    /// Enrolls a passkey through a full ceremony and expects it to succeed.
    fn enroll(&mut self, key: &mut SoftPasskey, ceremony: &Ceremony, name: &str) -> Value {
        let (id, challenge) = self.begin_registration(name);
        let (status, body) = self.complete_registration(&id, key.registration(&challenge, ceremony));
        assert_eq!(status, 200, "enrolling {name}: {body}");
        body
    }

    fn begin_login(&mut self) -> (String, String) {
        let (status, options) = self.call(Who::Nobody, "POST", "/api/v1/auth/login/begin", Some(json!({})));
        assert_eq!(status, 200, "{options}");
        (
            options["challenge_id"].as_str().expect("challenge id").to_string(),
            options["publicKey"]["challenge"]
                .as_str()
                .expect("challenge")
                .to_string(),
        )
    }

    fn complete_login(&mut self, id: &str, credential: Value) -> (u16, Value) {
        self.call(
            Who::Nobody,
            "POST",
            "/api/v1/auth/login/complete",
            Some(json!({"challenge_id": id, "credential": credential})),
        )
    }

    /// A complete login attempt: fresh challenge, assertion, completion.
    fn login(&mut self, key: &mut SoftPasskey, ceremony: &Ceremony) -> (u16, Value) {
        let (id, challenge) = self.begin_login();
        let assertion = key.assertion(&challenge, ceremony);
        self.complete_login(&id, assertion)
    }

    fn status(&mut self) -> Value {
        self.call(Who::Nobody, "GET", "/api/v1/auth/status", None).1
    }

    fn devices(&mut self) -> Value {
        let (status, doc) = self.call(Who::Owner, "GET", "/api/v1/auth/devices", None);
        assert_eq!(status, 200, "{doc}");
        doc
    }
}

fn ceremony() -> Ceremony {
    Ceremony::new(RP_ID, ORIGIN)
}

fn b64(text: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(text).expect("base64url")
}

macro_rules! rig {
    () => {
        match Rig::start() {
            Some(rig) => rig,
            None => return,
        }
    };
}

#[test]
fn every_algorithm_registers_and_signs_in() {
    let mut rig = rig!();
    assert_eq!(
        rig.status(),
        json!({"passkeys_enabled": true, "passkeys_registered": 0, "authenticated": false})
    );
    let mut keys: Vec<SoftPasskey> = Alg::ALL.iter().map(|alg| SoftPasskey::new(*alg, "owner")).collect();
    for (n, key) in keys.iter_mut().enumerate() {
        let enrolled = rig.enroll(key, &ceremony(), &format!("Passkey {}", key.alg().name()));
        assert_eq!(enrolled["ok"], true, "{:?}", key.alg());
        assert_eq!(enrolled["authenticated"], true);
        assert!(
            enrolled.get("session_token").is_none(),
            "the session token travels in a cookie only"
        );
        assert_eq!(rig.status()["passkeys_registered"], n + 1);
    }
    for key in keys.iter_mut() {
        let (status, body) = rig.login(key, &ceremony());
        assert_eq!(status, 200, "{:?}: {body}", key.alg());
        assert_eq!(body["authenticated"], true);
        assert!(body.get("session_token").is_none());
    }
    let devices = rig.devices();
    let used: Vec<bool> = devices["passkeys"]
        .as_array()
        .expect("passkeys")
        .iter()
        .map(|p| p["last_used_at"].is_string())
        .collect();
    assert_eq!(used, [true, true, true], "{devices}");
    assert_eq!(
        devices["passkeys"].as_array().map(Vec::len),
        Some(3),
        "three credentials stay registered"
    );
    assert_eq!(
        devices["sessions"].as_array().map(Vec::len),
        Some(6),
        "one session per ceremony"
    );
    for p in devices["passkeys"].as_array().expect("passkeys") {
        assert!(p.get("public_key").is_none(), "key material is not listed: {p}");
    }
}

#[test]
fn registration_and_login_options_pin_the_shape_clients_rely_on() {
    let mut rig = rig!();
    let (status, options) = rig.call(
        Who::Owner,
        "POST",
        "/api/v1/auth/register/begin",
        Some(json!({"name": "Laptop"})),
    );
    assert_eq!(status, 200);
    let public = &options["publicKey"];
    assert_eq!(public["rp"]["id"], RP_ID);
    assert!(public["rp"]["name"].is_string());
    assert_eq!(public["user"]["name"], "administrator");
    assert!(
        b64(public["challenge"].as_str().expect("challenge")).len() >= 32,
        "an unguessable challenge"
    );
    assert_eq!(public["timeout"], 120_000);
    assert_eq!(public["authenticatorSelection"]["residentKey"], "required");
    assert_eq!(public["authenticatorSelection"]["userVerification"], "required");
    let algs: Vec<i64> = public["pubKeyCredParams"]
        .as_array()
        .expect("algorithms")
        .iter()
        .filter_map(|p| p["alg"].as_i64())
        .collect();
    assert_eq!(algs, [-8, -7, -257], "EdDSA, ES256 and RS256");
    assert_eq!(public["excludeCredentials"].as_array().map(Vec::len), Some(0));
    assert!(options["challenge_id"].as_str().expect("id").len() >= 40);

    let mut key = SoftPasskey::new(Alg::Es256, "owner");
    let (id, challenge) = (
        options["challenge_id"].as_str().expect("id").to_string(),
        public["challenge"].as_str().expect("challenge").to_string(),
    );
    assert_eq!(
        rig.complete_registration(&id, key.registration(&challenge, &ceremony()))
            .0,
        200
    );

    let (_, second) = rig.call(
        Who::Owner,
        "POST",
        "/api/v1/auth/register/begin",
        Some(json!({"name": "Phone"})),
    );
    let excluded: Vec<&str> = second["publicKey"]["excludeCredentials"]
        .as_array()
        .expect("excluded")
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert_eq!(
        excluded,
        [key.credential_id_b64()],
        "a second key cannot repeat an enrolled credential"
    );

    let (status, login) = rig.call(Who::Nobody, "POST", "/api/v1/auth/login/begin", Some(json!({})));
    assert_eq!(status, 200);
    let public = &login["publicKey"];
    assert_eq!(public["rpId"], RP_ID);
    assert_eq!(public["userVerification"], "required");
    assert_eq!(public["timeout"], 120_000);
    let allowed: Vec<&str> = public["allowCredentials"]
        .as_array()
        .expect("allowed")
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert_eq!(allowed, [key.credential_id_b64()]);
    assert!(b64(public["challenge"].as_str().expect("challenge")).len() >= 32);
}

#[test]
fn the_sign_counter_may_stay_at_zero_but_never_go_back() {
    let mut rig = rig!();
    let mut key = SoftPasskey::new(Alg::Es256, "synced");
    // A synced passkey reports 0 every time.
    let synced = ceremony().synced().counter(Counter::Fixed(0));
    rig.enroll(&mut key, &synced, "Synced");
    assert_eq!(rig.login(&mut key, &synced).0, 200, "0 after the registration's 0");
    assert_eq!(rig.login(&mut key, &synced).0, 200, "0 after 0 is accepted");
    // A counter that starts counting is accepted and must then keep rising.
    assert_eq!(rig.login(&mut key, &ceremony().counter(Counter::Fixed(5))).0, 200);
    assert_eq!(
        rig.login(&mut key, &ceremony().counter(Counter::Fixed(5))).0,
        400,
        "a repeated counter is a replay"
    );
    assert_eq!(
        rig.login(&mut key, &ceremony().counter(Counter::Fixed(3))).0,
        400,
        "a lower non-zero counter"
    );
    assert_eq!(rig.login(&mut key, &synced).0, 400, "a counter that fell back to 0");
    assert_eq!(
        rig.login(&mut key, &ceremony().counter(Counter::Fixed(6))).0,
        200,
        "the key still works"
    );
    let (_, body) = rig.call(Who::Owner, "GET", "/api/v1/auth/devices", None);
    assert_eq!(body["passkeys"].as_array().map(Vec::len), Some(1));
}

#[test]
fn user_verification_and_presence_are_required_on_both_ceremonies() {
    let mut rig = rig!();
    let mut key = SoftPasskey::new(Alg::Es256, "owner");
    for refused in [
        ceremony().without_user_verification(),
        ceremony().without_user_presence(),
    ] {
        let (id, challenge) = rig.begin_registration("Unverified");
        let (status, body) = rig.complete_registration(&id, key.registration(&challenge, &refused));
        assert_eq!(status, 400, "{body}");
    }
    assert_eq!(rig.status()["passkeys_registered"], 0);
    rig.enroll(&mut key, &ceremony(), "Verified");
    for refused in [
        ceremony().without_user_verification(),
        ceremony().without_user_presence(),
    ] {
        assert_eq!(rig.login(&mut key, &refused).0, 400);
    }
    assert_eq!(
        rig.login(&mut key, &ceremony()).0,
        200,
        "a refused assertion leaves the passkey usable"
    );
}

#[test]
fn a_damaged_signature_a_foreign_origin_or_site_and_odd_client_data_fail_closed() {
    for alg in Alg::ALL {
        let mut rig = rig!();
        let mut key = SoftPasskey::new(alg, "owner");
        rig.enroll(&mut key, &ceremony(), "Owner");
        for (label, refused, replay) in [
            ("damaged signature", ceremony().tampered(), true),
            (
                "foreign origin",
                ceremony().origin("https://attacker.example.net"),
                true,
            ),
            (
                "origin with another scheme",
                ceremony().origin("http://app.example.com"),
                false,
            ),
            (
                "another site's authenticator data",
                ceremony().scoped_to("attacker.example.net"),
                false,
            ),
            ("cross-origin ceremony", ceremony().cross_origin(), false),
            (
                "registration client data type",
                ceremony().client_data_type("webauthn.create"),
                false,
            ),
        ] {
            let (id, challenge) = rig.begin_login();
            let assertion = key.assertion(&challenge, &refused);
            let (status, body) = rig.complete_login(&id, assertion.clone());
            assert_eq!(status, 400, "{alg:?} {label}: {body}");
            if replay {
                assert_eq!(
                    rig.complete_login(&id, assertion).0,
                    400,
                    "{alg:?} {label}: a refused response does not leave its challenge usable"
                );
            }
        }
        assert_eq!(
            rig.login(&mut key, &ceremony()).0,
            200,
            "{alg:?}: the owner can still sign in"
        );
    }
}

#[test]
fn a_signature_by_another_key_under_an_enrolled_credential_id_is_refused() {
    for alg in Alg::ALL {
        let mut rig = rig!();
        let mut key = SoftPasskey::new(alg, "owner");
        rig.enroll(&mut key, &ceremony(), "Owner");
        // Everything is right but the key: the credential id is enrolled, the counter rises, the flags are good.
        let mut forger = key.other_key("forger").with_credential_id(key.credential_id());
        let (status, body) = rig.login(&mut forger, &ceremony().counter(Counter::Fixed(1000)));
        assert_eq!(status, 400, "{alg:?}: {body}");
        assert_eq!(
            rig.login(&mut key, &ceremony().counter(Counter::Fixed(2000))).0,
            200,
            "{alg:?}: the refused attempt neither consumed the counter nor locked the owner out"
        );
    }
}

#[test]
fn registration_refuses_a_foreign_origin_a_foreign_site_and_a_repeated_credential() {
    let mut rig = rig!();
    let mut key = SoftPasskey::new(Alg::Es256, "owner");
    for (label, refused) in [
        ("foreign origin", ceremony().origin("https://attacker.example.net")),
        ("foreign site", ceremony().scoped_to("attacker.example.net")),
        ("cross-origin", ceremony().cross_origin()),
        (
            "assertion client data type",
            ceremony().client_data_type("webauthn.get"),
        ),
    ] {
        let (id, challenge) = rig.begin_registration("Refused");
        let (status, body) = rig.complete_registration(&id, key.registration(&challenge, &refused));
        assert_eq!(status, 400, "{label}: {body}");
    }
    assert_eq!(rig.status()["passkeys_registered"], 0);
    rig.enroll(&mut key, &ceremony(), "First");
    let (id, challenge) = rig.begin_registration("Again");
    let (status, _) = rig.complete_registration(&id, key.registration(&challenge, &ceremony()));
    assert_eq!(status, 400, "the same credential id is not enrolled twice");
    assert_eq!(rig.status()["passkeys_registered"], 1);
}

#[test]
fn registration_and_the_device_list_belong_to_the_owner() {
    let mut rig = rig!();
    let (status, body) = rig.call(
        Who::Nobody,
        "POST",
        "/api/v1/auth/register/begin",
        Some(json!({"name": "Denied"})),
    );
    assert_eq!(status, 403, "{body}");
    let (status, _) = rig.call(Who::Nobody, "GET", "/api/v1/auth/devices", None);
    assert_eq!(status, 403);
    let (status, _) = rig.call(
        Who::Owner,
        "POST",
        "/api/v1/auth/register/begin",
        Some(json!({"name": ""})),
    );
    assert_eq!(status, 400, "a passkey needs a name");
    let (status, _) = rig.call(
        Who::Owner,
        "POST",
        "/api/v1/auth/register/begin",
        Some(json!({"name": "x".repeat(101)})),
    );
    assert_eq!(status, 400, "a name has at most 100 characters");
    let (status, _) = rig.call(Who::Nobody, "POST", "/api/v1/auth/login/begin", Some(json!({})));
    assert_eq!(status, 400, "nobody may sign in before the owner enrolled a passkey");
    let mut key = SoftPasskey::new(Alg::EdDsa, "owner");
    rig.enroll(&mut key, &ceremony(), "Owner");
    let (id, challenge) = rig.begin_registration("Late");
    let credential = SoftPasskey::new(Alg::Es256, "late").registration(&challenge, &ceremony());
    let (status, body) = rig.call(
        Who::Nobody,
        "POST",
        "/api/v1/auth/register/complete",
        Some(json!({"challenge_id": id, "credential": credential})),
    );
    assert_eq!(status, 403, "completing a registration needs the owner too: {body}");
}

#[test]
fn a_challenge_is_single_use_expires_and_belongs_to_one_ceremony() {
    let mut rig = rig!();
    let mut key = SoftPasskey::new(Alg::Es256, "owner");
    rig.enroll(&mut key, &ceremony(), "Owner");
    // Single use: a valid response works once.
    let (id, challenge) = rig.begin_login();
    let assertion = key.assertion(&challenge, &ceremony());
    assert_eq!(rig.complete_login(&id, assertion).0, 200);
    let replay = key.assertion(&challenge, &ceremony());
    assert_eq!(rig.complete_login(&id, replay).0, 400, "the challenge was consumed");
    // Expiry: 120 s.
    let (id, challenge) = rig.begin_login();
    rig.sut.advance_clock(Duration::from_secs(121)).expect("clock");
    let late = key.assertion(&challenge, &ceremony());
    assert_eq!(rig.complete_login(&id, late).0, 400, "the challenge expired");
    // Purpose: a login challenge cannot complete a registration, nor the reverse.
    let (login_id, login_challenge) = rig.begin_login();
    let mut other = SoftPasskey::new(Alg::EdDsa, "other");
    let (status, _) = rig.complete_registration(&login_id, other.registration(&login_challenge, &ceremony()));
    assert_eq!(status, 400, "a login challenge is not a registration challenge");
    let (reg_id, reg_challenge) = rig.begin_registration("Other");
    let assertion = key.assertion(&reg_challenge, &ceremony());
    assert_eq!(
        rig.complete_login(&reg_id, assertion).0,
        400,
        "a registration challenge is not a login challenge"
    );
    // Unknown, malformed and missing challenge ids.
    for id in [
        json!("unknown-challenge-id-0123456789012345678901234567890"),
        json!("short"),
        json!(5),
        Value::Null,
    ] {
        let (status, _) = rig.call(
            Who::Nobody,
            "POST",
            "/api/v1/auth/login/complete",
            Some(json!({"challenge_id": id, "credential": {}})),
        );
        assert_eq!(status, 400);
    }
    assert_eq!(rig.login(&mut key, &ceremony()).0, 200);
}

#[test]
fn the_user_handle_must_be_the_owner_and_the_credential_must_be_enrolled() {
    let mut rig = rig!();
    let mut key = SoftPasskey::new(Alg::Es256, "owner");
    rig.enroll(&mut key, &ceremony(), "Owner");
    assert_eq!(
        rig.login(&mut key, &ceremony().user_handle(b"wrong user")).0,
        400,
        "an assertion for another user handle"
    );
    let mut stranger = SoftPasskey::new(Alg::Es256, "stranger");
    assert_eq!(
        rig.login(&mut stranger, &ceremony()).0,
        400,
        "a credential nobody enrolled"
    );
    assert_eq!(
        rig.login(&mut key, &ceremony()).0,
        200,
        "no user handle at all is acceptable"
    );
}

#[test]
fn sessions_last_thirty_days_and_end_with_their_passkey() {
    let mut rig = rig!();
    let mut key = SoftPasskey::new(Alg::Es256, "owner");
    rig.enroll(&mut key, &ceremony(), "Owner");
    assert_eq!(rig.login(&mut key, &ceremony()).0, 200);
    let devices = rig.devices();
    let sessions = devices["sessions"].as_array().expect("sessions");
    assert_eq!(sessions.len(), 2, "enrollment and login each opened one");
    assert!(
        sessions.iter().all(|s| s["current"] == false),
        "no cookie was presented"
    );
    let id = sessions[0]["id"].as_str().expect("session id").to_string();
    // One session can be ended on its own.
    let (status, body) = rig.call(Who::Owner, "DELETE", &format!("/api/v1/auth/sessions/{id}"), None);
    assert_eq!((status, &body), (200, &json!({"ok": true})));
    assert_eq!(rig.devices()["sessions"].as_array().map(Vec::len), Some(1));
    // The rest expire after 30 days.
    rig.sut.advance_clock(Duration::from_secs(29 * 86_400)).expect("clock");
    assert_eq!(
        rig.devices()["sessions"].as_array().map(Vec::len),
        Some(1),
        "still valid on day 29"
    );
    rig.sut.advance_clock(Duration::from_secs(2 * 86_400)).expect("clock");
    assert_eq!(
        rig.devices()["sessions"].as_array().map(Vec::len),
        Some(0),
        "expired after day 30"
    );
    // Revoking the passkey ends the sessions it opened and the ability to sign in.
    assert_eq!(rig.login(&mut key, &ceremony()).0, 200);
    assert_eq!(rig.devices()["sessions"].as_array().map(Vec::len), Some(1));
    let (status, _) = rig.call(
        Who::Owner,
        "DELETE",
        &format!("/api/v1/auth/passkeys/{}", key.credential_id_b64()),
        None,
    );
    assert_eq!(status, 200);
    let devices = rig.devices();
    assert_eq!(devices["passkeys"].as_array().map(Vec::len), Some(0));
    assert_eq!(devices["sessions"].as_array().map(Vec::len), Some(0));
    assert_eq!(rig.status()["passkeys_registered"], 0);
    let (status, _) = rig.call(Who::Nobody, "POST", "/api/v1/auth/login/begin", Some(json!({})));
    assert_eq!(status, 400, "with no passkey left, nobody can sign in");
}

#[test]
fn authentication_attempts_are_limited_per_address_and_action() {
    let mut rig = rig!();
    for attempt in 1..=12 {
        let (status, _) = rig.call(Who::Nobody, "POST", "/api/v1/auth/login/begin", Some(json!({})));
        assert_eq!(
            status, 400,
            "attempt {attempt} fails on the missing passkey, not on the limit"
        );
    }
    let (status, body) = rig.call(Who::Nobody, "POST", "/api/v1/auth/login/begin", Some(json!({})));
    assert_eq!(status, 429, "{body}");
    // Another action has its own allowance, and the status read is never limited.
    let (status, _) = rig.call(Who::Nobody, "POST", "/api/v1/auth/login/complete", Some(json!({})));
    assert_eq!(status, 400);
    assert_eq!(rig.call(Who::Nobody, "GET", "/api/v1/auth/status", None).0, 200);
}
