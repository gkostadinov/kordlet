# Migration from v1

The Rust controller takes over from an installation of v1, the Python controller, without stopping the work and
without changing any client. v1's code is no longer in this repository; the installation brings its own. v1's API is
served unchanged by `kordlet-compat-v1`, so the hub UI, the mobile app, v1's workers and its brain bridge keep working
against the Rust controller throughout.

## 1. Sidecar

`kordlet controller --sidecar` runs next to the live v1 controller. It imports v1's database into a journal of its
own, follows v1's changes read-only, and answers the v2 read API. Nothing it does affects v1. Use it to compare the
two: its shadow classes record where v2's decisions would differ from v1's.

## 2. Staging

Rehearse on a copy: `kordlet admin import-v1` into a scratch data directory, start a controller on it, and run the
flip there first.

## 3. Preflight

`kordlet admin preflight` checks that the disk can hold the import, the backups and the journal's growth, and
prints every term with its verdict. A failing preflight stops the flip.

## 4. Flip

`kordlet admin flip` moves authority from v1 to the Rust controller in eight steps, as a resumable state machine
with its own record in the data directory:

1. **Preflight**: the disk preflight, and the pinned v1 tree kept for a handback.
2. **Pause** v1 and wait for its running jobs. Publication and deploy jobs in their critical section are always
   waited for; any other job still running at the bound is carried across with its lease.
3. **Stop** the Python controller and confirm it exited.
4. **Import** to the end, check the stopped database's integrity, and compare its manifest with the journal.
5. **Mirror**: a copy of the stopped database, made with SQLite's backup API, that the handback path keeps current.
6. **Acquire** authority in the journal.
7. **Bind**: the Rust controller takes v1's addresses under its own service, started through the service manager;
   the old service definition is disabled, not edited.
8. **Read-only**: v1's original database is made read-only, so a Python controller started on it by accident fails
   loudly.

A failure in steps 1 or 2 resumes v1. A failure in steps 3 to 5 aborts and starts the Python controller again on its
untouched database, inside the lease window. After step 6 nothing aborts: a failed step is reported and a second
run resumes from it. `kordlet admin handback` gives authority back to v1 while the window is open.

## 5. Workers, one machine at a time

`kordlet worker import-v1` translates a v1 worker configuration and lists the environment variables it will stop
passing to agents (provider keys and other key-shaped names). Then `kordlet service switch --from <old> --to <new>`
starts the new worker, waits for its health commit, and disables the old service; on failure the old one stays.
Each machine runs one real card and a quiet period before the next moves.

## 6. Flags

With no flags the Rust controller behaves as v1. The behaviours that differ (time ledger, waits and stops,
recovery ladders, landing trains, slots, the stall watchdog, ...) are turned on one at a time, each after its
handback drill on staging.

## 7. Closing the window

When everything has moved, the compatibility window closes: the v1 tree and database are archived outside the
repository, the facade and its aliases are removed, lease tokens are hashed everywhere, and retention starts.

Closing is the owner's decision and cannot be undone. `kordlet admin compat close --reason <text> --backup <dir>`
asks the running controller over its admin socket and, by default, only previews: it prints every precondition with
what it found and what closing would change, and writes nothing. The preconditions are:

- the controller holds the write authority (not a sidecar, not a journal handed back);
- the window is not closed already;
- no worker without the Rust worker's capability (a v1-protocol Python worker) was seen in the last 14 days;
- the last flag change, or the flip when no flag changed since, is at least 14 days old;
- `<dir>` is a backup of this controller (`kordlet admin backup --output <dir>`) that verifies against its manifest,
  whose chain head is an event of this journal, and that is at most 24 hours old.

With `--confirm` and every precondition holding, the first run asks the owner for a tier 3 approval and stops. Only
the owner can accept it, with a passkey, on the web or mobile app; an agent can ask but never decide. Running the same
command with the same reason within 15 minutes of the acceptance then journals `system.compat_window_closed` and sets
`compat_window_open` to `false` in one transaction, spending the approval. From then on retention prunes, build mode
ends, the v1 mirror is no longer rebuilt, `kordlet admin handback` is refused, and the plaintext lease-token vault is
wiped while the v1 claim route stops writing to it. The `/api/v1` routes stay: the hub UI, the phone app and the
workers use them.

Transcripts stay in full after the close too, unless the owner sets `[retention] transcripts =
"compact_after_days:<n>"` in `kordlet.toml`. Then the controller compacts, in bounded passes, the entries of runs that
finished at least `n` days ago into gzip JSONL blobs of the content store. It never compacts an open run or a run an
eval case references (it reads them from the eval plane's store named by `KORDLET_EVAL_DIR`, and compacts nothing when
it cannot), and puts a run back in full when an eval case comes to reference it. Every transcript reader shows
compacted entries as before, and each blob is journaled as a `system.transcript_compaction` event.

## Agent hub

The agent hub moves on its own schedule; see [hub compatibility](hub-compat.md).
