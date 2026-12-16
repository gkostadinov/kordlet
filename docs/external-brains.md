# Use an existing chat as the swarm brain

The stdio MCP bridge lets a Codex or Claude session submit work, inspect results,
ask follow-up questions, manage enrolled nodes, and read account quota evidence.
It uses the session's existing model access and a scoped Kordlet credential.
The bridge itself makes no model inference calls and requires no OpenAI API key.

## Connect a brain

Create a private client JSON outside the source tree and shared storage:

```json
{
  "controller": "http://127.0.0.1:8787",
  "token_file": "/private/path/brain.key"
}
```

The key file contains a Kordlet brain token, with mode `0600` on POSIX.
Do not put the value in the client config, MCP arguments, prompts or URLs.
Enroll its file in the controller's `kordlet.toml` using only the projects and
scopes this brain needs:

```toml
[brains.personal-codex]
token_file = "/private/path/brain.key"
projects = ["demo"]
scopes = ["runs:create", "runs:read", "runs:message", "usage:read"]
```

Add `nodes:manage` when the human also authorizes this session to enroll,
enable or disable nodes. Server scopes are authoritative; tool availability
does not expand them. The administrator creates and distributes credentials
through private files. A brain token is separate from worker credentials.

Automatic publication additionally requires `cards:merge` for board merges and
`runs:deploy` for deployment. A verify-only card needs neither. Scoped brains
must name their project explicitly; an omitted project cannot inherit an
operator default outside their scope. Immutable card permissions cap later
publication, including when its execution mode changes.

Register this command as a stdio MCP server in the chosen harness:

```sh
kordlet mcp --config /private/path/brain-client.json
```

