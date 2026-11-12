//! The WebAuthn verifier: registration with `none` attestation and assertion verification for ES256, EdDSA and
//! RS256 over COSE keys (frozen surface F10).
//!
//! It ports what v1 asks of py_webauthn (`swarmhub/auth.py:172-238`): the relying-party id hash, the exact origin,
//! the challenge, user presence, user verification (required, as v1 requires it), the signature, and py_webauthn's
//! counter rule, which refuses an assertion only when either counter is non-zero and the new one is not greater, so a
//! synced passkey that reports 0 after 0 is accepted. The COSE key is kept as the bytes the authenticator sent, which
//! is what v1 stores, so an imported credential is a byte copy.
//!
//! Everything here is pure: no clock, no randomness, no storage. Challenges and counters come in as arguments.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::value::Value as Cbor;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// COSE algorithm identifier of ECDSA over P-256 with SHA-256.
pub const ES256: i64 = -7;
/// COSE algorithm identifier of Ed25519.
pub const EDDSA: i64 = -8;
/// COSE algorithm identifier of RSASSA-PKCS1-v1_5 with SHA-256 (Windows Hello).
pub const RS256: i64 = -257;
/// The algorithms offered in registration options, in py_webauthn's order of preference.
pub const SUPPORTED_ALGS: [i64; 3] = [EDDSA, ES256, RS256];

/// Authenticator data flag: user present.
pub const FLAG_UP: u8 = 0x01;
/// Authenticator data flag: user verified.
pub const FLAG_UV: u8 = 0x04;
/// Authenticator data flag: attested credential data follows.
pub const FLAG_AT: u8 = 0x40;
/// Authenticator data flag: extension data follows.
pub const FLAG_ED: u8 = 0x80;

/// Largest credential id accepted, in bytes (CTAP allows up to 1,023).
pub const MAX_CREDENTIAL_ID: usize = 1023;
/// Largest COSE public key accepted, in bytes (v1 refuses a stored key above 8,192 bytes).
pub const MAX_PUBLIC_KEY: usize = 8192;

/// Why a ceremony failed. The text names the check, never a key, a signature or a challenge.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WebauthnError(pub &'static str);

fn fail<T>(why: &'static str) -> Result<T, WebauthnError> {
    Err(WebauthnError(why))
}

/// What the relying party expects of every ceremony.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelyingParty {
    /// The relying-party id (a registrable domain or `localhost`).
    pub rp_id: String,
    /// The exact origin the browser must report, `scheme://host[:port]`.
    pub origin: String,
}

/// A credential that passed registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredCredential {
    /// The raw credential id.
    pub credential_id: Vec<u8>,
    /// The COSE public key, exactly as the authenticator encoded it.
    pub public_key: Vec<u8>,
    /// The COSE algorithm of the key.
    pub alg: i64,
    /// The signature counter the authenticator reported at registration.
    pub sign_count: u32,
}

/// An assertion that passed verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAssertion {
    /// The counter to store for the credential.
    pub new_sign_count: u32,
}

/// Decodes unpadded (or padded) base64url.
pub fn b64_decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

/// Encodes unpadded base64url.
pub fn b64_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn field<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |v, key| v.get(*key))
}

fn b64_field(value: &Value, path: &[&str], why: &'static str) -> Result<Vec<u8>, WebauthnError> {
    field(value, path)
        .and_then(Value::as_str)
        .and_then(b64_decode)
        .ok_or(WebauthnError(why))
}

/// The id and type checks py_webauthn makes on every credential: `id` equals the base64url of `rawId`, and the type is
/// `public-key`. Returns the raw id.
fn credential_id(credential: &Value) -> Result<Vec<u8>, WebauthnError> {
    let id = credential.get("id").and_then(Value::as_str).unwrap_or("");
    let raw = b64_field(credential, &["rawId"], "credential rawId is not base64url")?;
    if id.is_empty() || raw.is_empty() || raw.len() > MAX_CREDENTIAL_ID {
        return fail("credential id is missing or too long");
    }
    if id != b64_encode(&raw) {
        return fail("credential id and rawId differ");
    }
    if credential.get("type").and_then(Value::as_str) != Some("public-key") {
        return fail("credential type is not public-key");
    }
    Ok(raw)
}

