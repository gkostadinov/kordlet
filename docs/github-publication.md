# Trusted GitHub publication adapter

The optional scripts/merge_github_pr.py adapter publishes a verified worker
checkpoint through an ordinary GitHub pull request. It is an enrolled local
command, never a command supplied by the brain or card text.

Before enabling it, authorize the repository and destination branches on both
controller and worker, use completion_action merge or deploy, set
merge_policy protected_pr, and enroll the identical absolute helper argv.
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
- Protected target with strict required checks, administrator enforcement and
  force pushes disabled.
- A dedicated source branch for the durable run, with create-only publication.
- Matching PR head and target throughout the operation.
- GitHub's normal checks/reviews before requesting a merge with an exact-head
  precondition.
- Actual merged state and a resulting Git tree equal to the tested source.

The source-branch push uses an explicit empty expected lease. This creates a
previously absent run ref and cannot overwrite an existing ref. It never force
updates the target branch. Existing source/PR state is reconciled by reads.
An uncertain write response stops for inspection rather than blindly replaying.

Private merge-progress.json and merge-result.json receipts let the operator
inspect published branch/PR identity after interruptions. Pending checks, reviews,
queued merges, changed base, unavailable protection metadata or different source
never produce a success receipt. The worker independently reads the actual
merged PR again for protected_pr projects. The controller requires that verified
receipt before advancing the card.

Use the helper's --dry-run option to check local source and remote enrollment
without publishing. Offline tests cover success, moved targets, pending/edited
PRs and create-only publication. No test here creates a real GitHub PR.

This conservative adapter supports inspectable classic branch protection.
Ruleset-only or merge-queue configurations need an explicitly enrolled adapter
that understands those rules and preserves the same verified-source guarantees;
unsupported policies remain blocked.

Primary API contracts:

- [Merge a pull request](https://docs.github.com/en/rest/pulls/pulls#merge-a-pull-request)
- [Get branch protection](https://docs.github.com/en/rest/branches/branch-protection#get-branch-protection)
