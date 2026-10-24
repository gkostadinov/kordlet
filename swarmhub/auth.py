"""Optional WebAuthn passkeys and durable, revocable browser sessions."""
from __future__ import annotations
import base64
from collections import deque
from datetime import datetime, timezone
import hashlib
from http.cookies import SimpleCookie, CookieError
import json
import re
import secrets
import threading
import time
from urllib.parse import urlsplit


class AuthError(ValueError):
    pass


class AuthRateLimited(AuthError):
    pass


def _b64(value):
    return base64.urlsafe_b64encode(value).rstrip(b"=").decode("ascii")


def _unb64(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,4096}", value):
        raise AuthError("Invalid credential encoding")
    return base64.urlsafe_b64decode(value + "=" * (-len(value) % 4))


def _stamp(value=None):
    return datetime.fromtimestamp(time.time() if value is None else value, timezone.utc).isoformat()


class AuthManager:
    def __init__(self, store, config):
        self.store = store
        self.config = config.get("auth", {})
        self.enabled = bool(self.config.get("rp_id") and self.config.get("origin") and self.config.get("enabled", True))
        self.rp_id = self.config.get("rp_id", "")
        self.origin = self.config.get("origin", "")
        self.rp_name = str(self.config.get("rp_name", "Kordlet"))[:100]
        days = self.config.get("session_days", 30)
        if isinstance(days, bool) or not isinstance(days, int) or not 1 <= days <= 90:
            raise AuthError("Session lifetime must be 1–90 days")
        self.session_seconds = days * 86400
        if self.enabled:
            origin = urlsplit(self.origin)
            if (not isinstance(self.rp_id, str) or not re.fullmatch(r"[a-zA-Z0-9.-]{1,253}", self.rp_id)
                    or origin.scheme not in {"https", "http"} or not origin.hostname or origin.username or origin.password
                    or origin.query or origin.fragment or origin.path not in {"", "/"}
                    or not (origin.hostname == self.rp_id or origin.hostname.endswith("." + self.rp_id))
                    or origin.scheme == "http" and origin.hostname != "localhost"):
                raise AuthError("Passkeys require a stable HTTPS origin and matching RP domain")
            self.origin = origin.scheme + "://" + origin.netloc
        self._rates = {}
        self._rate_lock = threading.Lock()
        with self.store.lock:
            for sql in (
                "CREATE TABLE IF NOT EXISTS auth_credentials(id TEXT PRIMARY KEY,name TEXT NOT NULL,public_key BLOB NOT NULL,sign_count INTEGER NOT NULL,created_at TEXT NOT NULL,last_used_at TEXT)",
                "CREATE TABLE IF NOT EXISTS auth_challenges(id TEXT PRIMARY KEY,purpose TEXT NOT NULL,challenge BLOB NOT NULL,expires REAL NOT NULL,name TEXT NOT NULL)",
                "CREATE TABLE IF NOT EXISTS auth_sessions(id TEXT PRIMARY KEY,token_hash TEXT UNIQUE NOT NULL,credential_id TEXT NOT NULL,created REAL NOT NULL,last_seen REAL NOT NULL,expires REAL NOT NULL,revoked INTEGER NOT NULL DEFAULT 0)",
                "CREATE TABLE IF NOT EXISTS auth_meta(id TEXT PRIMARY KEY,value BLOB NOT NULL)",
            ):
                self.store.db.execute(sql)
            self.store.db.execute("INSERT OR IGNORE INTO auth_meta(id,value) VALUES('admin_user',?)", (secrets.token_bytes(32),))

    def _library(self):
        if not self.enabled:
            raise AuthError("Passkeys are not configured")
        try:
            import webauthn
            from webauthn.helpers import structs
        except ImportError:
            raise AuthError("Passkey support requires the optional webauthn package") from None
        return webauthn, structs

    def throttle(self, client_ip, action):
        key = (hashlib.sha256(str(client_ip)[:256].encode()).hexdigest(), str(action)[:50])
        stamp = time.monotonic()
        with self._rate_lock:
            for expired in [k for k, values in self._rates.items() if not values or values[-1] < stamp - 60]:
                del self._rates[expired]
            if key not in self._rates and len(self._rates) >= 1024:
                raise AuthRateLimited("Authentication is busy; retry later")
            attempts = self._rates.setdefault(key, deque())
            while attempts and attempts[0] < stamp - 60:
                attempts.popleft()
            if len(attempts) >= 12:
                raise AuthRateLimited("Too many authentication attempts; retry later")
            attempts.append(stamp)

    def _cookie_token(self, cookie):
        if not isinstance(cookie, str) or len(cookie) > 8192:
            return None
        try:
            parsed = SimpleCookie(); parsed.load(cookie)
            token = parsed["kordlet_session"].value
            return token if re.fullmatch(r"[A-Za-z0-9_-]{40,128}", token) else None
        except (KeyError, ValueError, CookieError):
            return None

    def _session(self, cookie):
        token = self._cookie_token(cookie)
        if not self.enabled or not token:
            return None
        row = self.store.db.execute("SELECT * FROM auth_sessions WHERE token_hash=? AND revoked=0 AND expires>?",
                                    (hashlib.sha256(token.encode()).hexdigest(), time.time())).fetchone()
        return dict(row) if row else None

    def session_identity(self, cookie):
        with self.store.transaction():
            session = self._session(cookie)
            if not session:
                return None
            if time.time() - session["last_seen"] > 60:
                self.store.db.execute("UPDATE auth_sessions SET last_seen=? WHERE id=?", (time.time(), session["id"]))
            return "admin"

    def status(self, cookie=None):
        with self.store.lock:
            registered = self.store.db.execute("SELECT COUNT(*) FROM auth_credentials").fetchone()[0]
        return {"passkeys_enabled": self.enabled, "passkeys_registered": registered,
                "authenticated": self.session_identity(cookie) == "admin"}

    def _challenge(self, purpose, challenge, name=""):
        challenge_id = secrets.token_urlsafe(32)
        with self.store.transaction():
            self.store.db.execute("DELETE FROM auth_challenges WHERE expires<?", (time.time(),))
            if self.store.db.execute("SELECT COUNT(*) FROM auth_challenges").fetchone()[0] >= 256:
                raise AuthRateLimited("Too many pending authentication requests")
            self.store.db.execute("INSERT INTO auth_challenges VALUES(?,?,?,?,?)",
                                  (hashlib.sha256(challenge_id.encode()).hexdigest(), purpose, challenge, time.time() + 120, name))
        return challenge_id

    def _take(self, body, purpose):
        challenge_id = body.get("challenge_id") if isinstance(body, dict) else None
        if not isinstance(challenge_id, str) or not re.fullmatch(r"[A-Za-z0-9_-]{40,64}", challenge_id):
            raise AuthError("Invalid or expired authentication challenge")
        digest = hashlib.sha256(challenge_id.encode()).hexdigest()
        # Commit consumption before verification; invalid signatures cannot replay a challenge.
        with self.store.transaction():
            row = self.store.db.execute("SELECT * FROM auth_challenges WHERE id=?", (digest,)).fetchone()
            self.store.db.execute("DELETE FROM auth_challenges WHERE id=?", (digest,))
        if not row or row["purpose"] != purpose or row["expires"] <= time.time():
            raise AuthError("Invalid or expired authentication challenge")
        credential = body.get("credential")
        if not isinstance(credential, dict) or len(json.dumps(credential)) > 65536:
            raise AuthError("Invalid credential response")
        try:
            client_data = json.loads(_unb64(credential["response"]["clientDataJSON"]))
            if client_data.get("crossOrigin", False) is not False:
                raise ValueError("Cross-origin ceremony refused")
        except Exception:
            raise AuthError("Invalid credential response") from None
        return dict(row), credential

    def begin_registration(self, body):
        """Internal method; the HTTP caller MUST already have administrator identity."""
        lib, structs = self._library()
        name = body.get("name", "My passkey") if isinstance(body, dict) else None
        if not isinstance(name, str) or not 1 <= len(name.strip()) <= 100:
            raise AuthError("Passkey name must contain 1–100 characters")
        with self.store.lock:
            rows = self.store.db.execute("SELECT id FROM auth_credentials").fetchall()
            if len(rows) >= 32:
                raise AuthError("Passkey limit reached")
            user = bytes(self.store.db.execute("SELECT value FROM auth_meta WHERE id='admin_user'").fetchone()[0])
        options = lib.generate_registration_options(rp_id=self.rp_id, rp_name=self.rp_name, user_id=user,
            user_name="administrator", user_display_name="Kordlet administrator", timeout=120000,
            exclude_credentials=[structs.PublicKeyCredentialDescriptor(id=_unb64(row["id"])) for row in rows],
            authenticator_selection=structs.AuthenticatorSelectionCriteria(
                resident_key=structs.ResidentKeyRequirement.REQUIRED, user_verification=structs.UserVerificationRequirement.REQUIRED))
        challenge_id = self._challenge("registration", bytes(options.challenge), name.strip())
        return {"challenge_id": challenge_id, "publicKey": json.loads(lib.options_to_json(options))}

    def _new_session(self, credential_id):
        token = secrets.token_urlsafe(48)
        stamp = time.time()
        self.store.db.execute("DELETE FROM auth_sessions WHERE expires<?", (stamp - 86400,))
        self.store.db.execute("INSERT INTO auth_sessions VALUES(?,?,?,?,?,?,0)",
            (secrets.token_urlsafe(18), hashlib.sha256(token.encode()).hexdigest(), credential_id, stamp, stamp, stamp + self.session_seconds))
        return {"ok": True, "session_token": token}

    def complete_registration(self, body):
        """Internal method; the HTTP caller MUST already have administrator identity."""
        lib, _ = self._library()
        row, credential = self._take(body, "registration")
        try:
            verified = lib.verify_registration_response(credential=credential, expected_challenge=bytes(row["challenge"]),
                expected_rp_id=self.rp_id, expected_origin=self.origin, require_user_presence=True, require_user_verification=True)
            credential_id = _b64(verified.credential_id)
            public_key = bytes(verified.credential_public_key)
            counter = int(verified.sign_count)
            if not credential_id or len(credential_id) > 4096 or not public_key or len(public_key) > 8192 or counter < 0:
                raise ValueError("Invalid verified credential")
        except Exception:
            raise AuthError("Passkey registration verification failed") from None
        with self.store.transaction():
            if self.store.db.execute("SELECT 1 FROM auth_credentials WHERE id=?", (credential_id,)).fetchone():
                raise AuthError("Passkey is already registered")
            self.store.db.execute("INSERT INTO auth_credentials VALUES(?,?,?,?,?,NULL)",
                                  (credential_id, row["name"], public_key, counter, _stamp()))
            self.store.event("auth.passkey_registered", {"credential_id": credential_id})
            return self._new_session(credential_id)

    def begin_login(self, body=None):
        lib, structs = self._library()
        with self.store.lock:
            rows = self.store.db.execute("SELECT id FROM auth_credentials").fetchall()
        if not rows:
            raise AuthError("No passkey has been enrolled by an administrator")
        options = lib.generate_authentication_options(rp_id=self.rp_id, timeout=120000,
            allow_credentials=[structs.PublicKeyCredentialDescriptor(id=_unb64(row["id"])) for row in rows],
            user_verification=structs.UserVerificationRequirement.REQUIRED)
        return {"challenge_id": self._challenge("login", bytes(options.challenge)), "publicKey": json.loads(lib.options_to_json(options))}

    def complete_login(self, body):
        lib, _ = self._library()
        challenge, credential = self._take(body, "login")
        credential_id = credential.get("id")
        if not isinstance(credential_id, str) or len(credential_id) > 4096:
            raise AuthError("Passkey authentication failed")
        with self.store.lock:
            row = self.store.db.execute("SELECT * FROM auth_credentials WHERE id=?", (credential_id,)).fetchone()
            user = bytes(self.store.db.execute("SELECT value FROM auth_meta WHERE id='admin_user'").fetchone()[0])
        if not row:
            raise AuthError("Passkey authentication failed")
        try:
            handle = credential.get("response", {}).get("userHandle")
            if handle is not None and _unb64(handle) != user:
                raise ValueError("Wrong user")
            verified = lib.verify_authentication_response(credential=credential, expected_challenge=bytes(challenge["challenge"]),
                expected_rp_id=self.rp_id, expected_origin=self.origin, credential_public_key=bytes(row["public_key"]),
                credential_current_sign_count=row["sign_count"], require_user_verification=True)
        except Exception:
            raise AuthError("Passkey authentication failed") from None
        with self.store.transaction():
            latest = self.store.db.execute("SELECT sign_count FROM auth_credentials WHERE id=?", (credential_id,)).fetchone()
            if not latest or latest["sign_count"] != row["sign_count"]:
                raise AuthError("Passkey changed during authentication; retry")
            self.store.db.execute("UPDATE auth_credentials SET sign_count=?,last_used_at=? WHERE id=?", (verified.new_sign_count, _stamp(), credential_id))
            return self._new_session(credential_id)

    def devices(self, cookie=None):
        with self.store.lock:
            current = self._session(cookie)
            keys = [dict(row) for row in self.store.db.execute("SELECT id,name,created_at,last_used_at FROM auth_credentials ORDER BY created_at")]
            sessions = [{"id": row["id"], "created_at": _stamp(row["created"]), "last_seen": _stamp(row["last_seen"]),
                         "current": bool(current and current["id"] == row["id"])} for row in self.store.db.execute(
                         "SELECT * FROM auth_sessions WHERE revoked=0 AND expires>? ORDER BY created", (time.time(),))]
        return {"passkeys": keys, "sessions": sessions}

    def revoke_passkey(self, credential_id):
        with self.store.transaction():
            self.store.db.execute("DELETE FROM auth_credentials WHERE id=?", (credential_id,))
            self.store.db.execute("UPDATE auth_sessions SET revoked=1 WHERE credential_id=?", (credential_id,))
            self.store.event("auth.passkey_revoked", {"credential_id": str(credential_id)[:4096]})
        return {"ok": True}

    def revoke_session(self, session_id):
        with self.store.transaction():
            self.store.db.execute("UPDATE auth_sessions SET revoked=1 WHERE id=?", (session_id,))
        return {"ok": True}

    def logout(self, cookie):
        with self.store.transaction():
            session = self._session(cookie)
            if session:
                self.store.db.execute("UPDATE auth_sessions SET revoked=1 WHERE id=?", (session["id"],))
        return {"ok": True}