/// Checks the client data of a ceremony and returns its raw bytes.
fn client_data(credential: &Value, kind: &str, challenge: &[u8], rp: &RelyingParty) -> Result<Vec<u8>, WebauthnError> {
    let raw = b64_field(
        credential,
        &["response", "clientDataJSON"],
        "client data is not base64url",
    )?;
    let data: Value = serde_json::from_slice(&raw).map_err(|_| WebauthnError("client data is not JSON"))?;
    if data.get("type").and_then(Value::as_str) != Some(kind) {
        return fail("client data type does not match the ceremony");
    }
    let got = data
        .get("challenge")
        .and_then(Value::as_str)
        .and_then(b64_decode)
        .ok_or(WebauthnError("client data challenge is missing"))?;
    if !ct_eq(&got, challenge) {
        return fail("client data challenge does not match");
    }
    if data.get("origin").and_then(Value::as_str) != Some(rp.origin.as_str()) {
        return fail("client data origin does not match");
    }
    if let Some(binding) = data.get("tokenBinding") {
        let status = binding.get("status").and_then(Value::as_str);
        if !matches!(status, Some("present" | "supported" | "not-supported")) {
            return fail("client data token binding status is invalid");
        }
    }
    Ok(raw)
}

/// Byte equality in time independent of where the inputs differ.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// The fixed part of authenticator data.
struct AuthData<'a> {
    rp_id_hash: &'a [u8],
    flags: u8,
    sign_count: u32,
    /// Bytes after the fixed 37: attested credential data and extensions.
    rest: &'a [u8],
}

fn parse_auth_data(bytes: &[u8]) -> Result<AuthData<'_>, WebauthnError> {
    if bytes.len() < 37 {
        return fail("authenticator data is too short");
    }
    Ok(AuthData {
        rp_id_hash: &bytes[..32],
        flags: bytes[32],
        sign_count: u32::from_be_bytes([bytes[33], bytes[34], bytes[35], bytes[36]]),
        rest: &bytes[37..],
    })
}

fn check_flags_and_rp(auth: &AuthData<'_>, rp: &RelyingParty) -> Result<(), WebauthnError> {
    if !ct_eq(auth.rp_id_hash, &Sha256::digest(rp.rp_id.as_bytes())) {
        return fail("relying party id hash does not match");
    }
    if auth.flags & FLAG_UP == 0 {
        return fail("user presence is required");
    }
    if auth.flags & FLAG_UV == 0 {
        return fail("user verification is required");
    }
    Ok(())
}

/// Decodes one CBOR item from the front of `bytes` and returns it with the number of bytes it took.
fn cbor_prefix(bytes: &[u8]) -> Result<(Cbor, usize), WebauthnError> {
    let mut reader = bytes;
    let value: Cbor = ciborium::de::from_reader(&mut reader).map_err(|_| WebauthnError("CBOR is malformed"))?;
    Ok((value, bytes.len() - reader.len()))
}

fn map_get(entries: &[(Cbor, Cbor)], label: i64) -> Option<&Cbor> {
    entries
        .iter()
        .find(|(k, _)| matches!(k, Cbor::Integer(i) if i128::from(*i) == i128::from(label)))
        .map(|(_, v)| v)
}

fn text_get<'a>(entries: &'a [(Cbor, Cbor)], label: &str) -> Option<&'a Cbor> {
    entries
        .iter()
        .find(|(k, _)| matches!(k, Cbor::Text(t) if t == label))
        .map(|(_, v)| v)
}

fn int_of(value: Option<&Cbor>) -> Option<i64> {
    match value {
        Some(Cbor::Integer(i)) => i64::try_from(i128::from(*i)).ok(),
        _ => None,
    }
}

fn bytes_of(value: Option<&Cbor>) -> Option<&[u8]> {
    match value {
        Some(Cbor::Bytes(b)) => Some(b),
        _ => None,
    }
}

/// A public key decoded from its COSE form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoseKey {
    /// An uncompressed P-256 point (`0x04 || x || y`).
    Es256(Vec<u8>),
    /// An Ed25519 public key.
    EdDsa([u8; 32]),
    /// An RSA modulus and exponent, big-endian.
    Rs256 { n: Vec<u8>, e: Vec<u8> },
}

impl CoseKey {
    /// The COSE algorithm identifier.
    pub fn alg(&self) -> i64 {
        match self {
            CoseKey::Es256(_) => ES256,
            CoseKey::EdDsa(_) => EDDSA,
            CoseKey::Rs256 { .. } => RS256,
        }
    }
}

