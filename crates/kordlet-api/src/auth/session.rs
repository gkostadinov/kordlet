//! Durable, revocable browser sessions (frozen surface F10).
//!
//! Ports `swarmhub/auth.py:96-127, 180-186, 248-274`: a session token is 48 random bytes as base64url, handed to
//! the browser once in the `kordlet_session` cookie (HttpOnly, SameSite=Strict, Secure on https) and stored only as
//! its SHA-256. A session is valid until it expires or is revoked; `last_seen` is refreshed at most once a minute;
//! sessions that expired more than a day ago are dropped when a new one is made; revoking a passkey revokes its
//! sessions. A session imported from v1 keeps its token hash, so the owner stays signed in across the flip.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::identity::{Auth, AuthError, token_hash, token_urlsafe, tx_read, tx_write};
use kordlet_journal::{Tx, TxError};
use kordlet_types::TsUs;

/// The cookie name.
pub const COOKIE: &str = "kordlet_session";
/// The storage key of the session list.
pub const SESSIONS: &str = "sessions";
/// How long an expired session is kept before it is dropped, in microseconds.
const KEEP_EXPIRED_US: i64 = 86_400 * TsUs::SECOND;
/// `last_seen` is refreshed when it is older than this, in microseconds.
const SEEN_REFRESH_US: i64 = 60 * TsUs::SECOND;

/// One stored session. Times are unix microseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    /// The public session id (v1: `token_urlsafe(18)`).
    pub id: String,
    /// SHA-256 hex of the cookie token.
    pub token_hash: String,
    /// The passkey that opened the session.
    pub credential_id: String,
    pub created_us: i64,
    pub last_seen_us: i64,
    pub expires_us: i64,
    pub revoked: bool,
}

impl SessionRow {
    fn live(&self, now: TsUs) -> bool {
        !self.revoked && self.expires_us > now.0
    }
}

