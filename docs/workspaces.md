# Source workspace location and trusted command adapters

Worker credentials, receipts, locks and telemetry belong in the private
`state_dir`. Agent source checkouts may use a separate enrolled directory:

```json
{
  "state_dir": "/private/path/kordlet/state",
  "worktree_dir": "/path/to/Development/KordletWorktrees"
}
```

`worktree_dir` is optional; its default remains `state_dir/worktrees`. Relative
configuration paths resolve beside the worker JSON. Each job still receives its
own project/run/attempt directory and Git branch. Existing interrupted checkouts
are retained, and retries receive a separate attempt directory.

The worker removes its finished job checkouts `job_worktree_retention_hours`
(default 72, `0` removes them when the job ends) after the job, with
`git worktree remove`. The job's `codex/swarm-…` branch stays in the enrolled
repository. A checkout with uncommitted changes (an interrupted, cancelled or
failed job), or one not on this worker's job branch, is kept for inspection and
never retried; delete it yourself with `git worktree remove --force` when done.
Installed dependencies (`node_modules`, `.kordlet-dependencies`) never count as
changes. Checkouts made by an older worker count from their creation and go a
day after the window.

Once the controller says a run can no longer continue (its card is done or in
Trash, the run completed or was cancelled, or the card has a newer run), the
worker's cleanup (`[cleanup]`, on by default, every 20 minutes) removes what the
run left: its job and warm card checkouts with their build output, their lock
files and run directory, and the attempt branches in the project's mirror that
the enrolled repository already has. A kept checkout's uncommitted work is saved
first as a binary patch under `state_dir/ended-run-work/<project>/<run>/` (with
a `.json` naming the commit it applies to), kept 30 days. A checkout holding a
repository of its own (a submodule's checkout, a clone, tracked, untracked or
ignored) is kept whole. One whose patch would pass 64 MiB stays listed and loses
only its build output: a `target` directory Cargo tagged as a cache, other
directories tagged so, and installed dependencies (`node_modules`,
`.kordlet-dependencies`); other ignored files such as a local `.env` stay. A
kept checkout is looked at again after a day, or sooner when its Git index,
`HEAD` or top-level listing changed. When
saving fails for another reason (a full disk, a timeout), everything stays and
the next pass tries again. A checkout a running step holds, or let go of in the
last ten minutes, and one whose attempt branch is not in the enrolled repository
yet, are never removed. Leftovers of runs the controller says it does not know
go two weeks after their last use; a pass the controller did not answer removes
nothing at all. `[cleanup.card_target]` keeps the projects' shared Test build
directory under a budget; see `examples/worker.example.toml`.

For Windows, place both the enrolled project clone (`projects.<id>.root`) and
`worktree_dir` under a normal Development folder that the existing Codex sandbox
can access. Git worktrees use their primary clone's Git metadata, so relocating
only the worktree cannot fix inaccessible primary metadata. Kordlet creates an
explicit source directory with inherited parent permissions, while private
state directories retain their restricted permissions. It does not change an
existing directory's ACL or alter the harness's `workspace-write` sandbox.
Python 3.13 and later give Windows `mkdir(mode=0o700)` a restricted ACL; this mode
is intentionally used for private state and avoided for explicitly relocated
source directories. See [Python's directory permissions](https://docs.python.org/3/library/os.html#os.mkdir).

Use named adapters when a trusted command lives outside the source checkout.
The controller and worker both enroll the same portable logical command:

```json
{
  "test_commands": [["@adapter:project-install"]],
  "evidence_commands": [["@adapter:project-capture"]]
}
```

Only the worker's private project configuration maps names to executable argv:

```json
{
  "command_adapters": {
    "project-install": ["@python", "/private/path/adapters/install.py"],
    "project-capture": ["@python", "/private/path/adapters/capture.py"]
  }
}
```

The names are bounded identifiers. Each logical adapter command contains exactly
one argument; task-supplied parameters and recursive adapters are rejected.
`@python` resolves to the worker's own interpreter, including inside the local
mapping. Fixed local argv execute without a shell. Controller-supplied mappings
are ignored, and test/deploy/merge logical argv must still exactly match local
enrollment. Receipts retain the logical command, making machine-specific private
paths unnecessary in the controller's command evidence. Adapter scripts should
use absolute local paths and read trusted worker context from their environment.
This avoids fragile relative paths when source worktrees move.
