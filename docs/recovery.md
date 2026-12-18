# Automatic recovery

Managed projects recover automatically within their existing authorization. A
project configured in `kordlet.toml` can opt in with `recovery = { enabled = true }`
under its `[projects.<id>]` table. An explicit `enabled = false` disables this
policy. Private configuration files belong outside the repository.

The controller records each recovery decision in its journal in the same
transaction as the job transition. Repeated completion requests and controller
restarts cannot apply the same decision twice. A wait retains its first deadline
and is reconsidered when eligible workers or other facts change.

## What recovers

| Failure | Automatic response |
| --- | --- |
| Temporary network or evidence download outage | Retry the same stage from its recorded source. |
| Unavailable account, quota, model or runtime | Prefer another healthy enrolled worker or allowed harness. |
| Missing or incompatible runtime | Select a compatible installed tool per job; otherwise try an eligible alternative. |
| Declared dependencies absent in an isolated checkout | Install from supported lockfiles before implementation or tests. |
| Trusted tests or independent review find a code problem | In Auto mode, repair the verified checkpoint, then rerun tests and review. |
| Invalid planning response | Request a bounded new plan before implementation starts. |
| Parallel steps changed the same lines | Queue a step that combines them, then rerun tests and review. |
| A worker stopped, or its lease ran out, during a step | Retry the step elsewhere. A merge that never started is queued again (three times at most); one cut off mid-run waits for reconciliation. |
| A worker cannot take its project lock on the shared hub | Hand the step to another worker. Before taking a lock, a worker releases its own recorded lock that no job of its own holds. |
| The destination branch moved before the merge | A linked task re-applies the verified change to the newer branch, one task at a time per branch: while another update or merge into that branch is in flight, it waits its turn. If it applies cleanly, no agent runs: Test runs again, and when the change is line-for-line the reviewed one its approval carries over. A conflict gets an agent that only resolves it and type-checks, then Test and a review of the files the agent changed. |
| An implementation step runs out of time | Retry it with twice the time. Work the step finished is committed and handed to the retry, unless conflicts were left unresolved. |
| A fresh follow-up fails temporarily | Retry only that question; historical project results stay unchanged. |
| An exact published PR is waiting for normal GitHub checks or reviews | Release the worker and poll the same merge job and PR within a separate bounded publication wait. |
| An agent on a machine fails its sign-in, or a context-only answer fails the safety check | Retry as for any agent failure, and pass that route over for later steps for up to 30 minutes ([Route cautions](#route-cautions)). |

Every candidate still has to satisfy project enrollment, enabled node status,
stage and machine restrictions, capacity, harness policy and private-history
scope. A busy eligible worker causes a bounded wait. Recovery does not enable a
disabled worker or choose a different repository.

Infrastructure attempts and code repairs use separate counters. Defaults cap
infrastructure retries at eight, code repairs at six (never more than ten), replanning at one, and
unchanged repeated failures at three. Existing project repair limits remain an
upper bound. The policy also bounds elapsed time and waiting; available provider
cost receipts can enforce an observed-cost limit. Missing cost data remains
unknown, rather than being reported as zero or as an accurate spending cap. Only pay-per-use
charges count: Claude prices every session at API rates, but a subscription sign-in is not
billed per token, so those estimates are shown and never stop a task.

## Route cautions

A route is one agent (harness) on one worker. When a step fails on a route because
the agent could not sign in (failure category or reason `authentication`, or the
provider's `authentication_error`) or because the context-only safety check
rejected the session (failure source `isolation`: the agent exposed or attempted a
tool in a context-only answer), the completion cautions that route. No other
failure does: a quota, model, network or code failure keeps its own handling.

While a route is cautioned, the claim and the lane scheduler give every step for
that agent to another eligible worker that offers it first, and a step that has
not run yet whose agent only cautioned routes offer moves to another allowed agent
(`job.harness_fallback` with reason
`requested_harness_cautioned_on_matching_fleet`; never a step whose agent the owner
chose, nor one a recovery aimed at its target). A caution never leaves a step
unplaceable: when the cautioned route is the only one that can take a step, for
example a step pinned to that machine, it still takes it. `route.selected` lists
the routes a claim passed over in `passed_over`, each with the reason in plain
words, and the step's `routing.route` keeps the same list.

A caution lasts 30 minutes from the latest failure, long enough for the next
questions and steps to go elsewhere while the agent is signed in again or its
configuration fixed, short enough that a machine fixed without telling Kordlet gets
work again by itself. A success on the route ends it sooner: any success ends a
sign-in caution, and the success of a context-only answer ends a safety-check
caution (no other step goes through that check). The cautions are kept in the
controller's `route_cautions` setting; a handback carries it to v1, which keeps it
and never reads it.

## Source and evidence

Repair requires a controller-verified bundle bound to the run, cycle, base and
exact source head. A review repair uses the successful test checkpoint. Source
changes invalidate earlier verification: tests and independent review run again.
The controller never substitutes a screenshot for a successful trusted check.

Parallel steps that changed the same lines have no combined source yet. When
Test cannot merge them, recovery queues a "Combine parallel changes" step that
counts as a code repair: its worker merges the steps, leaves the conflicts for
the agent to resolve, and records a merge commit that contains every step. A
step whose own inputs conflict resolves them the same way. Conflict markers left
behind, or a result missing a step, fail the step and it runs again.

By default a card's plan is one implementation step: its agent runs its own
subagents for independent parts. Separate steps each waited for a machine, set
up a checkout and installed dependencies, and their edits to shared files then
needed combining. A planner that still returns several parts gets them merged
into one step, in dependency order. Parts that need different machines stay
separate, and a project with `parallel_steps: true` keeps every planned step.
An implementation is asked to end its final response with one line, `Status: done` or `Blocked: <what stopped
it>`. One that changed nothing and ends `Blocked:` (or says in its last paragraph that it could not proceed) fails
as `agent_blocked` with its own report kept: a verification that could not reach its tools, data or screen stops
with its reasons instead of counting as done. Recovery treats it as a step that made no progress: it retries the step
twice, then plans again with the report in hand, and stops for the owner when that does not help.

Implementation steps get `implement_timeout_s` (default 3600, or the project's
`timeout_s` when that is longer). The owner sets both under Time limits on the
project's Edit page, and the project list shows them.

A destination that moves before the merge starts a linked update task. Up to 12
updates run per original task, of which at most 4 may need an agent (to resolve
conflicts or repair failing tests); a clean update costs one Test run. Past
either limit the update stops and names the busy branch. The owner's
**Bring up to date and merge** starts a fresh budget.
While the update runs, the original card's notice names the branch that moved, says that an agent is merging it in
and fixing any conflicts, and opens the update task's own card (**Open the update task**). The stopped merge shows in
its timeline as the change being brought up to date, not as a failure, and its step panel says what happens next.

One change is brought up to date at a time per branch. When a merge finds its branch moved while another update or
merge into the same project and branch is in flight, or while an earlier stopped merge waits for one, its update waits
instead of starting from a head that is about to move again. Only work that goes on by itself counts as in flight: a
running merge, a queued merge that an online, enabled worker could claim (or that was leased in the last ten minutes),
and an update that has a running or queued step or is in a working status. An update resting in Planned, Implemented
or Tested counts only while its card is on autopilot, a parked one only while its wait clears without the owner, and a
run whose merge succeeded (one that deploys next, say) no longer counts. A run that stops progressing (no running step
with a live lease and no step created, started or finished for 90 minutes) no longer holds the waiting updates: the
first one starts anyway, and if it goes stale on that run it simply waits again. A run that keeps progressing holds
them however long it takes. Waiting
updates go first come, first served by when their merges stopped. Once nothing holds the branch, the first one starts
from the newest head known: the merge commit a run in flight left after the update began to wait or up to two minutes
before the newest receipt was handled, else the newest head a stopped merge saw (both by the controller's clock); a stop for the owner lets the next one go at once. An update whose
own merge finds the branch moved again queues behind the others like a new one. A waiting card whose task is trashed,
cancelled or started again leaves the queue. Waiting spends no budget. The card shows **Waiting for another merge**,
names the task ahead and the branch, and opens that task (**Open the task ahead**); its timeline shows
`destination_update.waiting`. The card also offers **Bring up to date and merge**: the owner's own request skips the
queue and starts the update at once.

An update's agent runs only when the verified change does not apply cleanly. It is told to resolve what the apply left,
keeping the newer branch's work and the approved change's intent, to adapt the change only where the newer code requires
it, and to make the code it touched compile with the narrowest fast check; it does not run full test suites, the task's
original verification or sample steps, or redo finished work, and ends at once when nothing is left. Its task text
gives the original request only as background (the title and first paragraph, marked as already implemented, tested
and approved), and its session gets at most 60 minutes. When the apply left conflicts, before the agent starts the
worker snapshots the worktree as the apply left it (through a temporary copy of the index, so the real index keeps its
conflicts); afterwards it records the
conflicts the agent was given and the files the agent changed since the snapshot (`data.integration.changed_files`,
names only, at most 100, with `changed_files_total` and `changed_files_truncated`). The update's review then gets the
earlier approval's summary, those conflicts and files, how to read them (`git diff <base> HEAD -- <file>`, which shows
the approved change and the resolution together, since no diff of the resolution alone is recorded), the whole request
(up to 9,000 characters) marked as background, and is told not to build or run tests: the trusted tests already ran on
that snapshot. When the apply failed outright (it applies all or nothing, so the agent applied the whole change), the
list was cut short or not recorded, or a clean apply is not line for line the approved change, the review is the whole
one, as before. A rejection goes the normal repair way.

Only a failed artifact read with a normalized temporary transport error can
retry automatically. Identity, checksum, signature and source mismatches remain
integrity failures. Their evidence is not accepted or silently regenerated.

Expired leases are fenced. Read-only stages can resume when their prerequisites
are verified. An implementation with an uncertain outcome must first be
reconciled; timeout or failed process cleanup does not prove that execution has
stopped. Existing machine reservations and agent hub resource locks remain authoritative.

## Manual mode and attention

An infrastructure retry stays in the current Manual lane. A code finding does
not move a Manual card back to implementation automatically. The owner can use
**Repair in Implement** when a verified checkpoint and remaining owner repair
budget are available.

Merge/deploy failures require publication reconciliation. A validated open PR
waiting on checks is a known pending outcome, so deferred publication can poll it
every 120 seconds for at most 90 polls or three hours. It preserves the original
PR, tested source, first wait and deadline across restarts; it does not spend the
code-repair budget or start another implementation. Exhausting that wait leaves
the task unfinished with a recorded reason. See [Kanban](kanban.md#done-means-the-configured-completion-action-succeeded)
for publication enrollment and its proof requirements.

Recovery never guesses whether an external operation succeeded. An owner can
reconcile a known interrupted publication by reading its exact PR first; this is
separate from general stage retry and cannot authorize a new PR or different
source. After the automatic publication budget expires, a fresh controller read
that confirms the PR is already merged permits one owner-requested verification
attempt within 300 seconds. This does not renew the poll budget, and Done still
requires the worker's exact merged-tree proof. Invalid configuration, revoked scope,
unverified source, exhausted budgets and unresolved execution outcomes display
**Needs your attention** with the recorded reason. Stop and Pause retain their
meaning during recovery.

The web board, run detail and native clients use the same server-owned status:
queued, running, waiting, recovered or needs attention. The summary includes the
stage and bounded attempt count. Duplicate Retry buttons are hidden while an
automatic recovery is already active.

The task page's timeline shows a failed attempt that Kordlet retries by itself
(a failover, a recovery retry, a screen or computer-use requeue, or the next
attempt of the same step) as one line in the attention tone, not as a red failure:
who failed, why in a few words and who retries, for example "Codex on desk
couldn't answer (safety check) — retrying with Claude on laptop". The full summary
stays as the line's detail. A restart on the current settings reads as a restart.
Only a failure nothing retries, or one the owner retried by hand, stays a red
"failed" line. A claim that passed over a cautioned route adds a muted "Skipped"
line that says why.

## Runtime scope

Runtime checks read bounded project declarations and direct tool constraints;
they do not run project code to discover requirements. Selected executable paths
and environment stay private to that job. Public receipts contain versions,
reason codes and a requirements digest, never an environment dump.

The worker uses existing tools from enrolled or recognized runtime locations.
It does not download arbitrary runtimes, change account authentication, edit
shell profiles or weaken project pins. Managed projects run this check by
default; a project enrolled in a worker's `worker.toml` opts in with
`runtime_preflight = { enabled = true }` under its `[projects.<id>]` table (or
for every project with a top-level `runtime_preflight`). Unsupported provisioning
requires an explicit trusted installation adapter or owner setup.
