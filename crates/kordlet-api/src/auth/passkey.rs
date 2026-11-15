//! Passkey enrollment and sign-in ceremonies (frozen surface F10).
//!
//! Ports `swarmhub/auth.py:129-262`. A challenge is issued with a random id that the client sends back; only the
//! id's SHA-256 is stored, it expires after 120 s, at most 256 are pending, and taking one deletes it in its own
//! committed transaction **before** the response is verified, so a failed or forged response can never replay it.
//! At most 32 passkeys are enrolled; the credential id and key have size limits; the stored counter must not have
//! moved between verification and the update; revoking a passkey revokes its sessions.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::identity::{Auth, AuthError, random_bytes, token_hash, token_urlsafe, tx_read, tx_write};
use super::session::{new_session, revoke_where};
use super::webauthn::{self, b64_decode, b64_encode};
use kordlet_journal::{Tx, TxError};
use kordlet_types::TsUs;

/// Storage key of the enrolled passkeys.
pub const CREDENTIALS: &str = "credentials";
/// Storage key of the pending challenges.
pub const CHALLENGES: &str = "challenges";
/// Storage key of the owner's WebAuthn user handle.
pub const ADMIN_USER: &str = "admin_user";
/// Set once v1's sign-in rows were carried into this store ([`import_v1_passthrough`]).
pub const V1_CARRIED: &str = "v1_sign_in_carried";

/// Passkeys enrolled at most.
pub const MAX_PASSKEYS: usize = 32;
/// Pending challenges at most.
pub const MAX_PENDING: usize = 256;
/// Challenge lifetime in microseconds.
pub const CHALLENGE_US: i64 = 120 * TsUs::SECOND;
/// Largest credential response accepted, in bytes of JSON.
pub const MAX_RESPONSE_JSON: usize = 65_536;

/// One enrolled passkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialRow {
    /// The credential id, unpadded base64url (v1's primary key).
    pub id: String,
    /// The owner's name for it.
    pub name: String,
    /// The COSE public key as the authenticator sent it, unpadded base64url.
    pub public_key: String,
    /// The last signature counter seen.
    pub sign_count: u32,
    /// When it was enrolled (RFC 3339).
    pub created_at: String,
    /// When it last signed in (RFC 3339).
    pub last_used_at: Option<String>,
}

/// One pending challenge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeRow {
    /// SHA-256 hex of the challenge id handed to the client.
    pub id: String,
    /// `registration` or `login`.
    pub purpose: String,
    /// The challenge bytes, unpadded base64url.
    pub challenge: String,
    /// Expiry, unix microseconds.
    pub expires_us: i64,
    /// The passkey name requested at registration.
    pub name: String,
}

/// A completed approval ceremony.
#[derive(Debug)]
pub struct ApprovalCeremony {
    pub approval_id: String,
    pub nonce: String,
    pub challenge: Vec<u8>,
    pub started_us: i64,
}

/// What a completed ceremony hands the HTTP layer: the reply body and the session token for the cookie, which never
/// goes into the body.
#[derive(Debug)]
pub struct Completed {
    /// `{"ok": true}`.
    pub body: Value,
    /// The new session's cookie token.
    pub session_token: String,
}

fn passkey_event(kind: &str, credential_id: &str) -> Result<kordlet_types::NewEvent, TxError> {
    let mut data = Map::new();
    data.insert("credential_id".into(), json!(credential_id));
    let mut event = kordlet_domain::view::v1_event(kind, data, None)
        .ok_or_else(|| TxError::Invalid(format!("{kind} is not a v1 event kind")))?;
    event.actor = "admin".to_string();
    Ok(event)
}

/// The owner's user handle, made on first use (v1 makes it at start with `INSERT OR IGNORE`).
fn admin_user(tx: &mut Tx<'_>, fresh: Vec<u8>) -> Result<Vec<u8>, TxError> {
    if let Some(text) = tx_read::<String>(tx, ADMIN_USER)? {
        return b64_decode(&text).ok_or_else(|| TxError::Corrupt("admin user handle".into()));
    }
    tx_write(tx, ADMIN_USER, &b64_encode(&fresh))?;
    Ok(fresh)
}

