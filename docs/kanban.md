# Agent project management

The main workspace is a Kanban board: **Brainstorming → To do → Plan → Implement → Test → Review
→ Done**. Brainstorming is an optional draft conversation, separate from executable
cards. Internal card API lane keys remain `backlog`, `plan`, `implement`, `test`,
`review`, `done`. Cards link to durable runs, agent sessions, source checkpoints,
test evidence and follow-up conversation.

Enter one task and start the swarm. The server derives a title from the first
line, uses the selected/default project and its lead harness, and starts planning
without waiting for GitHub metadata. Project, agent, worker, merge branch and
execution mode remain optional advanced controls. A missing branch or merge
configuration does not prevent planning and implementation.

The recorded Plan is visible in task details as a summary and readable tasks,
descriptions and dependencies. A missing plan is labeled as missing, rather than
inferred from the run status. [Brainstorming](brainstorming.md) adds structured
questions and an editable plan before execution; only the owner can add that
plan to To do. Its task cards default to Manual, with optional Auto pickup after
the explicit commit.

## Exactly two execution modes

**Auto** is the default. The card starts planning immediately, then implements,
runs enrolled tests and gets independent review. It then follows the project's
trusted completion action: verification only, merge, or merge followed by
deployment and a revision-bound health check. Unattended publication still
requires the project's explicit merge/deployment enrollment. Auto cards added to To do for later pickup are eligible
when a matching enabled worker has capacity.

**Manual** processes the stage the card enters and then waits. Plan produces a
validated implementation DAG; Implement executes it; Test runs trusted commands;
Review checks the exact tested commit. A later stage cannot be selected before
the previous one succeeds. Failures remain visible in their lane. Mode changes
while work is active affect the next stage and do not preempt the current agent.

The normal quick actions are:

- Start task / Start swarm: `autopilot: true`, default `start_immediately: true`.
- Add to To do: `autopilot: false`, `start_immediately: false`.

`autopilot: true, start_immediately: false` queues automatic pickup from To do.
The browser does not optimistically move cards: `available_transitions` and the
returned card state are authoritative.

**Auto-fix CI** is a separate per-task choice, defaulting to the project's
`ci_autofix` setting or `true` when omitted. It does not grant publication rights
or bypass the required test, review and publication gates. When a repair is eligible, optional
`ci_recovery` metadata reports its real status, summary, attempt and limit, and
linked repair run. An absent repair object is not evidence that repair started.
A card whose merge found its branch moved while another change merges into that branch shows **Waiting for another
merge**: its `ci_recovery` is `waiting` with reason `destination_update_waiting`, and names the task it waits for
(`waiting_for`) and how many other waiting changes go first (`waiting_before`). Its **Bring up to date and merge**
skips the queue; see [Recovery](recovery.md).

## API

| Route | Result |
| --- | --- |
| `GET /api/v1/board?project=ID` | `{cards, brainstorms, lanes, total, history_total, next_cursor}`; card lanes are strings |
| `POST /api/v1/cards` | Create and return a direct card object |
| `GET /api/v1/cards/<id>` | Direct card object for a durable deep link |
| `POST /api/v1/cards/<id>` | Update supported fields; return direct card |
| `POST /api/v1/cards/<id>/move` | `{lane}` intent; return confirmed card state |
| `GET /api/v1/projects/<id>/branches` | Real GitHub metadata or explicit unavailability |
| `POST /api/v1/runs/<id>/retry` | Owner-only retry of an eligible failed stage, using `job_id` and `idempotency_key` |
| `POST /api/v1/runs/<id>/move-step` | Owner-only `{job_id, machine}`: a queued plan, implementation or review runs on that machine; a running one restarts there and keeps its work |
| `POST /api/v1/runs/<id>/proposals/<proposal>/apply` | Owner-only apply of a task change the task chat proposed; a stale one is refused with its reason |
| `POST /api/v1/runs/<id>/proposals/<proposal>/cancel` | Owner-only dismissal of a pending proposal; nothing changes |
| `GET /api/v1/trash?project=ID` | Deleted/hidden cards and a count filtered to the caller's permitted projects |
| `POST /api/v1/cards/<id>/delete` | Owner-only move to Trash, using `idempotency_key` |
| `POST /api/v1/cards/<id>/restore` | Owner-only restore without restarting, using `idempotency_key` |
| `POST /api/v1/cards/<id>/attachments?name=&idempotency_key=` | Owner-only upload of one image or PDF to a card (raw bytes) |
| `GET /api/v1/cards/<id>/attachments/<attachment>` | Owner-only details of a file the card holds |
| `GET /api/v1/cards/<id>/attachments/<attachment>/file` | Owner-only bytes of a file the card holds, for a preview |
| `POST /api/v1/cards/<id>/attachments/<attachment>/pin` | Owner-only `{pinned, idempotency_key}`; returns the card |
| `POST /api/v1/cards/<id>/attachments/<attachment>/remove` | Owner-only `{idempotency_key}`; returns the card |

