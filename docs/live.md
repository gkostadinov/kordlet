# Live agent feed, steering and instant replies

The owner can watch every running agent the way Claude Code or Codex shows its own
session: assistant messages, reasoning, tool calls with arguments and results,
file edits, todo lists and trusted test output. The owner can steer a running
agent and gets an immediate answer to progress questions.

Transcripts are stored only in the controller's private transcript database
(`transcript.db` in its data directory). Known credential patterns are redacted
on the worker and again on the controller.

## Transcript entry

Workers normalize each harness's events (Claude `stream-json`, Codex
`exec --json` and the other harnesses' streams) into one shape. Entries are upserted by `(job_id, id)`, so a tool call that starts and
later completes is one entry whose `status` changes.

```json
{
  "id": "toolu_01ABC",
  "kind": "message | reasoning | tool | todo | command | user | system | result | error",
  "ts": 1792878000.123,
  "turn": 0,
  "text": "assistant / reasoning / user / system / result / error text (<=16000)",
  "tool": {"name": "Bash", "title": "npm test", "input": "{\"command\":\"npm test\"}"},
  "output": "tool or command result tail (<=8000)",
  "status": "running | ok | error",
  "exit_code": 0,
  "files": [{"path": "src/a.ts", "change": "add | update | delete"}],
  "items": [{"text": "Write tests", "done": false}],
  "usage": {"input_tokens": 1, "output_tokens": 2, "total_cost_usd": 0.01},
  "steer_id": "steer-..."
}
```

Only `id`, `kind` and `ts` are required. `turn` is 0 for the original prompt and
increments for every steering turn. `tool.input` is a JSON string or a short
summary (<=4000). `tool.title` is a one-line human summary: the shell command,
the file path, the search pattern, the URL or the sub-agent description.

The controller adds `seq` (global, strictly increasing on every insert or
update), `job_id`, `run_id`, `worker_id` and `updated_at`.

### Mapping

Claude stream-json:

| Event | Entry |
| --- | --- |
| `system` / `init` | `system`, id `init-<turn>`, text names model and session |
| `assistant` content `text` | `message`, id `<message.id>:<index>` |
| `assistant` content `thinking` | `reasoning` |
| `assistant` content `tool_use` | `tool`, id = `tool_use.id`, status `running` |
| `user` content `tool_result` | update the `tool` entry with id = `tool_use_id`: `output`, status `ok`/`error` |
| `result` | `result`, id `result-<turn>`, text and usage |

Codex exec --json (`item.started` / `item.updated` / `item.completed`, id = `item.id`):

| Item type | Entry |
| --- | --- |
| `agent_message` | `message` |
| `reasoning` | `reasoning` |
| `command_execution` | `tool` name `shell`, title = command, output = aggregated output tail, exit code |
| `file_change` | `tool` name `edit`, `files` |
| `mcp_tool_call` | `tool` name `<server>.<tool>` |
| `web_search` | `tool` name `web_search`, title = query |
| `todo_list` | `todo` with `items` |
| `turn.completed` | `result` with usage |
| `turn.failed`, `error` | `error` |

Trusted command stages (tests, dependency setup, deploy, merge helpers) emit one
`command` entry per command: title = the argv joined, a rolling `output` tail,
status and exit code.

## Worker protocol

`POST /api/v1/workers/<id>/transcript`

```json
{"job_id": "...", "lease_token": "...", "entries": [ ... up to 200 entries ... ]}
```

Response: `{"ok": true, "cancelled": false, "steer": [Steer]}`. The body must stay
under 256 KB; workers flush at most every 400 ms and coalesce updates to the same
entry id. Entries are accepted for running jobs and for jobs cancelled while
still leased.

The heartbeat response for a leased job also carries `"steer": [Steer]`.

`Steer` is `{"id": "steer-…", "text": "...", "mode": "queue | interrupt", "created_at": "..."}`.
The controller keeps returning a steer until it is applied or rejected; workers
deduplicate by id.

Steerable stages (plan, implement, review and checkout-backed answers) run as
native sessions that also appear in the provider apps:

- Codex runs through `codex app-server`. Its threads are recorded as an
  interactive source, named "Kordlet <title> · <stage>", and listed in the
  Codex app. `queue` is delivered with `turn/steer` into the active turn;
  `interrupt` sends `turn/interrupt`, then `turn/start` with the guidance on
  the same thread.
- Claude runs with `--input-format stream-json --session-id <uuid>` and enables
  Remote Control, so the running session is reachable from claude.ai/code and
  the Claude apps (the worker reports its URL as a `system` entry with `url`).
  `queue` writes a user message, which the agent picks up at its next step;
  `interrupt` sends the `interrupt` control request, then the message.

Either harness falls back to `codex exec` or one-shot `claude -p` when the
native transport cannot start (`harnesses.codex.transport: "app-server" | "exec"`,
`harnesses.claude.transport: "stream-json" | "print"`, `harnesses.claude.remote_control`).
On those paths, and after a native session has closed, steering resumes the
same session instead: `claude -p --resume <session_id>` or
`codex exec … resume <session_id> -` with the stage's permissions, model and
reasoning.

