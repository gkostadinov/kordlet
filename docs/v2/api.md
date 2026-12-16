# API

Every client (web, mobile, CLI, MCP) uses one contract: `/api/v2`. The typed routes are described in
[`openapi.json`](openapi.json), generated from the code and checked for drift by `cargo xtask gen --check`. The v1
API (`/api/v1`) stays served unchanged by the compatibility facade while v1 clients use it; see
[`CONTRACT.md`](../../CONTRACT.md).

## Conventions

- **Authentication.** A passkey session cookie (web, mobile) or `Authorization: Bearer <token>`.
- **Mutations** carry the exact configured `Origin` (when sent from a browser) and an `Idempotency-Key` header of 8
  to 128 plain characters. A retry with the same key answers what the first request did; the same key with a
  different body is `409 idempotency_mismatch`.
- **Errors** have one shape: `{"error": {"code", "message", "detail"}}`. `code` is stable (`bad_request`,
  `not_found`, `conflict`, `forbidden`, `idempotency_mismatch`, `memory_unavailable`, ...); `message` is a sentence
  for people. This holds for every `/api/v2/` answer, including a refused credential, a body that does not parse
  and an unknown path; only MCP (`/api/v2/mcp`), once authenticated, answers in JSON-RPC's own error object.
- **Lists** are pages: `{"items", "next", "seq"}`. Pass `next` as `cursor` for the next page. `seq` is the journal
  sequence the page was read at: follow the stream from it and nothing committed in between is lost.

## The stream

`GET /api/v2/stream` is one resumable server-sent event stream. `Last-Event-ID` is the journal sequence.

| Event | Data |
|---|---|
| `card.patched` | A card view. Apply it if its `revision` is higher than the one you hold. |
| `run.patched` | A run view with its steps. |
| `step.progress` | `{run_id, step}`. |
| `approval.patched` | `{approval_id, kind}`. |
| `delta` | `{step_id, item_id, text}`: tokens an agent produced. Ephemeral: no `id`, never replayed. |
| `delta.resync` | Some deltas were lost; read the step's stored transcript again. |
| `resync` | The patch stream ended; reload and follow again from `last_seq`. |
| `session.ended` | `{code: "session_ended", message}`: the credentials the stream opened with no longer name the owner (revoked, logged out or expired); the stream ends and a reconnect is refused until the viewer signs in again. Checked before every patch and at least every second otherwise. |

The server state is authoritative. A client loads the board once and then applies patches; it never moves a card
optimistically.

## Main routes