Use the absolute path of the `kordlet` binary. Without `--profile`, it serves the
`brain-v1` tools described here; `--profile kordlet` serves the participant tools
instead (see [the v2 API](v2/api.md#mcp)). The process speaks newline-delimited
JSON-RPC on stdin/stdout and negotiates MCP `2024-11-05` or `2025-03-26`; startup
and errors never print a token.
The bridge supports `initialize`, `notifications/initialized`, `ping`,
`tools/list`, and `tools/call`. It exposes no shell, file-reading or arbitrary
HTTP tool. Remote controllers require HTTPS or a local SSH tunnel by default.

## Watch and steer from the chat

`workspace_status` gives the same instant summary as Home. `live_agents` lists
running jobs with machine, harness, elapsed time and latest activity.
`agent_transcript` reads a job's live transcript incrementally (`after` = last
`seq`). `steer_agent` sends guidance (`queue`) or interrupts and redirects
(`interrupt`). It needs `runs:message`. Asking a task's chat to "deploy to
production" needs `runs:deploy` and still waits for the owner's approval in
the hub.

## Choose who plans

`submit_plan` makes the existing chat the planner. The chat supplies a structured
DAG and the verified repository base commit. The controller validates the DAG,
records external-brain provenance, skips its internal planning stage, and sends
the implementation tasks to eligible worker sessions. For example:

```json
{
  "project": "demo",
  "idea": "Implement the approved feature",
  "brain_harness": "codex",
  "base_commit": "0123456789abcdef0123456789abcdef01234567",
  "idempotency_key": "unique-logical-request-id",
  "plan": {
    "summary": "Implement and verify the approved feature",
    "tasks": [
      {
        "id": "feature",
        "title": "Implement the feature",
        "prompt": "Implement the approved behavior in the enrolled repository.",
        "harness": "claude",
        "depends_on": []
      }
    ]
  }
}
```

The commit above is a format example; supply the actual full commit from the
enrolled repository. A plan contains at most 12 tasks, with task IDs, titles,
prompts, harness names and dependency IDs. It cannot install controller commands
or change deployment policy. Trusted project tests, independent review, bounded
repair and configured deployment still apply. The task text is data; it does not
override project authorization, machine reservations or resource locks.

`submit_task` accepts an idea and optional `brain_harness` when the controller
should launch its own planner. It uses the same `runs:create` scope and project
policy. This mode can consume another model session for planning.

For either submission, reuse the same `idempotency_key` after an uncertain
transport outcome. Do not create a new key merely because the response was lost.
The bridge never automatically retries mutations.

## Follow work from the same chat

The available tools are:

| Tool | Purpose |
| --- | --- |
| `list_projects` | Discover scoped projects and their default brain/completion policy |
| `list_cards` | Read the scoped Kanban board |
| `create_card` | Create an Auto card or Manual draft, optionally with this brain's external plan |
| `card_status` | Read a card and its allowed transitions |
| `move_card` | Request the next eligible lane |
| `set_card_mode` | Change Auto/Manual for subsequent stages |
| `set_card_ci_autofix` | Change bounded CI repair for a card, within the caller's publication scopes |
| `list_brainstorms` | Read project-scoped brainstorming drafts |
| `create_brainstorm` | Begin a planning conversation without starting implementation |
| `brainstorm_status` | Read structured questions, the editable plan and its revision |
| `message_brainstorm` | Send a message or answers to the selected brain |
| `save_brainstorm_plan` | Save edits against the current draft revision |
| `list_trash` | Read recoverable deleted cards in authorized projects |
| `project_branches` | Read actual GitHub branch metadata |
| `submit_plan` | Submit this chat's validated plan and base commit |
| `submit_task` | Submit an idea for the controller's planner |
| `run_status` | Read persisted run status, summary, jobs and bounded evidence |
| `ask_run` | Request `status`, `summary`, `details`, or a read-only follow-up answer |
| `follow_up_run` | Start a linked task or request a verified merge, using a stable idempotency key and the caller's create/merge scopes |
| `list_nodes` | Inspect enrolled nodes |
| `register_node` | Enroll a human-authorized machine and project set |
| `set_node_enabled` | Enable or disable an enrolled node |
| `deregister_node` | Revoke an idle node credential while preserving its history |
| `usage` | Read quota observations and recorded job usage |

Node enrollment returns a private credential-file path on the controller host,
not credential contents. Installing and starting a worker on that machine is a
separate operation. Existing chats are not silently awakened or commandeered.
Results remain queryable by run ID from another authorized client. The controller
stores task evidence; this bridge does not import private conversation archives.

For board-first ingestion, use `create_card` with project, description and an
idempotency key. Auto starts immediately by default. To use the existing chat as
the brain, include its `external_plan` and actual `base_commit`; no additional
internal planner is launched. A Manual draft uses `autopilot: false` and
`start_immediately: false`. Legacy submission tools remain direct-run workflows.

Use `create_brainstorm` for an idea that still needs discussion. Its selected
Codex or Claude brain can inspect source under the planning restrictions, ask
structured questions and propose multiple dependent tasks. Messages and plan
edits carry the current revision and a stable idempotency key. If a response is
lost, retry the exact request with the same key; resolve a revision conflict
before submitting a changed request.

Only the human owner can click **Add to To do** in the web or mobile interface.
No MCP tool commits a brainstorming draft, deletes a task or restores one.
The commit creates the approved cards together; Manual is the default, and Auto
starts only after that explicit commit. See [Brainstorming](brainstorming.md).

CI repair defaults on for new work and is bounded by the controller's attempt
and time limits. It requires the task's existing publication authority, exact
source evidence, trusted tests and independent review. A brain cannot re-enable
publication-capable repair without the required merge/deploy scopes. Turning it
off pauses further repair stages. Deleted tasks stop participating; restoring
one leaves execution paused until the owner explicitly restarts it. Existing
provider sessions, source checkouts and published changes remain historical
evidence. See [Task lifecycle](task-lifecycle.md).

## Account quota observations

Workers gather bounded read-only observations for their configured local
harnesses, cache them and refresh them periodically outside the lease heartbeat
critical path. Each provider read has a 15-second budget. Workers send normalized observations to
the controller; they do not forward raw account responses.

For Codex the collector launches the configured executable's app-server, sends
the required initialization handshake, and calls only
`account/rateLimits/read`. It prefers `rateLimitsByLimitId` when present and
otherwise reads the legacy `rateLimits` view. It never starts a thread/turn,
consumes earned resets, refreshes externally managed tokens, sends email, or
reads auth files or raw private session logs. Account IDs, when supplied by the
API, become stable hashed pseudonyms for deduplication.

Claude quota evidence is collected passively from genuine `rate_limit_event`
messages during already-authorized agent jobs. The official SDK defines
`utilization` as a fraction and `resetsAt` as Unix seconds. Only a numeric
utilization and a known rate-limit window produce a percentage. An `allowed`
status without utilization remains unavailable; it does not mean zero usage.
The normalized observation carries `source: "harness_stream"`.

There is no built-in idle Claude quota polling endpoint. Without a genuine
stream reading or an explicitly configured collector, account capacity reports
`availability: "unavailable"`.
A trusted local `usage_command` may supply this normalized JSON using an approved
account interface:

```json
{
  "availability": "available",
  "limits": [
    {
      "name": "weekly",
      "used_percent": 42,
      "reset_at": 1800000000,
      "window_minutes": 10080
    }
  ]
}
```

Configure an argument array in the harness's table of the worker's `worker.toml`,
for example `usage_command = ["/private/path/approved-quota-helper"]` under
`[harnesses.claude]`. Commands execute without a shell, with bounded output/time
and no credentials in arguments. Kordlet validates and copies only the quota
fields. A collector failure, missing
window, malformed metric, unsupported authentication mode or unavailable
provider remains explicitly unavailable. Null reset/window metadata stays null.
Set `usage_enabled = false` to disable collection for a harness.

Observations include an explicit `fresh_until` timestamp, at most fifteen
minutes after observation and no later than the reported reset. A failed idle
poll cannot erase or refresh a valid stream reading. Expired readings become
unavailable. `enabled = false` disables a harness executor in its worker
enrollment; `unavailable_reason = "login_required"` can retain an honest account
status while its owner renews authentication.

These observations measure account quota windows. Per-job token counts and
reported costs are separate task evidence; they cannot establish remaining
subscription capacity. No quota percentages are inferred from token totals,
session-file scans or pricing assumptions. Quotas may be shared across machines
using the same account, so do not sum percentages across nodes.

References verified October 24, 2026:

- [Official Codex app-server documentation](https://learn.chatgpt.com/docs/app-server)
- The installed Codex executable's generated `GetAccountRateLimitsResponse` and
  `InitializeParams` JSON schemas
- [Anthropic SDK rate-limit types and documented units](https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/types.py)
- [Published Anthropic TypeScript SDK stream event types](https://app.unpkg.com/@anthropic-ai/claude-agent-sdk@0.3.220/files/sdk.d.ts)
- [MCP stdio transport](https://modelcontextprotocol.io/specification/2025-03-26/basic/transports)
- [MCP lifecycle](https://modelcontextprotocol.io/specification/2025-03-26/basic/lifecycle)
