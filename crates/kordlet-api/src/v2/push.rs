//! Web Push: `GET /api/v2/push/key`, `POST /api/v2/push/subscribe`, `DELETE /api/v2/push/subscribe/<id>`, and the
//! sender the controller's push service uses (`ARCHITECTURE.md` 4.9).
//!
//! - **Encryption**: RFC 8291 `aes128gcm`. An ephemeral P-256 key agrees a secret with the browser's key; HKDF with the
//!   browser's authentication secret and a random salt derives the content key and nonce; the payload is one record
//!   ending with the delimiter `0x02`.
//! - **VAPID** (RFC 8292): an ES256 token for the push service's origin, valid 12 hours, with the controller's
//!   application-server key. The key pair is the private file `<data dir>/push/vapid.key` (the scalar in hex, 0600).
//! - The body is `{"id", "title"}` (`kordlet_controller::push::PushBody`): no card or run text.
//!
//! The routes are the owner's. This file is a frozen safety surface (`frozen.d/`): it holds key material.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::response::Response;
use axum::routing::{delete, get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use http::StatusCode;
use kordlet_controller::push::{self as ctl, Outcome, PushBody, Subscription};
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use p256::elliptic_curve::sec1::ToSec1Point as _;
use serde::Deserialize;
use serde_json::json;
use sha2::Sha256;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// The key file inside the data directory.
pub const KEY_FILE: &str = "push/vapid.key";
/// The record size written in the header.
const RECORD_SIZE: u32 = 4096;
/// How long a push service keeps an undelivered push.
const TTL_SECONDS: u32 = 24 * 3600;

/// Why encryption or signing failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PushError {
    #[error("{0}")]
    Key(String),
    #[error("{0}")]
    Crypto(String),
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(text: &str) -> Result<Vec<u8>, PushError> {
    URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .map_err(|_| PushError::Key("not base64url".into()))
}

/// The uncompressed SEC1 bytes (65) of a secret key's public key.
pub fn public_bytes(secret: &p256::SecretKey) -> Vec<u8> {
    secret.public_key().to_sec1_point(false).as_bytes().to_vec()
}

/// The x coordinate of `secret * public`: the ECDH shared secret.
fn ecdh(secret: &p256::SecretKey, public: &p256::PublicKey) -> Vec<u8> {
    let point = (p256::ProjectivePoint::from(*public.as_affine()) * *secret.to_nonzero_scalar()).to_affine();
    let encoded = point.to_sec1_point(false);
    encoded.x().map(|x| x.to_vec()).unwrap_or_default()
}

fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>, PushError> {
    let mut out = vec![0u8; len];
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, &mut out)
        .map_err(|_| PushError::Crypto("hkdf".into()))?;
    Ok(out)
}