/// Decodes a COSE key of one of the supported algorithms, checking that key type, curve and algorithm agree.
pub fn parse_cose_key(bytes: &[u8]) -> Result<CoseKey, WebauthnError> {
    if bytes.is_empty() || bytes.len() > MAX_PUBLIC_KEY {
        return fail("public key is empty or too large");
    }
    let (value, used) = cbor_prefix(bytes)?;
    if used != bytes.len() {
        return fail("public key has trailing bytes");
    }
    let Cbor::Map(entries) = value else {
        return fail("public key is not a COSE map");
    };
    let kty = int_of(map_get(&entries, 1));
    let alg = int_of(map_get(&entries, 3));
    match (kty, alg) {
        (Some(2), Some(ES256)) => {
            let crv = int_of(map_get(&entries, -1));
            let x = bytes_of(map_get(&entries, -2));
            let y = bytes_of(map_get(&entries, -3));
            match (crv, x, y) {
                (Some(1), Some(x), Some(y)) if x.len() == 32 && y.len() == 32 => {
                    let mut point = vec![0x04];
                    point.extend_from_slice(x);
                    point.extend_from_slice(y);
                    p256::ecdsa::VerifyingKey::from_sec1_bytes(&point)
                        .map_err(|_| WebauthnError("public key is not a P-256 point"))?;
                    Ok(CoseKey::Es256(point))
                }
                _ => fail("public key is not a P-256 key"),
            }
        }
        (Some(1), Some(EDDSA)) => {
            let crv = int_of(map_get(&entries, -1));
            match (crv, bytes_of(map_get(&entries, -2))) {
                (Some(6), Some(x)) if x.len() == 32 => {
                    let mut key = [0u8; 32];
                    key.copy_from_slice(x);
                    ed25519_dalek::VerifyingKey::from_bytes(&key)
                        .map_err(|_| WebauthnError("public key is not an Ed25519 point"))?;
                    Ok(CoseKey::EdDsa(key))
                }
                _ => fail("public key is not an Ed25519 key"),
            }
        }
        (Some(3), Some(RS256)) => match (bytes_of(map_get(&entries, -1)), bytes_of(map_get(&entries, -2))) {
            (Some(n), Some(e)) if (256..=1024).contains(&n.len()) && !e.is_empty() && e.len() <= 8 => {
                Ok(CoseKey::Rs256 {
                    n: n.to_vec(),
                    e: e.to_vec(),
                })
            }
            _ => fail("public key is not an RSA key of 2,048 to 8,192 bits"),
        },
        _ => fail("public key algorithm is not supported"),
    }
}

/// Verifies `signature` over `message` with a COSE key.
pub fn verify_signature(key: &CoseKey, message: &[u8], signature: &[u8]) -> bool {
    match key {
        CoseKey::Es256(point) => {
            use p256::ecdsa::signature::Verifier as _;
            let Ok(vk) = p256::ecdsa::VerifyingKey::from_sec1_bytes(point) else {
                return false;
            };
            let Ok(sig) = p256::ecdsa::Signature::from_der(signature) else {
                return false;
            };
            // WebAuthn does not require low-S; (r, s) verifies exactly when (r, n - s) does.
            let sig = sig.normalize_s();
            vk.verify(message, &sig).is_ok()
        }
        CoseKey::EdDsa(key) => {
            let Ok(vk) = ed25519_dalek::VerifyingKey::from_bytes(key) else {
                return false;
            };
            let Ok(sig) = ed25519_dalek::Signature::from_slice(signature) else {
                return false;
            };
            vk.verify_strict(message, &sig).is_ok()
        }
        CoseKey::Rs256 { n, e } => ring::signature::RsaPublicKeyComponents {
            n: n.as_slice(),
            e: e.as_slice(),
        }
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, message, signature)
        .is_ok(),
    }
}

