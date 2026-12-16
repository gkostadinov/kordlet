# Existing agent sessions on the board

The Agent Hub is an optional coordination CLI that agent sessions call; see
[hub compatibility](v2/hub-compat.md) for how Kordlet keeps its contract.
Without a worker's `hub` settings (in `worker.toml`) and the controller's
`[policy.hub_intake]` table (in `kordlet.toml`), workers take no hub locks and
no hub cards appear.

Kordlet can observe tasks already coordinated through the Agent Hub. The original
Codex, Claude, or other agent session remains responsible for that work. Intake
creates a read-only board card; it does not start another agent, create a run,
claim a task, change a hub lock, merge code, or deploy anything.

## Connect a project

On the web, use the project selector in the top bar and choose **Add project**.
The pencil beside the selected project opens **Edit project**. In the mobile
app, open the project picker and choose **Add project** or **Edit current
project**. Enter a GitHub repository URL or `owner/repository`. Repository
preview reports the real default branch and may suggest a verification command.
Enter the command used by the repository's tests. On mobile, display name, lead
agent, and worker selection are under **Project settings**.

New managed projects use verification-only completion. The board reports whether
workers and checks are ready; saving a project does not claim that enrollment is
finished. Edit the project to change its name, agent, verification command, or
selected workers; mobile also offers **Project setup** beside an unmet setup
requirement. The repository is immutable. Start waits for project readiness;
**Add to To do** can save a task while setup is unfinished.
Existing controller fixtures cannot be edited through the managed-project form.

The owner must separately configure intake on the controller. The
`[policy.hub_intake]` table includes:

- `enabled`: opt in to observation.
- `command`: the trusted local Agent Hub CLI prefix, as an argument array.
- `project_map`: exact Agent Hub project strings mapped to managed Kordlet
  project IDs. These explicit mappings take precedence.
- Optional `auto_map_projects = true`: match an exact canonical `owner/repository`
  against enrolled managed repositories, or match a plain name or Windows/POSIX
  path basename to a uniquely named repository. Comparisons ignore case. The
  default is `false`, which requires an explicit mapping.
- `since`: a timezone-aware timestamp defining the earliest report to import.
- Optional `interval_s`, `timeout_s`, and `max_tasks_per_poll` bounds.

Keep machine paths and credentials in private controller configuration. Intake
only reads the hub's task and agent listings. It does not read conversation
archives. A missing or unavailable hub leaves the last recorded card intact;
the report time identifies how old that information is.

Automatic mapping skips ambiguous names and unmatched projects. If two enrolled
repositories are `team-one/example` and `team-two/example`, a source named
`example` or `/work/example` needs an explicit mapping; the exact canonical
repository can identify the correct project. A different `owner/repository` is
never treated as a basename shortcut. URLs, credentials, and query-bearing
strings are not accepted as automatic identity shortcuts. Automatic mapping
does not create or enroll a project.

## Report a stage from the original session

Continue to register, claim, update, and finish tasks according to the Agent Hub
protocol and the human-authorized scope. To identify a stage, begin the task's
latest note with exactly one of these lines, followed by a progress description:

```text
Stage: plan
Stage: implement
Stage: test
Stage: review
```

For example, a task note can contain:

```text
Stage: test
Running the repository's configured checks on the implementation revision.
```

Queued tasks appear in **To do**. Active tasks use the reported stage, or
**Implement** when no stage is reported. Blocked and failed tasks retain their
reported stage. Completed tasks appear in **Done** with the exact label
**Reported complete · unverified**. A stage note is a report, not proof that a
test, review, merge, or deployment passed.

The mobile card shows **External session**, the reported tool and machine,
progress, last report time, and selectable session/task identifiers. Edit,
Move, and Auto/Manual controls are unavailable. Update the source hub task to
change its reported state. Session IDs are text; no arbitrary session URL is
opened or executed.

Imported cards remain separate from Kordlet-executed cards and their evidence
gates. They have no fabricated run, worker lease, job receipts, or verified
completion. Kordlet-originated tasks are excluded from intake to avoid loops.
