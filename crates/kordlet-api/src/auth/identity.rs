//! Identity and authentication state (frozen surface F10).
//!
//! Ports v1's roles (`swarmhub/server.py:60-89`): `admin` (the bearer administrator token, or the session cookie
//! when the request has no `Authorization` header), `worker` (a configured worker token, refused when its node is
//! revoked, or an enrolled node's credential hash) and `brain` (a token with scopes and projects). The order of the
//! checks and the error texts are v1's.
//!
//! The persistent part of authentication (passkeys, sessions, pending challenges, the owner's user handle) lives in
//! the journal database's non-journaled `volatile` table under the entity kind [`KIND`] and the id [`OWNER`]: it is
//! current state, not history, holds only hashes of bearer secrets, and must survive `kordlet admin rebuild`, which
//! recreates entity documents from events. Every change goes through the one writer. The passkey events v1 records
//! (`auth.passkey_registered`, `auth.passkey_revoked`) are appended to the hash-chained journal in the same
//! transaction.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::FromRequestParts;
use http::HeaderMap;
use http::request::Parts;
use kordlet_journal::{Journal, Tx, TxError};
use kordlet_secrets::Secret;
use kordlet_types::{Clock, EntityKind, TsUs};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use super::throttle::{Throttle, client_address};
use super::webauthn::{RelyingParty, ct_eq};
use crate::errors::ApiError;
use crate::state::AppState;

/// The entity kind under which authentication state is stored in the `volatile` table.
pub const KIND: EntityKind = EntityKind::new("auth");
/// The entity id of the one owner.
pub const OWNER: &str = "owner";

/// Why an authentication step failed, in v1's classes: `AuthError` (400), `AuthRateLimited` (429) and
/// `PermissionError` (403).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    /// v1's `AuthError`: answered 400 with the text.
    #[error("{0}")]
    Invalid(String),
    /// v1's `AuthRateLimited`: answered 429 with `Retry-After: 60`.
    #[error("{0}")]
    RateLimited(String),
    /// v1's `PermissionError`: answered 403 with the text.
    #[error("{0}")]
    Forbidden(String),
    /// Storage failed; answered 500 with the generic text.
    #[error("internal error")]
    Internal,
}

impl AuthError {
    pub(crate) fn invalid(text: &str) -> AuthError {
        AuthError::Invalid(text.to_string())
    }

    pub(crate) fn forbidden(text: &str) -> AuthError {
        AuthError::Forbidden(text.to_string())
    }
}

impl From<TxError> for AuthError {
    fn from(_: TxError) -> Self {
        AuthError::Internal
    }
}

impl From<kordlet_journal::JournalError> for AuthError {
    fn from(_: kordlet_journal::JournalError) -> Self {
        AuthError::Internal
    }
}

/// Passkey settings as the configuration states them (v1's `auth` object).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthConfig {
    /// `auth.enabled`, default true. Passkeys are on only when this is true and both `rp_id` and `origin` are set.
    pub enabled: bool,
    /// The relying-party id.
    pub rp_id: String,
    /// The origin the owner's browser uses.
    pub origin: String,
    /// The relying-party name shown by the authenticator.
    pub rp_name: String,
    /// Session lifetime in days, 1 to 90.
    pub session_days: i64,
}

impl Default for AuthConfig {
    fn default() -> Self {
        AuthConfig {
            enabled: true,
            rp_id: String::new(),
            origin: String::new(),
            rp_name: "Kordlet".to_string(),
            session_days: 30,
        }
    }
}

/// Validated passkey settings (`swarmhub/auth.py:39-58`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSettings {
    /// Whether passkeys and sessions are on.
    pub enabled: bool,
    /// The relying-party id.
    pub rp_id: String,
    /// The normalised origin, `scheme://netloc`.
    pub origin: String,
    /// The relying-party name, at most 100 characters.
    pub rp_name: String,
    /// Session lifetime in seconds.
    pub session_seconds: i64,
}

/// The parts of a URL that v1's origin check reads, as Python's `urlsplit` gives them.
struct Split<'a> {
    scheme: String,
    netloc: &'a str,
    rest: &'a str,
}

fn split_url(url: &str) -> Option<Split<'_>> {
    let (scheme, after) = url.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    Some(Split {
        scheme: scheme.to_ascii_lowercase(),
        netloc: &after[..end],
        rest: &after[end..],
    })
}

