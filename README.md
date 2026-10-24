# Kordlet

A project workspace for agents. Describe a task, start the swarm, and follow it from To do through planning, implementation, testing, review and completion. Codex and Claude can each be the brain or a worker, on local machines or remote VMs.

Kordlet keeps the task conversation, agent sessions, tested source checkpoints, usage observations and publication evidence together. The controller is portable; workers keep their own model authentication and toolchains. Jev and compatible Laya endpoints can be swapped independently of the brain or execution harness.

## Start with one task

The browser's **Start task** action creates an Auto card and immediately queues planning. **Add to To do** creates a Manual draft. Auto cards traverse the configured workflow; Manual cards process their current lane and wait for an allowed move. Project, agent, machine and actual GitHub target branch are advanced options. The server enforces prerequisite evidence and never marks a pending merge Done.

Open a task to see its recorded plan, including task descriptions and dependencies, alongside the conversation. Its **Agents** pane streams each agent's live transcript (messages, tool calls, edits, todo lists and test output) and lets you steer a running agent; **Live** shows every running agent at once, and ⌘K jumps anywhere. For an idea that needs discussion first, choose **Brainstorm** in the browser or **Brainstorm first** on mobile. One selected lead agent asks structured questions and develops an editable plan. Only the owner's explicit **Add to To do** creates its task cards. They default to Manual; choosing Auto makes them eligible to start after that same explicit action. [Brainstorming and plan approval](docs/brainstorming.md).

**Auto-fix CI** starts enabled unless the project default disables it. The per-task choice follows the task into execution; eligible failed PR checks can trigger up to two source repairs within two hours, under the existing test, review and publication gates. The interface shows the controller's repair reason, attempt count and linked work. A missing login, uncertain publication outcome or insufficient authority remains visible and cannot be solved by bypassing those gates.

**Delete** moves a task to project-scoped Trash and requests cancellation of its work while retaining evidence. Imported sessions use **Hide**. Restoring a normal task leaves it paused with Auto off; **Restart with a new Plan** is a separate action. [Trash, restoration and retained history](docs/task-lifecycle.md).

Use a Codex or Claude chat directly through the [MCP bridge](docs/external-brains.md) when that session should be the brain. Its structured plan enters the same board, router, isolated workers and verification gates. Other integrations use the versioned authenticated HTTP API and idempotency keys.

## Run privately

Python 3.10+ and Git are required. The controller core uses the standard library; passkey sign-in adds the optional WebAuthn package.

    python3 -m pip install '.[passkeys]'
    python3 -m swarmhub init --directory /private/kordlet
    python3 -m swarmhub controller --config /private/kordlet/controller.json
    python3 -m swarmhub worker --config /private/kordlet/worker.json

Use **Settings › Projects › Add project** to connect a GitHub repository, choose workers and set its verification commands. **Finish after** selects **Verify only** or **Merge into task branch**; the client starts with the latter selected. Automatic merging requires an owner-enrolled publisher for the repository and target branch. Repository discovery uses the controller’s existing GitHub CLI login; selected workers opt in to isolated managed checkouts using their own existing repository access. Enroll merge and deployment commands separately in private configuration; sanitized examples are in examples/. Open http://127.0.0.1:8787 locally or through SSH. For phones, use a stable private HTTPS hostname and [passkeys](docs/auth.md). The initial operator key bootstraps an owner passkey; normal browser use keeps a revocable HttpOnly device session.

    python3 -m swarmhub submit --config /private/kordlet/controller.json --project demo --brain claude --idea 'Add CSV export'
    python3 -m swarmhub status --config /private/kordlet/controller.json
    python3 -m unittest discover -s tests -v

No global Codex or Claude configuration is changed. Workers use explicit local executables and existing authentication. Expired logins and unavailable models remain visible failures. Observed subscription quota is separate from job tokens; unsupported quota windows are shown as unknown.

## Agent settings and recovery

Open **Machines → Workspace agent defaults** in the browser, or **Machines → Edit workspace defaults** in the mobile app, to choose Codex and Claude permissions, model and reasoning. Workers inherit these settings. The initial coding modes are **Full access** for Codex and **Bypass permissions** for Claude; more restrictive modes are available. Settings apply when a new job is claimed. Active jobs keep their captured settings.

Open a machine’s **Agent settings** for optional overrides. **Inherit workspace** follows the workspace value; **Worker default** for model and **Provider default** for reasoning explicitly use that worker’s local configuration even when the workspace has a value. **Use workspace defaults** clears the machine’s overrides. Model suggestions come from reported, cached metadata and do not guarantee account availability; a custom model ID remains optional. These controls never change global CLI configuration or authentication. Planning, review and source questions remain read-only; private session questions remain tool-free regardless of coding permissions.

**Retry failed stage** appears on eligible failed cards and runs. **Retry question** requeues an eligible failed evidence question using its original job and question, without adding a duplicate message. Fix the reported login, runtime or configuration problem first. The controller checks successful prerequisites, active jobs and remaining attempts; an unavailable retry explains its reason. Accepted retries retain source checkpoints and previous attempt evidence. An uncertain HTTP response keeps the same request identity when retried. Merge and deployment outcomes require reconciliation and cannot be replayed with this action.