The board returns thin draft projections in `brainstorms`; read a draft through
`GET /api/v1/brainstorms/<id>` for its conversation and plan. Imported session
history is collapsed initially. Board queries support `history=0|1`, a bounded
metadata-only `q`, `limit` and a returned `cursor`; they never search raw private
transcripts. Hidden records are excluded from the ordinary board.

Minimal creation:

```json
{"project":"demo","description":"Add CSV export while preserving filtering"}
```

An owner request may omit the project when one is enrolled or a trusted default
is configured. Scoped external brains must identify an authorized project. Full optional fields are `title`, `description`, `assignee` (with
`harness` and optional `worker_id`), `target_branch`, `autopilot`,
`start_immediately`, `ci_autofix`, initial `lane` (`backlog` or `plan`), `idempotency_key`, and
an optional validated `external_plan` with its exact `base_commit`. An external
Auto plan starts implementation immediately; a Manual external plan stops in
Plan with the plan recorded. A worker assignment
is a requirement, separate from the eventual lease owner. Independent review
uses the project's review harness and a separate read-only session.
When no explicit agent override is supplied, the lead plans and the validated
plan can delegate implementation tasks to either allowed harness. An explicit
card assignment pins those implementation tasks to the selected harness.

### A card's title

A card made without a `title` gets a placeholder at once: the first sentence of the
description's first line that says something (fenced code skipped), in plain words
(markdown markers and extra whitespace taken out), at most 70 characters, cut at a word
with "…" when it is longer. Its accepted plan then names it
(AUTO-TITLE-01). The card records where its title came from in `title_source`:

- `owner`: a title given when the card was made (`POST /api/v1/cards`, the MCP
  `card_create`), or changed later with `POST /api/v1/cards/<id>` (a title sent back
  unchanged keeps its source). No plan ever renames it,
  and a card made before titles had a source counts as the owner's.
- `derived`: the placeholder of a card made without a title, which also covers a new
  task the chat asked for. Its planner is asked for a top-level `title` of at most 60
  characters, in plain words, without a trailing period; the plan's schema allows it.
- `plan`: the title the card's accepted plan gave it. A later plan of the card (a replan,
  a move back to Plan) may rename it again.

When a plan is accepted for a `derived` or `plan` card and holds a non-empty `title`, the
card takes it (whitespace collapsed, markdown markers and a trailing period taken out,
clipped to 60 characters at a word) and `card.retitled {card_id, from, to, source: "plan"}`
is recorded on the run, which the task's timeline shows as a muted line. A plan without
a title changes nothing. A placeholder or a plan's title is not repeated in the request
the planner reads, which is the description alone. The linked tasks Kordlet makes itself
(destination updates, CI repairs, merges) keep the titles they are made with. A handback
keeps `title_source`: v1 stores a card's fields whole, and a flip brings it back.

### Machines a plan names

A plan task that must run on a particular machine names it in
`requirements.machines`, and a step runs only on a worker whose registered
`machine` is one of those names, exactly. The planner brief therefore lists the
machines that can take the project's work: every registered worker that lists
the project and whose node is enabled, not revoked and enrolled for it, with its
machine name, worker id, the system its `os:<system>` capability reports
(`windows`, `macos`, `linux`) and its harnesses (PLAN-MACHINES-01). When a plan
is accepted (a planner's completion, an `external_plan`, a follow-up's plan),
each name is checked against those machines:

