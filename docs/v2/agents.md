# Agents

Kordlet does not ship an agent of its own. A worker runs the agents you already use, on your machines and under your
own logins: Claude Code, Codex, any agent in the Paseo daemon, any agent built on oh-my-pi, and a local model through
Kordlet's own tool loop. Agents outside Kordlet join as MCP participants. Each one is a *harness* the worker enrolls
in its `worker.toml`, and a project chooses which harnesses may work on it.

| Harness | What runs | Driver | Where it may run |
|---|---|---|---|
| `claude` | Claude Code | `claude-cli` (stream-json in and out) | Any machine; confined in system mode |
| `codex` | Codex | `codex-appserver` (JSON-RPC: threads, turns, steer, interrupt), `codex-exec` as fallback | Any machine; confined in system mode |
| `paseo` | Claude Code, Codex or oh-my-pi in your Paseo daemon | `paseo-bridge` (a Node bridge to the daemon) | Only where sessions are unconfined |
| `omp` | Any agent built on oh-my-pi | `omp-rpc` (`omp --mode rpc`) | Any machine; confined in system mode |
| `api-loop` | A model through Kordlet's own tool loop | `api-loop` | Only in system mode |
| MCP participant | Any MCP client: a Claude Code or Codex chat, another agent | `kordlet mcp`, `POST /api/v2/mcp` | Wherever the client runs; it acts through the API only |

Every driver maps its agent's output into one transcript vocabulary (messages, reasoning, plan, tool calls, edits,
results), so mission control shows every agent the same way, and passes the same conformance suite before it is
used. See [providers](providers.md) for the drivers' details.

## Enrolling a harness

A harness takes work when three things line up:

1. **The worker enrolls it** in its `worker.toml` with a `[harnesses.<name>]` table, and registers it with the
   controller. A worker offers a harness only while its route is attested (the binary answers, the login works).
2. **The project allows it**: `allowed_harnesses` in the controller's `[projects.<id>]`. A project allows Claude and
   Codex unless you choose otherwise, so Paseo, omp and the API loop take work only in projects that name them.
   `planner_harness` picks the project's lead; choosing Paseo or omp as a lead adds it to the allowed list.
3. **The machine's run mode admits it** (below).

```toml
# kordlet.toml (the controller)
[projects.demo]
authorization = "Implement, test and open pull requests on the demo repository."
allowed_harnesses = ["claude", "codex", "paseo", "omp"]
planner_harness = "claude"
```

A card can also name its agent, and the owner can pin it from the card page. Failover between agents stays inside the
project's allowed list.

### Claude Code and Codex

```toml
# worker.toml
[harnesses.claude]
binary = "/absolute/path/to/claude"

[harnesses.codex]
binary = "/absolute/path/to/codex"
```

The worker uses the CLIs' own logins and never changes their global configuration or login files. Each job runs in its
own Git worktree; in system mode the session runs under Kordlet's OS profile with the permission profile of its stage
(a plan or a review is read-only). Steering goes into the running turn natively.

### Paseo

A `paseo` harness runs its agent in your local Paseo daemon, so the agent also shows in the Paseo
apps and stays there after the session. Kordlet's session process is a small Node bridge that uses the installed
Paseo client and the daemon's local credential; it never starts, stops or reconfigures the daemon.

```toml
# worker.toml
[harnesses.paseo]
binary = "/absolute/path/to/node"           # the Node the Paseo CLI runs on
package_dir = "/absolute/path/to/paseo-cli" # holds node_modules/@getpaseo
provider = "claude"                         # claude, codex or omp; a model "omp/<model>" picks its own
model = "sonnet"                            # optional
mode = "bypassPermissions"                  # optional: a writing stage's mode
archive_on_close = false                    # optional: archive the agent in Paseo when the session ends
# approvals = "external"                    # optional: answer permission requests yourself in the Paseo app
```