Owner integrations use `GET/POST /api/v1/execution/defaults`, `POST /api/v1/nodes/{id}/permissions`, and `POST /api/v1/runs/{id}/retry`. For node profiles, omitted model/reasoning fields inherit the workspace; explicit `null` selects the worker/provider default. Sending `modes: {codex: null}` and `profiles: {codex: null}` clears all Codex overrides. Mutations accept an `idempotency_key`; retry requires it together with `job_id`.

In **Edit project → Verification commands**, enter one executable and its arguments per line. Commands run in order from the isolated repository root; use a package manager’s directory option for a subproject. Quoted arguments keep spaces, but shell pipelines and command chaining are unsupported. The field accepts up to 30 nonempty lines, 2,000 characters per line and 12,000 total. Existing single-command projects keep working. The project API uses the same newline-separated `test_command` string; worker enrollment receives separate argument arrays in `test_commands`.

Managed projects collect PNG screenshots and JSON receipts written directly into the job’s private `KORDLET_EVIDENCE_DIR`. Collection stays bounded to that directory; the project editor cannot supply filesystem paths or custom evidence patterns.

The result chat supports questions and executable follow-ups. **Chat** recognizes the exact commands `merge`, `merge results` and `merge this`; **New task** starts linked work from the verified result. Explicit questions remain read-only. Action messages retain their request identity and link to the resulting task, including after a lost response. Imported session history remains question-only.

In Add/Edit project, **Finish after → Merge into task branch** enables automatic PR merging after trusted tests and independent review. The selected publisher must be privately enrolled for that exact repository, branch and publication policy. The task's destination branch is shown separately from its source checkpoint. **Verified only · not merged** means no publication happened; **Merged into …** requires an actual GitHub merge receipt. A follow-up targeting an advanced branch applies only the verified change to its current base, then verifies the integrated result before merging. [Publication setup and guarantees](docs/github-publication.md).

GitHub checks and reviews can take longer than a worker command. With deferred publication enrolled, an exact open PR waits durably in the same merge job and is checked again every two minutes, up to 90 polls or three hours. The worker is free between polls. The card stays unfinished until GitHub confirms the merge and the merged tree matches the tested source. Changed source or destination, exhausted waits and uncertain writes require attention; they never become a successful merge by timeout.

## Automatic dependency setup

Managed projects enable declared dependency setup by default before implementation and trusted tests. Installation stays inside each isolated job worktree and must be allowed by both project and worker enrollment. The project API’s `auto_install_dependencies` setting controls this behavior; manually enrolled projects need the matching private worker setting.

Supported setup uses npm lockfiles, pinned pnpm/Yarn versions with their lockfiles, or pinned `requirements.txt` packages installed as wheels in a private Python environment. JavaScript lifecycle scripts are disabled, manifests and lockfiles must remain unchanged, and completed setup can be reused for the same manifest digest. Planning, review and private-history questions do not install dependencies. A runtime preflight selects compatible existing tools for each managed implementation/test job without editing shell profiles. Missing tools can route the job to another enrolled worker; unsupported or contradictory project declarations require attention.

## Durable execution

The branch selected when planning starts determines the frozen source branch
and base commit. A later change to the card's merge target changes its destination
only; retries keep the original source and implementation checkpoints. To work
from a different source, return the card to To do and make a new plan.

Each job uses an isolated Git worktree. Immutable bundles transfer source between machines; trusted tests combine the implementation before independent read-only review. Completion policy is enrolled per project: verify only, merge the exact verified head, or merge and deploy it with a revision health check. Publication requires matching local and controller authorization. Agent text cannot supply commands or expand those permissions.

Lease fencing prevents stale completions from taking ownership. Safe agent stages can fail over to another available worker or harness. Publication with an uncertain outcome blocks for reconciliation. A supervisor restarts the controller over its local SQLite state; [backup/restore](docs/migration.md) moves the controller without moving model credentials. Run one controller per state directory.

Managed workflows use [automatic recovery](docs/recovery.md): temporary infrastructure failures have a separate retry budget, code repairs resume verified source checkpoints, and controller restarts retain decisions and wait deadlines. The board and run show what recovery is doing. Manual cards keep their lane boundaries; an uncertain publication, invalid evidence or unresolved execution outcome asks for attention instead of silently repeating work.

Existing direct Codex/Claude work can also appear as [read-only Agent Hub cards](docs/agent-hub-intake.md), with reported stages and explicitly unverified completion. Normal worker results include [saved-session resume instructions](docs/sessions.md).

Existing NAS hub registrations and canonical resource locks are supported through a bounded bridge. Existing conversations and interrupted locks are never seized. Worktrees provide source isolation, not an OS security boundary; enroll trusted repositories or use dedicated unprivileged VMs.

## Clients and operations

- [Kanban workflow and API](docs/kanban.md)
- [Brainstorming and editable plans](docs/brainstorming.md)
- [Trash and task restoration](docs/task-lifecycle.md)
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
