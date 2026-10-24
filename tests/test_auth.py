import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import secrets
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from unittest.mock import patch

from swarmhub.auth import AuthError, AuthManager, AuthRateLimited
from swarmhub.store import Store


def b64(value):
    return base64.urlsafe_b64encode(value).rstrip(b"=").decode()


class AuthPolicyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.store = Store(self.temp.name)
        self.addCleanup(self.store.close)
        self.config = {"auth": {"rp_id": "localhost", "origin": "http://localhost:8788"}}
        self.auth = AuthManager(self.store, self.config)

    def test_disabled_import_is_optional_and_not_authenticated(self):
        disabled = AuthManager(self.store, {})
        self.assertFalse(disabled.status()["passkeys_enabled"])
        self.assertIsNone(disabled.session_identity("invalid cookie"))
        with self.assertRaises(AuthError):
            disabled.begin_login()

    def test_remote_http_and_mismatched_rp_domain_are_rejected(self):
        for settings in ({"rp_id": "example.com", "origin": "http://example.com"},
                         {"rp_id": "example.com", "origin": "https://attacker.invalid"},
                         {"rp_id": "example.com", "origin": "https://example.com/extra"}):
            with self.subTest(settings=settings), self.assertRaises(AuthError):
                AuthManager(self.store, {"auth": settings})

    def test_sessions_are_hashed_persistent_expiring_and_revocable(self):
        with self.store.transaction():
            result = self.auth._new_session("test-key")
        token = result["session_token"]
        cookie = "kordlet_session=" + token
        row = self.store.db.execute("SELECT * FROM auth_sessions").fetchone()
        self.assertNotIn(token, json.dumps(dict(row)))
        self.assertEqual(self.auth.session_identity(cookie), "admin")
        restarted = AuthManager(self.store, self.config)
        self.assertEqual(restarted.session_identity(cookie), "admin")
        devices = restarted.devices(cookie)
        self.assertTrue(devices["sessions"][0]["current"])
        restarted.revoke_session(devices["sessions"][0]["id"])
        self.assertIsNone(restarted.session_identity(cookie))
        self.assertNotIn(token, json.dumps(devices))

    def test_expired_and_malformed_cookie_never_authenticate(self):
        with self.store.transaction():
            token = self.auth._new_session("test-key")["session_token"]
            self.store.db.execute("UPDATE auth_sessions SET expires=?", (time.time() - 1,))
        self.assertIsNone(self.auth.session_identity("kordlet_session=" + token))
        for cookie in (None, "", "kordlet_session=short", "kordlet_session=" + "x" * 10000, "invalid[=cookie"):
            self.assertIsNone(self.auth.session_identity(cookie))

    def test_challenge_is_consumed_on_invalid_response_and_expiry(self):
        challenge = self.auth._challenge("login", secrets.token_bytes(32))
        with self.assertRaises(AuthError):
            self.auth._take({"challenge_id": challenge, "credential": {}}, "login")
        self.assertEqual(self.store.db.execute("SELECT COUNT(*) FROM auth_challenges").fetchone()[0], 0)
        challenge = self.auth._challenge("login", secrets.token_bytes(32))
        self.store.db.execute("UPDATE auth_challenges SET expires=?", (time.time() - 1,))
        with self.assertRaises(AuthError):
            self.auth._take({"challenge_id": challenge}, "login")
        self.assertEqual(self.store.db.execute("SELECT COUNT(*) FROM auth_challenges").fetchone()[0], 0)

    def test_rate_limit_is_bounded_per_ip_and_action(self):
        for _ in range(12):
            self.auth.throttle("127.0.0.1", "login")
        with self.assertRaises(AuthRateLimited):
            self.auth.throttle("127.0.0.1", "login")
        self.auth.throttle("127.0.0.2", "login")
        self.assertLessEqual(len(self.auth._rates), 1024)


