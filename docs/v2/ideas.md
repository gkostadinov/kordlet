# Ideas: one branch and one pull request per plan

A brainstorm turns an idea into a plan of tasks, and each task becomes a card. In the **idea branch** publish mode the
cards of one plan do not publish on their own. They share a branch, each card's tested work goes straight into it, and
when the last card is done Kordlet tests the whole branch, reviews it, and opens one pull request into the target
branch. Auto-merge and auto-fix of that pull request are separate settings.

```
idea ── brainstorm ── plan + contracts ── cards (parallel where the plan allows)
                                            │  each: plan → implement → test → review
                                            ▼
                     kordlet/<idea>  ◄── tested work merged straight in (no PR per card)
                                            │  all cards done
                                            ▼
                     finish: bring up to date → test whole branch → review → one PR into the target
                                            │  auto-fix repairs failing checks; auto-merge merges when they pass
                                            ▼
                                          target (for example main)
```

## Publish modes

A project chooses what happens when a task is done (`publication.mode`):

| Mode | Behaviour |
|---|---|
| `idea_branch` | Cards of one plan merge into the plan's idea branch; one pull request per plan goes into the target. A card made on its own is an idea of one. |
| `auto_merge` | Each card merges into its target branch on its own. |
| `manual_merge` | Each card is published for the owner to merge. |
| `verify` | Nothing is published; the verified work stays with the worker. |

