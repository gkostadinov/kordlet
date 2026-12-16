# Kordlet

Mission control for a swarm of coding agents. Describe the work as a card, and the agents on your own machines
(Claude Code, Codex, anything in your Paseo daemon, oh-my-pi agents, a local model, or any MCP client) take it from
plan to tested, reviewed and landed code. You watch every agent live, steer any of
them, and decide only what needs you.

![A card moves from To do through Plan, Implement, Test and Review to Done](docs/assets/card-flow.gif)

**[▶ Watch the 45-second tour (MP4)](docs/assets/demo.mp4)** · every name in these pictures is made up; they come
from a seeded demo you can run yourself with `cargo xtask demo`.

One `kordlet` binary runs the controller, the workers, the owner CLI and an MCP bridge. The controller is a single
writer with an append-only, hash-chained journal on local SQLite; workers keep their own model logins and
toolchains, and run each job in its own Git worktree.

## Mission control

The web client is served by the controller at `/app/`. Sign in with a passkey.

**The board.** To do → Plan → Implement → Test → Review → Done. Cards move as their steps finish, by patches from
one resumable event stream; nothing refetches the board.

![The board with cards in every lane](docs/assets/board.png)

**A card, live.** Each step has a transcript like Claude Code's own: reasoning, the plan as a checklist, tool calls
with their input and output, file edits, test runs. The stage stepper shows where the card is, **Changes** shows the
diff of the checkpoint and **Time** where the time went. Under a running step, **Guide the agent** delivers your
message at its next step, or interrupts the turn and resumes the same session with it.

![A running card with its live transcript](docs/assets/card.png)

**Needs you.** Every stop has one cause and one action. A recoverable stop recovers on its own within its budget;
what is left for you is one sentence and one button: retry a blocked run, approve a deploy, answer a question.

![The Needs you inbox](docs/assets/needs-you.png)

**Approvals.** An effect outside a workspace (a deploy, a host command) waits for an approval that shows exactly what
it would do: the action and its tier, the targets, the blast radius and the hash of the payload you accept. Tier 2
is approved in place; tier 3 (production, a whole host) is signed with your passkey on its own page.

![An approval with its targets, blast radius and payload hash](docs/assets/approvals.png)

**Machines.** Every worker with its slots, its harnesses and the permission mode each runs in. A machine runs in
**system** mode (each project in Kordlet's sandbox with its permission profile) or **bypass** mode (every stage
unconfined, each CLI with its own checks off, for machines you trust); the owner switches it here, and the worker
applies it from its next job.

![Machines in bypass and system mode](docs/assets/machines.png)

**Chat.** Ask "how is it going?" and the answer comes at once from live state: what is in flight, which agent is on
what, what needs you. Deeper questions go to a context-only answer on their own lane, so they never wait behind
implementation work.

![A status question answered from live state](docs/assets/chat.png)

Mission control also has **Landing** (the merge train per target), **Quota** (subscription windows and metered
spend), **Memory** (facts with evidence and the notes sessions left), **Learning**, **Campaigns** and **Settings**.

## Agents

Kordlet runs the agents you already use, under your own logins, and shows them all the same way. Each is a harness a
worker enrolls in its `worker.toml`; a project's `allowed_harnesses` says which may work on it.

| Agent | Enroll on the worker | Notes |
|---|---|---|
| **Claude Code** | `[harnesses.claude]` | Native steering into the running turn |
| **Codex** | `[harnesses.codex]` | App-server threads and turns, steer and interrupt; exec as fallback |
| **Paseo** | `[harnesses.paseo]` | Runs Claude Code, Codex or oh-my-pi in your local Paseo daemon, so the agent also shows in the Paseo apps; on machines (or projects) you run unconfined |
| **oh-my-pi agents** | `[harnesses.omp]` | Any agent built on oh-my-pi, over `omp --mode rpc`; `approvals = "external"` for agents that ask their owner through their own channel |
| **A local model** | `[harnesses.api-loop]` | Kordlet's own tool loop on an OpenAI-compatible server; metered providers only through the controller's credential broker |
| **Any MCP client** | `kordlet mcp` | A Claude Code or Codex chat, or another agent, joins as a scoped participant: it reads the board, creates and steers cards, asks you for approvals |

Every machine's run mode applies to all of them: in **system** mode each session runs in Kordlet's OS sandbox with its
stage's permission profile; in **bypass** mode every stage runs unconfined. Paseo needs an unconfined machine or
project; the API loop needs system mode. [How to enroll each agent](docs/v2/agents.md)

## Run it

Rust (the version in `rust-toolchain.toml`) and Git. Build the binary:

```bash
cargo build --release --locked -p kordlet-cli
```

It is `target/release/kordlet`. Signed release builds install with `packaging/install/install.sh`.

**The controller** reads one file, `kordlet.toml`; start from
[`examples/kordlet.example.toml`](examples/kordlet.example.toml). It is strict: an unknown key is an error that
names its place, and secrets are named by path, never written in the file.

