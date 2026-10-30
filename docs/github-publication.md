# Trusted GitHub publication adapter

The optional scripts/merge_github_pr.py adapter publishes a verified worker
checkpoint through an ordinary GitHub pull request. It is an enrolled local
command, never a command supplied by the brain or card text.

Before enabling it, authorize the repository and destination branches on both
controller and worker, use completion_action merge or deploy, choose an enrolled
PR policy, and enroll the identical absolute helper argv.
Automatic publication additionally requires auto_merge. Deployment also needs
its independent commands, worker, health URL and revision field.

The helper uses the worker's existing local Git/GitHub CLI authentication.
It never exports a GitHub token to the controller. Read-only branch protection
inspection requires the appropriate repository access. Missing access blocks
publication; it does not bypass protection.

Owner-managed projects can select **Merge into task branch** in Add/Edit project.
This is an explicit publication policy change; the existing task's completion
receipt stays unchanged. New tasks automatically verify and merge into their
selected destination. Existing verified results can be published with the chat
command **merge results** or the available merge shortcut. The controller creates
a linked integration task on the current destination base, applies the prior
verified base-to-head delta, and runs fresh checks and independent review.
When the destination moved before a merge, the same linked task brings the change
up to date. A delta that applies cleanly skips the agent, and an unchanged one keeps
its review; see [recovery](recovery.md).

Each publisher needs a private local enrollment under
`managed_projects.publication` keyed by the exact GitHub repository. Its value
contains `branches`, `policy` (`pull_request` or `protected_pr`), and the fixed
local adapter `command` argv. Use `@python` plus the absolute installed
`scripts/merge_github_pr.py` path; keep this configuration outside source. The
controller receives only sanitized repository/branch/policy scopes, never those
paths or commands. It cannot use a publisher's generic capability to authorize
another repository or branch.

`pull_request` follows the repository's existing PR rules, including an
unprotected branch when the owner explicitly enrolls it. Its fixed local command
includes `--allow-unprotected`. This never changes protection settings, invokes
an admin bypass, overwrites an existing source ref, or force-updates the target.
`protected_pr` retains the stricter classic-protection requirements below.
Both modes require the destination to equal the freshly implemented/tested base,
and independently verify the actual PR head and destination after merging.

The adapter checks:

- Clean tracked source and HEAD equal the verified commit.
- The target still equals the base that was implemented and tested.
- For `protected_pr`, a protected target with strict required checks,
  administrator enforcement and force pushes disabled.
- A dedicated source branch for the durable run, with create-only publication.
- Matching PR head and target throughout the operation.
- GitHub's normal checks/reviews before requesting a merge with an exact-head
  precondition.
- Actual merged state and a resulting Git tree equal to the tested source.

The source-branch push uses an explicit empty expected lease. This creates a
previously absent run ref and cannot overwrite an existing ref. It never force
updates the target branch. Existing source/PR state is reconciled by reads.
An uncertain write response stops for inspection rather than blindly replaying.

Private `merge-progress.json` and `merge-result.json` receipts let the operator
inspect published branch/PR identity after interruptions. Pending checks, reviews,
queued merges, changed base, unavailable protection metadata or different source
never produce a success receipt. The worker independently reads the actual
merged PR again for both PR policies. The controller requires that verified
receipt before advancing the card.

## Waiting for GitHub checks

Enroll `--defer-pending --wait-seconds 0` in the fixed local adapter argv to release
the worker while GitHub checks or required reviews are pending. Without these
options, the helper retains its existing bounded command wait. Controller and
worker command enrollment must still agree exactly.

A deferred call writes `merge-pending.json` only for an exact, open, unmerged PR
with the expected source and destination. The worker validates its bounded fields,
checks its own clean source checkout, and independently reads the PR. This is a
waiting receipt, not successful publication. Nonzero command exits and uncertain
write responses cannot be converted into a pending receipt. Failed, cancelled or
action-required GitHub checks stop for attention; they are not classified as
ordinary waiting. Check/status reads are bounded and incomplete metadata blocks.

The controller retains the same run, merge job, verified source and PR identity.
It schedules the next poll after 120 seconds, with a limit of 90 polls and three
hours from the first wait. The original deadline and counters survive controller
restarts. Each poll checks current authorization and the recorded PR; it does not
create another task or replace the PR. Changed head, destination or tested base
requires attention rather than silently integrating new source. A temporarily
offline publisher keeps the queued wait until it returns or the deadline expires;
revoked repository or branch authority stops publication.

The card remains in its publication stage while waiting. Only an actual merged
PR with the expected head, target and tested Git tree can complete it. A verify-only
parent keeps its original verification receipt; a confirmed linked merge adds
publication evidence and changes its visible label to **Merged into …**.

## Interrupted publication

An old timeout or lost response may leave a PR open or already merged. The normal
**Retry failed stage** action cannot replay merge or deployment. Owner
reconciliation must start by reading the exact recorded PR and validating its
source, destination and prior verification. A confirmed pending PR can re-enter
the bounded wait; a confirmed merge still requires the complete merged-source
proof. Ambiguous identity, changed source, closed-unmerged PRs and invalid evidence
remain blocked. Reconciliation is not permission to publish different source,
change branch protection or expand repository scope.

The administrator-only endpoint is
`POST /api/v1/runs/{run_id}/reconcile-publication`. Its body contains exactly
`job_id`, a positive integer `pr_number`, and `idempotency_key`. Reuse the same
key after an uncertain HTTP response. The run and its current merge job must be
inactive and failed, lost or blocked as applicable; active work cannot be
reconciled through this endpoint. Brain and worker credentials cannot call it.

The controller reads the exact PR outside its state lock, checks repository,
durable source branch, source head and target, then revalidates the local state
before queuing the same merge job. An open PR requires the target to remain at
the tested base. An already merged PR still queues the enrolled helper for
independent merged-tree verification. The endpoint does not fabricate successful
command receipts or mark the task Done.

After the automatic poll or time budget is exhausted, reconciliation does not
restart that budget. If the controller's own fresh GitHub read confirms the
original PR is already merged, the owner may schedule one final verification
attempt with a 300-second window. It keeps the original PR, counters and deadline;
the helper must still prove the merged tree. A pending or failed result cannot
start another poll, and the one-use verification allowance cannot be reset with
a new request key. Clients cannot supply the controller's merged-state observation.

Use the helper's --dry-run option to check local source and remote enrollment
without publishing. Offline tests cover success, moved targets, pending/edited
PRs and create-only publication. No test here creates a real GitHub PR.

The `protected_pr` policy requires inspectable classic branch protection;
rulesets alone do not satisfy that policy. `pull_request` follows the repository's
normal PR rules. Merge-queue configurations need an explicitly enrolled adapter
that understands the queue and preserves the same verified-source guarantees;
a queued merge is never treated as a completed merge.

Primary API contracts:

- [Merge a pull request](https://docs.github.com/en/rest/pulls/pulls#merge-a-pull-request)
- [Get branch protection](https://docs.github.com/en/rest/branches/branch-protection#get-branch-protection)