@unittest.skipUnless(importlib.util.find_spec("webauthn"), "optional webauthn dependency not installed")
class AuthCryptographyTests(unittest.TestCase):
    """Real ES256/CBOR ceremonies through the actual WebAuthn verifier."""
    def setUp(self):
        import cbor2
        from cryptography.hazmat.primitives.asymmetric import ec
        self.cbor = cbor2
        self.ec = ec
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.store = Store(self.temp.name)
        self.addCleanup(self.store.close)
        self.auth = AuthManager(self.store, {"auth": {"rp_id": "localhost", "origin": "http://localhost:8788"}})
        self.key = ec.generate_private_key(ec.SECP256R1())
        self.credential_id = secrets.token_bytes(32)

    def registration(self, options, origin=None, flags=0x45):
        public = self.key.public_key().public_numbers()
        cose = self.cbor.dumps({1: 2, 3: -7, -1: 1, -2: public.x.to_bytes(32, "big"), -3: public.y.to_bytes(32, "big")})
        auth_data = hashlib.sha256(self.auth.rp_id.encode()).digest() + bytes([flags]) + bytes(4) + bytes(16) + len(self.credential_id).to_bytes(2, "big") + self.credential_id + cose
        client = json.dumps({"type": "webauthn.create", "challenge": options["publicKey"]["challenge"], "origin": origin or self.auth.origin, "crossOrigin": False}).encode()
        attestation = self.cbor.dumps({"fmt": "none", "attStmt": {}, "authData": auth_data})
        return {"id": b64(self.credential_id), "rawId": b64(self.credential_id), "type": "public-key", "response": {
            "clientDataJSON": b64(client), "attestationObject": b64(attestation), "transports": ["internal"]}}

    def enroll(self):
        options = self.auth.begin_registration({"name": "Test passkey"})
        return self.auth.complete_registration({"challenge_id": options["challenge_id"], "credential": self.registration(options)})

    def assertion(self, options, origin=None, flags=0x05, counter=1, rp_id=None, corrupt=False):
        from cryptography.hazmat.primitives import hashes
        auth_data = hashlib.sha256((rp_id or self.auth.rp_id).encode()).digest() + bytes([flags]) + counter.to_bytes(4, "big")
        client = json.dumps({"type": "webauthn.get", "challenge": options["publicKey"]["challenge"], "origin": origin or self.auth.origin, "crossOrigin": False}).encode()
        signature = self.key.sign(auth_data + hashlib.sha256(client).digest(), self.ec.ECDSA(hashes.SHA256()))
        if corrupt:
            signature = bytes([signature[0] ^ 1]) + signature[1:]
        return {"id": b64(self.credential_id), "rawId": b64(self.credential_id), "type": "public-key", "response": {
            "clientDataJSON": b64(client), "authenticatorData": b64(auth_data), "signature": b64(signature)}}

    def test_real_registration_login_logout_and_key_revocation(self):
        enrollment = self.enroll()
        self.assertEqual(self.auth.status()["passkeys_registered"], 1)
        self.assertEqual(self.auth.session_identity("kordlet_session=" + enrollment["session_token"]), "admin")
        options = self.auth.begin_login()
        login = self.auth.complete_login({"challenge_id": options["challenge_id"], "credential": self.assertion(options)})
        cookie = "kordlet_session=" + login["session_token"]
        self.assertEqual(self.auth.session_identity(cookie), "admin")
        self.assertEqual(self.store.db.execute("SELECT sign_count FROM auth_credentials").fetchone()[0], 1)
        self.auth.logout(cookie)
        self.assertIsNone(self.auth.session_identity(cookie))
        self.auth.revoke_passkey(b64(self.credential_id))
        self.assertIsNone(self.auth.session_identity("kordlet_session=" + enrollment["session_token"]))

    def test_real_signature_origin_rp_and_user_verification_fail_closed(self):
        self.enroll()
        for overrides in ({"corrupt": True}, {"origin": "https://attacker.invalid"}, {"rp_id": "attacker.invalid"}, {"flags": 0x01}):
            with self.subTest(overrides=overrides):
                options = self.auth.begin_login()
                body = {"challenge_id": options["challenge_id"], "credential": self.assertion(options, **overrides)}
                with self.assertRaises(AuthError):
                    self.auth.complete_login(body)
                with self.assertRaises(AuthError):
                    self.auth.complete_login(body)

    def test_registration_requires_expected_origin_and_user_verification(self):
        for origin, flags in (("https://attacker.invalid", 0x45), (self.auth.origin, 0x41)):
            with self.subTest(origin=origin, flags=flags):
                options = self.auth.begin_registration({"name": "Invalid key"})
                with self.assertRaises(AuthError):
                    self.auth.complete_registration({"challenge_id": options["challenge_id"], "credential": self.registration(options, origin, flags)})
        self.assertEqual(self.auth.status()["passkeys_registered"], 0)

    def test_replayed_counter_and_wrong_user_handle_are_rejected(self):
        self.enroll()
        options = self.auth.begin_login()
        self.auth.complete_login({"challenge_id": options["challenge_id"], "credential": self.assertion(options)})
        repeated = self.auth.begin_login()
        with self.assertRaises(AuthError):
            self.auth.complete_login({"challenge_id": repeated["challenge_id"], "credential": self.assertion(repeated, counter=1)})
        wrong = self.auth.begin_login()
        credential = self.assertion(wrong, counter=2)
        credential["response"]["userHandle"] = b64(b"wrong user")
        with self.assertRaises(AuthError):
            self.auth.complete_login({"challenge_id": wrong["challenge_id"], "credential": credential})

    def test_login_requires_administrator_enrollment(self):
        with self.assertRaises(AuthError):
            self.auth.begin_login()

    def test_http_bootstrap_requires_admin_and_cookie_secret_stays_out_of_json(self):
        from swarmhub.controller import Controller
        from swarmhub.server import Server
        key = Path(self.temp.name) / "admin.key"
        token = secrets.token_urlsafe(40)
        key.write_text(token); key.chmod(0o600)
        config = {"data_dir": self.temp.name, "token_file": str(key), "projects": {},
                  "auth": {"rp_id": "kordlet.example", "origin": "https://kordlet.example"}}
        controller = Controller(config, store=self.store)
        server = Server(("127.0.0.1", 0), controller)
        self.auth = server.auth
        thread = threading.Thread(target=server.serve_forever, daemon=True); thread.start()
        self.addCleanup(server.server_close); self.addCleanup(server.shutdown)
        base = "http://127.0.0.1:" + str(server.server_port)
        def call(path, body=None, bearer=None, cookie=None):
            headers = {"Content-Type": "application/json", "Host": "kordlet.example", "Origin": "https://kordlet.example"}
            if bearer:
                headers["Authorization"] = "Bearer " + bearer
            if cookie:
                headers["Cookie"] = cookie
            request = urllib.request.Request(base + path, headers=headers, data=json.dumps(body).encode() if body is not None else None)
            return urllib.request.urlopen(request, timeout=3)
        with self.assertRaises(urllib.error.HTTPError) as caught:
            call("/api/v1/auth/register/begin", {"name": "Denied"})
        self.assertEqual(caught.exception.code, 403); caught.exception.close()
        with call("/api/v1/auth/register/begin", {"name": "HTTP test"}, token) as response:
            begin = json.load(response)
        with call("/api/v1/auth/register/complete", {"challenge_id": begin["challenge_id"], "credential": self.registration(begin)}, token) as response:
            data, set_cookie = json.load(response), response.headers["Set-Cookie"]
        self.assertNotIn("session_token", data)
        self.assertIn("HttpOnly", set_cookie); self.assertIn("Secure", set_cookie); self.assertIn("SameSite=Strict", set_cookie)
        cookie = set_cookie.split(";", 1)[0]
        self.assertNotIn(cookie.split("=", 1)[1], json.dumps(data))
        with call("/api/v1/snapshot", cookie=cookie) as response:
            self.assertEqual(response.status, 200)
        with call("/api/v1/auth/logout", {}, cookie=cookie) as response:
            self.assertIn("Max-Age=0", response.headers["Set-Cookie"])
        with self.assertRaises(urllib.error.HTTPError) as caught:
            call("/api/v1/snapshot", cookie=cookie)
        self.assertEqual(caught.exception.code, 403); caught.exception.close()


if __name__ == "__main__":
    unittest.main()