```toml
schema = 1

[server]
host = "127.0.0.1"
port = 8787
data_dir = "data"            # the journal, transcripts and memory: local private storage only

[secrets]
admin_token_file = "keys/admin.key"

[auth]
rp_id = "kordlet.example"
origin = "https://kordlet.example"

[projects.demo]
authorization = "Implement, test and open pull requests on the demo repository."
allowed_harnesses = ["claude", "codex"]
```

```bash
kordlet doctor --config kordlet.toml
```

```bash
kordlet controller --config kordlet.toml
```

Open `http://127.0.0.1:8787/app/` locally, or put it behind a TLS proxy or an SSH tunnel. It listens on loopback
unless you say otherwise.

**A worker** runs on every machine that does work, with its own `worker.toml` (start from
[`examples/worker.example.toml`](examples/worker.example.toml)): the controller's address, a token file, a state
directory, the agents it runs (see [Agents](#agents)) and the repositories it serves. `run_mode = "system"` or
`"bypass"` sets how the machine runs its agents.

```bash
kordlet worker run --config worker.toml
```

**From the terminal**, the owner CLI talks to the same API: `kordlet status`, `kordlet stops`, `kordlet ask`,
`kordlet card new|show|move`, `kordlet tail`, `kordlet steer`, `kordlet approve`, `kordlet landing`,
`kordlet quota`. **From Claude Code or Codex**, `kordlet mcp --config <client.json>` is a stdio MCP server: that chat
can create cards, submit plans, read live agents and steer them (production still waits for you).

## Try the demo

The pictures above come from a demo controller on loopback, seeded with made-up projects, cards, machines (with
Claude Code, Codex, Paseo and omp agents), transcripts and approvals; a script plays one machine over the worker API
to move a card through the lanes. No agent actually runs in it. It
needs Node, Playwright's Chromium and `ffmpeg`:

```bash
npm --prefix web ci
```

```bash
npx --prefix web playwright install chromium
```

```bash
cargo xtask demo --open
```

`--open` opens mission control on the demo in a browser window. Without it, `cargo xtask demo` captures the
screenshots, the GIF and the video into `docs/assets/` again.

## Guarantees

- Each job runs in an isolated Git worktree. Trusted tests run from the project's configuration, outside the model
  loop, and an independent review checks the exact tested commit.
- **Done** means the configured completion happened: verify only, a real merge receipt, or a deploy with a
  revision-bound health check. An uncertain merge or deploy is reported, never replayed.
- Leases are fenced: a step that lost its lease cannot report a result. Safe stages fail over to another machine or
  harness, and the controller recovers its state from the journal after a restart.
- Workers never change global Codex or Claude configuration or logins. Provider keys stay out of agents'
  environments, credential patterns are redacted from transcripts, and transcripts live only in the controller's
  data directory.
- Effects outside a workspace need an approval bound to the hash of what they do; production and host-wide effects
  need your passkey.

## Develop

```bash
cargo xtask ci
```

`cargo xtask ci` is the trusted command: format, crate boundaries, frozen safety surfaces, public readiness,
generated-file drift, clippy, `cargo deny`, the tests, the test-count ratchet and the conformance scenarios. A change
is done when it is green. The crates, their dependency order and the ratchets are described in
[`docs/v2/README.md`](docs/v2/README.md), and the contribution rules in [CONTRIBUTING.md](CONTRIBUTING.md).

## Docs

[Overview](docs/v2/README.md) · [Agents](docs/v2/agents.md) · [Architecture](docs/v2/architecture.md) ·
[Security](docs/v2/security.md) · [Configuration](docs/v2/configuration.md) ([every key](docs/v2/configuration-reference.md)) ·
[API, stream and MCP](docs/v2/api.md) · [Providers](docs/v2/providers.md) ·
[Hub compatibility](docs/v2/hub-compat.md) · [Migration from v1](docs/v2/migration.md) ·
[Mobile companion](docs/mobile.md) · [Security policy](SECURITY.md)

Guides: [execution boundaries](docs/architecture.md) · [board and card API](docs/kanban.md) ·
[brainstorming](docs/brainstorming.md) · [live feed and steering](docs/live.md) · [environments](docs/environments.md) ·
[recovery](docs/recovery.md) · [owner repair](docs/operator-repair.md) · [Trash](docs/task-lifecycle.md) ·
[source sync](docs/source-sync.md) · [workspaces](docs/workspaces.md) · [worker sessions](docs/sessions.md) ·
[session history](docs/session-history.md) · [agent hub intake](docs/agent-hub-intake.md) ·
[external brains](docs/external-brains.md) · [routers](docs/router.md) · [passkeys](docs/auth.md) ·
[interface review](docs/design-review.md)

## Licence

The Rust workspace and the web client are `MIT OR Apache-2.0` ([LICENSE](LICENSE), [LICENSE-APACHE](LICENSE-APACHE));
the hub UI in `hub/`, which came from v1, is MIT.
