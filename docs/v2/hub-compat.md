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
   are renamed into place; on shares that do not support a full sync, a plain sync is used.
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
machine back. From H4, exclusive verbs fail closed with exit 3 when the controller is unreachable, which sessions
already handle by continuing independent work; append-only verbs fall back to the share and are imported later.

## Rules that do not change

Hub tasks stay read-only cards managed by their original session, and tasks Kordlet created are never taken in
again. Kordlet never edits another agent's registration, never wakes a conversation, never writes hub files on
another agent's behalf, never touches a machine's launcher or global instructions, and never releases a stale lock
or removes a leftover folder without an owner-approved action that writes receipts.

The hub files carry no signatures; the format assumes one trusted user on a private share. After H4 every verb
reaches the controller under the calling machine's own token, so writes are attributed.