/// Verifies a registration response (`navigator.credentials.create` as JSON) against the challenge the relying
/// party issued. Only the `none` attestation format is accepted, as v1 requests no attestation.
pub fn verify_registration(
    credential: &Value,
    challenge: &[u8],
    rp: &RelyingParty,
) -> Result<RegisteredCredential, WebauthnError> {
    let raw_id = credential_id(credential)?;
    client_data(credential, "webauthn.create", challenge, rp)?;
    let attestation = b64_field(
        credential,
        &["response", "attestationObject"],
        "attestation object is not base64url",
    )?;
    let (value, used) = cbor_prefix(&attestation)?;
    if used != attestation.len() {
        return fail("attestation object has trailing bytes");
    }
    let Cbor::Map(entries) = value else {
        return fail("attestation object is not a map");
    };
    let fmt = match text_get(&entries, "fmt") {
        Some(Cbor::Text(t)) => t.as_str(),
        _ => return fail("attestation format is missing"),
    };
    if fmt != "none" {
        return fail("only the none attestation format is accepted");
    }
    match text_get(&entries, "attStmt") {
        Some(Cbor::Map(statement)) if statement.is_empty() => {}
        _ => return fail("none attestation had an unexpected statement"),
    }
    let auth_bytes = match text_get(&entries, "authData") {
        Some(Cbor::Bytes(b)) => b.as_slice(),
        _ => return fail("authenticator data is missing"),
    };
    let auth = parse_auth_data(auth_bytes)?;
    check_flags_and_rp(&auth, rp)?;
    if auth.flags & FLAG_AT == 0 {
        return fail("attested credential data is missing");
    }
    let rest = auth.rest;
    if rest.len() < 18 {
        return fail("attested credential data is too short");
    }
    let id_len = usize::from(u16::from_be_bytes([rest[16], rest[17]]));
    if id_len == 0 || id_len > MAX_CREDENTIAL_ID || rest.len() < 18 + id_len {
        return fail("attested credential id is malformed");
    }
    let attested_id = &rest[18..18 + id_len];
    if attested_id != raw_id.as_slice() {
        return fail("attested credential id differs from the credential id");
    }
    let key_bytes = &rest[18 + id_len..];
    let (_, key_len) = cbor_prefix(key_bytes)?;
    let public_key = key_bytes[..key_len].to_vec();
    let trailing = &key_bytes[key_len..];
    if auth.flags & FLAG_ED != 0 {
        let (_, ext_len) = cbor_prefix(trailing)?;
        if ext_len != trailing.len() {
            return fail("authenticator data has trailing bytes");
        }
    } else if !trailing.is_empty() {
        return fail("authenticator data has trailing bytes");
    }
    let key = parse_cose_key(&public_key)?;
    Ok(RegisteredCredential {
        credential_id: raw_id,
        public_key,
        alg: key.alg(),
        sign_count: auth.sign_count,
    })
}

/// Verifies an authentication response (`navigator.credentials.get` as JSON) for a stored credential.
///
/// `public_key` is the stored COSE key and `current_sign_count` the stored counter. The caller checks that the
/// credential id names that credential and that a returned user handle is the owner's.
pub fn verify_authentication(
    credential: &Value,
    challenge: &[u8],
    rp: &RelyingParty,
    public_key: &[u8],
    current_sign_count: u32,
) -> Result<VerifiedAssertion, WebauthnError> {
    credential_id(credential)?;
    let client = client_data(credential, "webauthn.get", challenge, rp)?;
    let auth_bytes = b64_field(
        credential,
        &["response", "authenticatorData"],
        "authenticator data is not base64url",
    )?;
    let signature = b64_field(credential, &["response", "signature"], "signature is not base64url")?;
    let auth = parse_auth_data(&auth_bytes)?;
    check_flags_and_rp(&auth, rp)?;
    let new = auth.sign_count;
    if (new > 0 || current_sign_count > 0) && new <= current_sign_count {
        return fail("signature counter did not increase");
    }
    let key = parse_cose_key(public_key)?;
    let mut message = auth_bytes.clone();
    message.extend_from_slice(&Sha256::digest(&client));
    if !verify_signature(&key, &message, &signature) {
        return fail("signature is invalid");
    }
    Ok(VerifiedAssertion { new_sign_count: new })
}

fn descriptors(ids: &[String]) -> Vec<Value> {
    ids.iter().map(|id| json!({"id": id, "type": "public-key"})).collect()
}

/// Registration options as py_webauthn's `options_to_json` writes them for v1's call
/// (`swarmhub/auth.py:172-178`): resident key and user verification required, no attestation, 120 s.
pub fn registration_options(
    rp: &RelyingParty,
    rp_name: &str,
    user_id: &[u8],
    challenge: &[u8],
    exclude: &[String],
) -> Value {
    let params: Vec<Value> = SUPPORTED_ALGS
        .iter()
        .map(|alg| json!({"type": "public-key", "alg": alg}))
        .collect();
    let mut options = Map::new();
    options.insert("rp".into(), json!({"name": rp_name, "id": rp.rp_id}));
    options.insert(
        "user".into(),
        json!({"id": b64_encode(user_id), "name": "administrator", "displayName": "Kordlet administrator"}),
    );
    options.insert("challenge".into(), json!(b64_encode(challenge)));
    options.insert("pubKeyCredParams".into(), Value::Array(params));
    options.insert("timeout".into(), json!(120_000));
    options.insert("excludeCredentials".into(), Value::Array(descriptors(exclude)));
    options.insert(
        "authenticatorSelection".into(),
        json!({"residentKey": "required", "requireResidentKey": true, "userVerification": "required"}),
    );
    options.insert("attestation".into(), json!("none"));
    Value::Object(options)
}

