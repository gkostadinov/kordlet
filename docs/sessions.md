# Reopen a worker session

Normal planning, implementation and review results record the actual harness
session ID, machine, working directory and persistence policy. When the CLI
saved its session, Kordlet shows a copyable resume command. Run it on the named
machine as the same local user, with the same harness history and an available
working folder. Kordlet does not execute the command for you.

| Harness | Open in the app | Resume command | Notes |
| --- | --- | --- | --- |
| Claude | `claude://resume?session=SESSION_ID` | `claude --resume SESSION_ID` | Headless `claude -p` sessions are hidden from the Desktop session list by design (`entrypoint: sdk-cli`), but the deep link imports them. It needs the job's worktree to still exist. When a worker enables Remote Control, the job also links to the session on claude.ai/code, reachable from any device. |
| Codex | `codex://threads/SESSION_ID` | `codex resume SESSION_ID` | The Codex app's sidebar lists interactive sources only, so `codex exec` threads don't appear there by default. Open them by link, or use `codex resume --include-non-interactive` in the CLI picker. |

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
