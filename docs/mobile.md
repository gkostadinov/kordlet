# Kordlet mobile companion

The native iOS/Android source is in `mobile/`. It uses Expo SDK 58, React Native 0.88,
Expo Router and native safe areas. Dependencies are pinned in `package.json` and
`package-lock.json`; no controller address or credential is embedded in the app.

The six tabs are Board, Needs you, Ask, Runs, Machines and Usage. The board starts with one task
prompt. Enter/**Start swarm** creates an Auto To do card and immediately starts planning;
**Add to To do** creates a Manual draft. Project and target defaults are
remembered, with per-project branch defaults. Quick tasks leave assignment to the
controller so a mixed-harness plan can use both Codex and Claude. Explicit advanced
agent assignments are sent only when selected. Advanced assignment, real repository
branch selection and manual lane controls remain under task options.

The six server lanes are To do (`backlog`), Plan, Implement, Test, Review and Done.
On a phone, a horizontal lane selector shows full-width cards instead of squeezing
six columns onto the screen. Auto cards advance through configured verification
gates. Manual cards process their current lane and wait for an allowed move after
success. The app only offers the controller's `available_transitions`; it never
marks a card Done optimistically. Done follows the project's trusted completion
policy: verification, a verified merge, or a verified merge followed by healthy
deployment. The displayed Verified/Merged/Deployed label comes from the backend's
recorded completion evidence. Card details link to the same run conversation,
summary, job evidence and decision trail. Reported first-agent timing is derived
from actual worker-action `first_action_at` evidence, separate from lease dispatch.
Current-stage receipts distinguish Waiting for worker, Starting agent and Processing;
a prior stage's start does not make the current stage appear active.

**Needs you** lists what is stopped and what waits for an approval, each with one sentence and one button.
What approving takes depends on the tier: tier 0 and 1 are a tap; tier 2 is a tap only while the app is
unlocked; tier 3 opens the controller's own approval page (`/app/approve.html`) in the system browser, where
the passkey signs exactly the payload shown; tier 4 is a human action the app never performs. Declining never
needs more than an unlocked app. **Ask** answers a question from the controller's live state, and a card's live
view follows its transcript over one foreground stream, with steer and interrupt. Unsent text is kept as a
draft on the device.

Follow-up questions use the controller's saved run context. Machine enrollment,
draining, enabling and
revocation call the management API; enrollment creates a private credential file
on the controller and still requires installing a worker on that machine.

## Connection and unlocking

Enter your private HTTPS controller origin and controller access key once.
The app verifies the key against `/api/v1/snapshot` before saving it. On iOS and
Android, connection and non-secret workspace defaults are persisted using Expo
SecureStore with device-only keychain accessibility. Reopening restores them;
normal use does not require pasting the key again. Ideas, conversations, logs and
quota observations stay in memory and are refreshed from the controller.

If supported by the device, enable **Biometric unlock** during connection. The
saved key then requires native biometric authentication when read after reopening
the app. Cancellation or lockout keeps the stored key intact and provides **Unlock
saved workspace** to try again. Changing enrolled fingerprints/Face ID can
invalidate a protected key and require reconnecting once. Biometric protection
requires the native Kordlet build and a real device; Expo Go is not a substitute
for this verification. The app obscures its interface when inactive and stops
foreground polling while backgrounded. The biometric option protects stored-key
retrieval; it is not a server passkey or a claim of biometric reauthentication on
every foreground transition.

PWA passkeys are a separate browser/WebAuthn flow. This native version uses its
saved device credential, with optional local biometrics; it does not claim native
WebAuthn support. The browser preview keeps its connection only in memory.

Remote origins require HTTPS. Development builds additionally offer an explicit
HTTP toggle limited to localhost/loopback. LAN plaintext addresses are rejected.
Use the private installation's VPN and trusted TLS endpoint on a physical phone.
Credentials are sent in an Authorization header, never in a URL or deep link.

## Push notifications

**Turn on notifications** on the Needs you tab asks for permission, gets the phone's Expo push token and
registers it with the controller (`POST /api/v2/push/devices`). The controller keeps one subscription per
phone however often it registers, and sends through Expo's push service only a fixed sentence and an opaque
id: never a card title, a prompt or any other text from the work. Tapping a notification opens the screen it
points to.

Push needs an Expo project of your own. Its id is not stored in this repository; give it to the build in
`KORDLET_EXPO_PROJECT_ID` (for example in a git-ignored `mobile/.env.local`, which Expo reads when it loads
`app.config.ts`). A build without it says so when you turn notifications on, and keeps them off. Push also
needs a native build with your platform push credentials (Apple's push key on iOS); Expo Go and the web
build do not receive it.

## Run and verify

Use Node 22.20 or a newer compatible release:

```sh
cd mobile
npm ci
npm run typecheck
npm run lint
npm test
npm run export:native
npx expo install --check
npx expo-doctor
```

`npm run export:native` produces iOS and Android Hermes bundles under `mobile/dist`.
This verifies JavaScript bundling, not native linking, device installation, signing
or App Store/TestFlight acceptance. The source includes a code-native Kordlet mark
and a deterministic icon generator (`node scripts/generate-icon.mjs`); it uses no
downloaded branding assets or external CDN.

Start development with `npm start`. A native development build can be generated
with `npx expo run:ios` or `npx expo run:android` once the platform toolchain is
available. Expo generates `ios/` and `android/`; do not edit those directories by
hand. `eas.json` provides development, internal preview and production profiles.
EAS builds require the owner's Expo account, project registration and platform
signing credentials. No signing credentials are stored in this repository and no
signed installer has been produced by this implementation step.

## Verified boundary and remaining work

Validated locally: strict TypeScript, Expo lint, twenty-three API/evidence/security
tests, Expo Doctor (20/20 checks), dependency compatibility checks, and iOS/Android
Metro/Hermes export. The real TypeScript client was also checked against an
isolated actual Python controller: Manual To do stayed idle without a run; Auto
immediately created a planning run; queued jobs had no reported start time; all
six lanes matched; absent branch metadata stayed unavailable. No worker or paid
model ran in that API check. The API client never automatically retries mutations
and reports missing/stale quotas as unknown. Card creation preserves a UUID for the same logical draft across uncertain retries.
Legacy direct-run submission also preserves its provided idempotency key.
Account-limit observations and task token counts remain separate.

Run Details shows the controller's actual capture and receipt metadata, including
machine, source commit and SHA256. Images load only after **View image**. The
client authenticates a bounded binary request, verifies the recorded checksum and
raster format, and renders an in-memory base64 URI; credentials never enter image
URLs. Full-size viewing uses the same loaded bytes. Hiding the image, leaving the
screen or backgrounding releases the view's image references and cancels pending
loads. No media, request logs or conversations are written to device storage.

Run and card screens show the recorded plan as a summary, task descriptions,
prerequisites and acceptance criteria. **Brainstorm first** opens a separate
conversation with one selected main brain. Its read-only rounds ask structured
questions and refine a plan; they do not implement or publish changes. Plans can
be edited before the explicit **Add to To do** action. The default creates manual
cards. An explicit Auto switch lets eligible cards start after that action, while
dependent cards wait for the controller's prerequisite checks. Draft requests
retain their idempotency key in memory across uncertain responses and navigation;
the client never resends mutations automatically.

Task deletion is reversible through the selected project's **Trash**. The app
shows cancellation as requested until the controller records the worker's
acknowledgment. Restore keeps execution cards manual and paused; **Restart task**
creates new work without erasing the retained run. Imported sessions use **Hide**
and **Restore**, with no upstream task mutation. The per-task **Automatically fix
failed PR checks** switch defaults on and is sent as the bounded CI recovery
policy; it does not bypass verification or publication checks.

Phone-sized browser rendering (390×844) was also verified against the actual
isolated controller, including Manual draft creation and Auto planning dispatch.
There were zero page errors. That checks the shared React Native UI and API flow;
it does not replace real iOS/Android device verification.

Physical-device navigation, keyboard behavior, biometric prompts, native TLS/VPN
connection, signed builds and push delivery still need real-device verification.
Registration and the controller's side of push are tested without a device; the
controller keeps working while the app is closed, and the app refreshes when
reopened.

At initial installation on 2026-10-24, `npm audit` reports five high advisories in
the current Expo CLI toolchain (`node-forge` and `zod`, including transitive
dependants). The registry's offered remediation would replace the current Expo
SDK with an incompatible old release. No forced downgrade or unverified major
override was applied. This remains an upstream dependency limitation to revisit
before release. No arbitrary updates or code-signing endpoints are exposed by
this app.

Primary framework references:
- [Expo SDK 58](https://docs.expo.dev/versions/v58.0.0/)
- [Expo Router installation](https://docs.expo.dev/router/installation/)
- [SDK 58 SecureStore](https://docs.expo.dev/versions/v58.0.0/sdk/securestore/)
- [JavaScript tabs](https://docs.expo.dev/router/advanced/tabs/)
