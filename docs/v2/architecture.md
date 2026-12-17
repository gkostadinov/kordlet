# Architecture

Kordlet runs human-authorized coding and operations work across your machines and agent harnesses. You describe
the work as a card; a single controller decides what runs where, workers run agent sessions and trusted commands
on enrolled machines, and every change of state is written to an append-only journal. This page describes the Rust
core (v2), which replaced v1's Python controller; [migration](migration.md) moves a v1 installation over.

## Processes

| Role | Runs on | Does |
|---|---|---|
| `kordlet controller` | one machine | The single writer: the journal and its projections, the scheduler, recovery, landing trains, timers, approvals and permits, accounts and quota, memory, the HTTP API, the stream and MCP over HTTP. |
| `kordlet worker` | every machine that does work | Leases steps from the controller, runs agent sessions and trusted commands in per-run worktrees, streams progress and token deltas, and reports results. |
| `kordlet fx` | the controller's host | Custody: the keys that sign permits and releases, and metered provider keys. It runs as its own OS user when custody isolation is in place. |
| `kordlet sentinel` | another always-on machine | Pages you when the controller goes silent. |
| `kordlet run-current` | every machine | Supervises the installed version of a role and commits or reverts an update. |
| clients | anywhere | The web client at `/app/`, the mobile app, the owner CLI (`kordlet status`, `ask`, `tail`, `steer`, `card`, ...), MCP clients through `kordlet mcp`, and the hub verbs (`kordlet hub`). |

## The core loop

1. A card is created (web, mobile, CLI, MCP, or an imported hub task). It names a project and what to do.
2. The scheduler plans its run: plan, implement, test, review, and the landing steps the project allows. Each step
   is offered to the machines and accounts that can do it, by lane and slot, with quota headroom checked before
   dispatch.
3. A worker leases the step. The lease is fenced: a step that loses its lease cannot report a result.
4. The worker runs the agent session in a workspace sandbox (or under an explicit bypass enrollment), streams its
   transcript, and runs trusted test commands from the project profile, never from model output.
5. Review and tests gate landing. The landing train per target integrates, verifies and merges one entry at a time.
6. Every stop has one cause and one action. A recoverable stop recovers on its own within its budget; anything
   that needs you appears in the inbox with one sentence and one button.

## The journal

Every change is an event in a SQLite journal on the controller's local disk:

- **One writer.** Commands are decided by pure functions over the current state and committed in one transaction
  with their events. Nothing else writes.
- **Hash chained, with a signed head.** Each event carries the hash of the one before it, and the head is signed
  with a key from the secret store, so a replaced or edited journal is noticed. An event can be redacted (its
  payload replaced by a tombstone) without breaking the chain.
- **Projections.** Entity documents, indexes and the read models of the API are projections of the journal. They can
  be rebuilt from it (`kordlet admin rebuild`).
- **Idempotent ingress.** Every mutation carries an idempotency key; a retry answers what the first attempt did.

The controller's data directory holds the journal, `transcript.db` (agent transcripts) and `memory.db` (facts,
episodes, notes and the repository atlas). It must be on local private storage, never on a network share.

## Crates

The workspace is one dependency order; `cargo xtask check-boundaries` rejects any other edge:

```
types  domain  proc  journal  net  hub  secrets  kit  exec  targets  sim  memory  eval
controller  worker  api  compat-v1  cli          (testkit: a dev-dependency only)
```

- `kordlet-types` and `kordlet-domain` do no I/O and read no clock: the decisions are pure and replayable.
- Only `kordlet-net` opens sockets, and every side effect needs a `LiveGrant` issued in a role's entry point, so a
  test or a dry run cannot reach the network by accident.
- Only `kordlet-journal` opens SQLite connections; only `kordlet-proc` and `kordlet-secrets` contain `unsafe`.
- `kordlet-sim` runs the scheduler and recovery deterministically, for tests and for replaying a recorded journal
  against a candidate policy (`kordlet admin replay`).

## Memory

Memory holds what Kordlet has learned, with evidence: facts with trust (owner-stated, verified, model-inferred,
untrusted source), scope (global, project, machine, target, task) and two time axes (when Kordlet believed it,
when it held). A fact needs evidence that exists and hashes to its recorded value. Sessions read memory only within
their scope; another project's memory needs a grant bound to the digest of what it allows. A session can leave a
note, which consolidation may turn into a candidate fact; a note is never a fact by itself.

## Self-improvement

The kit (prompts, skills, hooks, routing tables, policies) changes only through an evaluation gate: candidates are
evaluated on a time-forward corpus with hidden oracles run after the candidate's sandbox is gone, accepted by a
lexicographic rule, served to a canary share, and rolled back automatically on regression. Safety surfaces are
frozen and outside what the loop may change. Learning starts in `observe` mode.

One rule of the gate, G4, is a fixed regression set from incidents (`conformance/incidents.toml`, frozen and
versioned) that must pass whatever else a candidate gains. Where a kit file decides the outcome, the incident is a
case the gate re-decides on every candidate's kit with the controller's own code, for nothing (no model call, no
replay): a candidate that fails one is failed before any replay, and the decision names the incident. Where no kit
file reaches the outcome, the incident is an invariant of the build, held by the tests and scenarios the set names
and not replayed, because a candidate cannot change it; the decision says so rather than counting it as passed.

| Incident | Checked | Held by the build today |
|---|---|---|
| A run that collects zero tests is a failure | Invariant | Partly: a non-zero exit fails the test stage and an oracle that ran no check is unscored; a runner that exits 0 having collected nothing is not caught |
| Exit code 0 with a blocked final message is a failure | Invariant | Partly: every implementation is asked to end with `Status: done` or `Blocked: <what stopped it>` (BLOCKED-REPORT-01), and one that changed nothing and ends blocked, or says so in its last paragraph, fails as `agent_blocked`; a session that changed files and says it was blocked still counts |
| A sandbox denial that produced no edits is a failure | Invariant | Partly: template runs and gate replays refuse an unchanged base; the parity pipeline tests and reviews it |
| An unchanged base is not a completed change | Invariant | Partly: as above |
| Mocked captures are labelled as such | Invariant | Yes: the capture label comes from the project profile, never from a model |
| A moved destination is integrated, not reported as failed | Kit case (recovery ladder) | Yes |
| An uncertain deploy is not replayed | Kit case (recovery ladder) | Yes: no admissible ladder can replay it |

A passing decision says that G4 passed and goes to the canary as it is. The eval role's `waive_g4` (off by default)
lets a pass through only where G4 could not be evaluated on the candidate; it never turns a failed incident into a
pass.

## Interaction

All clients use one contract: `/api/v2` with typed commands, idempotency keys and one resumable event stream. See
[the API](api.md). The `/api/v1` routes, which the hub UI and the phone app use, are served by `kordlet-compat-v1`.
