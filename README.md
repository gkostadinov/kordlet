# Kordlet

Mission control for a swarm of coding agents. Describe an idea, and Codex and
Claude agents on your machines take it from plan to merged, deployed code.
You can watch every agent live and steer any of them from one place.

The controller is portable and stores everything in local SQLite. Workers keep
their own model logins and toolchains. An optional routing model (Jev or a
compatible Laya endpoint) can choose between eligible machines and harnesses.

## The daily loop

- **Home**: one box to start a task, add it to To do, brainstorm, or ask the
  hub anything. Below it: what needs you (approvals, blocked or failed tasks,
  open questions), the agents working right now with their live activity, and
  what's in flight.
- **Task**: the conversation on the left, the agents on the right. Every
  plan, implement, test, review and deploy job has a live transcript like
  Claude Code's: messages, reasoning, tool calls with inputs and results, file
  edits, todo lists and test output. A stage stepper shows where the task is.
- **Live**: every running agent side by side, streaming.
- **Board**: To do → Plan → Implement → Test → Review → Done. Auto cards move
  through every lane on their own. Manual cards stop after each stage.
- **Brainstorm**: one lead agent asks structured questions and drafts an
  editable plan. Only your **Add to To do** turns it into task cards.
- **Machines**: each worker's status, harness logins, current job and usage.

## Talk to it

Ask "how is it going?" in a task, or "what's everyone doing?" on Home, and you
get an answer at once, built from live state: which agent is on which machine,
what it is doing right now, what's queued and what's blocked. Other questions
go to a context-only brain on a dedicated question lane, so they never wait
behind implementation work. [Live feed, steering and instant replies](docs/live.md)

## Steer running agents

Under any running agent's transcript:

- **Send guidance**: delivered into the running session at the agent's next step.
- **Interrupt & redirect**: stops the current turn and resumes the same session
  with your message.
- **Cancel task**: stops the work.

Your messages appear in the transcript with their delivery status.

## Staging and production

Enroll `environments` on a project. A Done task's exact verified commit deploys
to staging automatically. Once staging reports a healthy revision, the hub asks
you to approve production. You can also type "deploy to staging" or "deploy to
production" in a task's chat. [Environments](docs/environments.md)

## Open sessions in the Claude and Codex apps

Each job shows its provider session with **Open in Claude/Codex app**
(`claude://resume?session=…`, `codex://threads/…`, on the machine that ran it)
and a copyable resume command. [Sessions](docs/sessions.md)

## Drive it from Claude Code or Codex

Register the MCP bridge in any Claude Code or Codex session and that chat
becomes a brain for the swarm. It can create tasks, submit its own plans, read
live agents and transcripts, steer agents, ask for deployments (production
still waits for you) and read usage. [External brains](docs/external-brains.md)

## Run it

Python 3.10+ and Git. The core uses only the standard library. Passkey sign-in
adds the optional WebAuthn package.

    python3 -m pip install '.[passkeys]'
    python3 -m swarmhub init --directory /private/kordlet
    python3 -m swarmhub controller --config /private/kordlet/controller.json
    python3 -m swarmhub worker --config /private/kordlet/worker.json

Open http://127.0.0.1:8787 locally or through an SSH tunnel. For phones, use a
private HTTPS hostname and [passkeys](docs/auth.md). Use **Settings › Projects › Add project** to connect a
GitHub repository, choose workers and set verification commands. Sanitized
example configs are in `examples/`.

    python3 -m swarmhub submit --config /private/kordlet/controller.json --project demo --idea 'Add CSV export'
    python3 -m swarmhub status --config /private/kordlet/controller.json
    python3 -m unittest discover -s tests -v

## Optional integrations

Kordlet runs on its own. These integrations connect it to services that are not
part of this repository; leave them out of the config and their features stay off.

- **Agent hub** (worker `hub`, controller `hub_intake`): an external
  coordination CLI that holds per-project locks and lists the tasks other agent
  sessions are working on. Workers then take the project's lock before each
  job, and those tasks appear as read-only cards. [Agent hub intake](docs/agent-hub-intake.md)
- **Conversation archive** (worker `private_history`): a local, read-only
  HTTP reader on `127.0.0.1:8785` that indexes earlier Codex and Claude sessions
  by machine. It adds imported history cards and **Ask about this session**.
  [Session history](docs/session-history.md)
- **Routing model** (controller `router`): a Jev or Laya endpoint chooses
  between eligible workers. Without one, jobs go to eligible workers in a fixed
  order. [Router](docs/router.md)

## Guarantees

- Each job runs in an isolated Git worktree. Trusted tests run outside the model
  loop, and an independent review checks the exact tested commit.
- **Done** means the configured completion happened: verify only, a real merge
  receipt, or a deploy with a revision-bound health check. An uncertain merge
  or deploy is reported, never replayed.
- Lease fencing stops stale workers. Safe stages fail over to another machine
  or harness, and the controller recovers its state after restarts.
  [Recovery](docs/recovery.md)
- Workers never change global Codex or Claude configuration or logins.
  Credential patterns are redacted from transcripts, which live only in the
  controller's SQLite.

## Docs

[Architecture](docs/architecture.md) · [Kanban API](docs/kanban.md) ·
[Live feed and steering](docs/live.md) · [Environments](docs/environments.md) ·
[Brainstorming](docs/brainstorming.md) · [Trash and restore](docs/task-lifecycle.md) ·
[Router](docs/router.md) · [Source sync](docs/source-sync.md) ·
[GitHub publication](docs/github-publication.md) · [External brains](docs/external-brains.md) ·
[Sessions](docs/sessions.md) · [Passkeys](docs/auth.md) · [Migration and Docker](docs/migration.md) ·
[Services and tunnels](docs/services.md) · [Mobile](docs/mobile.md) · [Security](SECURITY.md)

## Kordlet v2

The orchestration core is being rewritten in Rust: one `kordlet` binary for the controller, workers, the owner CLI,
the hub verbs and an MCP bridge, with an append-only journal, a typed `/api/v2` and a new mission-control web
client at `/app/`. It serves this v1 API unchanged while the two run side by side. Start at
[`docs/v2/README.md`](docs/v2/README.md): [architecture](docs/v2/architecture.md) · [security](docs/v2/security.md) ·
[configuration](docs/v2/configuration.md) · [API and MCP](docs/v2/api.md) · [providers](docs/v2/providers.md) ·
[hub compatibility](docs/v2/hub-compat.md) · [migration from v1](docs/v2/migration.md).