- a machine's own name is kept, and one that differs only in case becomes that name;
- an OS word that no machine is named (`windows`, `win`, `macos`, `mac`, `linux`,
  `ubuntu`) becomes every machine of that system, when their workers report it;
- any other name refuses the plan. A planner's plan fails as `invalid_plan` with a
  summary that names the machine and lists the real ones, and goes back to the
  planner like any invalid plan (an Auto card's replan, or the owner's retry); an
  `external_plan` is refused with the same reason.

A step queued before this check that names no such machine waits with the queue
explanation `queued.unknown_machine`, "it needs machine 'windows', and no enrolled
machine has that name (machines: …)", instead of a missing node; planning the
task again, or enrolling a machine of that name, lifts it.

Cards contain `id`, `project`, `title`, `description`, `lane`, `assignee`,
`target_branch`, `autopilot`, `run_id`, `status`, `summary`, `created_at`,
`updated_at`, `available_transitions`, `queued_for_auto`, `completion_action`,
and a `completion` receipt after Done. Every lane missing from
`available_transitions` has a reason in `transition_blocked`, such as why Done is
not ready or that a queued step must finish or the run be stopped first; a
refused move answers that reason.
During publication the card remains in Review with `status: "merging"` or
`"deploying"` and `requested_lane: "done"`; it enters Done only after its
configured completion evidence is present.
`dispatch_at` records a real lease claim; `first_action_at` and `started_at`
record the first worker session/command-start event. Current-stage activity uses
`current_stage_dispatched_at`, `current_stage_started_at` and a safe `active_jobs`
projection. A new stage or retry cannot inherit an old stage's action timestamp.
Queued work has no invented agent-start timestamp. Clients can supply an optional `idempotency_key` when
creating a card and must reuse it after an uncertain response; repeating the
same logical request returns the current card without duplicating work.

Task scope cannot change while work is active. While any step of the card's run
is queued or running, the card names it in `active_step` and `edit_blocked` says
that only `autopilot` and `ci_autofix` can change; the owner can stop the run
(`POST /api/v1/runs/<id>/cancel`), which cancels queued steps, asks running agents
to stop, keeps finished steps and restarts nothing. An emptied `target_branch`
becomes the project's default merge branch, as for a new card; the project list
shows it as `default_target_branch`, with the granted `merge_branches` and the
publishing worker in `publication.worker_id`. Move an inactive card back to
To do before replacing its task description; its previous run remains in
`run_history`. Completed cards are immutable; use a follow-up card for further work.

### Changing a task from its chat

The task chat's answer agent changes nothing itself. When the owner asks it to
change the task, it ends its answer with one fenced `kordlet-proposal` block
holding `{"changes": [...]}` in a fixed vocabulary: `rewrite_task`
(`description`, optional `title`: replace the task text and plan again from
Plan), `move_step` (`job_id`, `machine`: run a queued or running plan,
implementation or review on another machine), `switch_agent` (`harness`
`claude` or `codex`, with `job_id` for one step or without it for the task's
later steps) and `add_note` (`text`: guidance the task's next agent step
receives, as a queued steer). The block is data, never authorization. The
controller takes it out of the answer and checks every change against the card,
its run, the project and the machines as they are: the step belongs to the
card's current run and is queued or running; a machine is an enabled node
enrolled for the project that offers the agent and is online; the agent is one
the project allows; the texts fit the card's limits. It computes what applying
would do itself and records it on the answer message as `proposal`
(`{id, status: "pending", changes, effects: [{text, stops}], stops_running}`);
an invalid block leaves only a short `proposal_note` saying why, and the answer
text is shown either way (`proposal.created`).

