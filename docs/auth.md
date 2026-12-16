# Passkeys and browser sessions

Kordlet can use FIDO2 passkeys for the web app and installed PWA. Touch ID,
Face ID, Windows Hello and compatible hardware security keys verify the user
through the browser's WebAuthn API. Browser sessions use a random server-issued
cookie; model/provider keys never enter the browser.

The controller verifies each ceremony itself: the RP ID hash, the exact origin,
the challenge, user presence and user verification, the signature (ES256, EdDSA
or RS256 over the authenticator's COSE key) and the signature counter.
Registration accepts `none` attestation. Nothing extra needs to be installed.

## Stable origin

Set the `[auth]` table of `kordlet.toml` before enrolling a passkey:

```toml
[auth]
rp_id = "kordlet.your-domain.example"
origin = "https://kordlet.your-domain.example"
rp_name = "Kordlet"
session_days = 30
```

The reverse proxy must serve that exact HTTPS origin. RP ID contains the domain,
without protocol, port or path. Kordlet verifies the configured origin rather
than deriving it from an untrusted request header. Local development can use
`rp_id = "localhost"` and `origin = "http://localhost:8788"`; a remote plain-HTTP
origin is refused. Mobile browsers need the stable HTTPS address, even when the
controller is reachable only through a private network or VPN.

Passkeys are bound to the RP domain. Keep the origin/RP stable when moving the
controller; changing the domain requires enrolling suitable credentials for the
new RP. The controller keeps public credential records, user handles, counters
and hashed sessions in its journal, so a backup (`kordlet admin backup`) includes
them. Authenticator private keys remain in the authenticator or its passkey sync
provider.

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

## HTTP routes

| Route | Access |
| --- | --- |
| `GET /api/v1/auth/status` | Public status only |
| `POST /api/v1/auth/login/begin` | Public, throttled |
| `POST /api/v1/auth/login/complete` | Public, throttled |
| `POST /api/v1/auth/register/begin` | Administrator, throttled |
| `POST /api/v1/auth/register/complete` | Administrator, throttled |
| `GET /api/v1/auth/devices` | Administrator |
| `DELETE /api/v1/auth/passkeys/<id>` | Administrator |
| `DELETE /api/v1/auth/sessions/<id>` | Administrator |
| `POST /api/v1/auth/logout` | Revoke supplied session |

Begin operations return `{challenge_id, publicKey}`. Complete operations receive
`{challenge_id, credential}`. A completed ceremony hands the session token to the
browser only in the `kordlet_session` cookie (`HttpOnly; SameSite=Strict; Path=/`,
`Secure` on an HTTPS origin, and a Max-Age matching the session lifetime); the
response body says `authenticated: true` and never contains the token, so browser
JavaScript cannot read it. Logout clears the cookie. Only a live, unrevoked
session identifies the administrator.

Authentication operations other than status are throttled per client address
and action before any work is done; a throttled request gets HTTP 429. The client
address honours `X-Forwarded-For` only from `server.trusted_proxies`. Existing API
authorization, origin checks and scope checks continue to apply after cookie
authentication.

## Verification and storage

Challenges are random, expire after two minutes and are consumed before
verification, including failed attempts. Pending challenge count and per-IP
attempt memory are bounded. The verifier checks the expected challenge,
configured origin/RP and user verification, and refuses cross-origin ceremonies
and contradictory user handles. Authentication advances the stored counter
atomically. Concurrent changes require a fresh attempt. A counter is refused
only when the stored or the new value is non-zero and the new one is not
greater, so modern synced passkeys whose authenticators report zero still work.

Session secrets are random 48-byte values. The controller stores only their SHA-256
hashes, creation/last-seen timestamps, fixed expiry, credential association and
revocation state. The cookie's random secret is not a database session ID.
Sessions survive controller restarts and remain explicitly revocable. The data
directory, backups and private configuration retain the existing local-file
permissions. An actual platform authenticator enrollment still needs a human
interaction.

Reference: [WebAuthn specification](https://www.w3.org/TR/webauthn-2/)