/// The network location of an origin header (`urlsplit(origin).netloc`), or an empty string.
pub fn origin_netloc(origin: &str) -> &str {
    split_url(origin).map_or("", |s| s.netloc)
}

fn hostname(netloc: &str) -> Option<String> {
    let host = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let host = if let Some(stripped) = host.strip_prefix('[') {
        stripped.split_once(']').map(|(h, _)| h)?
    } else {
        host.split(':').next().unwrap_or("")
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

impl AuthSettings {
    /// Validates the configuration as v1 does at start.
    pub fn new(config: &AuthConfig) -> Result<AuthSettings, AuthError> {
        if !(1..=90).contains(&config.session_days) {
            return Err(AuthError::invalid("Session lifetime must be 1–90 days"));
        }
        let enabled = config.enabled && !config.rp_id.is_empty() && !config.origin.is_empty();
        let mut origin = config.origin.clone();
        if enabled {
            let bad = || AuthError::invalid("Passkeys require a stable HTTPS origin and matching RP domain");
            let rp_ok = (1..=253).contains(&config.rp_id.len())
                && config
                    .rp_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
            let split = split_url(&config.origin).ok_or_else(bad)?;
            let host = hostname(split.netloc).ok_or_else(bad)?;
            let path_only = split.rest.split(['?', '#']).next().unwrap_or("");
            let ok = rp_ok
                && matches!(split.scheme.as_str(), "https" | "http")
                && !split.netloc.contains('@')
                && !split.rest.contains(['?', '#'])
                && matches!(path_only, "" | "/")
                && (host == config.rp_id || host.ends_with(&format!(".{}", config.rp_id)))
                && !(split.scheme == "http" && host != "localhost");
            if !ok {
                return Err(bad());
            }
            origin = format!("{}://{}", split.scheme, split.netloc);
        }
        Ok(AuthSettings {
            enabled,
            rp_id: config.rp_id.clone(),
            origin,
            rp_name: config.rp_name.chars().take(100).collect(),
            session_seconds: config.session_days * 86_400,
        })
    }

    /// Passkeys and sessions off.
    pub fn disabled() -> AuthSettings {
        AuthSettings {
            enabled: false,
            rp_id: String::new(),
            origin: String::new(),
            rp_name: "Kordlet".to_string(),
            session_seconds: 30 * 86_400,
        }
    }

    /// What the WebAuthn verifier expects.
    pub fn relying_party(&self) -> RelyingParty {
        RelyingParty {
            rp_id: self.rp_id.clone(),
            origin: self.origin.clone(),
        }
    }
}

/// A brain credential: a token limited to scopes and projects.
pub struct BrainToken {
    /// The configured name; the identity of the caller.
    pub name: String,
    /// The bearer token.
    pub token: Secret,
    /// Capabilities such as `runs:read`.
    pub scopes: Vec<String>,
    /// Projects the token may touch.
    pub projects: Vec<String>,
}

impl std::fmt::Debug for BrainToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrainToken")
            .field("name", &self.name)
            .field("token", &"<redacted>")
            .field("scopes", &self.scopes)
            .field("projects", &self.projects)
            .finish()
    }
}

/// The configured bearer credentials. Values are held only in memory and never formatted.
#[derive(Default)]
pub struct Tokens {
    /// The administrator token (v1's `token_file`).
    pub admin: Option<Secret>,
    /// Worker tokens by worker id (v1's `worker_tokens`), in configuration order.
    pub workers: Vec<(String, Secret)>,
    /// Brain tokens (v1's `brain_tokens`), in configuration order.
    pub brains: Vec<BrainToken>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("admin", &self.admin.as_ref().map(|_| "<redacted>"))
            .field("workers", &self.workers.iter().map(|(id, _)| id).collect::<Vec<_>>())
            .field("brains", &self.brains)
            .finish()
    }
}

/// A caller's role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The owner.
    Admin,
    /// A worker machine.
    Worker,
    /// A scoped automation client.
    Brain,
}

impl Role {
    /// v1's name of the role.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Worker => "worker",
            Role::Brain => "brain",
        }
    }
}

/// Who is calling: v1's `(role, name)` pair. `name` is the worker id or the brain token's name; `None` for the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub role: Role,
    pub name: Option<String>,
}

impl Identity {
    /// The owner.
    pub fn admin() -> Identity {
        Identity {
            role: Role::Admin,
            name: None,
        }
    }
}