/// The session token in a `Cookie` header, as v1 accepts it: at most 8,192 bytes of header, and a token of 40 to 128
/// base64url characters. When the cookie appears more than once the last one counts, as with Python's
/// `SimpleCookie`.
pub fn cookie_token(cookie: &str) -> Option<&str> {
    if cookie.len() > 8192 {
        return None;
    }
    let token = cookie
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .filter(|(name, _)| name.trim() == COOKIE)
        .map(|(_, value)| value.trim())
        .next_back()?;
    let ok = (40..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    ok.then_some(token)
}

/// The `Set-Cookie` value that hands a new session to the browser.
pub fn set_cookie(token: &str, max_age_seconds: i64, secure: bool) -> String {
    format!(
        "{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_seconds}{}",
        if secure { "; Secure" } else { "" }
    )
}

/// The `Set-Cookie` value that clears the session cookie.
pub fn clear_cookie() -> String {
    format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

/// Makes a session for a credential inside a writer transaction and returns its token
/// (`swarmhub/auth.py:180-186`). The token appears nowhere else.
pub(crate) fn new_session(
    tx: &mut Tx<'_>,
    credential_id: &str,
    now: TsUs,
    lifetime_seconds: i64,
    token: String,
    id: String,
) -> Result<String, TxError> {
    let mut sessions: Vec<SessionRow> = tx_read(tx, SESSIONS)?.unwrap_or_default();
    sessions.retain(|s| s.expires_us >= now.0 - KEEP_EXPIRED_US);
    sessions.push(SessionRow {
        id,
        token_hash: token_hash(&token),
        credential_id: credential_id.to_string(),
        created_us: now.0,
        last_seen_us: now.0,
        expires_us: now.0 + lifetime_seconds * TsUs::SECOND,
        revoked: false,
    });
    tx_write(tx, SESSIONS, &sessions)?;
    Ok(token)
}

/// Revokes every session matching `pick` inside a writer transaction.
pub(crate) fn revoke_where(tx: &mut Tx<'_>, pick: impl Fn(&SessionRow) -> bool) -> Result<(), TxError> {
    let mut sessions: Vec<SessionRow> = tx_read(tx, SESSIONS)?.unwrap_or_default();
    let mut changed = false;
    for s in sessions.iter_mut().filter(|s| pick(s)) {
        if !s.revoked {
            s.revoked = true;
            changed = true;
        }
    }
    if changed {
        tx_write(tx, SESSIONS, &sessions)?;
    }
    Ok(())
}

/// A session as v1's importer finds it in `auth_sessions` (times are float unix seconds).
#[derive(Debug, Clone, PartialEq)]
pub struct V1Session {
    pub id: String,
    pub token_hash: String,
    pub credential_id: String,
    pub created: f64,
    pub last_seen: f64,
    pub expires: f64,
    pub revoked: bool,
}

fn seconds_to_us(seconds: f64) -> i64 {
    // Rounded to the microsecond, as v1 wrote `time.time()`; saturating for absurd values.
    (seconds * 1_000_000.0).round() as i64
}

/// Imports v1 sessions inside a writer transaction, replacing a stored session with the same id. The token hash is
/// copied unchanged, so the browser's existing cookie keeps working.
pub fn import_v1_sessions(tx: &mut Tx<'_>, rows: &[V1Session]) -> Result<usize, TxError> {
    let mut sessions: Vec<SessionRow> = tx_read(tx, SESSIONS)?.unwrap_or_default();
    for row in rows {
        let valid_hash = row.token_hash.len() == 64 && row.token_hash.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_hash || row.id.is_empty() {
            return Err(TxError::Invalid(
                "a v1 session needs an id and a SHA-256 token hash".into(),
            ));
        }
        sessions.retain(|s| s.id != row.id);
        sessions.push(SessionRow {
            id: row.id.clone(),
            token_hash: row.token_hash.to_ascii_lowercase(),
            credential_id: row.credential_id.clone(),
            created_us: seconds_to_us(row.created),
            last_seen_us: seconds_to_us(row.last_seen),
            expires_us: seconds_to_us(row.expires),
            revoked: row.revoked,
        });
    }
    sessions.sort_by_key(|s| s.created_us);
    tx_write(tx, SESSIONS, &sessions)?;
    Ok(rows.len())
}

impl Auth {
    /// The live session a cookie names, if passkeys are on (`swarmhub/auth.py:106-112`).
    pub(crate) async fn session(&self, cookie: &str) -> Result<Option<SessionRow>, AuthError> {
        let Some(token) = cookie_token(cookie) else {
            return Ok(None);
        };
        if !self.enabled() {
            return Ok(None);
        }
        let digest = token_hash(token);
        let now = self.now();
        let sessions: Vec<SessionRow> = self.read(SESSIONS).await?.unwrap_or_default();
        Ok(sessions
            .into_iter()
            .find(|s| super::webauthn::ct_eq(s.token_hash.as_bytes(), digest.as_bytes()) && s.live(now)))
    }

    /// Whether the cookie carries a live owner session; refreshes `last_seen` when it is over a minute old
    /// (`swarmhub/auth.py:114-121`).
    pub async fn session_identity(&self, cookie: &str) -> Result<bool, AuthError> {
        let Some(session) = self.session(cookie).await? else {
            return Ok(false);
        };
        let now = self.now();
        if now.0 - session.last_seen_us > SEEN_REFRESH_US {
            self.write(move |tx| {
                let mut sessions: Vec<SessionRow> = tx_read(tx, SESSIONS)?.unwrap_or_default();
                if let Some(s) = sessions.iter_mut().find(|s| s.id == session.id) {
                    s.last_seen_us = now.0;
                    tx_write(tx, SESSIONS, &sessions)?;
                }
                Ok(())
            })
            .await?;
        }
        Ok(true)
    }

    /// `{passkeys_enabled, passkeys_registered, authenticated}` (`swarmhub/auth.py:123-127`).
    pub async fn status(&self, cookie: &str) -> Result<Value, AuthError> {
        let registered = self.credentials().await?.len();
        let authenticated = self.session_identity(cookie).await?;
        Ok(json!({
            "passkeys_enabled": self.enabled(),
            "passkeys_registered": registered,
            "authenticated": authenticated,
        }))
    }

    /// Makes a session outside any other change; for imports and tests. Returns the cookie token.
    pub async fn open_session(&self, credential_id: &str) -> Result<String, AuthError> {
        let token = token_urlsafe(48)?;
        let id = token_urlsafe(18)?;
        let now = self.now();
        let lifetime = self.session_seconds();
        let credential_id = credential_id.to_string();
        self.write(move |tx| new_session(tx, &credential_id, now, lifetime, token, id))
            .await
    }

    /// The passkeys and live sessions, marking the caller's own (`swarmhub/auth.py:248-255`). No token or hash is
    /// included.
    pub async fn devices(&self, cookie: &str) -> Result<Value, AuthError> {
        let current = self.session(cookie).await?;
        let keys: Vec<Value> = self
            .credentials()
            .await?
            .into_iter()
            .map(|c| json!({"id": c.id, "name": c.name, "created_at": c.created_at, "last_used_at": c.last_used_at}))
            .collect();
        let now = self.now();
        let mut sessions: Vec<SessionRow> = self.read(SESSIONS).await?.unwrap_or_default();
        sessions.retain(|s| s.live(now));
        sessions.sort_by_key(|s| s.created_us);
        let sessions: Vec<Value> = sessions
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "created_at": kordlet_types::rfc3339(TsUs(s.created_us)),
                    "last_seen": kordlet_types::rfc3339(TsUs(s.last_seen_us)),
                    "current": current.as_ref().is_some_and(|c| c.id == s.id),
                })
            })
            .collect();
        Ok(json!({"passkeys": keys, "sessions": sessions}))
    }

    /// Revokes one session by id (`swarmhub/auth.py:264-267`).
    pub async fn revoke_session(&self, session_id: &str) -> Result<Value, AuthError> {
        let id = session_id.to_string();
        self.write(move |tx| revoke_where(tx, |s| s.id == id)).await?;
        Ok(json!({"ok": true}))
    }

    /// Revokes the caller's own session (`swarmhub/auth.py:269-274`).
    pub async fn logout(&self, cookie: &str) -> Result<Value, AuthError> {
        if let Some(session) = self.session(cookie).await? {
            self.write(move |tx| revoke_where(tx, |s| s.id == session.id)).await?;
        }
        Ok(json!({"ok": true}))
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

/// Registration point: the routes this module serves. The v1 session routes are served by the compatibility crate
/// (`/api/v1/auth/*`) through the functions above; the v2 UI's own routes join here.
pub fn routes() -> axum::Router<crate::state::AppState> {
    axum::Router::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_token_follows_v1_rules() {
        let token = "a".repeat(64);
        assert_eq!(cookie_token(&format!("kordlet_session={token}")), Some(token.as_str()));
        assert_eq!(
            cookie_token(&format!("other=1; kordlet_session={token}; x=y")),
            Some(token.as_str())
        );
        for bad in [
            String::new(),
            "kordlet_session=short".into(),
            format!("kordlet_session={}", "x".repeat(10_000)),
            "invalid[=cookie".into(),
            format!("kordlet_session={}!", "a".repeat(50)),
            format!("kordlet_sessionx={token}"),
        ] {
            assert_eq!(cookie_token(&bad), None, "{bad}");
        }
        let later = "b".repeat(64);
        assert_eq!(
            cookie_token(&format!("kordlet_session={token}; kordlet_session={later}")),
            Some(later.as_str())
        );
    }

    #[test]
    fn set_cookie_has_the_v1_attributes() {
        let v = set_cookie("tok", 2_592_000, true);
        assert_eq!(
            v,
            "kordlet_session=tok; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000; Secure"
        );
        assert!(!set_cookie("tok", 1, false).contains("Secure"));
        assert_eq!(
            clear_cookie(),
            "kordlet_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
        );
    }

    #[test]
    fn seconds_convert_to_microseconds() {
        assert_eq!(seconds_to_us(1.5), 1_500_000);
        assert_eq!(seconds_to_us(1_700_000_000.123_456), 1_700_000_000_123_456);
    }
}
