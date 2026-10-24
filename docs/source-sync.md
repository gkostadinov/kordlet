# Keep branch selection and source commits consistent

Enable source synchronization explicitly in the controller's trusted project
configuration and each eligible worker's private project enrollment:

```json
{
  "github_repo": "owner/repository",
  "source_sync": {
    "remote": "origin",
    "branches": ["main", "preview"],
    "default_branch": "main"
  }
}
```

The repository must already exist on the worker. Its configured `origin` fetch
URL must identify exactly the enrolled GitHub repository, using credential-free
HTTPS or GitHub SSH syntax. A worker may enroll a different existing remote name;
the controller sends a repository identity and branch, never a URL or command.
Existing local Git authentication remains responsible for access. Kordlet does
not extract, copy or insert GitHub credentials, change global Git configuration,
or bypass host-key checks.

When synchronization is enabled, the card's selected target branch also becomes
its planning source. The branch must be in the controller and worker allowlists.
A card without a target uses the trusted default, or the sole enrolled branch.
Multiple allowed branches require an explicit default or card selection. The
run and its jobs retain this selection as `source_context`. Changing it after
planning requires returning the card to To do and creating a new plan.

Before preparing a workspace, the worker fetches only that branch into
`refs/kordlet/source/*`. It does not checkout, reset, stash or overwrite the
primary working tree or its branch. The planner starts at the actual fetched
commit, even when that worker's primary HEAD points elsewhere. The accepted
planner's commit is then pinned for implementation, tests, review and publication.

Another worker missing that commit fetches the same allowed branch using its
own existing Git access. A shallow clone obtains the allowed branch's complete
history. The pinned commit must be an ancestor of the fetched branch; branch
advancement never replaces it. Missing or unrelated commits, force-pushed
histories, a changed remote, failed authentication, or removed enrollment fail
closed before an agent worktree is created. Kordlet never fetches an arbitrary
model-supplied SHA, remote, refspec or shell command to resolve the mismatch.
Dependency bundles are imported only after the pinned base is available.

Every participating worker therefore needs read access to the enrolled source
repository. A worker without that access cannot repair its missing base and the
normal failure/recovery policy applies. Enrollment does not grant push, merge
or deployment authorization. Those remain separate trusted project policies.

Projects without `source_sync` retain their existing local `base_ref`/HEAD
behavior and perform no source fetch. For these legacy projects, a target branch
continues to describe the publication destination. Offline acceptance fixtures
do not need synchronization and remain unchanged.

The offline tests exercise real Git fetches, shallow history, ancestry and
worktrees against local repository fixtures; only GitHub remote identity is
stubbed. No GitHub credentials or model calls are used.

Git behavior is based on the official [fetch](https://git-scm.com/docs/git-fetch),
[ref format](https://git-scm.com/docs/git-check-ref-format), and
[ancestry](https://git-scm.com/docs/git-merge-base) documentation.