A project created from the hub or the phone starts in `idea_branch` (the form sends it). A project created through the
API without `publication.mode` keeps the earlier default, and an existing project keeps its mode until the owner
changes it. `idea_branch` needs a project that can merge (a publisher, enrolled destination branches and a merge
policy other than `never`); the project's `auto_merge` follows its `pr_auto_merge`, and idea branches take direct
pushes whatever `direct_push` says. A brainstorm can override the mode for its own plan (`publish_mode`:
`idea_branch`, `per_card` or `verify`; `per_card` is the project's own per-card publication).

A card published on its own (`per_card`, or a card of an `idea_branch` project that is no idea's) merges into its
target through the normal merge path. In an `idea_branch` project it merges without the owner only when its effective
`pr_auto_merge` is on: its brainstorm draft's when the draft set one (only the owner can turn it on), else the
project's; otherwise it waits for the owner's merge, as in `manual_merge`. Other modes are unchanged.

## Settings

Project (`publication` in `POST /api/v1/projects[/<id>]`):

| Key | Default | Meaning |
|---|---|---|
| `mode` | `idea_branch` for new projects | See above. |
| `branch_prefix` | `kordlet/` | Prefix of every idea branch. Lowercase letters, digits and `._-/`, 1–32 characters, ends with `/`, no empty segment, no segment starting with `.` or `-` or ending with `.lock`, no `..`, never `refs/` and never `codex/kordlet/` (the runs' own branches). The project setting, the controller and the worker check it with the one rule. |
| `pr_auto_merge` | `false` | Kordlet merges the pull request once its required checks pass (never through GitHub's own auto-merge). |
| `auto_fix` | `true` | Repair failing checks of an idea's pull request (the project's `ci_autofix`). |
| `subagents` | `true` | Let every step use subagents (see below). |
| `new_branches` | none | Merge branches that do not exist yet, created from the default branch by the first plain merge into each (NEW-TARGET-BRANCH-01, [kanban](../kanban.md#a-merge-branch-that-does-not-exist-yet)). The publisher's private scope must list each. Sent alone, it keeps the mode and is accepted while the project has work. An idea's finish pull request never creates its target: name the branch and let a card merge into it first. |

The settings may be sent alone (`{"publication": {"pr_auto_merge": true}}`), which keeps the mode and branches and is
accepted while the project has work. In `idea_branch` mode the project's `auto_merge` follows `pr_auto_merge`; a card
published on its own merges by its effective `pr_auto_merge` (see above).

Brainstorm draft (create and update): `publish_mode`, `target_branch`, `pr_auto_merge`, `ci_autofix`, `subagents`. Each is copied
from the project when absent: the draft stores only what was sent, and its reads show the values in force. They can change until the plan is added to To do; after that the idea keeps its own copy,
and `pr_auto_merge` and `ci_autofix` stay editable on the idea (`POST /api/v1/brainstorms/<id>/idea`).

A new card (`POST /api/v1/cards`) takes `publish_mode`, `pr_auto_merge` and `subagents` under the same names, checked
as a draft's are and copied from the project when absent; a card made on its own in `idea_branch` mode is an idea of
one ([below](#a-card-made-on-its-own)). The hub and the phone send each of these keys (on a card or a draft) only when
the owner changed it from the project's, so a controller without ideas never receives one.

The owner changes a committed plan's idea with one change per `POST /api/v1/brainstorms/<id>/idea`, each with an
`idempotency_key`:

| Body | Effect |
|---|---|
| `{"pr_auto_merge": true\|false}` | Turn auto-merge of the idea's pull request on or off: on, Kordlet merges it once its required checks pass; off, it only stops queuing merges. |
| `{"ci_autofix": true\|false}` | Turn auto-fix of its failing checks on or off. |
| `{"action": "retry", "card_id": "…"}` | Retry a stopped card of the idea (see below). |
| `{"action": "finish_without", "card_id": "…"}` | Drop a stopped card from the idea. |
| `{"action": "replan"}` | Reopen the brainstorm to plan the rest. |
| `{"action": "abandon"}` | Close the idea: no more cards publish into it and no pull request opens. The branch stays. |

The answer is the draft (bare or as `{"draft": …}`) with its updated `idea`. The changes are allowed only while the
idea is neither `merged` nor `closed` (a setting sent to such an idea is refused with `409`), and the three choices
only while it is `needs_owner`. `{"action": "retry", "card_id"}` naming a card in `dropped_card_ids` brings it back at
any time while the idea is live: it counts again and runs again, and when the idea was finishing its finish run
stops and the idea is `active` until the card lands (refused while the finish merge step is running).

Only the owner can turn `pr_auto_merge` on: a brain, an MCP participant or a hub principal that asks for it gets an
owner approval (tier 2, kind `idea_pr_auto_merge`, effect `idea.pr_auto_merge`, 7 days), and the idea opens its pull
request without merging until the owner approves. While it waits the draft shows `pr_auto_merge_pending`
(`{approval_id, requested_by, requested_at}`); a newer request or the owner's own setting supersedes it. Approved, the
draft (or its idea, once committed) gets `pr_auto_merge: true`; declined or expired, nothing changes. Every step is
journaled as `brainstorm.idea_changed`.

## The idea

Adding a plan to To do in idea mode stores an `idea` object on the draft:

```json
{"branch": "kordlet/<slug>", "target_branch": "main", "prefix": "kordlet/",
 "pr_auto_merge": false, "ci_autofix": true, "subagents": true, "status": "active",
 "head": null, "card_ids": ["card-…"], "dropped_card_ids": [],
 "finish_card_id": null, "pr": null, "created_at": "…", "updated_at": "…"}
```

- **Branch name.** `<prefix><slug>`, where the slug is the plan's title in lowercase ASCII words joined by `-`, at
  most 48 characters. A name a live idea of the project already uses, one a run of the project publishes from
  (`publication_branch`, or a name GitHub showed to hold other work), or one in the project's reported GitHub branch
  list, gets `-2`, `-3`, … A run's own `kordlet/<slug>` publication branch in turn never takes a live idea's branch,
  pushed or not.
- **Target.** The draft's `target_branch`, else the project's default target branch, else its default branch.
- **Status.** `active` → `finishing` (finish card created) → `pr_open` → `merged`; or `needs_owner` (a card failed or
  was cancelled, see below) and `closed` (the pull request was closed without merging, or the owner abandoned the
  idea).
- **Head.** The idea branch's head after the last publication into it. `null` until the first card lands.
- **Waiting for the owner.** `stopped` (`{card_id, title, because, at}`, `because` being `failed`, `cancelled` or
  `trash`) names the card that stopped the idea; `replanning: true` while a re-plan is open. A stopped finish card
  adds `"finish": true`, and its `because` may also be `checks_failed` (failing checks Kordlet does not repair),
  `not_merged` (checks passed with auto-merge on, and Kordlet could not merge it within the follow-ups) or
  `checks_pending` (the required checks stayed pending for 24 hours). A
  `because` from an earlier version that this one no longer sets reads as stopped, and the owner's Retry starts the
  finish card again.
- **Follow-ups.** `followups` counts how often the finish merge step was queued again for the open pull request,
  `restarts` how often the finish card started again on its own (see Finishing); the owner's Retry sets both to 0, and
  every start of the finish card sets `followups` to 0.

Drafts read through `GET /api/v1/brainstorms[/<id>]` carry the idea with `landed` and `total` (its cards that are not
dropped, and how many of them are done). Every change to an idea is journaled as `brainstorm.idea_changed`.

Every card of the idea gets `target_branch` = the idea branch, `completion_action` = `merge` and `idea_id` = the draft
id. The idea branch is accepted as a source and a merge destination wherever an enrolled branch is (source allowlist,
merge branches, the branch report before Done), and only for that project and only while the idea is not `closed`
or `merged`. It is never the repository's default branch. The controller adds the live idea branches of a project to
its effective policy as `idea_branches` (`{"<branch>": {draft_id, target_branch, head, status}}`); this key is derived
and never set by hand. A card merging into its idea branch needs no owner merge permission (its
`terminal_permissions` stay as they are).

**Before the branch exists** (`head` is `null`) a card's run starts from the head of the idea's target branch, and
its publication creates the idea branch. After that every card starts from the idea branch's current head, so it sees
the work of the cards that landed before it.

**Dependencies** work as for any merging card: a dependent card waits until its prerequisites have merged into the
same target (the idea branch) and starts from that head.

## A card made on its own

A card created with `POST /api/v1/cards` publishes in its body's `publish_mode`, else the project's:

| Mode | The card |
|---|---|
| `idea_branch` | Becomes an idea of one (below). |
| `per_card` | Publishes on its own into its target, as the project does. In an `idea_branch` project it merges by itself only when its own `pr_auto_merge` is on (else the project's); otherwise it waits for the owner's merge, as in `manual_merge` (`ideas::card_auto_merge`). Only the owner can send `pr_auto_merge: true` for such a card; anyone else's is refused. |
| `verify` | `completion_action: verify`: nothing is published. |

**An idea of one** is held, as a plan's idea is, by a brainstorm draft, so landing, the finish card, the pull request
watch and the owner's idea actions are the same: a draft already `committed`, with `origin: {"source": "card",
"card_id": …}`, one plan task made from the card's title and description, the card in `created_cards`, no brain run and
no conversation. Its idea is made as a plan commit makes one (branch from the card's title, target from the card's
requested target, else the project's) with the card in `card_ids`, and the card gets the idea branch as its
`target_branch`, `completion_action: merge` and `idea_id`. The card's `pr_auto_merge` is set on the idea when the owner
sends it; anyone else's `true` waits for the owner's approval as a draft's does. `subagents` is kept on the card and
the idea. When the card lands, the idea gets its finish card and its pull request like any idea: the finish card runs
its own implement, test and review steps, which on an unchanged branch change nothing; that cycle is kept because the
finish run must test and review the head it publishes and write the pull request's text.

A card is an idea of one only when the project can merge, the card is on no workflow template and its creator may
merge (an MCP participant's or an eval source card may not). A body that asks for `idea_branch` otherwise is refused
with the reason. A project default of `idea_branch` that cannot apply leaves the card a card of its own, which publishes as `per_card`
does.

The draft of an idea of one is not listed by `GET /api/v1/brainstorms` unless `cards=1` is given (Trash,
`deleted=1`, lists it). It takes no question (`committed_followup` says why) and cannot be re-planned: when its card
stops, the owner retries the card or closes the idea (`finish_without`, which closes an idea left without cards), or
abandons it. The card's idea chip on the board and the phone's card page lead to the draft.

## Contracts

The brainstorm's plan carries `contracts`: the shared data formats, interfaces and file owners that the tasks agree
on, at most 8000 characters. The owner sees them with the plan before adding it to To do. Every card of the idea
carries them in its prompt: whole in `approved_plan_task.contracts`, and appended to its description under
`Contracts:` (clipped to keep the card's idea within the run's 20,000 characters). A plan in any mode may carry
contracts; the brainstorm prompt says how the tasks ship in the draft's publish mode. A separate contracts task, which the others depend on, is planned only when shared code
(a common type, schema or module) has to exist before the other tasks can start. Tasks of one idea need not ship on
their own; they must keep the contracts.

## Publishing a card into the idea branch

After its review a card's merge step publishes into the idea branch without a pull request:

- **Unchanged branch.** The tested head is pushed as is (`direct_push`), as for any non-default enrolled branch.
- **Branch moved** (another card landed first). The worker fetches the idea branch, merges the tested head into it
  (`git merge --no-ff`, message `Merge <card title> into <idea branch>`), and pushes the merge commit when the merge is
  clean. Receipt: `{"merged": true, "method": "idea_merge", "target_branch", "head" (the tested head),
  "base_head" (the idea head it merged onto), "merge_commit", "tree", "merged_tree"}`. GitHub's branch head must be the
  merge commit, and the merge commit's parents must be exactly `base_head` and `head`. `idea_merge` is accepted only
  into the branch of a live idea of the card's project.
- **Conflict.** Nothing is pushed. The card is brought up to date with the idea branch, the conflict is resolved, and
  the card is tested again, as when any destination moves after testing.

A clean merge is not tested again on its own: the whole branch is tested before the pull request opens.

A card lands only while its idea takes it: a card dropped from the idea (`dropped_card_ids`), or any card once its
idea is `finishing`, `pr_open`, `merged` or `closed`, stops at its merge step with that reason and never publishes on
its own instead. The owner's Retry on the idea brings a dropped card back (see above).

The landing step carries `idea_head`, the idea branch head the controller recorded (`null` before the first card
lands), filled in when a worker claims the step, so a landing queued while another was landing names the head that
one left. The worker uses the branch only when it is the idea's: absent while `idea_head` is `null` (or already at the
tested head, a retried landing), else at `idea_head` or a descendant of it. Any other branch of that name, for
example one another publication made, stops the step with nothing pushed.

One landing of an idea runs at a time: a landing waits while another landing of the same idea is with a worker. A
held landing takes no worker slot from anything else: the scheduler skips it with its own reason
(`queued.idea_landing`, naming the idea branch and why), and the card's waiting reason is `idea_landing`.

A landing whose merge onto the moved idea branch conflicts is reported as a moved destination, and the card is brought
up to date as any card is: by a linked task (`recovery_kind` `destination_update`) that starts from the idea branch
head the worker saw, applies the card's tested change, and is tested and reviewed again. That task carries the card's
`idea_id`, so it lands for the card through the idea's path (`idea_branch`, naming the recorded `idea_head`), never
the per-card one. When it lands, the card is completed through it at once (its run `completed` with
`completion.via_run_id`, the card in Done), the idea's head moves to what it landed, and the finish card is made when
it was the last card. When the owner drops the card (Finish without it, or Re-plan), its linked tasks that have not
ended are blocked and their open waits closed, so nothing of them runs or lands. A landing whose destination moved
gets no linked task when its card is dropped or its idea is `finishing`, `pr_open`, `merged` or `closed`: its run
stops with that reason, as the landing itself would be refused. A card that names a live idea's branch without
belonging to that idea (its `idea_id` names another idea, or none) gets no exemption: it needs its own merge
permission, and the idea branch is no enrolled merge branch.

## A card that fails or is cancelled

When a card of an idea is cancelled, moved to Trash, or stops with no automatic recovery left, the idea moves to
`needs_owner` and the owner gets one attention item with three choices:

- **Retry** the card (with its finished work kept, as for any retry).
- **Finish without it.** The card is dropped from the idea (`dropped_card_ids`); cards that depend on it stop waiting
  for it and start from the idea branch as it is.
- **Re-plan.** The brainstorm reopens with the idea's state so the brain can plan the rest.

An idea whose last card is dropped this way is `closed`: nothing is left to publish. The idea of one card made on its
own offers only Retry and Close the idea (its `finish_without`); it has no plan to re-plan.

A stopped **finish card** is the idea's pull request, so it cannot be finished without: the attention item, the hub and
the phone offer Retry, Re-plan and Abandon (Retry and Abandon for the idea of one card), and `finish_without` for it
is refused with what is possible.

Bringing a dropped card back, retrying a card that is not the finish card, or re-planning stops the finish run when
there is one, so nothing merges the idea's pull request before the changes of the cards still to land are tested and
reviewed with the rest; the finish card starts again once they have landed. While a worker holds the finish merge
step, these actions are refused and the owner is asked to try again when it ends.

The owner answers with `POST /api/v1/brainstorms/<id>/idea` and `{"action": "retry" | "finish_without" | "replan"}`. A
failed card counts as stopped only when no step of its run is queued or running and no linked task of it (a
destination update) is going. A parked run (its own or a linked task's) whose open wait clears without the owner (a
timer, a poll, a capacity change) is going; one parked for the owner (an owner stop, an approval, or no open wait)
with nothing queued or running is not. When the card the idea waits on (`stopped.card_id`) lands or is done after all
(the owner answered its own stop, say), the idea goes back to `active` at once (and at the next board tick for any
other way to Done), and its finish card is made when it was the last card. On Re-plan the card is dropped, the
brainstorm gets a message that lists what landed, what is open and what was dropped, and a new round plans the rest;
adding that plan appends its cards to the same idea and branch. The same route sets the idea's `pr_auto_merge` and
`ci_autofix`, and `{"action": "abandon"}` closes the idea (its cards are not cancelled, but its branch is no longer
accepted anywhere). Owner only.

## Finishing

When every card of the idea that is not dropped is done, Kordlet creates the **finish card** (`origin.source` =
`idea_finish`) without asking: when the last card lands, or at the next board tick when the last one was dropped (a
finish card that exists already, after a dropped card was brought back, starts again instead). It
carries `idea_id`, `autopilot`, the idea's `ci_autofix` and `terminal_permissions` `{merge: true, deploy: false}`: the
owner's commit of the plan authorizes the idea's one pull request, and whether it merges into the target is the idea's
`pr_auto_merge`, which only the owner turns on. The idea moves to `finishing` with `finish_card_id`.

- Its run starts from the idea branch head (`source_branch` = the idea branch) and publishes from the idea branch
  (`publication_branch` = the idea branch) into the idea's target.
- **Bring up to date.** Its single task (an external plan, so no planner runs) merges the target into the idea branch
  when the target moved and resolves any conflict, changing nothing else. When the target has not moved, the task
  changes nothing, and the run still tests, reviews and publishes (`ChangeRequired` does not apply to it).
- **Test.** The project's test command runs on the whole branch.
- **Review.** The reviewer sees the plan, the contracts, every card's title, summary and acceptance criteria, and the
  whole change from the target to the idea branch. It writes the pull request's title and description: what the idea
  does, a section per card, the test result, and what it could not confirm. When the repository squash-merges, the
  description follows the repository's commit-message rules. The review step's job carries `review_output:
  "pull_request"`, and its answer has `pr_title` (at most 200 characters, one line) and `pr_body` (at most 16000)
  besides `approved` and `summary` (`kits/builtin/schemas/review-pull-request.json`; the extra prompt is the kit's
  `[idea_finish] review` fragment). An answer without them gives a plain title (the card's) and description.
- **Pull request.** The worker moves the idea branch to the tested head only by fast-forward (nothing to push when it
  is there already; a branch the tested head does not descend from, or a missing one, stops the step with nothing
  pushed: the idea branch is never replaced), then opens the pull request into the target with that title and
  description (or updates the open one). Kordlet never turns on GitHub's own auto-merge.
  - With `pr_auto_merge` on, it first checks the target (moved past the tested head, or not protected as enrolled:
    reported as below), waits for the required checks up to the step's wait, and once they passed merges the pull
    request itself (squash) with the checks of the normal merge path: the target unmoved (its head is the tested head
    or one of its ancestors; otherwise the usual `destination_changed`, see below), the enrolled strict protection for
    `protected_pr`, GitHub showing the pull request mergeable and `clean`, and the merged tree equal to the tested
    tree. Checks that have not passed merge nothing: the step reports the open pull request, and the controller's
    reading queues it again once they pass (below). A merge made on GitHub meanwhile is read back the same way.
  - With `pr_auto_merge` off, the step reports the open pull request with its checks, and it waits for the owner.
  - Failing required checks never start a CI repair of the finish run (it would start from the target and publish
    its own change over the idea branch); see **Failing checks**.
- **Done.** The finish card is done when the pull request is merged, or, with auto-merge off, when it is open and its
  checks have passed. The idea's `pr` holds `{"number", "url", "state", "checks"}` (and `checks_pending_since` while
  its checks are pending, see below); other fields stored by an earlier
  version (`pr.auto_merge`, a `notice`) are ignored.
- **Failing checks.** When the worker reports the pull request's required checks failing (`ci_failed`, with the failed
  checks and bounded excerpts of their logs), the idea records the pull request (`pr.checks` `failed`) and the head
  the publication pushed (the failure's `head`, taken only as below). With `ci_autofix` on, the finish card starts
  again from that head (`restarts`, the same 4 as below): its task also asks to make the failed checks pass with a
  real, minimal fix, and lists the checks and their excerpts as untrusted evidence. Its run merges the target in,
  fixes the checks, is tested and reviewed, and publishes by fast-forward again. With `ci_autofix` off, or after the
  last restart, the idea needs the owner (`checks_failed`) and the run keeps waiting on the pull request; the owner's
  Retry queues its merge step again. No linked task of a finish run is ever made (a CI repair, a destination update, a
  merge follow-up or an answer's task is refused for it); one an earlier version made stops with the finish run.
- **Target moved.** A finish run whose target moved before its pull request merged (`destination_changed`) is not
  updated by applying its change onto the new target, as an ordinary card's is: its change is the target merged into
  the idea branch. The finish card starts again from its tested head instead (`restarts`), so the next run merges the
  newer target in, tests and reviews it. After 4 restarts it stops and the idea needs the owner. The worker reads the
  target before it waits and again before it merges, so a target that moved past the tested head is reported as
  `destination_changed` and nothing merges. The finish push comes before the target is read, so the idea branch is at
  the tested head by then: the idea records that head each time (as the worker names it, see below; from a worker
  that names none, the run's verified commit), so the owner's Retry after the last restart starts from it and its
  publication can fast-forward.
- **What the worker saw.** A finish publication that stops (any failure, the moved target included) reports what
  GitHub shows the worker (`data.idea_pull_request`: `{source_branch, target_branch, verified_via}` with `head` when
  the idea branch is at the tested head, and `{pr_number, pr_url, state}` when the branch has one open pull request;
  left out when it has neither). The controller records the pull request as a live idea's `pr`, so it follows it, and
  the head as the idea's `head`. The idea's head only moves forward: a reported head (here, on failing checks or on a
  pull request result) is taken only when it is the run's verified commit and the run started from the recorded head
  (or the head is already recorded); anything else is ignored.
- **Never outside its idea.** A finish card (`origin.source` `idea_finish`) publishes only into its live idea: once
  the idea is `closed` or `merged` its merge step stops with that reason, and its result never takes the per-card
  path. A finish publication of a closed idea that stops (its target moved, say) restarts nothing: the run stops.

### Following the pull request up

While the finish run waits on its open pull request (status `merging`) and no worker holds its merge step, the
controller's reading of the pull request (below) follows it up by queuing that same merge step again (a new attempt,
as a pending publication is): failing checks with `ci_autofix` on (the worker reports them as `ci_failed` with their
excerpts, and the finish card starts again to fix them, see **Failing checks**; with `ci_autofix` off the idea needs
the owner once, `because` `checks_failed`); and passed checks with `pr_auto_merge` on and nothing merged (the worker
merges it, with the checks above). With `pr_auto_merge` off, passed checks finish the card with the pull request open,
and nothing is queued to merge it. At most 8 times; then the idea needs the owner (`not_merged` or `checks_failed`).
Nothing is queued while the idea waits for the owner. A finish card that stops for good (failed, blocked, cancelled or
in Trash, nothing of it running) moves an idea that is `finishing` or `pr_open` to `needs_owner` too. The owner's
Retry queues the merge step again when the run still waits on the pull request, and otherwise starts the finish card
again; Finish without it is refused for a finish card.

Required checks that stay pending while the finish run waits on them are not waited on forever: the controller notes
when it first read them pending (`pr.checks_pending_since`, dropped once they are not, and on a new publication), and
after 24 hours of pending checks, with no worker holding the merge step, the idea needs the owner (`checks_pending`).
The controller's reading puts it back to `pr_open` by itself once the checks finish, and the owner's Retry counts the
24 hours again.

The attention item, the hub and the phone name why the finish card waits: `checks_failed` (its pull request's
required checks fail and Kordlet does not fix them automatically: fix them on the idea branch or turn auto-fix on
before retrying), `not_merged` (the checks passed but Kordlet could not merge it: look at the pull request on GitHub)
and `checks_pending` (the required checks have been pending for a day).

A finish card that was done with its pull request open starts again on its own only while the idea is `pr_open` (not
while more cards land) and auto-merge is on with nothing merged; after 4 such starts (`restarts`) the idea needs the
owner (`not_merged`). Failing checks of a done finish card's pull request need the owner (`checks_failed`).

Turning `pr_auto_merge` **off** only stops Kordlet from queuing merges: a merge step no worker took yet takes the new
setting, one a worker holds ends with the setting it was claimed with (so it can still merge the pull request within
that step's wait), and the next reading of the pull request finishes the card once its checks passed. Turning it **on** queues a waiting merge step again with it (the worker
merges once the checks passed, and the controller's reading queues it again once they pass), and a finish card that
was done with its pull request open (auto-merge was off) starts again, so its run tests, reviews and publishes with
auto-merge.

**Abandoning** an idea stops its finish card: a finish run that has not ended stops at once, nothing more is queued
to merge its pull request, and the controller no longer reads it. A finish publication a worker holds at that moment
ends first (so it can still merge the pull request within that step's wait): its receipt is still recorded for the
closed idea (the pull request it opened or merged), and the run stops on it. Every card of the idea whose merge into the branch no worker took yet stops too. An abandoned idea's
pull request stays on GitHub for the owner to close.

## Machines that cannot push

Agents never push: an agent leaves its changes uncommitted in its sandbox, and the worker records them. A card's
merge step is not tied to the machine that tested it: the test step uploads the tested work as a git bundle, and the
publishing worker rebuilds the exact tested commit from it, so work done on a machine with no GitHub access is
published by one that has it. The controller only stores the bundle; it never holds a credential that can push.

A worker advertises the publishing capabilities (`github-pr-merge-v1`, `github-pr-open-v1`) for a repository only when
its GitHub login can push to that repository (`permissions.push` of `GET /repos/<owner>/<name>`, re-read every ten
minutes). A worker that cannot push never claims a merge step, and the card names the missing publisher instead of
failing on the push.

- The worker re-reads the push permission of each repository of its publication registry at most every ten minutes
  (with the GitHub CLI the managed projects use) and leaves out of `publication_scopes` every repository its login
  cannot push to; a failed read counts as no push access. A change re-registers the worker at once.
- A merge step of a GitHub project that no machine may publish gets the scheduler's explain record
  `queued.publisher_unavailable` ("no online machine can publish it to `<repo>`: it needs one whose GitHub login can
  push there"), and the card's waiting reason is `no_publisher` with that text. A step pinned to one publisher (its
  `requirements.worker_id` or the project's `merge_worker`) names that machine instead ("its publisher `<worker>` is
  offline or cannot publish it now").

## Subagents

Every step may use its harness's own native subagents (Claude Code's subagents through its `Task` tool, Codex's
and omp's own subagent features where their CLI has them) unless the project or the idea turns them off (`subagents`,
default `true`). The setting in force is the run's own, else the card's (when it was sent at creation), else the
idea's for a card of an idea, else that of the brainstorm draft the card came from (`origin.draft_id`, in any publish
mode) or the run's own brainstorm, else the project's; only `"subagents": false` is sent on a step's job. Kordlet does not imitate subagents; it lets the harness use
its own:

- Plan and review sessions get read-only subagents, with the same read-only tools as the session (Claude Code's
  `Task`; Codex's multi-agent feature, bound by the session's read-only sandbox). omp's bundled subagents may change
  files, so an omp plan or review runs without them.
- The implement prompt asks the agent to split independent parts of its task across subagents working in the same
  worktree, each with its own files, and to integrate and check their work before it finishes. The domain appends
  this paragraph to the task only when the step may use subagents.
- A driver whose CLI has no subagents runs the step without them; the step's transcript starts with a `subagents`
  system entry that says why, which the card shows with the rest of the transcript.
- Off: the run's steps carry `"subagents": false`, and each driver turns its CLI's subagents off (Claude Code
  `--disallowedTools Task`, Codex `--disable` of its multi-agent features, omp `task.maxRecursionDepth: 0`). The run's
  `subagents` wins over the project's `publication.subagents`. See
  [providers](providers.md#native-subagents).

## On the board

- The brainstorm and the board show an idea's progress: cards landed out of total, the idea branch, the finish card
  and the pull request with its checks. A card counts as landed when it is in Done; dropped cards are not counted.
  A card with an `idea_id` shows a chip with the branch and the progress; a card's own `idea` summary
  (`branch`, `status`, `landed`, `total`) wins over the one worked out from its brainstorm.
- The hub's and the phone's brainstorm show the idea's owner actions: auto-merge and auto-fix switches (disabled once
  the idea is `merged` or `closed`), **Retry** and **Finish without it** for the card the idea's `stopped` names (sent
  with its `card_id`) and **Re-plan**, only while the idea is `needs_owner` and no re-plan is open (for a stopped
  finish card Retry and Re-plan only, and for the idea of one card no Re-plan), and **Abandon** with a confirmation
  until the idea is `merged` or `closed`. Mission control (`web/`) shows the idea read-only.
- The New window (Start task and Brainstorm) has an **Advanced** section with the publish mode, the target branch,
  auto-merge, auto-fix and subagents, prefilled from the project. The phone's task options and brainstorm sheet have
  the same fields. Before the plan is added to To do the brainstorm's settings change them on the draft.
- A plan with `contracts` shows them above its tasks, and the plan editor keeps and edits them (at most 8000
  characters); a plan without them never gets the field.
- The project settings have the publish mode, the branch prefix, auto-merge, auto-fix and subagents. Each is sent only
  when changed; the branch prefix and auto-merge only in `idea_branch` mode, auto-fix not in `verify`. The mode (with
  the hub's publisher) goes only when it or the publisher changed, and an edit sends no other unchanged field, so a
  change of the idea settings alone is accepted while the project has work.
- A UI talking to a controller without ideas (no `publish_mode` on a draft, no `idea` on a committed one) keeps
  today's behaviour and hides the idea view.
- A card of an idea carries `idea_id` and `idea` (`{draft_id, branch, target_branch, status, landed, total, pr}`)
  in the hub's card reads and in `GET /api/v2/cards[/<id>]`.

## Worker contract

The merge step's job carries `target_branch`, `publication_branch` and `publish_mode`:

| `publish_mode` | Job also carries | Worker does | Result |
|---|---|---|---|
| `idea_branch` (a card of an idea; `target_branch` is the idea branch) | `idea_head` (the recorded head when a worker claims it, or `null`) | Reads the idea branch; stops with nothing pushed unless it is the idea's (absent while `idea_head` is `null`, else at or descending from `idea_head`). Absent: creates it at the tested head (push with a lease that the branch does not exist). At the run's base, or an ancestor of the tested head: fast-forward push. Moved: `merge --no-ff` onto its head; clean → push the merge commit with a lease on that head; conflict → `destination_changed`. | `direct_push` receipt (plus `"created": true` when it created the branch), or the `idea_merge` receipt above, or the usual `destination_changed` receipt. |
| `idea_pull_request` (the finish card; `target_branch` is the idea's target, `publication_branch` the idea branch) | `pull_request {title, body}`, `pr_auto_merge`, `ci_autofix` | Fast-forwards the idea branch to the tested head (lease on its observed head), or pushes nothing when it is there; any other branch head, or no branch, stops the step with nothing pushed. Opens the pull request into the target, or updates the title and body of the open one. Waits for the checks up to the step's wait. `pr_auto_merge`: checks the target first, and once the checks passed merges the pull request itself (squash, with the title and body) with the normal merge path's checks; GitHub's own auto-merge is never turned on. | Merged: the usual merge receipt with `pr_number`, `pr_url` and `source_branch`. Not merged: `{"method": "idea_pull_request", "pull_request_opened": true, "merged": false, "checks": "passed" | "pending", "pr_number", "pr_url", "head", "target_branch", "source_branch"}`. Failing checks: the usual `ci_failed` result with `source_branch` = the idea branch. Any other failure: `data.idea_pull_request` with what GitHub shows (`head` when the idea branch is at the tested head, the open pull request). |

Details of the worker's side:

- **Who may publish.** An idea publication needs the same GitHub repository and pull request policy in both
  enrollments and never resumes a pending publication. An `idea_branch` target must have the idea branch shape (the
  prefix rules above and a slug of lowercase letters, digits and single `-`), must be one of the project's live
  `idea_branches` the step's `project_config` carries (never a `closed` or `merged` one), and is never a default,
  merge or source branch of either
  enrollment: an idea branch is a working branch, like a run's own source branch. The finish step's
  `publication_branch` follows the same rule; its target must be a merge branch of the worker's enrollment when
  `pr_auto_merge` is on, else a merge or source branch.
- **The merge onto a moved idea branch** is made without touching the checkout: the worker fetches the branch,
  `git merge-tree --write-tree` gives the merged tree or the conflict, and `git commit-tree -p <branch head> -p <tested
  head>` makes the merge commit (author `Kordlet`), pushed with a lease on the branch head. GitHub's branch head and
  the merge commit's parents are read back before the receipt.
- **The finish push** never replaces the idea branch: the worker pushes nothing when the branch is at the tested head,
  fast-forwards it when the tested head descends from its head (a lease on that head), and stops the step without a
  push for any other head or a missing branch. An `idea_lease` an earlier controller put on the job is removed from
  the step when a worker claims it, so it is neither handed out nor read.
- **Pull request.** With `pr_auto_merge` the worker merges (squash, `PUT pulls/<n>/merge` with the tested head) once
  the checks passed, within the step's wait, only with the target unmoved, strictly protected when enrolled, and the
  pull request `clean`; a target that moved past the tested head is reported as `destination_changed` although the
  idea's own pull request is open. No step sends a GraphQL request: GitHub's auto-merge is never turned on or off.
- **Receipts** are re-read with the worker's own GitHub read before it reports them and carry `"verified_via":
  "github_api"`.
- **Helper environment** (built by the worker, never by model text): `KORDLET_PUBLISH_MODE` (`idea_branch` or
  `idea_pull_request`), `KORDLET_DEFAULT_BRANCH`, for a landing `KORDLET_IDEA_HEAD` (empty before the first card
  lands), and for the finish step `KORDLET_SOURCE_BRANCH`, `KORDLET_PR_TITLE`, `KORDLET_PR_BODY`,
  `KORDLET_PR_AUTO_MERGE` (`1`/`0`).
- **Sources.** A claimed step's `project_config` carries the project's live `idea_branches`; a worker with source
  sync adds the ones in the idea branch shape (never its default branch) to its source allowlist, so it fetches the
  idea branch as it fetches an enrolled branch. A project without source sync starts from the pinned base commit,
  which the worker's checkout must already have.

The controller accepts a receipt only with the worker's own GitHub read-back (`"verified_via": "github_api"`) and the
exact branch, head and pull request it expects, as for other publications, and keeps reading a live idea's open pull
request (state, checks, merge) through its own read-only GitHub access until it is merged or closed, so a merge made
on GitHub after the step ended (by a person, say) still finishes the idea, and passed checks with auto-merge on queue
the finish merge step that merges it.

- The merge step's result is recorded on the idea as `pr` `{number, url, state, checks}` and `status` `pr_open`, or
  `merged`. A pending finish publication leaves the run merging; the controller's reading completes it.
- The controller reads the pull request of each live idea that has one open (`pr_open`, or `active`, `finishing` or
  `needs_owner` with `pr.state` `open`) at most every two minutes (`GET pulls/<n>`, then the head's `check-runs` and
  `status`) and stores `{number, state, merged, checks, head}` as the system setting
  `idea_pr:<draft id>`, which the domain applies and does not keep: a merge sets the idea `merged` and completes the
  finish card; a pull request closed without merging sets the idea `closed` and blocks the finish run; an open one
  records its checks, with auto-merge off and checks passed completes the finish card, and otherwise follows the pull
  request up (above).
