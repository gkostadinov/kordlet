# Passkeys and browser sessions

Kordlet can use FIDO2 passkeys for the web app and installed PWA. Touch ID,
Face ID, Windows Hello and compatible hardware security keys verify the user
through the browser's WebAuthn API. Browser sessions use a random server-issued
cookie; model/provider keys never enter the browser.

Install the optional server dependency `webauthn==3.0.1`. The implementation uses
Duo Labs' maintained [py_webauthn](https://github.com/duo-labs/py_webauthn) verifier
for authenticator data, signatures, challenges, origin, RP ID and counters. It
does not implement signature algorithms itself. The dependency requires Python
3.10 or newer. Controllers without passkeys configured do not import it.

## Stable origin

Set the private controller configuration before enrolling a passkey:

```json
{
  "auth": {
    "rp_id": "kordlet.your-domain.example",
    "origin": "https://kordlet.your-domain.example",
    "rp_name": "Kordlet",
    "session_days": 30
  }
}
```

The reverse proxy must serve that exact HTTPS origin. RP ID contains the domain,
without protocol, port or path. Kordlet verifies the configured origin rather
than deriving it from an untrusted request header. Local development can use
`rp_id: "localhost"` and `origin: "http://localhost:8788"`; a remote plain-HTTP
origin is refused. Mobile browsers need the stable HTTPS address, even when the
controller is reachable only through a private network or VPN.

Passkeys are bound to the RP domain. Keep the origin/RP stable when moving the
controller; changing the domain requires enrolling suitable credentials for the
new RP. Controller backups include public credential records, user handles,+counters and hashed sessions in SQLite. Authenticator private keys remain in
the authenticator or its passkey sync provider.

## Administrator enrollment and recovery

An existing administrator authenticates the registration endpoints using the
private bootstrap/admin credential or an existing browser session. The first
enrollment cannot be performed by an unauthenticated visitor. A successful
registration yields a new browser session. Normal subsequent sign-in uses a
passkey and does not require typing an access token on mobile.

Keep the existing administrator/recovery credential in its private server file;
do not embed it in source, sessionStorage, URLs, QR codes or logs. Worker and MCP
brain credentials keep their existing scoped Bearer authentication and are
separate from browser sessions. The browser should discard any bootstrap value
after the authenticated enrollment operation.

Enrolling another passkey requires administrator authentication. Each ceremony
requires user verification and presence. Registration requests resident keys so
platform passkeys and compatible security keys can support passwordless use.
Administrators can list and revoke devices/sessions. Revoking a passkey also
revokes every session issued through it; the private recovery credential remains
the way to regain administrator access if all passkeys are lost.

## HTTP integration contract

`AuthManager(store, config)` owns only its `auth_*` SQLite tables. The server
must authenticate administrator identity before calling registration, device
management and revocation methods:

| Route | Manager call | Access |
| --- | --- | --- |
| `GET /api/v1/auth/status` | `status(cookie)` | Public status only |
| `POST /api/v1/auth/login/begin` | `begin_login(body)` | Public, throttled |
| `POST /api/v1/auth/login/complete` | `complete_login(body)` | Public, throttled |
| `POST /api/v1/auth/register/begin` | `begin_registration(body)` | Administrator, throttled |
| `POST /api/v1/auth/register/complete` | `complete_registration(body)` | Administrator, throttled |
| `GET /api/v1/auth/devices` | `devices(cookie)` | Administrator |
| `DELETE /api/v1/auth/passkeys/<id>` | `revoke_passkey(id)` | Administrator |
| `DELETE /api/v1/auth/sessions/<id>` | `revoke_session(id)` | Administrator |
| `POST /api/v1/auth/logout` | `logout(cookie)` | Revoke supplied session |

Begin operations return `{challenge_id, publicKey}`. Complete operations receive
`{challenge_id, credential}` and return an internal `{ok, session_token}`. The
HTTP server must remove `session_token` from the response body and set
`kordlet_session` as `HttpOnly; Secure; SameSite=Strict; Path=/`, with a bounded
Max-Age matching `manager.session_seconds`. Never expose this token to browser
JavaScript. Clear the cookie on logout. `session_identity(cookie_header)` returns
`"admin"` only for a live, unrevoked session and otherwise returns `None`.

The server calls `throttle(peer_ip, action)` for authentication operations before
doing work and maps `AuthRateLimited` to HTTP 429. It must use its established
trusted-proxy policy when determining a client IP. `AuthError` is a bounded
validation failure. Existing API authorization, origin checks and scope checks
continue to apply after cookie authentication.

## Verification and storage

Challenges are random, expire after two minutes and are consumed before
verification, including failed attempts. Pending challenge count and per-IP
attempt memory are bounded. The real library checks the expected challenge,
configured origin/RP and user verification; Kordlet also refuses cross-origin
ceremonies and contradictory user handles. Authentication advances the stored
counter atomically. Concurrent changes require a fresh attempt. Modern synced
passkeys whose authenticators use zero counters remain subject to the library's
supported counter rules.

Session secrets are random 48-byte values. SQLite stores only their SHA-256
hashes, creation/last-seen timestamps, fixed expiry, credential association and
revocation state. The cookie's random secret is not a database session ID.
Sessions survive controller restarts and remain explicitly revocable. Database,
backups and private configuration retain the existing local-file permissions.

`tests/test_auth.py` exercises policy behavior without the optional package and
runs real ES256/CBOR registration and signed authentication fixtures when it is
installed. Those tests reject wrong origins/RPs, malformed signatures, missing
user verification, replayed counters, wrong user handles and reused challenges.
An actual platform authenticator enrollment still needs a human interaction.

References verified October 24, 2026:

- [Duo Labs registration guidance](https://duo-labs.github.io/py_webauthn/registration.html)
- [Duo Labs authentication guidance](https://duo-labs.github.io/py_webauthn/authentication.html)
- [Official package metadata](https://pypi.org/project/webauthn/)
- [WebAuthn specification](https://www.w3.org/TR/webauthn-2/)