pub(crate) struct Inner {
    pub(crate) journal: Journal,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) settings: AuthSettings,
    pub(crate) tokens: Tokens,
    pub(crate) trusted_proxies: Vec<IpAddr>,
    pub(crate) throttle: Throttle,
}

/// The authenticator: tokens, sessions and passkeys. Cloning shares it.
#[derive(Clone)]
pub struct Auth {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("settings", &self.inner.settings)
            .field("tokens", &self.inner.tokens)
            .field("trusted_proxies", &self.inner.trusted_proxies)
            .finish_non_exhaustive()
    }
}

/// The SHA-256 of a token, lower-case hex, as v1 stores token hashes.
pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// `n` random bytes from the operating system.
pub(crate) fn random_bytes(n: usize) -> Result<Vec<u8>, AuthError> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).map_err(|_| AuthError::Internal)?;
    Ok(buf)
}

/// Python's `secrets.token_urlsafe(n)`: `n` random bytes as unpadded base64url.
pub(crate) fn token_urlsafe(n: usize) -> Result<String, AuthError> {
    Ok(super::webauthn::b64_encode(&random_bytes(n)?))
}

/// Reads one stored authentication value inside a writer transaction.
pub(crate) fn tx_read<T: DeserializeOwned>(tx: &Tx<'_>, key: &str) -> Result<Option<T>, TxError> {
    tx.volatile(KIND, OWNER, key)?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| TxError::Corrupt(e.to_string()))
}

/// Writes one stored authentication value inside a writer transaction.
pub(crate) fn tx_write<T: Serialize>(tx: &mut Tx<'_>, key: &str, value: &T) -> Result<(), TxError> {
    let value = serde_json::to_value(value).map_err(|e| TxError::Invalid(e.to_string()))?;
    tx.volatile_put(KIND, OWNER, key, Some(&value))
}

impl Auth {
    /// The authenticator over a journal. `clock` gives expiry stamps and the throttle's monotonic time;
    /// `trusted_proxies` are the peers whose `X-Forwarded-For` the throttle believes.
    pub fn new(
        journal: Journal,
        clock: Arc<dyn Clock>,
        settings: AuthSettings,
        tokens: Tokens,
        trusted_proxies: Vec<IpAddr>,
    ) -> Auth {
        Auth {
            inner: Arc::new(Inner {
                journal,
                clock,
                settings,
                tokens,
                trusted_proxies,
                throttle: Throttle::new(),
            }),
        }
    }

    /// The validated settings.
    pub fn settings(&self) -> &AuthSettings {
        &self.inner.settings
    }

    /// Whether passkeys and sessions are on.
    pub fn enabled(&self) -> bool {
        self.inner.settings.enabled
    }

    /// The normalised origin.
    pub fn origin(&self) -> &str {
        &self.inner.settings.origin
    }

    /// Session lifetime in seconds.
    pub fn session_seconds(&self) -> i64 {
        self.inner.settings.session_seconds
    }

    /// A brain token's scopes and projects by name.
    pub fn brain(&self, name: &str) -> Option<(&[String], &[String])> {
        self.inner
            .tokens
            .brains
            .iter()
            .find(|b| b.name == name)
            .map(|b| (b.scopes.as_slice(), b.projects.as_slice()))
    }

    pub(crate) fn now(&self) -> TsUs {
        self.inner.clock.now()
    }