/// RFC 8291 `aes128gcm` with a given ephemeral key and salt (random ones in [`encrypt`]).
pub fn encrypt_with(
    payload: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
    as_secret: &p256::SecretKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, PushError> {
    let ua = p256::PublicKey::from_sec1_bytes(ua_public).map_err(|_| PushError::Key("the browser key".into()))?;
    let as_public = public_bytes(as_secret);
    let shared = ecdh(as_secret, &ua);
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(&as_public);
    let ikm = hkdf(auth_secret, &shared, &key_info, 32)?;
    let cek = hkdf(salt, &ikm, b"Content-Encoding: aes128gcm\0", 16)?;
    let nonce: [u8; 12] = hkdf(salt, &ikm, b"Content-Encoding: nonce\0", 12)?
        .try_into()
        .map_err(|_| PushError::Crypto("nonce".into()))?;
    let mut plain = payload.to_vec();
    plain.push(0x02);
    let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|_| PushError::Crypto("aes key".into()))?;
    let sealed = cipher
        .encrypt(&Nonce::from(nonce), plain.as_slice())
        .map_err(|_| PushError::Crypto("aes-gcm".into()))?;
    let mut out = Vec::with_capacity(16 + 4 + 1 + as_public.len() + sealed.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(as_public.len() as u8);
    out.extend_from_slice(&as_public);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// RFC 8291 encryption with a fresh ephemeral key and salt.
pub fn encrypt(payload: &[u8], ua_public: &[u8], auth_secret: &[u8]) -> Result<Vec<u8>, PushError> {
    let mut seed = [0u8; 32];
    let mut salt = [0u8; 16];
    getrandom::fill(&mut seed).map_err(|_| PushError::Crypto("entropy".into()))?;
    getrandom::fill(&mut salt).map_err(|_| PushError::Crypto("entropy".into()))?;
    let secret = p256::SecretKey::from_slice(&seed).map_err(|_| PushError::Crypto("ephemeral key".into()))?;
    seed.fill(0);
    encrypt_with(payload, ua_public, auth_secret, &secret, &salt)
}

/// The origin (`scheme://host[:port]`) of a push endpoint.
pub fn origin(endpoint: &str) -> Option<String> {
    let url = url::Url::parse(endpoint).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// A VAPID `Authorization` header value for `audience`, valid until `expires` (seconds since the epoch).
pub fn vapid_header(key: &p256::SecretKey, audience: &str, subject: &str, expires: u64) -> Result<String, PushError> {
    use p256::ecdsa::signature::Signer as _;
    let header = b64(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = b64(json!({"aud": audience, "exp": expires, "sub": subject})
        .to_string()
        .as_bytes());
    let input = format!("{header}.{claims}");
    let signer = p256::ecdsa::SigningKey::from(key);
    let signature: p256::ecdsa::Signature = signer.sign(input.as_bytes());
    let jwt = format!("{input}.{}", b64(&signature.to_bytes()));
    Ok(format!("vapid t={jwt}, k={}", b64(&public_bytes(key))))
}

/// The VAPID key of a data directory, created on first use.
pub fn vapid_key(data_dir: &Path) -> Result<p256::SecretKey, PushError> {
    let path = data_dir.join(KEY_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let bytes = hex::decode(text.trim()).map_err(|_| PushError::Key("the VAPID key file is not hex".into()))?;
        return p256::SecretKey::from_slice(&bytes).map_err(|_| PushError::Key("the VAPID key is not a key".into()));
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|_| PushError::Crypto("entropy".into()))?;
    let key = p256::SecretKey::from_slice(&seed).map_err(|_| PushError::Crypto("VAPID key".into()))?;
    write_private(&path, hex::encode(seed).as_bytes()).map_err(|e| PushError::Key(e.to_string()))?;
    seed.fill(0);
    Ok(key)
}

/// Writes a new file only its owner may read, in a directory only its owner may enter.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Sends pushes over HTTP with the controller's VAPID key.
pub struct WebPush {
    grant: LiveGrant,
    client: Client,
    data_dir: PathBuf,
    subject: String,
    runtime: tokio::runtime::Handle,
}

impl WebPush {
    pub fn new(
        grant: LiveGrant,
        data_dir: &Path,
        subject: &str,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, String> {
        let policy = NetPolicy::new()
            .with_timeout(Duration::from_secs(20))
            .with_user_agent("kordlet-push");
        Ok(WebPush {
            grant,
            client: Client::try_new(policy).map_err(|e| e.to_string())?,
            data_dir: data_dir.to_path_buf(),
            subject: subject.to_string(),
            runtime,
        })
    }

    fn request(&self, s: &Subscription, body: &PushBody) -> Result<Request, String> {
        let audience = origin(&s.endpoint).ok_or("the endpoint is not an https URL")?;
        let key = vapid_key(&self.data_dir).map_err(|e| e.to_string())?;
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            + 12 * 3600;
        let auth = vapid_header(&key, &audience, &self.subject, expires).map_err(|e| e.to_string())?;
        let payload = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let sealed = encrypt(
            &payload,
            &unb64(&s.p256dh).map_err(|e| e.to_string())?,
            &unb64(&s.auth).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Request::post(&s.endpoint)
            .and_then(|r| r.header("authorization", &auth))
            .and_then(|r| r.header("content-encoding", "aes128gcm"))
            .and_then(|r| r.header("content-type", "application/octet-stream"))
            .and_then(|r| r.header("ttl", &TTL_SECONDS.to_string()))
            .map(|r| r.body(sealed))
            .map_err(|e| e.to_string())
    }
}

impl ctl::Sender for WebPush {
    fn send(&self, s: &Subscription, body: &PushBody) -> Outcome {
        let req = match self.request(s, body) {
            Ok(r) => r,
            Err(e) => return Outcome::Failed(e),
        };
        match self.runtime.block_on(self.client.send(&self.grant, req)) {
            Ok(resp) if resp.is_success() => Outcome::Delivered,
            Ok(resp) if matches!(resp.status.as_u16(), 404 | 410) => Outcome::Gone,
            Ok(resp) => Outcome::Failed(format!("the push service answered {}", resp.status.as_u16())),
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct SubscribeBody {
    endpoint: String,
    keys: Keys,
}

#[derive(Debug, Deserialize)]
struct Keys {
    p256dh: String,
    auth: String,
}

async fn get_key(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let dir = state.journal.dir().to_path_buf();
    let key = tokio::task::spawn_blocking(move || vapid_key(&dir))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &json!({"key": b64(&public_bytes(&key))})))
}

async fn post_subscribe(
    State(state): State<AppState>,
    caller: Identity,
    axum::Json(body): axum::Json<SubscribeBody>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    if origin(&body.endpoint).is_none() || body.endpoint.len() > 2048 {
        return Err(ApiError::BadRequest("endpoint must be an https URL".into()));
    }
    let p256dh = unb64(&body.keys.p256dh).map_err(|_| ApiError::BadRequest("keys.p256dh".into()))?;
    if p256::PublicKey::from_sec1_bytes(&p256dh).is_err() {
        return Err(ApiError::BadRequest("keys.p256dh is not a P-256 key".into()));
    }
    if unb64(&body.keys.auth).map(|a| a.len()) != Ok(16) {
        return Err(ApiError::BadRequest("keys.auth must be 16 bytes".into()));
    }
    let id = format!("push-{}", &hex::encode(sha2_256(body.endpoint.as_bytes()))[..16]);
    let sub = Subscription {
        id: id.clone(),
        endpoint: body.endpoint,
        p256dh: body.keys.p256dh,
        auth: body.keys.auth,
    };
    let journal = state.journal.clone();
    tokio::task::spawn_blocking(move || ctl::subscribe(&journal, sub))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &json!({"ok": true, "id": id})))
}

fn sha2_256(bytes: &[u8]) -> Vec<u8> {
    use sha2::Digest as _;
    Sha256::digest(bytes).to_vec()
}

async fn delete_subscribe(
    State(state): State<AppState>,
    caller: Identity,
    UrlPath(id): UrlPath<String>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let journal = state.journal.clone();
    let removed = tokio::task::spawn_blocking(move || ctl::unsubscribe(&journal, &id))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|_| ApiError::Internal)?;
    if removed {
        Ok(json_reply(StatusCode::OK, &json!({"ok": true})))
    } else {
        Err(ApiError::NotFound)
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new()
        .route("/api/v2/push/key", get(get_key))
        .route("/api/v2/push/subscribe", post(post_subscribe))
        .route("/api/v2/push/subscribe/{id}", delete(delete_subscribe))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Vec<u8> {
        unb64(text).unwrap()
    }

    /// RFC 8291, Appendix A.
    #[test]
    fn the_rfc_8291_example_encrypts_to_its_published_bytes() {
        let as_secret = p256::SecretKey::from_slice(&d("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")).unwrap();
        assert_eq!(
            b64(&public_bytes(&as_secret)),
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
        );
        let ua_public = d("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4");
        let auth = d("BTBZMqHH6r4Tts7J_aSIgg");
        let salt: [u8; 16] = d("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let body = encrypt_with(
            b"When I grow up, I want to be a watermelon",
            &ua_public,
            &auth,
            &as_secret,
            &salt,
        )
        .unwrap();
        assert_eq!(
            b64(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn a_vapid_token_verifies_under_the_public_key_and_names_the_origin() {
        use p256::ecdsa::signature::Verifier as _;
        use serde_json::Value;
        let key = p256::SecretKey::from_slice(&[7u8; 32]).unwrap();
        let header = vapid_header(
            &key,
            "https://push.example.com",
            "mailto:owner@example.com",
            1_900_000_000,
        )
        .unwrap();
        let (t, k) = header.strip_prefix("vapid t=").unwrap().split_once(", k=").unwrap();
        let parts: Vec<&str> = t.split('.').collect();
        let claims: Value = serde_json::from_slice(&d(parts[1])).unwrap();
        assert_eq!(claims["aud"], "https://push.example.com");
        let vk = p256::ecdsa::VerifyingKey::from_sec1_bytes(&d(k)).unwrap();
        let sig = p256::ecdsa::Signature::from_slice(&d(parts[2])).unwrap();
        assert!(vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig).is_ok());
        assert_eq!(
            origin("https://push.example.com:8443/send/abc"),
            Some("https://push.example.com:8443".into())
        );
        assert_eq!(origin("http://push.example.com/x"), None);
    }

    #[test]
    fn the_vapid_key_is_made_once_and_kept_private() {
        let dir = tempfile::tempdir().unwrap();
        let a = vapid_key(dir.path()).unwrap();
        let b = vapid_key(dir.path()).unwrap();
        assert_eq!(public_bytes(&a), public_bytes(&b));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.path().join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
    }
}
