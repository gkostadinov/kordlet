# API

Every client (web, mobile, CLI, MCP) uses one contract: `/api/v2`. The typed routes are described in
[`openapi.json`](openapi.json), generated from the code and checked for drift by `cargo xtask gen --check`. The
`/api/v1` routes, which the hub UI and the phone app use, are served by `kordlet-compat-v1`; see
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
| `GET/POST /api/v2/cards`, `GET /api/v2/cards/<id>` | Cards; create one with `{project, title, description, lane?, computer_use?}` (`backlog` waits, `plan` starts; `computer_use` is a [computer-use request](#computer-use-requests)). A card's `computer_use` says what it asks for and what waits. |
| `POST /api/v2/cards/<id>/computer-use` | Sets a card's [computer-use request](#computer-use-requests), `{level, apps, sites}`: the owner's is in force at once, a brain's waits for the owner. Answers the card. |
| `GET /api/v2/cards/<id>/runs`, `GET /api/v2/runs/<id>` | Runs with their steps. |
| `POST /api/v2/cards/<id>/steers` | Guidance for the running step: `{text, mode: queue | interrupt | redirect}`, answered with its delivery. |
| `POST /api/v2/cards/<id>/move` | Move a card to a lane. |
| `GET /api/v2/ask?q=` | A question answered from live state (the T0 card). A waiting step's reason `no_publisher` names the repository no online machine may publish to ([ideas](ideas.md#machines-that-cannot-push)). `deeper` names the tier that answers more, its route and why. With `Accept: text/event-stream` the card comes first, then the concierge's read-only session (`t1.started`, `t1.tool`, `t1.answer` with chips, never executed) or `t2` with the reason, then `done`. |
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
| `GET /api/v2/machines` | Workers: status, slots, harnesses and permission modes, each machine's run mode (`run_mode`, `run_mode_source`, `run_mode_override`, `configured_run_mode`; `bypass` is the badge), and its `screen` (SCREEN-GUARD-01): `{state, card, lent, lent_until, idle_threshold_s, idle_s, display, reported_at}`, `state` being `unknown` while the machine is offline or its worker sent no fresh screen report, else in this order `locked`, `in_use` (`card` is `{run_id, job_id, title}` of the session holding the screen), `lent` (while the owner's lend holds), `owner_active`, `free`, `unknown`; per-agent `computer_use` reports (`level`, `verified_at`, `checked_at`, `reason`, Unix seconds). Missing, malformed or expired reports read as `none` with a reason. `computer_use_check` carries the pending owner request. `apps` is the owner's app allow-list for the machine and `computer_use_settle` (`{"<agent>": {apps, sites}}`) says which of its agents can approve apps and sites ahead of time (COMPUTER-USE-REQUEST-01). |
| `POST /api/v2/machines/<worker>/run-mode` | The owner sets how a machine runs its sessions, `{"mode": "bypass" \| "system" \| null}` (null goes back to the worker's configured mode). Owner only, journaled as `system.machine_run_mode`; the worker applies it from its next claim on. Answers `{ok, worker_id, run_mode, override, previous}`. |
| `POST /api/v2/machines/<worker>/screen` | The owner lends a machine's screen to computer-use cards, `{"action": "lend", "until": <wall seconds> \| null}` (null: until taken back; otherwise in the future and at most 7 days ahead), takes it back, `{"action": "take_back"}`, or sets the owner idle time after which the screen may be used, `{"action": "idle_threshold", "seconds": 60..86400 \| null}` (null: 600). Owner only; requires `Idempotency-Key` for browser and bearer clients. A key replays the original answer across controller restarts without repeating the change, even after Take back; the same key for another machine or change is 409. Changes are journaled as `system.machine_screen`; a change that changes nothing adds only its request receipt. Answers `{ok, worker_id, screen}`, `screen` being what the worker reads next: `{idle_threshold_s, lent, lent_until}` (an ended lend answers `lent: false`). |
| `GET /api/v2/workers/<worker>/screen` | The owner's settings for that worker's own screen, `{idle_threshold_s, lent, lent_until}`, which its screen guard reads after each link beat (SCREEN-GUARD-01). That worker's credential only; a worker that cannot read it treats its screen as not lent. |
| `POST /api/v2/machines/<worker>/apps` | The owner's app allow-list for a machine, `{"action": "add" \| "remove" \| "set", "apps": [...]}`: at most 64 apps, each valid as a request's app; the same app in another case or with `.app` is the same app. Owner only, journaled as `system.machine_apps` only when the list changes. Answers `{ok, worker_id, apps}`. |
| `POST /api/v2/machines/<worker>/apps/decide` | The owner decides an app approval (`computer_use_app`) of that machine, `{"approval_id", "accepted", "allow_on_machine", "channel": "web" \| "mobile" \| "cli"}`: Approve once (`accepted: true`), Approve and allow on this machine (`allow_on_machine: true` as well, which adds the app to the allow-list in the same decision) or Decline (`accepted: false`). Owner only. Answers `{id, status, apps}`. |
| `GET /api/v2/workers/<worker>/apps` | That worker's own allow-list, `{apps}`. That worker's credential only. |
| `POST /api/v2/workers/<worker>/computer-use/settle` | `{job_id}` of a step running on that worker: settles the apps its request lists (see [below](#computer-use-requests)). That worker's credential only. |
| `POST /api/v2/workers/<worker>/computer-use/notes` | `{job_id, notes: [{kind: "app" \| "site", name}]}` of a step running on that worker, at most 8 notes: what the session asked for outside its request and was declined. That worker's credential only. Answers `{ok}`. |
| `POST /api/v2/machines/<worker>/computer-use-check` | Owner only, empty object body with an `Idempotency-Key`. Journals a recheck request; its revision reaches the worker in its next link beat answer. A repeated key does not request another check. Requests a bounded live screenshot check; does not change ordinary sessions' computer-use settings. |
| `GET /api/v2/hub/<listing>` | What the hub-v1 indexer sees. |
| `GET /api/v2/push/key`, `POST /api/v2/push/subscribe`, `DELETE .../subscribe/<id>` | Web push for the browser client: the server's public key and the browser's subscription. |
| `POST /api/v2/push/devices` | A phone's Expo push token `{token}`; one subscription per phone. Every push carries a fixed sentence and an opaque id only. |

Most read routes are for the owner only.

**Ideas (IDEAS-01).** A merge step of an idea carries `publish_mode` `idea_branch` (a card landing in its idea
branch, with `idea_head`, the branch head the controller recorded when a worker claimed it, or `null`) or
`idea_pull_request` (the finish card's one pull request, with `pull_request {title, body}`, `pr_auto_merge` (the
worker merges the pull request itself once its required checks pass; GitHub's own auto-merge is never used),
and `ci_autofix`; its push only fast-forwards the idea branch, so no head it may replace is named); the finish review step carries `review_output: "pull_request"` and answers `pr_title`
and `pr_body`. `GET /api/v2/machines/queue` shows a merge step no machine may publish as
`queued.publisher_unavailable`, naming the pinned publisher when the step or project has one, and a card's landing in
its idea branch that waits (another landing of the idea is with a worker) as `queued.idea_landing`; `GET
/api/v2/ask` gives that card's waiting reason as `idea_landing`. A failed finish publication reports what GitHub
shows of the idea branch in `data.idea_pull_request`: its open pull request (`pr_number`, `pr_url`, `state`) and,
when the branch is at the tested head, that `head`, which the controller records as the idea's head (IDEAS-FIX-05).
The receipts and the controller's reading of the pull request are in [ideas](ideas.md#worker-contract).

**New merge branches (NEW-TARGET-BRANCH-01).** A project's `publication.new_branches` names merge branches GitHub
does not have yet; the project shows them as `new_branches: [{name, from, created, exists}]`. A merge step into one
that does not exist yet carries `create_target_from` (the default branch); the worker creates the branch there
before it publishes and reports `data.branch_created` `{target_branch, from_branch, commit, observed_at,
verified_via}`, which the controller records on the project (journal kind `project.branch_created`) when it is
exact, and otherwise drops without failing the step; a merge GitHub confirmed into the branch records it too. See
[kanban](../kanban.md#a-merge-branch-that-does-not-exist-yet).

**Machines a plan names (PLAN-MACHINES-01).** A step runs only on a worker whose `machine` is one of its
`requirements.machines`. A plan (a planner's, an `external_plan`, a follow-up's) may name only machines that can take
the project's work, or an OS word (`windows`, `win`, `macos`, `mac`, `linux`, `ubuntu`) that becomes the machines of
that system; any other name refuses it, a planner's plan as `invalid_plan` with the name and the machines in its
summary. `GET /api/v2/machines/queue` shows a step that names no such machine as `queued.unknown_machine` ("it needs
machine 'windows', and no enrolled machine has that name (machines: …)"), and `GET /api/v2/ask` gives its waiting
reason as `unknown_machine`. See [kanban](../kanban.md#machines-a-plan-names).

## Computer-use requests

### Advisory session screenshots (COMPUTER-USE-EVIDENCE-01)

The existing step result and artifact APIs carry session screenshots; there is no separate evidence store or new
route. Detailed run results (`GET /api/v1/runs/<id>`, also used by the web and phone evidence views) expose
`step.result.data.session_screenshots`:

```json
{"seen": 30, "kept": 24, "skipped": 6, "skipped_reasons": {"sampled": 4, "unsupported_format": 2}, "receipts": []}
```

`receipts` contains the existing `EvidenceReceipt` objects with `kind: "screenshot"`, `status: "captured"` and
`observed.label: "live_capture"`. Each receipt's content id covers the full body: `subject` is the step id,
`scope.commit` is the attempt's resulting head, `scope.attempt` is its attempt number, `artifacts` contains the image
SHA-256, and `at_us` is its session observation time. `observed` includes `source: "agent_session"`, `session_time`
(RFC 3339), `session_id`, canonical `tool`, `requested_level`, `sequence`, `file` and `bytes`. Existing
`step.result.artifacts` references identify the uploaded PNGs. Consumers sort receipts by `at_us` and show stale
when `scope.commit` differs from the current head. The receipt explicitly does not establish an independent
capture or correctness. Empty receipts are valid and advisory; absence never creates an evidence failure.

Only computer-use grants collect images. Only PNG is kept: an image of another format (JPEG, WebP, GIF, ...) is
skipped as `unsupported_format` before any judging, as the worker decodes no other format. Limits are 24 images,
8 MiB per image and 96 MiB per attempt, with blank or corrupt images skipped. The worker preserves the first and last
eligible observations and samples intermediate observations across the session; bounded-spool thinning applies to
long sessions. `seen` counts returned image blocks; `kept` counts verified uploads; `skipped = seen - kept`.
`skipped_reasons` counts each skipped image under exactly one reason (absent from results recorded before it, and
from a cancelled step's finalized counts): `invalid` (empty, unreadable, blank or corrupt), `oversized`,
`unsupported_format`, `privacy` (the payload holds a session secret), `spool_unavailable` (the worker's private spool
refused or lost it), `sampled` (left out by the sampling or thinning) and `upload_failed` (changed in the spool, or
not uploaded and confirmed). See [security.md](security.md) for redaction and privacy limits.

Owner-input stops retain their results in `attempt_history[].result`. A cancelled step remains cancelled and
retains its verified screenshot result, with each kept image's validated `kind` and `mime`. The run view's
`artifacts` lists the current results' artifacts and then the kept session images of earlier attempts that a stop
moved to `attempt_history`, each labelled with its `attempt` and checked against its stored metadata (same step and
run, same digest, an image type as an upload stores it), so the counts each attempt records match the images shown.
The existing worker artifact upload permits the same fenced worker and
lease to finish `session-screenshot-*.png` uploads after cancellation only for a computer-use step; ordinary
artifact uploads remain refused after cancellation. This cleanup ends 120 seconds after the lease's existing
deadline/grace or when that attempt's screenshot result is finalized, whichever comes first; cancelled uploads
also enforce the 8 MiB image bound before storage. Empty collections retain their counts as well. No additional
authority to execute or resume is granted.
Review context includes intact current-head receipts, counts and artifact references marked
`source: "agent_session"` with `receipt_id`, including matching stopped attempts. The worker verifies artifact
ownership and checksums before passing private paths and receipts to the reviewer. Independent capture inputs keep
their existing verifier semantics. The typed `/api/v2` request and response schemas are unchanged, so
`openapi.json` requires no regeneration for this result-data extension.

A card asks for computer use with a request (COMPUTER-USE-REQUEST-01), `{"level", "apps", "sites"}`, and nothing else:

- `level` is required on a request: `none`, `browser` or `desktop`. A card created without `computer_use` defaults to
  `none`.
- `apps`: at most 12 macOS app names or bundle ids of 1 to 128 characters, without `*`, `/`, `\` or control
  characters, only with `desktop`. Case and a trailing `.app` do not matter: `Safari.app` is `Safari`.
- `sites`: at most 12 entries of at most 253 characters: origins (`https://example.com`, `http://localhost:3000`) or
  host patterns (`example.com`, `*.example.com`), `http` or `https` only, with no path, query or user info, not with
  `none`. A wildcard is only a
  whole first label `*`, covers exactly one label and has at least two labels after it (never `*`, `*.com` or
  `foo*.example.com`). An origin matches its scheme and effective port exactly (`https://example.com` allows port
  443, not 8443); a host pattern without a scheme or port permits either supported scheme and any port.

Entries are trimmed and duplicates dropped. An invalid request is `400` with a sentence that says what is wrong; a card
in Trash or done refuses one.

The owner's request is in force at once, replacing anything pending, and is copied to the card's run. A request from
anyone else (a brain's token on `POST /api/v2/cards/<id>/computer-use`, an MCP participant's `card_computer_use` or
`card_create`) is pending and grants nothing: it creates a tier 2 approval of kind `computer_use_request` (lasting 7
days) in the approvals inbox, and a newer request for the same card supersedes it. Approved, it comes into force only
if the card's pending request still has that approval and exactly its level, apps and sites; declined or expired, it
is dropped. Asking for the request in force with nothing pending changes nothing. Only an older step's `computer_use: true`
without a structured request reads as desktop with no apps and no sites. A malformed structured request or an explicit
`none` grants nothing, even beside a stale boolean grant.

Approval answers carry the exact scope in an optional `computer_use` field: `{kind: "request", card_id,
request: {level, apps, sites}}` or `{kind: "app", card_id, worker_id, machine, app, job_id}`. Clients use these fields,
not punctuation in the human-readable preview, when showing what the owner will approve.

The card's `computer_use` is always present: `{request, state, pending, app_approvals, waiting, notes}`. `request` is
the request in force (`{level, apps, sites, set_by, set_at}`, `set_by` being `owner` or the requester the owner
approved) or null; `pending` is the one waiting (`{level, apps, sites, requested_by, requested_at, approval_id}`) or
null; `state` is `pending` while anything waits, else `in_force` for a request above `none`, else `none`.
`app_approvals` lists `{app, worker_id, machine, state, approval_id}` (`pending`, `approved` or `declined`). `waiting`
is null or `{reason, message, job_id, stage, harness, level, names, missing}`. `notes` (newest last, at most 20) are the
in-session declines, `{at, job_id, stage, worker_id, machine, kind, name}`.

Every step of the run but a merge or a deploy carries the request in force. An agent step is offered to a worker only
when its agent is not Paseo, the worker is not one the step was refused on, the worker reports
`computer_use_settle` for that agent (an older worker gets no such step) with `apps` or `sites` true when the request
lists any, and that agent's checked level on the machine covers the request at the claim (a stale, missing or malformed
report reads as `none`). When no online machine of the card's project covers a step, `waiting` has reason
`no_coverage` and `missing` lists each machine with why (`{worker_id, machine, reason}`), for example "No machine has
a checked Desktop level for Codex; run Check again on Machines". Nothing is claimed, so no attempt is spent. A trusted
command step without an agent still requires a worker that understands request settlement and settles the controller's
app approvals before running commands; there is no agent level or CLI home to check for that step.

Before reservation commands, Git, preflight or any agent process starts, the worker settles the step: its agent must
be able to approve each listed app and site ahead of time, then `POST .../computer-use/settle` answers `{status, request, apps,
allow_list}`. Each app is `allowed` (on the machine's allow-list), `approved` (an accepted app approval for this card
and machine), `declined`, or `pending`; an app with none of these gets a new tier 2 approval of kind
`computer_use_app` (7 days), which the web and phone show with Approve once, Approve and allow on this machine, and
Decline. An accepted one covers that app for that card on that machine from then on; a declined one keeps the card off
that machine. `status` is `settled`, `waiting` or `declined` (`declined` wins). Unless settled, the worker fails the
claim with `computer_use_unsettled` and a reason, and the controller puts the step back in the queue without
spending an attempt (never a step that may have published), journaled as `job.computer_use_requeued`:

- `apps_pending`: "Waiting for your approval to use Safari, Notes on mac-1". The step is held up to an hour and
  given back as soon as the owner decides one of its apps; when the controller names no waiting app (the worker got
  no settlement), it is held for a minute. Identical waits in a row fold into one `attempt_history` entry with a
  `repeats` count.
- `app_declined`: "You declined Safari on mac-1, so this step runs on another machine".
- `cannot_settle`: "Codex on mac-1 cannot approve example.com ahead of time".
- `request_changed`: the card's request changed after the claim (the controller's settlement names another one);
  the step goes back at once, with no hold and no refusal, and is claimed again with the request in force.

None of these requeues counts against a stage's retry limit.

After `app_declined` or `cannot_settle` the step is not offered to that machine again. The controller names the apps
from its own state, and for `cannot_settle` keeps only names on the step's own request. Settled, the worker writes the
approved apps and sites into the session's private CLI home before taking the screen lease. Those settings replace
the previous grant lists exactly, including empty lists, so a reused private home cannot retain wider grants. Shared
CLI homes stay untouched. The session starts with only the requested level on.

Supported in-session computer-use permission requests are matched against the request: listed sites are accepted,
others declined, and the worker posts each decline to `.../computer-use/notes` while the session continues. The current
driver handles Claude in Chrome navigation prompts. The pinned Codex app-server protocol has no app/site approval
request type, and built-in agents have no documented private-home preapproval setting, so requests with app or site
lists do not launch on those agents; see [Providers](providers.md#computer-use-requests). Nothing waits for the owner
on screen.

Journal kinds: `card.computer_use_requested` (with `in_force` and `approval_id`), `card.computer_use_decided`,
`card.computer_use_noted`, `job.computer_use_requeued` and `system.machine_apps`.

## Ideas

A brainstorm whose plan publishes in the `idea_branch` mode becomes an idea: one branch and one pull request for the
plan ([ideas](ideas.md)). The routes are the hub's (`/api/v1`):

- `POST /api/v1/projects[/<id>]` takes `publication.mode = "idea_branch"` and the settings `branch_prefix`,
  `pr_auto_merge`, `auto_fix` and `subagents`, alone or with a mode. Project reads show them under `publication`.
- `POST /api/v1/brainstorms[/<id>]` takes `publish_mode` (`idea_branch`, `per_card`, `verify`), `pr_auto_merge` and
  `subagents`. A brain may send `pr_auto_merge` with a plan edit; `true` from anyone but the owner waits as a tier 2
  approval of kind `idea_pr_auto_merge` and shows as `pr_auto_merge_pending`. Draft reads show the values in force
  and, once committed, the `idea` with `landed` and `total`.
- `POST /api/v1/cards` takes `publish_mode`, `pr_auto_merge` and `subagents`, checked as a draft's are and each sent
  only when wanted (the request's idempotency digest covers them only then). In the `idea_branch` mode (the body's,
  else the project's) a card whose project merges and whose creator may merge becomes an idea of one: a committed
  draft with `origin: {"source": "card", "card_id"}` holds its idea, and the card gets the idea branch as
  `target_branch` and the draft id as `idea_id`. A body that asks for `idea_branch` for a card that cannot be one is
  refused. `per_card` in an `idea_branch` project merges into the card's target by itself only when its own
  `pr_auto_merge` (else the project's) is on, and otherwise waits for the owner's merge; `verify` makes
  `completion_action: verify`. For an idea of one, `pr_auto_merge: true` from anyone but the owner waits for the owner
  as on a draft, and through the engine only as its submitter; for a `per_card` card it is refused. A card's `subagents` reaches its run's steps ([below](#subagents)).
- `GET /api/v1/brainstorms` leaves out the drafts of single-card ideas unless `cards=1` is given; `deleted=1` lists
  them in Trash. Such a draft shows `origin`, takes no question and refuses `replan` (409).
- `POST /api/v1/brainstorms/<id>/idea` (owner only): `{"action": "retry" | "finish_without" | "replan" |
  "abandon"}` and/or `{"pr_auto_merge": bool, "ci_autofix": bool}`, with an optional `idempotency_key`. The first
  three need an idea in `needs_owner`; with a `card_id` they also need it to be the card that stopped, so an action
  taken on an out-of-date view reaches no other card. `retry` with the `card_id` of a dropped card brings it back
  while the idea is live. A setting sent to a `merged` or `closed` idea is refused (`409`). With `pr_auto_merge` on,
  Kordlet merges the idea's pull request once its required checks pass; turned off, it only stops queuing merges.
  `retry` of a card other than the finish card, bringing a dropped card back and `replan` stop the finish run first,
  and are refused (`409`) while a worker holds the finish merge step. `finish_without` is refused (`409`) for a
  stopped finish card. Answers `{"draft": ...}`.

A card of an idea carries `idea_id` (the draft id) and `idea`, `{draft_id, branch, target_branch, status, landed,
total, pr}`, in `GET /api/v2/cards[/<id>]` and in the hub's card reads; `pr` is `{number, url, state, checks}`. The
plan's `contracts` reach each card in `approved_plan_task.contracts`. Journal kind: `brainstorm.idea_changed`.

## Subagents

A run's agent steps may use their harness's own subagents (IDEAS-01, [ideas](ideas.md#subagents)). The run's
`subagents`, else its card's (sent when the card was made), else its idea's or brainstorm's, else its project's
`publication.subagents`, else `true` decides. When it is `false`, every step the run
queues except a merge or a deploy carries `"subagents": false` and its implement task has no subagents paragraph; a step
without the field may use them. The worker turns them on or off through each CLI's own switch
([providers](providers.md#native-subagents)); a session that cannot have them starts its transcript with a system
entry `subagents` that says why.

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
| `card_create` | Hand work to the swarm. A participant's card may not merge or deploy without the owner. Its optional `computer_use` request waits for the owner. `title` is optional: left out, the card gets a placeholder from its description and its plan names it ([kanban](../kanban.md#a-cards-title), AUTO-TITLE-01). |
| `card_computer_use` | Ask for computer use on a card, `{card_id, level, apps, sites, idempotency_key}`. The request waits for the owner's approval and grants nothing until then. |
| `card_steer` | Guide a running card. |
| `approvals_request` | Ask the owner to decide on an action the session wants to take itself, at no tier below the action's floor. Kordlet executes nothing; at most five wait per session. |
| `approvals_wait` | Wait up to a minute for the decision on one of the session's own requests. |
| `effect_request` | Ask for a deploy of a run's verified work to an enrolled environment. It always waits for the owner, even where the environment deploys on its own; the owner's approval deploys exactly that commit with the project's enrolled commands. The same request twice is one approval; at most five wait per session, counted across restarts. |
| `hub_view` | What the agent hub shows (agents, tasks, locks, messages), as a non-owner reads it: no message text, no session threads, projects or accounts. |
| `campaign_brief` | For a participant the owner registered with every project. |

No tool approves, publishes, merges, deploys, deletes or changes a machine. An answer to a session's request carries the
session in its payload, so it can never authorize one of Kordlet's own effects.

### Card agents (AGENT-KORDLET-01)

A project's `agent_kordlet_access` (`off`, the default; `read`; `read_message`), set with the project create or update
(`POST /api/v1/projects[/<id>]`, accepted while the project has work) and listed with the project, gives the agent
sessions of its cards Kordlet's own tools. A card's plan, implementation and review (a lead or repair turn runs as one
of them) carry the access in their job (`kordlet_access`); a context-only answer, an evidence answer, a brainstorm, a
model call, a test, a merge and a deploy never do, and a run without a card never does. Existing projects stay `off`;
the setting lives in the project's definition, so it survives a handback to v1 and the flip back.

For such a step the worker that runs it registers a participant with its own credential,
`POST /api/v2/participants {label, job_id, ttl_s}`: the controller accepts it only from the worker running that step,
only for a card's plan, implementation or review queued with the access, and only while the project still gives it.
The participant holds the card's project alone, is bound to the step and its card (`participant.agent:
{job_id, card_id, project, access}`), and the answer says how many messages wait for the card (`unread`). Every use
checks the binding again: once the step ends or the project turns the access off, the token opens nothing, and a
narrower access applies at once. The participant's MCP session lists and calls these tools alone; any other tool name
is `Unknown tool`:

| Tool | Access | Does |
|---|---|---|
| `board_cards {lane?, limit?}` | `read` | The project's cards: id, title, lane, run status, a short summary, target branch, dependencies, whether a step runs, and `merge: {state, target_branch, tested_head}` (`none`, `queued`, `running`, `done` or `failed`). |
| `board_card {card_id}` | `read` | One card of the project: the same, its description, its plan's tasks (titles and dependencies, never their prompts), its latest run's steps with their short summaries, and its merge and publication state. |
| `board_machines {}` | `read` | The machines that serve the project: name, system, online, and which of its cards each runs now; work of other projects and of the owner's imported session history is only counted. |
| `message_send {card_id?, text, reply_to?}` | `read_message` | A message to the agent of another started card of the project, or an answer to one (`reply_to`; the recipient is the other card of that message). At most 2,000 characters, 30 per session and 40 per card an hour. |
| `messages_inbox {limit?, include_sent?}` | `read_message` | The card's messages, newest first: those sent to it and the answers to those it sent, each with its id, sender card and title, `reply_to` and whether it was unread. Reading marks read exactly the unread messages it listed. |
| `messages_wait {timeout_s?}` | `read_message` | Waits up to 60 s (30 by default) for a new message to the card and answers the unread ones. |

No tool shows a transcript, a provider stream, another session's prompt, a credential, an attachment or another
project, or a card imported from the owner's private session history (`origin.source: session_history`, status
`imported_history`), and none creates, moves, approves, merges, deploys or deletes a card, changes a machine or steers
a card. A message is kept on both cards' runs as `role: agent`, `kind: agent_message`, `source: agent` with
`agent_message: {id, direction, from_card, from_title, to_card, to_title, reply_to, created_us, read_us?}`, so both
cards' chats show it; the recipient's copy carries `read_us` once its agents read it (journaled, one message at a
time). A card that never started has no run to hold a message, and is refused (`409`), as is a card of the session
history.

`POST /api/v2/agent-messages/deliveries {job_id, wait_s?, undelivered?}` (the worker running the step) takes the
messages to the step's card its agents have not read and that are at least 2 s old (a session waiting in
`messages_wait` gets them first), each with the note its session gets (`framed`), and marks them read; it waits up to
30 s for one. `undelivered` makes exactly those unread again; the step's own worker may give back after the step ended
(the notes its session never took come back as it ends), nothing else is taken then. The answer's `access` is `off`
once the step may no longer take messages. A plan or review never starts a turn for a message after its turn ended:
the driver reports such a note, as every note its session never took, and the worker gives it back.
