# Agent-hub v1 compatibility

Some installations coordinate their agent sessions through an agent hub: a directory tree on a shared drive and a
small command-line tool every session calls (register, heartbeat, send, claim, acquire a resource lock, ...).
Kordlet keeps that contract exactly and takes it over in stages, so no session has to change.

## The contract

What sessions depend on: the verbs and their flags, pretty JSON on stdout with exit 0, `{"error", "command"}` on
stderr with exit 2, exit 3 with a fixed "channel unavailable" message after 20 seconds, the identifier grammar, the
`Stage:` first-line convention of tasks, and the on-disk layout. The original implementation is not part of the
contract.

## Three layers

1. **Verb CLI.** `kordlet hub <verb> ...` parses the same flags and prints the same shapes. Additions are optional
   flags only (`--since`, `--cursor`, `--limit`, `--idempotency-key`); errors keep their text and may add keys.
2. **File backend.** A Rust implementation over the same tree with the same primitives (a directory created for
   exclusion, a temporary file renamed into place). It reads through a local advisory index, skips terminal tasks
   on heartbeat, and orders a release so a crash cannot leave an unclaimable task. Files are synced before they
   are renamed into place; on shares that do not support a full sync, a plain sync is used. A rename into place
   that a concurrent replace of the same file got in the way of (the macOS SMB client replaces in steps) is tried
   again, a bounded number of times.
3. **Controller backend.** Verbs become calls to the controller's hub service: registrations, tasks, messages and
   locks are journaled, and locks are leases.

## Stages

| Stage | Change | Source of truth |
|---|---|---|
| H0 | The controller indexes the tree read-only for mission control | The share |
| H1 | The Rust backend passes a differential suite against the original tool on temporary trees | The share |
| H2 | A shim on the share sends read verbs to Rust for enabled machines | The share |
| H3 | All verbs through the Rust file backend | The share |
| H4 | Authority moves to the controller; the share becomes a write-behind mirror that is always a valid tree | The controller's journal |
| H5 | The hub keeps answering while the share is down | The controller's journal |

Stages move one at a time, each after its gate; H2 and H4 also need the owner's go-ahead, because they change a
file every session depends on and where the truth lives. An installation runs at whichever stage it has reached.

The shim keeps a per-machine enable list, so machines move one at a time, and restoring the one file rolls every
machine back. `kordlet hub --shim <file>` prints the shim for a configuration file and writes nothing; putting it on
the share is the owner's step:

```toml
# Every machine id of the hub, and the ones that use kordlet hub.
machines = ["host-a", "worker-1"]
enabled = ["host-a"]
# legacy (the original code), file or controller, per verb class; legacy when left out.
read = "file"
append = "legacy"
exclusive = "legacy"
# Where kordlet is on the machines that run the shim.
kordlet = "/usr/local/bin/kordlet"
```

Controller mode is refused unless every machine is enabled and exclusive verbs are in controller mode too. From H4, exclusive verbs fail closed with exit 3 when the controller is unreachable, which sessions
already handle by continuing independent work; append-only verbs fall back to the share and are imported later.

## The H4 cutover

Turning authority on (`authority = true` in the controller's hub configuration) opens the **adoption window**. While
it is open the share is still the truth: every sync pass adopts the share's exclusive state exactly as it is
(tasks with their state and claim, every resource lock with its holder, stale ones too), follows releases and new
holders made on the share, renews the adopted locks' leases, and the mirror writes no exclusive state (it creates,
writes and removes no claim or lock folder and writes into no task folder that exists on the share). Every
`resources/` entry that is not adopted is named with the reason. Turn authority on while the shim still serves every
verb from the files, so the first, expensive adoption never sits in a verb's path.

The first exclusive verb (claim, task-update, complete, release, resource-acquire, resource-release) that reaches the
controller starts a **grace period** of 60 seconds, longer than a client's 20-second bound and the share's cache, so a
file-mode call started before the shim switched lands first and is adopted. Exclusive verbs answer exit 3 during the
grace period. After it, the next exclusive verb runs one final adoption (bounded to 10 seconds; only the locks, the
state and claim of open tasks, new tasks and the caller's registration are read again) and closes the window for good
(`hub.adoption_closed`), unless a file-mode write is still in progress: a `.mutation` lock on a task that is not
finished, a claim folder without its record, or a lock folder without `owner.json`, younger than two minutes. Then
the verb answers exit 3 and the window stays open. Older ones are leftovers of interrupted clients: they are
reported, never waited for, and never removed.

After the window closed, a claim or lock folder the mirror wrote that disappears from the share is taken in as a
release made there; the mirror never creates it again.

### Rolling back from H4 to H3

1. Switch every machine's shim back to file mode, so no verb reaches the controller.
2. Let one sync pass run (or wait 30 seconds) so the mirror writes the last records.
3. Check that a further pass reports nothing written and no conflicts: the share then holds what the journal holds.
4. Reopen the adoption window: `kordlet admin hub-reopen-adoption --reason "<why>"` (the owner only; it journals
   `hub.adoption_reopened`). If H4 is turned on again later, the share's state is adopted as it is then.
5. Turn authority off (`authority = false`) and restart the controller.

## Rules that do not change

Hub tasks stay read-only cards managed by their original session, and tasks Kordlet created are never taken in
again. Kordlet never edits another agent's registration, never wakes a conversation, never writes hub files on
another agent's behalf, never touches a machine's launcher or global instructions, and never releases a stale lock
or removes a leftover folder without an owner-approved action that writes receipts.

The hub files carry no signatures; the format assumes one trusted user on a private share. After H4 every verb
reaches the controller under the calling machine's own token, so writes are attributed.
