# Reopen a worker session

Normal planning, implementation and review results record the actual harness
session ID, machine, working directory and persistence policy. When the CLI
saved its session, Kordlet shows a copyable resume command. Run it on the named
machine as the same local user, with the same harness history and an available
working folder. Kordlet does not execute the command for you.

| Harness | Open in the app | Resume command | Notes |
| --- | --- | --- | --- |
| Claude | `claude://resume?session=SESSION_ID` | `claude --resume SESSION_ID` | While a job runs, Remote Control makes its session reachable from claude.ai/code and the Claude desktop and mobile apps on any device; the job links to it. Remote Control sessions are archived when the job ends. Afterwards, the deep link imports the saved session into Claude Desktop on the worker's machine (headless sessions are otherwise hidden from its list), as long as the job's worktree still exists. |
| Codex | `codex://threads/SESSION_ID` | `codex resume SESSION_ID` | Plan, implement and review threads run through `codex app-server`, so they are listed in the Codex app on the worker's machine, named "Kordlet <task> · <stage>". Threads from the `codex exec` fallback, context-only answers and brainstorms stay out of the sidebar; open them by link or with `codex resume --include-non-interactive`. |

App links resolve sessions stored on the machine that ran the job. Open a
running job's session only to watch it. Writing to it while the worker is
still active creates two writers for the same session.

The web result offers **Copy resume command**. The mobile result shows selectable
machine, working folder and exact command text. Commands quote the actual POSIX
or Windows path. Session IDs and commands reported by a model are not trusted;
the worker creates this metadata from its invocation and local working directory.
Legacy results may have only an ID, so no path or command is invented.

Historical follow-up answers can run in a separate context-only session using
bounded controller evidence, with no repository checkout or tools. These sessions
are ephemeral and have no resume command. They do not revive a cleaned-up test
checkout, alter the original result or claim that a new verification ran.

A worker can privately withhold this capability for one harness by setting
`harnesses.codex.context_only_enabled` to `false` in its enrolled worker
configuration (the same setting is available for Claude). The default is `true`;
non-boolean values withhold context-only capability. This opt-out skips the
capability probe and leaves normal planning, implementation and review enabled.
Use it when an installed CLI cannot run with every required context-only
isolation control, such as a mandatory execution feature that cannot be
disabled. It never relaxes those controls or enables tools for history answers.

Persistence records the CLI invocation policy. History can later be removed, and
explicit cleanup can remove a test working folder. An ID does not synchronize
session history across users or machines. Kordlet retains its own task evidence
and conversation separately.

See the official [Codex CLI command reference](https://developers.openai.com/codex/cli/reference/)
and [Claude Desktop documentation](https://code.claude.com/docs/en/desktop#coming-from-the-cli)
for the installed harness’s supported UI and CLI behavior.

## Show job sessions under your existing project (opt-in)

By default each job runs in the worker's own worktree, so the Codex app and
Claude Desktop each list it as a separate project. Those worktrees are removed
`job_worktree_retention_hours` (default 72) after the job; see
[workspaces](workspaces.md). Set `"app_projects": true`
in a worker's config to file sessions under the project you already have open
in those apps for the same repository:

- The worker finds your checkout of the repository on that machine from the
  Codex app's saved projects and Claude Desktop's sessions, matching the
  `origin` URL. It accepts only a main checkout, never a linked worktree. Set
  `app_project_root` per project to choose it explicitly, or `false` to opt one
  project out.
- **Claude:** the job runs in `<checkout>/.claude/worktrees/kordlet-<job>-attempt-N`
  (`git worktree add --detach --lock`). Claude Desktop files sessions there
  under your project. This is used only where `.claude/worktrees` is already
  ignored, so `git status` in your checkout doesn't change. No branches are
  created, and your hooks and maintenance are disabled for the worker's own git
  commands. The worktrees are removed `app_worktree_retention_hours` (default
  72) after the job, so you can still open the session in the app until then.
- **Codex:** the app-server thread is started with your project's `projectId`.
  The Codex app's sidebar shows that assignment only once the app's
  unified-projects sync is on; until then Codex threads still appear on their own.

Trade-offs while a Claude job runs inside your checkout:
- Claude also reads your working copy's `CLAUDE.md`.
- Tools that search upward (Node module resolution, config files) can find your
  `node_modules` or configs.
- Your git hooks run if the agent commits.
- Your repository's `.git/worktrees` holds one locked entry per job until cleanup.