    /// Reads one stored value through the read pool, off the async threads.
    pub(crate) async fn read<T: DeserializeOwned + Send + 'static>(
        &self,
        key: &'static str,
    ) -> Result<Option<T>, AuthError> {
        let pool = self.inner.journal.readers();
        let value = tokio::task::spawn_blocking(move || pool.volatile(KIND, OWNER, key))
            .await
            .map_err(|_| AuthError::Internal)??;
        value
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| AuthError::Internal)
    }

    /// Runs a job on the one writer.
    pub(crate) async fn write<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Tx<'_>) -> Result<R, TxError> + Send + 'static,
    ) -> Result<R, AuthError> {
        Ok(self.inner.journal.writer().submit(job).await?.value)
    }

    /// Records an attempt at an authentication action for the throttle (`swarmhub/auth.py:81-94`).
    pub fn throttle(&self, client: &str, action: &str) -> Result<(), AuthError> {
        self.inner
            .throttle
            .check(client, action, self.inner.clock.monotonic_us())
            .map_err(|t| AuthError::RateLimited(t.0.to_string()))
    }

    /// The address the throttle keys on for this request.
    pub fn client_of(&self, extensions: &http::Extensions, headers: &HeaderMap) -> String {
        client_address(extensions, headers, &self.inner.trusted_proxies)
    }

    /// v1's origin rule for every request (`swarmhub/server.py:91-96`): an `Origin` header, when present, must name
    /// this host, and must equal the configured origin when passkeys are on.
    pub fn check_origin(&self, headers: &HeaderMap) -> Result<(), AuthError> {
        let Some(origin) = headers.get(http::header::ORIGIN) else {
            return Ok(());
        };
        let origin = origin.to_str().unwrap_or("");
        let host = headers
            .get(http::header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if origin_netloc(origin) != host {
            return Err(AuthError::forbidden("Cross-origin access denied"));
        }
        if self.enabled() && origin != self.origin() {
            return Err(AuthError::forbidden("Origin does not match this workspace"));
        }
        Ok(())
    }

    /// The v2 API's rule for a state-changing request (`ARCHITECTURE.md` 10.2): an `Origin` header is required and
    /// must equal the configured origin, or name this host when passkeys are off.
    pub fn require_exact_origin(&self, headers: &HeaderMap) -> Result<(), AuthError> {
        let Some(origin) = headers.get(http::header::ORIGIN).and_then(|o| o.to_str().ok()) else {
            return Err(AuthError::forbidden("Origin header required"));
        };
        if self.enabled() {
            if origin != self.origin() {
                return Err(AuthError::forbidden("Origin does not match this workspace"));
            }
            return Ok(());
        }
        let host = headers
            .get(http::header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if host.is_empty() || origin_netloc(origin) != host {
            return Err(AuthError::forbidden("Cross-origin access denied"));
        }
        Ok(())
    }

    /// Resolves the caller (`swarmhub/server.py:60-84`).
    pub async fn identify(&self, headers: &HeaderMap) -> Result<Identity, AuthError> {
        let required = || AuthError::forbidden("Authentication required");
        let authorization = match headers.get(http::header::AUTHORIZATION) {
            None => "",
            Some(v) => v.to_str().map_err(|_| required())?,
        };
        if !bearer_client(headers) {
            let cookie = headers
                .get(http::header::COOKIE)
                .and_then(|c| c.to_str().ok())
                .unwrap_or("");
            if self.session_identity(cookie).await? {
                return Ok(Identity::admin());
            }
        }
        if !authorization.starts_with("Bearer ") || authorization.len() > 9000 {
            return Err(required());
        }
        let token = &authorization[7..];
        let tokens = &self.inner.tokens;
        if tokens
            .admin
            .as_ref()
            .is_some_and(|t| ct_eq(token.as_bytes(), t.expose()))
        {
            return Ok(Identity::admin());
        }
        for (worker_id, expected) in &tokens.workers {
            if ct_eq(token.as_bytes(), expected.expose()) {
                if self.node_revoked(worker_id).await? {
                    return Err(AuthError::forbidden("Node credential revoked"));
                }
                return Ok(Identity {
                    role: Role::Worker,
                    name: Some(worker_id.clone()),
                });
            }
        }
        for brain in &tokens.brains {
            if ct_eq(token.as_bytes(), brain.token.expose()) {
                return Ok(Identity {
                    role: Role::Brain,
                    name: Some(brain.name.clone()),
                });
            }
        }
        if let Some(node_id) = self.node_identity(token).await? {
            return Ok(Identity {
                role: Role::Worker,
                name: Some(node_id),
            });
        }
        Err(required())
    }

    async fn nodes(&self) -> Result<Vec<kordlet_types::EntityDoc>, AuthError> {
        let pool = self.inner.journal.readers();
        Ok(
            tokio::task::spawn_blocking(move || pool.entities_of(kordlet_domain::entities::node::KIND))
                .await
                .map_err(|_| AuthError::Internal)??,
        )
    }

    async fn node_revoked(&self, worker_id: &str) -> Result<bool, AuthError> {
        Ok(self
            .nodes()
            .await?
            .iter()
            .any(|n| n.id == worker_id && n.doc.get("revoked").and_then(serde_json::Value::as_bool) == Some(true)))
    }

    /// An enrolled, unrevoked node whose credential hash is the token's (`swarmhub/management.py:138-144`).
    async fn node_identity(&self, token: &str) -> Result<Option<String>, AuthError> {
        let digest = token_hash(token);
        Ok(self
            .nodes()
            .await?
            .into_iter()
            .find(|n| {
                n.doc.get("revoked").and_then(serde_json::Value::as_bool) != Some(true)
                    && ct_eq(
                        n.doc
                            .get("credential_hash")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .as_bytes(),
                        digest.as_bytes(),
                    )
            })
            .map(|n| n.id))
    }
}

/// Whether a request comes from a bearer client: it carries a non-empty `Authorization` header. An empty one is no
/// credential, so the request is a browser's (its session cookie), for [`Auth::identify`] and for the v2 mutation
/// headers alike.
pub fn bearer_client(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::AUTHORIZATION)
        .is_some_and(|v| !v.as_bytes().is_empty())
}

