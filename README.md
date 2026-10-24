# Kordlet

A project workspace for agents. Describe a task, start the swarm, and follow it from To do through planning, implementation, testing, review and completion. Codex and Claude can each be the brain or a worker, on local machines or remote VMs.

Kordlet keeps the task conversation, agent sessions, tested source checkpoints, usage observations and publication evidence together. The controller is portable; workers keep their own model authentication and toolchains. Jev and compatible Laya endpoints can be swapped independently of the brain or execution harness.

## Start with one task

The browser's **Start task** action creates an Auto card and immediately queues planning. **Add to To do** creates a Manual draft. Auto cards traverse the configured workflow; Manual cards process their current lane and wait for an allowed move. Project, agent, machine and actual GitHub target branch are advanced options. The server enforces prerequisite evidence and never marks a pending merge Done.

Use a Codex or Claude chat directly through the [MCP bridge](docs/external-brains.md) when that session should be the brain. Its structured plan enters the same board, router, isolated workers and verification gates. Other integrations use the versioned authenticated HTTP API and idempotency keys.

## Run privately

Python 3.10+ and Git are required. The controller core uses the standard library; passkey sign-in adds the optional WebAuthn package.

    python3 -m pip install '.[passkeys]'
    python3 -m swarmhub init --directory /private/kordlet
    python3 -m swarmhub controller --config /private/kordlet/controller.json
    python3 -m swarmhub worker --config /private/kordlet/worker.json

Use **Add project** in the top bar to connect a GitHub repository, choose workers and set its verification command. Repository discovery uses the controller’s existing GitHub CLI login; selected workers opt in to isolated managed checkouts using their own existing repository access. New projects verify work without publication. Enroll deployment/merge commands separately in private configuration; sanitized examples are in examples/. Open http://127.0.0.1:8787 locally or through SSH. For phones, use a stable private HTTPS hostname and [passkeys](docs/auth.md). The initial operator key bootstraps an owner passkey; normal browser use keeps a revocable HttpOnly device session.

    python3 -m swarmhub submit --config /private/kordlet/controller.json --project demo --brain claude --idea 'Add CSV export'
    python3 -m swarmhub status --config /private/kordlet/controller.json
    python3 -m unittest discover -s tests -v

No global Codex or Claude configuration is changed. Workers use explicit local executables and existing authentication. Expired logins and unavailable models remain visible failures. Observed subscription quota is separate from job tokens; unsupported quota windows are shown as unknown.

## Durable execution

Each job uses an isolated Git worktree. Immutable bundles transfer source between machines; trusted tests combine the implementation before independent read-only review. Completion policy is enrolled per project: verify only, merge the exact verified head, or merge and deploy it with a revision health check. Publication requires matching local and controller authorization. Agent text cannot supply commands or expand those permissions.

Lease fencing prevents stale completions from taking ownership. Safe agent stages can fail over to another available worker or harness. Publication with an uncertain outcome blocks for reconciliation. A supervisor restarts the controller over its local SQLite state; [backup/restore](docs/migration.md) moves the controller without moving model credentials. Run one controller per state directory.

Existing direct Codex/Claude work can also appear as [read-only Agent Hub cards](docs/agent-hub-intake.md), with reported stages and explicitly unverified completion. Normal worker results include [saved-session resume instructions](docs/sessions.md).

Existing NAS hub registrations and canonical resource locks are supported through a bounded bridge. Existing conversations and interrupted locks are never seized. Worktrees provide source isolation, not an OS security boundary; enroll trusted repositories or use dedicated unprivileged VMs.

## Clients and operations

- [Kanban workflow and API](docs/kanban.md)
- [Architecture and practical workflow](docs/architecture.md)
- [Router setup and comparison](docs/router.md)
- [Trusted branch synchronization across workers](docs/source-sync.md)
- [Protected GitHub publication](docs/github-publication.md)
- [Existing chats as brains](docs/external-brains.md)
- [Passkeys and device sessions](docs/auth.md)
- [Controller migration and Docker](docs/migration.md)
- [User services and SSH tunnels](docs/services.md)
- [Mobile app and PWA](docs/mobile.md)
- [Security and publication hygiene](SECURITY.md)

The responsive browser app is installable as a PWA. Native iOS/Android source lives in mobile/; physical-device validation and signing remain separate release steps. Private runtime files, machine paths, credentials, logs and backups belong outside the source checkout. Run the public-source scanner before publishing.