The worker acknowledges each delivered steer with a transcript entry
`{"kind": "user", "id": "steer-<id>", "steer_id": "<id>", "text": "...", "turn": n}`.
A stage that cannot be steered (trusted commands, no provider session,
context-only answers) emits
`{"kind": "system", "id": "steer-<id>", "steer_id": "<id>", "status": "error", "text": "Steering unavailable: <reason>"}`.
A job accepts at most 10 steering turns; with the `steer_limit` flag on,
`steer_limit` in `[policy]` sets the cap (1 to 100).

`POST /api/v1/workers/<id>/claim` accepts `{"lane": "interactive"}`. That lane
returns only context-only answer jobs and has its own capacity of one per
worker, so a question never waits behind implementation work. Workers advertise
`"interactive_lane": true` at registration and poll the interactive lane in a
separate thread.

## Browser API (owner)

| Route | Result |
| --- | --- |
| `GET /api/v1/live` | `{server_time, workers: [LiveWorker], active: [ActiveJob], recent: [ActiveJob]}` |
| `GET /api/v1/jobs/<id>/transcript?after=SEQ&limit=500` | `{job: ActiveJob, entries: [Entry], next_after}` |
| `GET /api/v1/runs/<id>/transcript?after=SEQ&limit=500` | `{entries: [Entry], next_after}` |
| `GET /api/v1/jobs/<id>/transcript?format=md`, `GET /api/v1/runs/<id>/transcript?format=md` | Markdown export (download) of a job, or of a whole task with its conversation |
| `GET /api/v1/stream?events_after=N&transcript_after=M` | Server-sent events, see below |
| `POST /api/v1/jobs/<id>/steer` | `{text, mode, idempotency_key}` → `{steer, job}` |
| `POST /api/v1/ask` | `{text, project?, idempotency_key?}` → see "Asking the hub" |

`ActiveJob`:

```json
{
  "id": "job-…", "run_id": "run-…", "card_id": "card-…", "project": "…",
  "task_title": "Card or run title", "title": "Job title", "stage": "implement",
  "status": "running", "harness": "claude", "worker_id": "macbook-worker",
  "machine": "macbook", "attempt": 1, "started_at": "ISO", "finished_at": null,
  "elapsed_s": 93, "session_id": "…", "steerable": true, "pending_steer": 0,
  "steering": [{"id": "steer-…", "text": "…", "mode": "queue", "status": "pending | applied | rejected"}],
  "last": Entry, "activity": "running `npm test`",
  "counts": {"messages": 4, "tools": 12, "edits": 3, "errors": 0},
  "links": {"machine": "macbook", "app_url": "claude://resume?session=…", "resume_command": "claude --resume …",
            "remote_url": "https://claude.ai/code/…"}
}
```

`links.app_url` opens the session in the Claude app (`claude://resume?session=`) or
the Codex app (`codex://threads/`). Both apps resolve sessions stored on their
own machine, so the link works on the worker that ran the job. `remote_url`
appears when a Claude worker enabled Remote Control: the session is then
reachable from claude.ai/code and the Claude apps on any device. Workers report
it as a `system` entry with `url`. Entries may also carry `session_id`.

### Asking the hub

`POST /api/v1/ask` answers progress questions at once:
`{answer, source: "controller_live", created_at, progress_question: true}`.
Other questions go to the project's workspace conversation (a hidden run of
kind `workspace`) as a context-only answer with workspace-wide facts and the
latest activity of every running agent:
`{answer: null, status_answer, source: "agent_pending", run_id, message, job}`.
The reply arrives as an assistant message on `run_id` (watch the stream or
`GET /api/v1/runs/<run_id>`); its text also streams as the answer job's
transcript.

`LiveWorker`: `{id, machine, online, last_seen_s, capacity, harnesses, enabled, jobs: [ActiveJob]}`.

### Stream

`GET /api/v1/stream` uses the browser session cookie or the `Authorization`
header. Clients that hold a bearer token read it with `fetch` and a streaming
body reader because `EventSource` cannot send headers. Frames:

- `event: hello` with `{events_after, transcript_after, server_time}`
- `event: events` with `{events: [...]}` (same shape as `GET /api/v1/events`)
- `event: transcript` with `{entries: [Entry]}`
- `event: live` with the `GET /api/v1/live` payload, at most every 2 s while it changes
- `: ping` comments every 15 s

The server ends a stream after about five minutes; clients reconnect with the
last cursors. The response sets `X-Accel-Buffering: no` for nginx.

## Instant replies

`POST /api/v1/runs/<id>/messages` answers progress questions ("how is it going",
"any update", "status", "where are we", "what are you doing", "progress",
"eta") at once from live controller state, including what each active agent is
doing right now. The reply has `source: "controller_live"`. Other questions still
create a context-only answer job, which now runs in the interactive lane and
includes the latest transcript activity of active jobs in its evidence.