impl FromRequestParts<AppState> for Identity {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        Ok(state.auth.identify(&parts.headers).await?)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn config(rp_id: &str, origin: &str) -> AuthConfig {
        AuthConfig {
            rp_id: rp_id.into(),
            origin: origin.into(),
            ..AuthConfig::default()
        }
    }

    #[test]
    fn remote_http_and_mismatched_rp_domain_are_rejected() {
        for (rp, origin) in [
            ("example.com", "http://example.com"),
            ("example.com", "https://attacker.invalid"),
            ("example.com", "https://example.com/extra"),
            ("example.com", "https://example.com?q=1"),
            ("example.com", "https://user@example.com"),
            ("exa mple.com", "https://example.com"),
            ("example.com", "example.com"),
        ] {
            assert_eq!(
                AuthSettings::new(&config(rp, origin)).unwrap_err(),
                AuthError::invalid("Passkeys require a stable HTTPS origin and matching RP domain"),
                "{rp} {origin}"
            );
        }
    }

    #[test]
    fn valid_origins_are_normalised() {
        let s = AuthSettings::new(&config("localhost", "http://localhost:8788")).unwrap();
        assert!(s.enabled);
        assert_eq!(s.origin, "http://localhost:8788");
        let s = AuthSettings::new(&config("example.com", "HTTPS://hub.example.com/")).unwrap();
        assert_eq!(s.origin, "https://hub.example.com");
        assert_eq!(s.session_seconds, 30 * 86_400);
    }

    #[test]
    fn disabled_without_rp_or_origin_and_session_days_bounded() {
        assert!(!AuthSettings::new(&AuthConfig::default()).unwrap().enabled);
        let off = AuthConfig {
            enabled: false,
            ..config("localhost", "http://localhost")
        };
        assert!(!AuthSettings::new(&off).unwrap().enabled);
        for days in [0, 91] {
            let c = AuthConfig {
                session_days: days,
                ..AuthConfig::default()
            };
            assert_eq!(
                AuthSettings::new(&c).unwrap_err(),
                AuthError::invalid("Session lifetime must be 1–90 days")
            );
        }
        let long = AuthConfig {
            rp_name: "x".repeat(150),
            ..AuthConfig::default()
        };
        assert_eq!(AuthSettings::new(&long).unwrap().rp_name.len(), 100);
    }

    #[test]
    fn netloc_and_hostname_follow_urlsplit() {
        assert_eq!(origin_netloc("https://a.example.com:8443/x"), "a.example.com:8443");
        assert_eq!(origin_netloc("null"), "");
        assert_eq!(hostname("[::1]:80").as_deref(), Some("::1"));
        assert_eq!(hostname("Host.Example:1").as_deref(), Some("host.example"));
        assert_eq!(hostname(""), None);
    }

    #[test]
    fn token_hash_is_sha256_hex() {
        assert_eq!(
            token_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(token_urlsafe(48).unwrap().len(), 64);
    }

    #[test]
    fn debug_never_prints_tokens() {
        let tokens = Tokens {
            admin: Some(Secret::from_string("admin-secret-value-123456".into())),
            workers: vec![(
                "worker-1".into(),
                Secret::from_string("worker-secret-value-123456".into()),
            )],
            brains: vec![BrainToken {
                name: "brain".into(),
                token: Secret::from_string("brain-secret-value-1234567".into()),
                scopes: vec!["runs:read".into()],
                projects: vec!["demo".into()],
            }],
        };
        let text = format!("{tokens:?}");
        assert!(!text.contains("secret-value"), "{text}");
        assert!(text.contains("worker-1"));
    }
}