/// Stores a challenge after dropping expired ones (`swarmhub/auth.py:129-137`).
fn put_challenge(tx: &mut Tx<'_>, row: ChallengeRow, now: TsUs) -> Result<Result<(), AuthError>, TxError> {
    let mut pending: Vec<ChallengeRow> = tx_read(tx, CHALLENGES)?.unwrap_or_default();
    pending.retain(|c| c.expires_us >= now.0);
    if pending.len() >= MAX_PENDING {
        // The expired ones are still dropped, as v1 commits its DELETE before raising.
        tx_write(tx, CHALLENGES, &pending)?;
        return Ok(Err(AuthError::RateLimited(
            "Too many pending authentication requests".into(),
        )));
    }
    pending.push(row);
    tx_write(tx, CHALLENGES, &pending)?;
    Ok(Ok(()))
}

fn valid_challenge_id(id: &str) -> bool {
    (40..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A v1 passkey row as the importer finds it in `auth_credentials`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1Credential {
    pub id: String,
    pub name: String,
    /// The COSE key bytes, as py_webauthn returned them.
    pub public_key: Vec<u8>,
    pub sign_count: i64,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

/// Imports v1 passkeys and the owner's user handle inside a writer transaction. Key bytes are copied unchanged;
/// a credential already stored under the same id is replaced.
pub fn import_v1_credentials(
    tx: &mut Tx<'_>,
    admin_user_handle: &[u8],
    rows: &[V1Credential],
) -> Result<usize, TxError> {
    if admin_user_handle.is_empty() || admin_user_handle.len() > 64 {
        return Err(TxError::Invalid("a v1 user handle has 1 to 64 bytes".into()));
    }
    tx_write(tx, ADMIN_USER, &b64_encode(admin_user_handle))?;
    let mut stored: Vec<CredentialRow> = tx_read(tx, CREDENTIALS)?.unwrap_or_default();
    for row in rows {
        if row.id.is_empty() || row.id.len() > 4096 || row.public_key.is_empty() || row.public_key.len() > 8192 {
            return Err(TxError::Invalid("a v1 passkey breaks the size limits".into()));
        }
        stored.retain(|c| c.id != row.id);
        stored.push(CredentialRow {
            id: row.id.clone(),
            name: row.name.clone(),
            public_key: b64_encode(&row.public_key),
            sign_count: u32::try_from(row.sign_count.max(0)).unwrap_or(u32::MAX),
            created_at: row.created_at.clone(),
            last_used_at: row.last_used_at.clone(),
        });
    }
    stored.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    tx_write(tx, CREDENTIALS, &stored)?;
    Ok(rows.len())
}

/// The flip's sign-in carry-over: v1's `auth_credentials`, `auth_meta` and `auth_sessions` rows, as the importer kept
/// them verbatim (`kordlet_compat_v1::import::auth`, blobs as `{"$base64": ...}`), moved into the identity store. Only
/// passkeys whose id is not stored yet are added (a passkey already here keeps its own sign count), the owner's user
/// handle only when none is stored, and only the live sessions (not revoked, not expired at `now`) of the passkeys
/// added. Answers how many passkeys were added; a second run adds none.
pub fn import_v1_passthrough(tx: &mut Tx<'_>, rows: &[(String, Value)], now: TsUs) -> Result<usize, TxError> {
    use base64::Engine as _;
    // Once only: a passkey the owner removes here afterwards must not come back from the lingering v1 rows.
    if tx_read::<bool>(tx, V1_CARRIED)? == Some(true) {
        return Ok(0);
    }
    tx_write(tx, V1_CARRIED, &true)?;
    let blob = |v: Option<&Value>| -> Option<Vec<u8>> {
        let text = v?.get("$base64")?.as_str()?;
        base64::engine::general_purpose::STANDARD.decode(text).ok()
    };
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    let stored: Vec<CredentialRow> = tx_read(tx, CREDENTIALS)?.unwrap_or_default();
    let mut credentials = Vec::new();
    for (table, row) in rows {
        if table != "auth_credentials" {
            continue;
        }
        let (Some(id), Some(public_key)) = (text(row.get("id")), blob(row.get("public_key"))) else {
            continue;
        };
        if stored.iter().any(|c| c.id == id) {
            continue;
        }
        credentials.push(V1Credential {
            id,
            name: text(row.get("name")).unwrap_or_else(|| "Imported passkey".into()),
            public_key,
            sign_count: row.get("sign_count").and_then(Value::as_i64).unwrap_or(0),
            created_at: text(row.get("created_at")).unwrap_or_default(),
            last_used_at: text(row.get("last_used_at")),
        });
    }
    if credentials.is_empty() {
        return Ok(0);
    }
    let handle = match tx_read::<String>(tx, ADMIN_USER)? {
        Some(t) => b64_decode(&t).ok_or_else(|| TxError::Corrupt("admin user handle".into()))?,
        None => rows
            .iter()
            .find(|(t, r)| t == "auth_meta" && r.get("id").and_then(Value::as_str) == Some("admin_user"))
            .and_then(|(_, r)| blob(r.get("value")))
            .ok_or_else(|| TxError::Invalid("v1 passkeys without v1's owner user handle".into()))?,
    };
    let added = import_v1_credentials(tx, &handle, &credentials)?;
    let now_s = now.0 as f64 / 1_000_000.0;
    let sessions: Vec<super::session::V1Session> = rows
        .iter()
        .filter(|(t, _)| t == "auth_sessions")
        .filter_map(|(_, r)| {
            let f = |k: &str| r.get(k).and_then(Value::as_f64);
            let session = super::session::V1Session {
                id: text(r.get("id"))?,
                token_hash: text(r.get("token_hash"))?,
                credential_id: text(r.get("credential_id"))?,
                created: f("created")?,
                last_seen: f("last_seen").or_else(|| f("created"))?,
                expires: f("expires")?,
                revoked: r
                    .get("revoked")
                    .is_some_and(|v| v.as_i64().unwrap_or(0) != 0 || v.as_bool() == Some(true)),
            };
            (!session.revoked && session.expires > now_s && credentials.iter().any(|c| c.id == session.credential_id))
                .then_some(session)
        })
        .collect();
    if !sessions.is_empty() {
        super::session::import_v1_sessions(tx, &sessions)?;
    }
    Ok(added)
}

impl Auth {
    fn require_enabled(&self) -> Result<(), AuthError> {
        if self.enabled() {
            Ok(())
        } else {
            Err(AuthError::invalid("Passkeys are not configured"))
        }
    }

    /// The enrolled passkeys, oldest first.
    pub async fn credentials(&self) -> Result<Vec<CredentialRow>, AuthError> {
        Ok(self.read(CREDENTIALS).await?.unwrap_or_default())
    }

    async fn challenge(&self, purpose: &'static str, challenge: Vec<u8>, name: String) -> Result<String, AuthError> {
        let id = token_urlsafe(32)?;
        let now = self.now();
        let row = ChallengeRow {
            id: token_hash(&id),
            purpose: purpose.to_string(),
            challenge: b64_encode(&challenge),
            expires_us: now.0 + CHALLENGE_US,
            name,
        };
        self.write(move |tx| put_challenge(tx, row, now)).await??;
        Ok(id)
    }

    /// Consumes a challenge and checks the response's envelope (`swarmhub/auth.py:139-159`). The deletion is
    /// committed before anything is verified.
    async fn take(&self, body: &Value, purpose: &str) -> Result<(ChallengeRow, Value), AuthError> {
        let expired = || AuthError::invalid("Invalid or expired authentication challenge");
        let id = body.get("challenge_id").and_then(Value::as_str).unwrap_or("");
        if !valid_challenge_id(id) {
            return Err(expired());
        }
        let digest = token_hash(id);
        let row = self
            .write(move |tx| {
                let mut pending: Vec<ChallengeRow> = tx_read(tx, CHALLENGES)?.unwrap_or_default();
                let found = pending.iter().position(|c| c.id == digest).map(|i| pending.remove(i));
                if found.is_some() {
                    tx_write(tx, CHALLENGES, &pending)?;
                }
                Ok(found)
            })
            .await?;
        let now = self.now();
        let row = match row {
            Some(row) if row.purpose == purpose && row.expires_us > now.0 => row,
            _ => return Err(expired()),
        };
        let invalid = || AuthError::invalid("Invalid credential response");
        let credential = body.get("credential").filter(|c| c.is_object()).ok_or_else(invalid)?;
        if serde_json::to_vec(credential).map_or(usize::MAX, |v| v.len()) > MAX_RESPONSE_JSON {
            return Err(invalid());
        }
        let client: Value = credential
            .pointer("/response/clientDataJSON")
            .and_then(Value::as_str)
            .and_then(b64_decode)
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .ok_or_else(invalid)?;
        if !client.is_object() || client.get("crossOrigin").is_some_and(|v| v != &Value::Bool(false)) {
            return Err(invalid());
        }
        Ok((row, credential.clone()))
    }

    /// Starts enrolling a passkey (`swarmhub/auth.py:161-178`). The HTTP caller must already be the owner.
    pub async fn begin_registration(&self, body: &Value) -> Result<Value, AuthError> {
        self.require_enabled()?;
        let name = match body.get("name") {
            None => "My passkey",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => "",
        };
        let name = name.trim();
        if !(1..=100).contains(&name.chars().count()) {
            return Err(AuthError::invalid("Passkey name must contain 1–100 characters"));
        }
        let credentials = self.credentials().await?;
        if credentials.len() >= MAX_PASSKEYS {
            return Err(AuthError::invalid("Passkey limit reached"));
        }
        let fresh = random_bytes(32)?;
        let user = self.write(move |tx| admin_user(tx, fresh)).await?;
        let challenge = random_bytes(64)?;
        let exclude: Vec<String> = credentials.into_iter().map(|c| c.id).collect();
        let settings = self.settings();
        let options = webauthn::registration_options(
            &settings.relying_party(),
            &settings.rp_name,
            &user,
            &challenge,
            &exclude,
        );
        let challenge_id = self.challenge("registration", challenge, name.to_string()).await?;
        Ok(json!({"challenge_id": challenge_id, "publicKey": options}))
    }

    /// Completes enrolment, records `auth.passkey_registered` and opens a session (`swarmhub/auth.py:188-208`).
    pub async fn complete_registration(&self, body: &Value) -> Result<Completed, AuthError> {
        self.require_enabled()?;
        let (row, credential) = self.take(body, "registration").await?;
        let failed = || AuthError::invalid("Passkey registration verification failed");
        let challenge = b64_decode(&row.challenge).ok_or_else(failed)?;
        let verified = webauthn::verify_registration(&credential, &challenge, &self.settings().relying_party())
            .map_err(|_| failed())?;
        let credential_id = b64_encode(&verified.credential_id);
        if credential_id.is_empty()
            || credential_id.len() > 4096
            || verified.public_key.is_empty()
            || verified.public_key.len() > 8192
        {
            return Err(failed());
        }
        let now = self.now();
        let lifetime = self.session_seconds();
        let token = token_urlsafe(48)?;
        let session_id = token_urlsafe(18)?;
        let entry = CredentialRow {
            id: credential_id.clone(),
            name: row.name,
            public_key: b64_encode(&verified.public_key),
            sign_count: verified.sign_count,
            created_at: kordlet_types::rfc3339(now),
            last_used_at: None,
        };
        let token = self
            .write(move |tx| {
                let mut stored: Vec<CredentialRow> = tx_read(tx, CREDENTIALS)?.unwrap_or_default();
                if stored.iter().any(|c| c.id == entry.id) {
                    return Ok(Err(AuthError::invalid("Passkey is already registered")));
                }
                stored.push(entry);
                tx_write(tx, CREDENTIALS, &stored)?;
                tx.append(vec![passkey_event("auth.passkey_registered", &credential_id)?], now)?;
                new_session(tx, &credential_id, now, lifetime, token, session_id).map(Ok)
            })
            .await??;
        Ok(Completed {
            body: json!({"ok": true}),
            session_token: token,
        })
    }

    /// Starts a sign-in (`swarmhub/auth.py:210-219`).
    pub async fn begin_login(&self) -> Result<Value, AuthError> {
        self.require_enabled()?;
        let credentials = self.credentials().await?;
        if credentials.is_empty() {
            return Err(AuthError::invalid("No passkey has been enrolled by an administrator"));
        }
        let challenge = random_bytes(64)?;
        let allow: Vec<String> = credentials.into_iter().map(|c| c.id).collect();
        let options = webauthn::authentication_options(&self.settings().relying_party(), &challenge, &allow);
        let challenge_id = self.challenge("login", challenge, String::new()).await?;
        Ok(json!({"challenge_id": challenge_id, "publicKey": options}))
    }

    /// Completes a sign-in and opens a session (`swarmhub/auth.py:221-246`).
    pub async fn complete_login(&self, body: &Value) -> Result<Completed, AuthError> {
        self.require_enabled()?;
        let (row, credential) = self.take(body, "login").await?;
        let failed = || AuthError::invalid("Passkey authentication failed");
        let credential_id = match credential.get("id") {
            Some(Value::String(id)) if id.len() <= 4096 => id.clone(),
            _ => return Err(failed()),
        };
        let stored = self
            .credentials()
            .await?
            .into_iter()
            .find(|c| c.id == credential_id)
            .ok_or_else(failed)?;
        let user: Option<String> = self.read(ADMIN_USER).await?;
        let user = user.and_then(|u| b64_decode(&u)).unwrap_or_default();
        match credential.pointer("/response/userHandle") {
            None | Some(Value::Null) => {}
            Some(Value::String(handle)) => {
                let handle = b64_decode(handle).ok_or_else(failed)?;
                if user.is_empty() || !webauthn::ct_eq(&handle, &user) {
                    return Err(failed());
                }
            }
            Some(_) => return Err(failed()),
        }
        let challenge = b64_decode(&row.challenge).ok_or_else(failed)?;
        let key = b64_decode(&stored.public_key).ok_or_else(failed)?;
        let verified = webauthn::verify_authentication(
            &credential,
            &challenge,
            &self.settings().relying_party(),
            &key,
            stored.sign_count,
        )
        .map_err(|_| failed())?;
        let now = self.now();
        let lifetime = self.session_seconds();
        let token = token_urlsafe(48)?;
        let session_id = token_urlsafe(18)?;
        let before = stored.sign_count;
        let token = self
            .write(move |tx| {
                let mut all: Vec<CredentialRow> = tx_read(tx, CREDENTIALS)?.unwrap_or_default();
                let Some(entry) = all.iter_mut().find(|c| c.id == credential_id) else {
                    return Ok(Err(AuthError::invalid("Passkey changed during authentication; retry")));
                };
                if entry.sign_count != before {
                    return Ok(Err(AuthError::invalid("Passkey changed during authentication; retry")));
                }
                entry.sign_count = verified.new_sign_count;
                entry.last_used_at = Some(kordlet_types::rfc3339(now));
                tx_write(tx, CREDENTIALS, &all)?;
                new_session(tx, &credential_id, now, lifetime, token, session_id).map(Ok)
            })
            .await??;
        Ok(Completed {
            body: json!({"ok": true}),
            session_token: token,
        })
    }

    /// Starts the passkey ceremony of a T3 approval (`ARCHITECTURE.md` 8.5): a random nonce of this ceremony, and the
    /// challenge derived from the approval's id, its payload hash and that nonce, kept like a sign-in challenge
    /// (single use, 120 s) under the purpose `approval`. A captured assertion matches no other ceremony.
    pub async fn begin_approval(&self, approval_id: &str, payload_sha256: &str) -> Result<Value, AuthError> {
        self.require_enabled()?;
        let nonce = b64_encode(&random_bytes(16)?);
        let challenge = kordlet_domain::approval::t3_challenge(approval_id, payload_sha256, &nonce);
        let credentials = self.credentials().await?;
        if credentials.is_empty() {
            return Err(AuthError::invalid("No passkey has been enrolled by an administrator"));
        }
        let allow: Vec<String> = credentials.into_iter().map(|c| c.id).collect();
        let options = webauthn::authentication_options(&self.settings().relying_party(), &challenge, &allow);
        let challenge_id = self
            .challenge("approval", challenge.to_vec(), approval_id.to_string())
            .await?;
        Ok(json!({"challenge_id": challenge_id, "publicKey": options}))
    }

    /// Completes the passkey ceremony of an approval: the challenge is taken (once), the assertion verified against an
    /// enrolled passkey and its counter moved on, and no session is opened. Answers the approval id the ceremony was
    /// started for, the ceremony's nonce, the challenge it signed and when the ceremony started (microseconds).
    pub async fn complete_approval(&self, body: &Value) -> Result<ApprovalCeremony, AuthError> {
        self.require_enabled()?;
        let (row, credential) = self.take(body, "approval").await?;
        let failed = || AuthError::invalid("Passkey authentication failed");
        let credential_id = match credential.get("id") {
            Some(Value::String(id)) if id.len() <= 4096 => id.clone(),
            _ => return Err(failed()),
        };
        let stored = self
            .credentials()
            .await?
            .into_iter()
            .find(|c| c.id == credential_id)
            .ok_or_else(failed)?;
        let challenge = b64_decode(&row.challenge).ok_or_else(failed)?;
        let key = b64_decode(&stored.public_key).ok_or_else(failed)?;
        let verified = webauthn::verify_authentication(
            &credential,
            &challenge,
            &self.settings().relying_party(),
            &key,
            stored.sign_count,
        )
        .map_err(|_| failed())?;
        let now = self.now();
        let before = stored.sign_count;
        self.write(move |tx| {
            let mut all: Vec<CredentialRow> = tx_read(tx, CREDENTIALS)?.unwrap_or_default();
            let Some(entry) = all.iter_mut().find(|c| c.id == credential_id) else {
                return Ok(Err(AuthError::invalid("Passkey changed during authentication; retry")));
            };
            if entry.sign_count != before {
                return Ok(Err(AuthError::invalid("Passkey changed during authentication; retry")));
            }
            entry.sign_count = verified.new_sign_count;
            entry.last_used_at = Some(kordlet_types::rfc3339(now));
            tx_write(tx, CREDENTIALS, &all)?;
            Ok(Ok(()))
        })
        .await??;
        let (approval_id, nonce) = row.name.split_once('\n').ok_or_else(failed)?;
        Ok(ApprovalCeremony {
            approval_id: approval_id.to_string(),
            nonce: nonce.to_string(),
            challenge,
            started_us: row.expires_us - CHALLENGE_US,
        })
    }

    /// Removes a passkey, revokes its sessions and records `auth.passkey_revoked` (`swarmhub/auth.py:257-262`).
    pub async fn revoke_passkey(&self, credential_id: &str) -> Result<Value, AuthError> {
        let id = credential_id.to_string();
        let now = self.now();
        self.write(move |tx| {
            let mut all: Vec<CredentialRow> = tx_read(tx, CREDENTIALS)?.unwrap_or_default();
            let before = all.len();
            all.retain(|c| c.id != id);
            if all.len() != before {
                tx_write(tx, CREDENTIALS, &all)?;
            }
            revoke_where(tx, |s| s.credential_id == id)?;
            let clipped: String = id.chars().take(4096).collect();
            tx.append(vec![passkey_event("auth.passkey_revoked", &clipped)?], now)?;
            Ok(())
        })
        .await?;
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

/// Registration point: the routes this module serves. The v1 passkey routes are served by the compatibility crate
/// (`/api/v1/auth/*`) through the functions above; the v2 UI's own routes join here.
pub fn routes() -> axum::Router<crate::state::AppState> {
    axum::Router::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_ids_follow_the_v1_pattern() {
        assert!(valid_challenge_id(&"a".repeat(43)));
        assert!(!valid_challenge_id(&"a".repeat(39)));
        assert!(!valid_challenge_id(&"a".repeat(65)));
        assert!(!valid_challenge_id(&format!("{}+", "a".repeat(42))));
    }

    #[test]
    fn passkey_events_are_v1_kinds() {
        let e = passkey_event("auth.passkey_registered", "abc").unwrap();
        assert_eq!(e.event.kind(), "auth.passkey_registered");
        assert_eq!(e.stream, "system");
        assert!(passkey_event("auth.not_a_kind", "abc").is_err());
    }
}