/// Authentication options as py_webauthn writes them for v1's call (`swarmhub/auth.py:216-219`).
pub fn authentication_options(rp: &RelyingParty, challenge: &[u8], allow: &[String]) -> Value {
    json!({
        "challenge": b64_encode(challenge),
        "timeout": 120_000,
        "rpId": rp.rp_id,
        "allowCredentials": descriptors(allow),
        "userVerification": "required",
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rp() -> RelyingParty {
        RelyingParty {
            rp_id: "localhost".into(),
            origin: "http://localhost:8788".into(),
        }
    }

    fn cbor(value: &Cbor) -> Vec<u8> {
        let mut out = Vec::new();
        ciborium::ser::into_writer(value, &mut out).unwrap();
        out
    }

    fn int(n: i64) -> Cbor {
        Cbor::Integer(n.into())
    }

    #[test]
    fn base64url_round_trips_and_accepts_padding() {
        assert_eq!(b64_decode(&b64_encode(b"\xff\x00a")).unwrap(), b"\xff\x00a");
        assert_eq!(b64_decode("YQ==").unwrap(), b"a");
        assert!(b64_decode("not base64!").is_none());
    }

    #[test]
    fn cose_key_types_must_agree_with_the_algorithm() {
        let ed = cbor(&Cbor::Map(vec![
            (int(1), int(1)),
            (int(3), int(-8)),
            (int(-1), int(6)),
            (
                int(-2),
                Cbor::Bytes(
                    ed25519_dalek::SigningKey::from_bytes(&[7; 32])
                        .verifying_key()
                        .to_bytes()
                        .to_vec(),
                ),
            ),
        ]));
        assert_eq!(parse_cose_key(&ed).unwrap().alg(), EDDSA);
        let wrong_kty = cbor(&Cbor::Map(vec![(int(1), int(2)), (int(3), int(-8)), (int(-1), int(6))]));
        assert!(parse_cose_key(&wrong_kty).is_err());
        let unsupported = cbor(&Cbor::Map(vec![(int(1), int(2)), (int(3), int(-35))]));
        assert_eq!(
            parse_cose_key(&unsupported).unwrap_err().0,
            "public key algorithm is not supported"
        );
        let mut trailing = ed.clone();
        trailing.push(0);
        assert!(parse_cose_key(&trailing).is_err());
        assert!(parse_cose_key(&[]).is_err());
        let small_rsa = cbor(&Cbor::Map(vec![
            (int(1), int(3)),
            (int(3), int(-257)),
            (int(-1), Cbor::Bytes(vec![1; 128])),
            (int(-2), Cbor::Bytes(vec![1, 0, 1])),
        ]));
        assert!(parse_cose_key(&small_rsa).is_err(), "RSA below 2,048 bits is refused");
    }

    #[test]
    fn credential_id_must_equal_raw_id_and_type_must_be_public_key() {
        let good = json!({"id": "YWJj", "rawId": "YWJj", "type": "public-key"});
        assert_eq!(credential_id(&good).unwrap(), b"abc");
        let differ = json!({"id": "YWJk", "rawId": "YWJj", "type": "public-key"});
        assert!(credential_id(&differ).is_err());
        let typed = json!({"id": "YWJj", "rawId": "YWJj", "type": "password"});
        assert!(credential_id(&typed).is_err());
        assert!(credential_id(&json!({})).is_err());
    }

    #[test]
    fn options_have_py_webauthn_shape() {
        let reg = registration_options(&rp(), "Kordlet", b"user", b"challenge", &["YWJj".into()]);
        assert_eq!(reg["rp"], json!({"name": "Kordlet", "id": "localhost"}));
        assert_eq!(reg["user"]["id"], json!(b64_encode(b"user")));
        assert_eq!(reg["excludeCredentials"], json!([{"id": "YWJj", "type": "public-key"}]));
        assert_eq!(reg["authenticatorSelection"]["userVerification"], json!("required"));
        assert_eq!(reg["pubKeyCredParams"].as_array().unwrap().len(), 3);
        let login = authentication_options(&rp(), b"c", &["YWJj".into()]);
        assert_eq!(login["rpId"], json!("localhost"));
        assert_eq!(login["userVerification"], json!("required"));
        assert_eq!(login["timeout"], json!(120_000));
    }

    #[test]
    fn short_authenticator_data_is_refused() {
        assert!(parse_auth_data(&[0; 36]).is_err());
        let parsed = parse_auth_data(&[0; 37]).unwrap();
        assert_eq!(parsed.sign_count, 0);
        assert!(parsed.rest.is_empty());
    }

    #[test]
    fn constant_time_equality_handles_lengths() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }
}