The hub shows a pending proposal under the answer: each change and its effect
in plain words ("Move the queued Implement to win-box", "Stops the running
Implement on macbook — its work is kept, and it continues on win-box without
spending an attempt", "Cancels the current run and plans again with the new task
text"), running work it stops called out, and **Apply** and **Cancel**. Nothing
happens until the owner applies it. Apply (`POST
/api/v1/runs/<id>/proposals/<proposal>/apply`, the owner only: never a brain, a
worker or the agent's text) checks the proposal again at that moment. When the
step finished or started, the card moved, a machine went offline or what
applying would do changed, it is refused with that reason and nothing is
applied (`proposal.refused`). Otherwise every change is applied in one decision
through the operations the owner's own buttons use (`proposal.applied`): a
running step moves or changes agent through the restart that keeps its work and
spends no attempt (`job.reassigned`, then `job.restart_requested`); a queued one
changes in place; a new task text cancels the run and plans again in the same
decision, so an Auto card never picks up its old text in between and Auto stays
as it was; a note is a queued steer. A repeated apply answers what the first one
did. Cancel (`.../cancel`) dismisses a pending proposal (`proposal.cancelled`).
Applied and refused proposals appear in the task's timeline.

Cards committed from a brainstorm can declare `depends_on_cards`. A dependent
card waits for verified completion of every prerequisite. Verification-only
work carries the exact checked source bundles and requires compatible bases
and source branches. Publishing work requires real prerequisite merges into the
same target branch and verifies those merge commits are ancestors of the new
source. A Done label or agent assertion alone cannot unlock dependent work.
Deleting a prerequisite cancels affected dependent work and makes the blocker
visible; restoring it does not automatically resume that work.

Deleted cards remain available in [Trash](task-lifecycle.md). A restored normal
card exposes `restore_paused: true`, Auto off, and only the allowed Plan restart.
`POST /cards/<id>/move` with `{"lane":"plan"}` creates a new manual run while
retaining and fencing the previous run. It is an explicit restart, not a replay
of a cancelled job.

## Files on a card

A card can hold images and PDFs the owner wants every stage to see: the files a
[brainstorm](brainstorming.md#attaching-images-and-pdfs) conversation carried,
inherited by reference when its plan is added to To do, and files the owner
uploads to the card itself (the web card view, the mobile card screen,
`kordlet card attach|attachments|pin|unpin|detach`, or the routes above and
`/api/v2/cards/<id>/attachments`).
Uploads use the brainstorm upload's checks and limits: PNG, JPEG, WebP, GIF or
PDF, at most 10 MB, the type read from the first bytes, a JPEG without Exif and
XMP, a PDF byte for byte; a card holds at most 100 files. Each entry of the
card's `attachments` list holds the reference (id, name, type, kind, size,
SHA-256), `pinned`, `source` (`brainstorm` or `card`), `added_at` and, for an
inherited file, its `draft_id`.

New files are pinned. Every plan, implement, test and review job of the card's
run carries the references of its pinned files, newest first, at most 12 files
and 20 MB per job (an older file is never taken past a newer one that did not
fit; `attachments_omitted` says how many were left out). An unpinned file stays
in the card's history and on its screen but no job receives it; removing a file
takes it off the card while its record and the journal's history stay. Attach,
pin, unpin and remove are owner-only, journalled and idempotent under
`idempotency_key`, and refused while the card is in Trash. A card with no
pinned file queues exactly the jobs it always did.

The worker fetches each file under the job's lease (only a running job of its
own that names the file and its checksum, in the file's project, may read it),
checks it as a brainstorm round does and writes it to a private
`context-inputs/<attempt>` directory. Plan and implement prompts list the files
as the owner's untrusted visual context; a review lists them under "Owner
reference files for this card", apart from the worker-made "Private review
evidence files", so the reviewer can tell what the owner wants from screenshots
of the result. A test job downloads and checks the same private context before
running its trusted commands, exposes that directory as
`KORDLET_CONTEXT_INPUTS_DIR`, and records the owner-reference list in its result.
A missing or changed file fails the job with an evidence failure. The run history
shows which files each step received.

A review reads the evidence of the source head it reviews (the files an agent wrote
to `KORDLET_EVIDENCE_DIR`, and a granted session's own screenshots) in name order,
up to 20 MB of evidence files and 96 MB of session screenshots, 8 MB each. A file
past those limits is left out and named in the review's file list as not included;
it never fails the review. A file whose bytes no longer match their recorded
checksum still does. An implementation that writes evidence is told the limit, and
to capture the relevant window or region rather than the whole screen.

## Real branch metadata, local credentials

The controller accepts trusted `github_repo = "owner/repo"` and optional
`github_token_file` on the project. A configured private scoped token uses fixed
HTTPS GitHub API calls with redirects disabled. No repository/host/token can be
supplied by card text. A local authenticated `gh api` read-only adapter is also
available; no token is exported into arguments or another machine.

Workers may supply a normalized read-only GitHub cache through their authenticated
heartbeat. The controller checks the expected repository, branch syntax,
protection flags and observation time. Only observations no older than five
minutes are available. This keeps broad local GitHub authentication on the
worker. The cache contains names, protection flags and the API-reported default
branch, never credentials. The source is labeled `worker_github_api`.

Branch responses have `{available, branches:[{name,protected}], default_branch?}`.
No `main` or other branch is fabricated when the API is unavailable. A trusted
project default branch or verified API-reported default can fill an omitted
merge target once merge rights are enrolled. The actual merge worker rechecks
the remote repository and normal branch/PR protection.

## Done means the configured completion action succeeded

`completion_action` belongs to trusted project enrollment. It is persisted on
creation and cannot be increased by a card request, external plan or a later
configuration change. Its default is `deploy` when `auto_deploy` is enrolled,
otherwise `merge`. Existing cards without the field retain their original
merge-only meaning. A later, narrower project policy blocks a stronger existing
card instead of silently changing its outcome.

| Action | Evidence required for Done |
| --- | --- |
| `verify` | Trusted tests and independent review of the exact same source commit |
| `merge` | Verification plus an actual merge of that exact head into the selected target |
| `deploy` | Verification, actual merge, enrolled deployment of the exact verified source, and a healthy response identifying that same revision |

An isolated acceptance project should explicitly enroll:

```toml
[projects.acceptance]
completion_action = "verify"
merge_policy = "never"
```

Verification-only completion never merges or deploys and does not require
publication scopes or GitHub branch discovery. Its receipt identifies the
verified head and the test/review jobs. It does not claim that retained worker
checkouts have been cleaned; cleanup is a separate operation with its own
receipt. Manual verification waits for the Done move; Auto verification finishes
as soon as independent review succeeds.

A normal code project can enroll protected merging:

```toml
[projects.demo]
completion_action = "merge"
merge_enabled = true
auto_merge = false
merge_policy = "protected_pr"
github_repo = "owner/repository"
merge_branches = ["approved-target"]
merge_commands = [["/absolute/path/to/trusted-merge-helper"]]
```

`merge_enabled` permits an explicit manual Done request. `auto_merge: true` also
permits Auto cards to request that terminal action. Controller and worker
policy, repository and enrolled commands must agree. Card terminal permission
caps still apply; switching to Auto cannot grant publication authority.

For a project with `github_repo`, the worker publishes through Kordlet's own
GitHub adapter; the enrolled `merge_commands` must still match on controller and
worker, and the adapter reads its options (`--allow-unprotected`,
`--defer-pending`, `--wait-seconds`) from them. An `@adapter:<name>` merge
command, such as a managed project's fixed `@adapter:github-merge`, also takes its wait
options from the command the worker enrolls for the adapter (for a managed
project, its publication grant), and only when that command has
`--defer-pending`: with `--defer-pending --wait-seconds 0`, the merge opens the
pull request and hands it to the controller, which polls it every two minutes
for up to three hours and merges it once its checks pass, instead of the step
waiting ten minutes for the checks and then failing. When the merge defers
pending checks, a pull request that is neither mergeable nor visibly waiting
is read again for at least a minute before the step fails. An idea publication keeps the adapter's own handling, and the grant
cannot loosen the protection check. A project without a GitHub
repository runs its enrolled commands instead, and they must leave a bounded
merge receipt. Publication preserves normal PR protection, uses the exact
verified head, and fails or waits when the target base changes. It never uses a
bypass, force push or silent rebase. If the source changes, it needs new tests
and review. For `protected_pr`, the worker independently reads the GitHub API
after publishing and verifies that the PR is actually merged from the expected
head into the expected target. A queued merge, a receipt alone, a wrong head or
an unavailable API is insufficient. The controller requires the matching Git/PR
receipt, including `pr_number`, canonical `pr_url`, and
`verified_via: "github_api"`.

For `completion_action: "deploy"`, additionally enroll `auto_deploy`,
`deploy_commands`, `health_url` and `health_commit_field` on controller and worker.
The card stays in Review after merging, then deployment uses the immutable tested
source checkpoint. Done requires the configured health endpoint to report that
exact revision. An HTTP 200 without the revision is insufficient for this board
policy. Direct run submission retains its separately enrolled deployment policy.

Missing configuration, missing terminal authority and protection failures keep
Done unavailable with a reason; they never fall back to a weaker completion
action. An uncertain merge or deployment is blocked for reconciliation and is
not automatically replayed. A successful receipt is stored in both card and run
`completion` with action, head, time and the relevant verification/publication
job identifiers.

Existing non-board run submission remains compatible with the controller's
original automatic workflow. Kanban cards use trusted internal lane context;
an untrusted API body cannot install commands or bypass the stage gates.

### A merge branch that does not exist yet

The owner can retarget a managed GitHub project's cards to a branch GitHub does not have yet, for example a release
branch `releases/v1.8.0` beside the default `main`, and let the first merge into it create it (NEW-TARGET-BRANCH-01).
The owner names the branch once on the project, `POST /api/v1/projects/<id>` with
`{"publication": {"new_branches": ["releases/v1.8.0"]}}` (the hub's project Edit page has a field for it under
**Where tasks merge**; one per line or separated by commas):

- Each name must be a valid branch name, not the repository's default branch, not an idea or task branch (under the
  project's idea prefix, `codex/kordlet/` or `kordlet/`) and not a branch the project already enrolls. A project that
  only verifies names none. `new_branches` is separate from `branches`, which keeps refusing a branch the project does
  not enroll; the two may be sent together to choose a named branch as a destination.
- The branch becomes a source branch (`source_sync.branches`) and a merge branch (`merge_branches`), but only when a
  fresh publisher's private scope lists it, as for every merge branch: the worker's `worker.toml` must also list it
  under `[managed_projects.publication."owner/repo"] branches`. A worker whose private scope lists a branch the
  controller does not enroll yet ignores that branch (it logs it once) and keeps publishing the others, so the scope
  can be extended first.
- Naming one keeps the project's mode, publisher and protection, and is accepted while the project has work. It only
  adds branches: on a project with no pinned publisher, the machine chosen must list the new branch and every current
  merge branch, so none is dropped and the default target stays; when no fresh machine does, the change is refused.
  Naming it again keeps its record. The project records it as `new_branches: {"<name>": {"from": "<default branch>",
  "created": null}}`, and the project list shows `new_branches: [{name, from, created, exists}]`.

While the branch does not exist (no creation recorded, and the project's GitHub branch list does not show it), a run
whose target it is takes its source from the default branch, and a plain merge card into it goes to Done without
waiting for GitHub to list the branch. The run's merge step carries `create_target_from: "<default branch>"`. An idea
may target the branch too, and its cards land in the idea branch as usual; but an idea publishes only into a target
that exists, so its finish card's Done says the branch does not exist yet until a plain card's merge has created it. The worker accepts it only for a plain merge
(never an idea, pull-request-only or resumed pending publication) into a merge branch of its own enrollment, from the
default branch both enrollments and GitHub name. Before it publishes, its GitHub adapter reads the destination: when
it is missing, it creates it at the default branch's head (`POST /repos/<owner>/<repo>/git/refs`, create-only; a
branch that exists is never moved, and an answer that GitHub refused because another publication created it first is
settled by reading the branch again), reads it back (again, briefly, when GitHub does not show it at once), and
reports `data.branch_created`
`{target_branch, from_branch, commit, observed_at, verified_via: "github_api"}`. Then it publishes as usual, through a
pull request or, where `direct_push` is enrolled, by fast-forwarding the new branch to the tested head. When the
default branch moved past the tested base, the branch is created at its newer head and nothing is published: the
moved destination starts the linked update task, as for any destination that moved. A dry run only says it would
create the branch.

The controller checks the receipt exactly (the step's target and `create_target_from`, a full commit, the GitHub API,
read during the step's attempt) and records an exact one on the project (`created: {commit, observed_at}`, journaled
as `project.branch_created`); from then on runs into the branch start from it. A receipt that is not exact (a worker
clock running behind, say) proves nothing and is dropped: it never fails the merge, which may have published already.
A destination another merge moved after this one created it is not a reason either: the creation is recorded and the
moved destination starts the update task. When no receipt comes back (another attempt created the branch, or the
creation's answer was lost), a merge into the branch that GitHub confirmed, a merged pull request or an enrolled direct
push, records the branch at its merge commit. A project with the `protected_pr`
policy publishes into the new branch only when the repository's own rules protect it as they protect its other merge
branches.

Primary branch API: [GitHub branch endpoints](https://docs.github.com/en/rest/branches/branches).

## Explicit recovery

The owner can use **Retry failed stage** after fixing a login, machine or test configuration issue. It reuses the run and successful source checkpoints. The browser offers only a failed current-cycle Plan, Implement, Test or Review stage when no jobs are active, fewer than three attempts have occurred and publication has not been attempted. The server remains authoritative and can reject a stale or unsafe retry. An uncertain response retains the same retry key; the UI confirms success only after a controller receipt. Merge and deployment failures require reconciliation and never receive this retry action.

When several Implement steps of the current cycle stopped (for example two agents hit a usage limit at once), one **Retry N stopped steps** queues all of them together; steps that finished keep their results, and parallel steps that never started are queued again. Each stopped step must meet the same attempt and prerequisite rules. **Start over with a new plan** remains available, but it discards the finished steps.

## What needs you: `attention`

Cards (`GET /api/v1/board`, `GET /api/v1/cards/<id>`) and brainstorm drafts carry
`attention` when the owner can or must act. It says what happened in plain
language and lists the actions that resolve it, so a client never shows a
problem without its fix:

```json
{"level": "error", "title": "Implementation stopped",
 "explanation": "The worker on windows couldn't take its project lock on the shared agent hub…",
 "detail": "raw controller summary",
 "actions": [
   {"id": "retry", "label": "Retry implementation", "primary": true, "method": "POST",
    "path": "/api/v1/runs/<run>/retry", "body": {"job_id": "<job>"}},
   {"id": "repair", "label": "Fix the review findings", "method": "POST", "path": "/api/v1/runs/<run>/repair",
    "body": {"job_id": "<job>"}, "input": {"name": "instructions", "label": "Anything the agent should know? (optional)"}},
   {"id": "restart", "label": "Start over with a new plan", "method": "POST", "path": "/api/v1/cards/<id>/move",
    "body": {"lane": "plan"}, "confirm": "…"},
   {"id": "edit", "label": "Edit task", "client": "edit-task"},
   {"id": "delete", "label": "Delete task", "client": "delete-task", "danger": true}]}
```

Clients send `method`/`path`/`body` as given, adding an `idempotency_key`, and
collect an optional `input` value into the body. `client` actions are local
(`edit-task`, `edit-plan`, `open-agents`, `open-machines`, `scroll-questions`,
`focus-composer`, `delete-task`, `delete-brainstorm`). Pending production
approvals, blocked or failed runs, unanswered brainstorm questions, failed
planning rounds and ready plans all produce attention.

The title names the actual cause when it is known, such as "Claude hit its
usage limit" (with the reset time from the provider's message) or "ubuntu-vm ran
out of disk space", and says when nothing is wrong with the code. Only review
or test findings offer **Fix the review findings**; a review that could not run
offers **Retry review** instead. Machine problems add **Check machines**. When
more than one step stopped, `causes` lists each one (`step`, `machine`,
`title`, `text`, `job_id`) and the task page shows them under the explanation.
When automatic recovery cannot check a step's saved progress, the run's
`recovery.detail` records why.

## Deleting brainstorms and projects

| Route | Result |
| --- | --- |
| `POST /api/v1/brainstorms/<id>/delete` / `restore` | Owner-only. Hides the draft and stops its running round; `GET /api/v1/brainstorms?deleted=1` lists deleted drafts |
| `POST /api/v1/projects/<id>/delete` / `restore` | Owner-only archive: the project, its cards and drafts disappear, new work is refused and workers drop it on their next sync. Refused (409) while tasks are in progress. `GET /api/v1/projects?archived=1` lists archived projects |