| Route | What |
|---|---|
| `GET/POST /api/v2/cards`, `GET /api/v2/cards/<id>` | Cards; create one with `{project, title, description, lane?}` (`backlog` waits, `plan` starts). |
| `GET /api/v2/cards/<id>/runs`, `GET /api/v2/runs/<id>` | Runs with their steps. |
| `POST /api/v2/cards/<id>/steers` | Guidance for the running step: `{text, mode: queue | interrupt | redirect}`, answered with its delivery. |
| `POST /api/v2/cards/<id>/move` | Move a card to a lane. |
| `GET /api/v2/ask?q=` | A question answered from live state (the T0 card). `deeper` names the tier that answers more, its route and why. With `Accept: text/event-stream` the card comes first, then the concierge's read-only session (`t1.started`, `t1.tool`, `t1.answer` with chips, never executed) or `t2` with the reason, then `done`. |
| `GET /api/v2/stops`, `POST /api/v2/stops/<id>/act` | What is stopped, one cause each, and its action. |
| `GET /api/v2/approvals`, `POST .../decide`, `.../passkey/begin`, `.../passkey/complete` | Approvals; a tier 3 acceptance goes only through the passkey ceremony, and nothing makes a tier 4 action executable. |
| `GET /api/v2/time?card=|week=` | Where the time went. |
| `GET /api/v2/landing/<target>` | A target's landing train (`owner/repo#branch`, URL-encoded). |
| `GET /api/v2/accounts` | Accounts and their quota windows. |
| `GET /api/v2/memory/search?q=`, `/facts/<id>`, `/disputes`, `/notes` | Memory. |
| `GET /api/v2/memory/preferences`, `POST /api/v2/memory/preferences/<id>/confirm` | Rules the owner set in their own messages, found by consolidation, waiting as unconfirmed preferences with the verbatim quote. The confirm (owner only) makes one an owner-stated fact and answers `{status, fact_id}`; an expired one answers `preference_expired`. |
| `POST /api/v2/memory/import/knowledge`, `GET /api/v2/memory/export/knowledge?scope=` | Notes in and out: `{dir_name, notes: [{name, text, modified_us}], scope?}` imports each line as an owner-stated fact (a hand-edited exported line comes back as a candidate only); the export answers `{files: [{name, text}]}`. `kordlet import knowledge <dir>` and `kordlet export knowledge <dir>` use them. |
| `GET /api/v2/learning/<list>`, `POST /api/v2/learning/<id>/undo` | What the self-improvement loop changed, and undo. |
| `GET /api/v2/learning/modes`, `POST /api/v2/learning/mode` | Each scope's learning mode with the power test the eval role reported, and the owner's switch (`{scope, mode}`: `off`, `observe`, `shadow`, `auto`). `shadow` and `auto` need the controller's custody isolation; `auto` needs a passing power test; a refusal says which is missing. `kordlet kit modes` and `kordlet kit mode <scope> <mode>` use them. |
| `GET /api/v2/campaigns`, `/campaigns/<id>/brief` | Campaigns and their briefs. |
| `GET /api/v2/machines` | Workers: status, slots, harnesses and permission modes, each machine's run mode (`run_mode`, `run_mode_source`, `run_mode_override`, `configured_run_mode`; `bypass` is the badge), and its `screen` (SCREEN-GUARD-01): `{state, card, lent, lent_until, idle_threshold_s, idle_s, display, reported_at}`, `state` being `unknown` while the machine is offline or its worker sent no fresh screen report, else in this order `locked`, `in_use` (`card` is `{run_id, job_id, title}` of the session holding the screen), `lent` (while the owner's lend holds), `owner_active`, `free`, `unknown`; per-agent `computer_use` reports (`level`, `verified_at`, `checked_at`, `reason`, Unix seconds). Missing, malformed or expired reports read as `none` with a reason. `computer_use_check` carries the pending owner request. |
| `POST /api/v2/machines/<worker>/run-mode` | The owner sets how a machine runs its sessions, `{"mode": "bypass" \| "system" \| null}` (null goes back to the worker's configured mode). Owner only, journaled as `system.machine_run_mode`; the worker applies it from its next claim on. Answers `{ok, worker_id, run_mode, override, previous}`. |
| `POST /api/v2/machines/<worker>/screen` | The owner lends a machine's screen to computer-use cards, `{"action": "lend", "until": <wall seconds> \| null}` (null: until taken back; otherwise in the future and at most 7 days ahead), takes it back, `{"action": "take_back"}`, or sets the owner idle time after which the screen may be used, `{"action": "idle_threshold", "seconds": 60..86400 \| null}` (null: 600). Owner only; requires `Idempotency-Key` for browser and bearer clients. A key replays the original answer across controller restarts without repeating the change, even after Take back; the same key for another machine or change is 409. Changes are journaled as `system.machine_screen`; a change that changes nothing adds only its request receipt. Answers `{ok, worker_id, screen}`, `screen` being what the worker reads next: `{idle_threshold_s, lent, lent_until}` (an ended lend answers `lent: false`). |
| `GET /api/v2/workers/<worker>/screen` | The owner's settings for that worker's own screen, `{idle_threshold_s, lent, lent_until}`, which its screen guard reads after each link beat (SCREEN-GUARD-01). That worker's credential only; a worker that cannot read it treats its screen as not lent. |
| `POST /api/v2/machines/<worker>/computer-use-check` | Owner only, empty object body with an `Idempotency-Key`. Journals a recheck request; its revision reaches the worker in its next link beat answer. A repeated key does not request another check. Requests a bounded live screenshot check; does not change ordinary sessions' computer-use settings. |
| `GET /api/v2/hub/<listing>` | What the hub-v1 indexer sees. |
| `GET /api/v2/push/key`, `POST /api/v2/push/subscribe`, `DELETE .../subscribe/<id>` | Web push for the browser client: the server's public key and the browser's subscription. |
| `POST /api/v2/push/devices` | A phone's Expo push token `{token}`; one subscription per phone. Every push carries a fixed sentence and an opaque id only. |

Most read routes are for the owner only.

## MCP

Kordlet is an MCP server in two ways:

- **`kordlet mcp`** (stdio), for a Claude Code or Codex session. `--profile brain-v1` serves v1's 28 brain tools with
  their closed schemas, each answered by the v1 API under the client's own token. `--profile kordlet` registers a
  participant and forwards to the controller's MCP endpoint.
- **`POST /api/v2/mcp`** (MCP over HTTP, answered as JSON). The `initialize` answer names the session in
  `Mcp-Session-Id`; later requests carry it. A session belongs to the caller that opened it.

### Participants

A participant is an app session acting under a scoped token. A registrar (the owner, a worker, or a brain with
`participants:register`) registers one with `POST /api/v2/participants`
`{label, machine?, projects?, card_id?, ttl_s?}` and receives its token once. The token:

- holds a subset of the registrar's projects and is bound to the machine (a worker's participants run on that
  worker; a brain's get the brain's own pseudo-machine);
- expires (12 hours by default, 7 days at most) and dies with a revoked worker or a removed brain;
- works only on the MCP endpoint.

A worker or brain holds at most 128 live participants and all of them together at most 3072, so the owner always
has room for its 1024; a registration beyond that is `429 too_many_participants` until some expire.

A registrar may also open an MCP session directly; the session then registers its own participant on its first
tool call, and the model never sees a token. That participant ends with its session: when the session is deleted,
idles out (two hours) or is dropped as its caller's oldest.

### The `kordlet` profile

| Tool | Does |
|---|---|
| `participant_register` | Names the session: a label, fewer projects, the card it works on. |
| `memory_search`, `memory_get` | Read memory within the participant's scope. |
| `memory_note` | Leave a note for consolidation. A note is never a fact. |
| `atlas_lookup` | A subtree's summary, only for the tree hash given. |
| `cards_list`, `card_get`, `run_get` | Read cards and runs of the participant's projects. |
| `card_create` | Hand work to the swarm. A participant's card may not merge or deploy without the owner. |
| `card_steer` | Guide a running card. |
| `approvals_request` | Ask the owner to decide on an action the session wants to take itself, at no tier below the action's floor. Kordlet executes nothing; at most five wait per session. |
| `approvals_wait` | Wait up to a minute for the decision on one of the session's own requests. |
| `effect_request` | Ask for a deploy of a run's verified work to an enrolled environment. It always waits for the owner, even where the environment deploys on its own; the owner's approval deploys exactly that commit with the project's enrolled commands. The same request twice is one approval; at most five wait per session, counted across restarts. |
| `hub_view` | What the agent hub shows (agents, tasks, locks, messages), as a non-owner reads it: no message text, no session threads, projects or accounts. |
| `campaign_brief` | For a participant the owner registered with every project. |

No tool approves, publishes, merges, deploys, deletes or changes a machine. An answer to a session's request carries the
session in its payload, so it can never authorize one of Kordlet's own effects.
