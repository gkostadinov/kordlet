# Configuration

The controller reads one file, `kordlet.toml`. Every table and key is listed, with its type and default, in the
[generated reference](configuration-reference.md); this page explains how the pieces fit together. Start from
[`examples/kordlet.example.toml`](../../examples/kordlet.example.toml) and check a file with `kordlet doctor`.

## Rules

- **Strict.** An unknown table or key is an error that names its place (`projects.demo.merge_polcy`), so a typo
  never turns a safety setting off. What has no place in the schema goes in `[passthrough]`, which nothing reads.
- **Secrets by path.** The file names secret files; it never holds a secret. Each must be a private regular file
  (mode `600`), not a symlink, with one line of 20 to 8,192 characters. Error messages never quote a value from the
  file.
- **Paths** are relative to the file's directory; `~/` is the home directory.
- **The data directory** (`server.data_dir`) holds the journal, `transcript.db` and `memory.db`. Keep it on local
  private storage, never on a network share.

## A minimal controller

```toml
schema = 1

[server]
host = "127.0.0.1"
port = 8787
data_dir = "data"

[secrets]
admin_token_file = "keys/admin.key"

[auth]
rp_id = "kordlet.example"
origin = "https://kordlet.example"

[projects.demo]
authorization = "Implement, test and open pull requests on the demo repository."
allowed_harnesses = ["claude", "codex"]
```

Put the controller behind a TLS proxy or an SSH tunnel; it listens on loopback unless
`server.listen_beyond_loopback` is set. Workers on other machines can use a second listener with TLS
(`[server.worker_listener]`).

## Credentials

| Who | Where | Scope |
|---|---|---|
| The owner | `secrets.admin_token_file`, and passkeys (`[auth]`) | Everything |
| A worker with a static token | `[workers.<id>] token_file` | The projects listed, or configured for it |
| An enrolled node | enrolled with a one-time pairing key; no entry here | Its enrolled projects |
| An automation client | `[brains.<name>] token_file` | Its `scopes` and `projects` |
| An MCP participant | registered at run time by one of the above | A subset of its registrar's projects |

A brain token needs the scope `participants:register` to register MCP participants.

## Projects

`[projects.<id>]` holds a project's policy: its authorization sentence (what agents may do, in plain words),
allowed harnesses, trusted test and deploy commands as argv arrays, branch and landing settings, and environments.
The keys are v1's project keys; the reference lists every one.

How a project publishes finished work (`publication`: its mode, the idea branch prefix, pull request auto-merge,
auto-fix and subagents) is set from the hub's project settings or `POST /api/v1/projects/<id>`, not in this file;
see [ideas](ideas.md#settings). A project defined only in this file publishes as its merge keys say
(`completion_action`, `merge_enabled`, `auto_merge`, `ci_autofix`, ...), and its steps may use subagents. In the
`idea_branch` mode a card published on its own merges without the owner only by its effective `pr_auto_merge` (its
brainstorm draft's, else the project's), not by `auto_merge` alone. The idea branch prefix follows one rule
everywhere (`kordlet_types::link::idea_prefix_ok`); `codex/kordlet/` and segments starting with `.` or `-` are
refused.

`publication.subagents` (default `true`) lets every agent step of the project use its harness's own subagents; `false`
turns them off for every run that does not set its own `subagents` ([ideas](ideas.md#subagents),
[providers](providers.md#native-subagents)).

## Policy and flags

`[policy]` holds the controller-wide keys the scheduler and services read (router, session history, hub intake,
execution settings, ...), as v1 named them. `flags` turns on behaviours that differ from v1, one at a time; with no
flags the controller behaves as v1 did. `[policy.model_providers.<id>]` is v2's own: the API-loop providers the
controller's background roles (the memory consolidator) may use, with their endpoint, model, roles and credential
file ([providers](providers.md#api-loop-providers-for-background-roles)). `[policy.model_calls]` is v2's own too. It
names the workers whose harness login runs Kordlet's own model calls when no provider key is set, and the caps on
them ([providers](providers.md#model-calls-on-a-workers-login)), including the caps on candidate replays that run on
that login ([providers](providers.md#candidate-replays-on-a-workers-login)).

## Workers

A worker has its own configuration, created by `kordlet worker import-v1` from a v1 worker file or written by hand
from [`examples/worker.example.toml`](../../examples/worker.example.toml). It names the controller, its token file,
its state directory, the harnesses it runs and the project roots it serves.

`run_mode` says how the machine runs its agents: `"system"` (the default: each project as its enrollment says, with
Kordlet's OS profile and the permission profiles) or `"bypass"` (every stage of every project unconfined, each CLI in
its bypass permission mode; stages that need Kordlet's sandbox go to a machine in system mode). The older
`sandbox_default` is still read: `"bypass"` means `run_mode = "bypass"` for the whole machine and `"sandboxed"` means
`"system"`; the two may not disagree. The owner can switch a machine from the Machines page, which wins until cleared
and reaches the worker with its next job. See [security](security.md#execution-security).

A worker advertises a repository of its publication registry (and the publishing capabilities) only while its GitHub
login can push to that repository (`permissions.push` of `GET /repos/<owner>/<name>`, read with the managed
projects' GitHub CLI, `gh` by default, at most every ten minutes). An idea branch is published by such a worker
without being listed in `merge_branches` (IDEAS-01, see [ideas](ideas.md#worker-contract)).

## MCP clients

`kordlet mcp --config <client.json>` is a stdio MCP server for Claude Code, Codex and other MCP clients:

```json
{"controller": "https://kordlet.example", "token_file": "brain.token", "machine": "laptop", "label": "Claude Code"}
```

`--profile brain-v1` serves v1's 28 brain tools; `--profile kordlet` registers a participant with the token's
authority and serves the native tools. `token_file` and `ca_file` are relative to the client file. Plain HTTP is
accepted only on loopback unless `allow_insecure_http` is set. See [the API](api.md#mcp).
