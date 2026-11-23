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

## H5: the hub keeps answering while the share is down

At H4 the controller can answer every verb from its journal, but no session can reach it without the share: each
machine's local launcher runs the share's `bin/agent_hub.py` (directly, or over ssh through a gateway), so with the
share down every verb fails before it starts. H5 replaces the local launcher, one machine at a time.

### What changes

* **The local launcher.** `kordlet hub --launcher <file>` prints a standard-library Python launcher and writes
  nothing. It reads the machine's existing `agent-hub-config.json` (`machine`, `transport`, `root`, `gateway`, `ssh`)
  unchanged and sends each verb first to `kordlet hub` in controller mode: on the machine itself, or on the ssh
  gateway for a machine that reaches the hub through one. Only when that call did nothing (`kordlet hub` exited 75: no
  controller configured, the controller unreachable or refusing before it ran anything; or kordlet missing, on the
  gateway the remote shell's exit 127 or 126 for a kordlet missing or not executable there) does a
  read or append verb run the share's entry point as at H4, and only when the share is there (its entry point and
  `channel.json` are files, probed in a child process so a hung mount cannot hang the session). An exclusive verb,
  or one the launcher cannot classify, then exits 3. Any other answer of `kordlet hub` is the answer: no verb is run
  twice. The whole call keeps the 20-second bound and the exact messages sessions know; a child still running at the
  bound is killed. The private `transcripts` verb is passed to the local transcript client exactly as before. The
  launcher writes nothing anywhere, so no verb can leave a local queue.
* **Appends with the share down** go to the controller, which journals them; the mirror writes them out when the
  share returns. With the controller down as well, every verb answers exit 3 with the channel's "unavailable"
  message: the H4 fallback to the share has nowhere to write, and nothing is kept locally to replay.
* **The controller.** Verbs never touch the share once the adoption window is closed. A sync pass that finds the
  share unavailable (`channel.json` cannot be read, an operation does not answer, or the share goes away during the
  pass) stops without importing or writing anything; passes then back off from 5 seconds, doubling to 2 minutes
  (verbs do not shorten the wait), and the outage is journaled as `hub.unavailable` (at the first failure and at each
  doubling of the count) and its end as `hub.available`. The first pass after the share returns mirrors everything
  the journal gained, releases included.
* **The mirror and reverse sync** never take a share that is down for releases: a missing claim or lock folder counts
  as released only when the channel marker and the folder that held it (`resources/`, the task's folder) are still
  there after the scan. The mirror never creates the root and creates other folders one level at a time while the
  marker is there, so an unmount during a pass cannot leave a tree on the local disk where the share was mounted.

`protocol` and the host of `register` answer from `AGENTS.md` and `machines.json` as the controller last read them.
The adoption window must be closed (it closes with the first exclusive verb after the cutover): while it is open an
exclusive verb needs the share and answers exit 3 without it.

The gate: `cargo xtask ci` green, which runs the launcher's tests against stand-ins, the controller rehearsal on
temporary trees (`crates/kordlet-controller/tests/h5_hub_share_down.rs`: every verb class answered with the share
renamed away, made unreadable or missing `resources/`; nothing released or written where it was; the mirror caught
up and read back through the file backend, and through the reference CLI when `KORDLET_HUB_V1_REFERENCE` names it)
and the end-to-end test with the binary and a controller process (`crates/kordlet-cli/tests/h5_local_launcher.rs`).

### Installing the launcher (the owner, per machine)

The launcher replaces one file every session on that machine runs, so the owner installs it, one machine at a time.
For each machine:

1. Make sure `kordlet hub` in controller mode answers where the launcher will run it. On a machine with kordlet, its
   hub configuration (`~/.config/kordlet/hub.toml`, or the file named below) holds `controller_url` and `token_file`
   (an owner-only file with that machine's worker token). For a machine whose transport is `ssh`, the same holds on
   its gateway, whose token then sends the verbs, as the share's shim does today. Check it with the machine's id and
   root as in `agent-hub-config.json`; it should print the agents:

   ```sh
   KORDLET_HUB_BACKEND=controller kordlet hub --root <root> --machine <machine> agents
   ```

2. Write the launcher's configuration, for example `~/.config/kordlet/launcher.toml`. On a machine that runs kordlet
   itself:

   ```toml
   # The absolute path of kordlet where it runs.
   kordlet = "/usr/local/bin/kordlet"
   # Only when kordlet hub should read another hub configuration than ~/.config/kordlet/hub.toml.
   # hub_config = "/path/to/hub.toml"
   ```

   On a machine that reaches the hub through its ssh gateway (`transport` is `ssh`), the paths are the gateway's:

   ```toml
   kordlet = "/usr/local/bin/kordlet"
   via = "gateway"
   hub_config = "/home/<gateway user>/.config/kordlet/hub.toml"
   ```

3. Render it next to the current launcher, keep a copy of the current one, and put the new one in its place. The
   configuration file beside it stays as it is:

   ```sh
   kordlet hub --launcher ~/.config/kordlet/launcher.toml > ~/.codex/agent-hub.py.h5
   cp -p ~/.codex/agent-hub.py ~/.codex/agent-hub.pre-h5.py
   chmod 700 ~/.codex/agent-hub.py.h5
   mv ~/.codex/agent-hub.py.h5 ~/.codex/agent-hub.py
   ```

4. Check it as a session would: `python3 ~/.codex/agent-hub.py agents` prints the same agents as before. A session's
   next `heartbeat` is then journaled by the controller as a `hub.applied` event naming this machine.

Kordlet's own workers call their machine's launcher, so they keep answering with the share down too once it is in
place.

### Rolling back from H5 to H4

On each machine, put the copy kept in step 3 (`agent-hub.pre-h5.py` in the same folder) back in place of
`agent-hub.py`; the configuration file beside it was never changed. Sessions then reach the share's entry point
again, exactly as at H4. The controller's changes need no rollback: with the share up they behave as at H4, and a
pass that would have failed still fails, only reported and spaced out. Nothing needs to be cleaned up, because the
launcher never wrote anything.

## Rules that do not change

Hub tasks stay read-only cards managed by their original session, and tasks Kordlet created are never taken in
again. Kordlet never edits another agent's registration, never wakes a conversation, never writes hub files on
another agent's behalf, never touches a machine's launcher or global instructions, and never releases a stale lock
or removes a leftover folder without an owner-approved action that writes receipts.

The hub files carry no signatures; the format assumes one trusted user on a private share. After H4 every verb
reaches the controller under the calling machine's own token, so writes are attributed.