The daemon, not Kordlet, runs the agent, so no sandbox of Kordlet's confines it. A Paseo session therefore runs only
where you declared sessions unconfined: on a machine in bypass mode, or for a project enrolled with
`sandbox = "bypass"` in that worker's `[projects.<id>]`. A writing stage runs in the provider's unattended mode, a
read-only stage in its planning mode. Permission requests are declined by the bridge and shown declined, unless
`approvals = "external"` leaves them to you in Paseo.

### omp (oh-my-pi agents)

An `omp` harness runs any agent built on oh-my-pi over `omp --mode rpc`: one supervised process per session, with
steering into the running turn and interrupt-and-resume.

```toml
# worker.toml
[harnesses.omp]
binary = "/absolute/path/to/omp"
model = "provider/model"                    # optional
# args = ["--extension", "..."]             # optional: extra argv for the agent
# approvals = "external"                    # the agent asks its owner through its own channel
```

`approvals = "external"` is for an agent whose approvals happen outside Kordlet: it runs its extensions headless and
asks through its own channel, and Kordlet never answers an approval on your behalf, opens none and records none.
Without it, a dialog the agent raises is declined and shown to you as an approval request.

### The API loop (local models, and metered providers through custody)

An `api-loop` harness runs a plan, implement, review or answer stage through Kordlet's own tool loop instead of an
agent CLI: the model asks for one tool call per turn (`read`, `search`, and for an implementation `edit` and `run`),
and the worker runs it in the session's checkout under the same OS profile any confined session gets. An
implementation ends only after a command that checks the work (one of the project's test commands, when it has them)
passed after the last change.

```toml
# worker.toml: a model server on this machine
[harnesses.api-loop]
endpoint = "http://127.0.0.1:8080"
model = "local-coder"
loopback_unauthenticated = true
roles_allowed = ["reader", "reviewer", "implementer"]
```

Reached directly, it runs on a local model only (the `openai-compatible` preset at cost basis `local`). A metered
provider's key never reaches a worker: name `custody_provider` instead, and each turn goes through the controller's
credential broker, which attaches the key, checks the model and the spend caps, and journals the spend. See
[providers](providers.md#the-api-loop-as-a-workers-agent).

### MCP participants: agents outside Kordlet

Any MCP client can join the swarm without being run by a worker. `kordlet mcp --config <client.json>` is a stdio MCP
server for a Claude Code or Codex session (or any agent that speaks MCP); `POST /api/v2/mcp` serves the same over
HTTP.

```json
{"controller": "https://kordlet.example", "token_file": "brain.token", "machine": "laptop", "label": "Claude Code"}
```

The session becomes a *participant*: a scoped token that holds a subset of its registrar's projects, is bound to a
machine and expires. With the `kordlet` profile it can read cards, runs and memory, create cards, steer a running
card, leave notes, and ask you for approvals; no tool approves, merges, deploys or changes a machine. `--profile
brain-v1` serves v1's brain tools for older clients. See [the API](api.md#mcp).

## Run modes apply to every harness

Each machine runs in one of two modes, set by `run_mode` in its `worker.toml` and switched by the owner from the
Machines page (the switch wins until cleared, and reaches the worker with its next job):

| | System mode (`run_mode = "system"`, the default) | Bypass mode (`run_mode = "bypass"`) |
|---|---|---|
| Claude Code, Codex, omp | Each project as its enrollment says, with Kordlet's OS profile and the stage's permission profile | Every stage unconfined, each CLI in its own bypass permission mode |
| Paseo | Only for a project enrolled with `sandbox = "bypass"` | Every stage, the provider's unattended mode for writing stages |
| API loop | Confined by Kordlet's OS profile | Refused: its stages go to a machine in system mode |
| MCP participants | Not run by a worker: they act through the API with their scoped token, whatever the mode | Same |

Provider keys and other secrets stay out of every agent's environment in both modes, and the Machines page shows the
permission mode each harness runs in, with a **Bypass** badge on a machine in bypass mode. See
[security](security.md#execution-security).
