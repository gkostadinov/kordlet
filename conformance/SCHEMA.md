# Conformance scenarios

A conformance scenario is a black-box description of one guarantee of the controller and worker. The same scenario
runs against the Python v1 package (the oracle) and, later, against the Rust controller and worker. The runner lives
in `crates/kordlet-testkit` (`scenario.rs`); this file is the reference for authors.

```
cargo xtask conformance --sut python --area core              # run one area against v1
cargo xtask conformance --sut python --area core --filter lease --keep
cargo xtask conformance --in-scope                            # what `cargo xtask ci` runs
cargo xtask conformance --pure recovery                       # differential property tests of one policy
cargo xtask conformance --sut rust-controller --area pipeline --drill flip [--seed <n>] [--flags <a,b>]
cargo xtask conformance --sut rust --area leases --drill handback [--seed <n>]   # with Rust workers
```

`--keep` keeps each scenario's working directory (the system under test's configuration, data, logs, fixture
repositories and fake CLI logs) and prints where it is. `--jobs <n>` runs that many scenarios at the same time.

## Layout

| Path | What it holds |
|---|---|
| `scenarios/<area>/<name>.toml` | One scenario; `name` equals the file stem and `area` the directory |
| `inventory/<area>.toml` | The v1 test functions the area draws from, each with the scenarios that cover it or the area that converts it |
| `python/sut_shim.py` | Runs v1's controller or worker, unmodified, on the shared clock |
| `python/pure_shim.py` | Calls one of v1's pure policy functions on JSON input, for the differential tests |

The areas are those of the build plan: `core leases pipeline recovery scheduler board publication ci destination
environments brainstorm answers projects management auth http brain live hub_intake history portability worker
worktrees deps runtime adapters evidence private_history release services hub_bridge`.

## A scenario

```toml
name = "lease-expiry-moves-work-and-fences-the-old-token"
area = "core"
description = "What the scenario shows, in plain sentences."
guarantees = [1]                       # ranked critical guarantees (1 to 17) it protects
covers = ["tests/test_failover.py::test_read_only_expiry_moves_to_another_worker_and_fences_old_lease"]
forbidden_strings = ["CANARY..."]      # optional canaries, at least 8 characters each
memory_steps = [1, 14]                 # optional: steps that rely on state v1 keeps only in memory

[fixture.projects.demo]                # v1 project configuration, verbatim
authorization = "Local fixture only"
allowed_harnesses = ["codex", "claude"]

[[fixture.workers]]
id = "worker-a"
projects = ["demo"]

[[step]]
path = "/api/v1/runs"
body = { project = "demo", idea = "Implement feature", idempotency_key = "request" }
save = { run = "/id" }

[[expect]]
get = "/api/v1/runs/${run}"
pointer = "/status"
equals = "planning"
```

`covers` names the v1 tests whose behaviour the scenario checks (`tests/<file>.py::<test>`). When no v1 test checks a
behaviour directly, an entry may name the v1 function instead (`swarmhub/<file>.py::<function>`); only `tests/`
entries are inventoried.

## Fixture

| Key | Meaning |
|---|---|
| `[fixture.controller]` | Extra controller configuration keys, merged into the generated configuration (for example `router`, `worker_projects`) |
| `[fixture.projects.<id>]` | v1 project configuration |
| `[[fixture.workers]]` | `id`; `kind` (`scripted`, the default, or `process`); `machine` (defaults to the id); `harnesses` (default both); `projects`; `capacity` (default 1); `register` (scripted workers register before the first step unless false); `extra` (more registration fields, or worker configuration keys for a process worker) |
| `[[fixture.brains]]` | A brain credential: `name`, `scopes`, `projects` |
| `[[fixture.repos]]` | A Git repository: `name`, `branch` (default `main`), `files` (path to content of the first commit), `commits` (further commits). A bare origin is created beside it. A process worker enrolls the project of the same name at this checkout |

Credentials are generated per scenario. The runner plays every **scripted** worker itself through the worker protocol.
A **process** worker is a real worker process of the system under test; its harness binaries are the fake CLIs, and its
projects point at the fixture repositories.

## Provider scripts

A `[[provider_script]]` entry is one recorded provider turn that the fake CLI of a process worker replays:

| Key | Meaning |
|---|---|
| `cli` | `claude` or `codex` |
| `stage` | Informational |
| `when_stdin`, `when_argv` | The turn is chosen when standard input (or, for the Codex app server, the turn input) contains every string, and the arguments contain every string. The first matching turn with uses left wins, so list the more specific turns first |
| `expect_argv`, `forbid_argv`, `expect_stdin`, `forbid_stdin` | Assertions on what the CLI received. A violation, or a run that no turn matches, fails the scenario |
| `lines` | The recorded wire transcript (Claude stream-json, Codex `exec --json`, or Codex app-server notifications), written to standard output. `${session_id}` and `${cwd}` are replaced |
| `write_files` | Files written into the working directory before the transcript |
| `stderr`, `exit_code`, `delay_ms` (a wait before the last line), `times` (uses, 0 for unlimited) | |
| `pad_bytes` | Filler characters inserted after the first `"text":"` of the last line, for a line too long to write inline |
| `report_env` | Variable names; the run records in the fake's log which of them were set, with their values |
| `vars` | `true`: `${name}` in `lines` takes the scenario variable's value as it is when the CLI runs (after each step the turn is written again with the variables known then), for an answer that must name something the run created, such as a forge read that names the run's source branch. Names not known yet, and the fake's own `${session_id}` and `${cwd}`, stay as written |
| `on_request` | `[[provider_script.on_request]]` entries of a stateful session: `method` (a Codex app-server method such as `turn/interrupt`, `turn/steer`, `thread/start` or a rate-limit read; or a Claude control request subtype such as `interrupt` or `remote_control`), `result` or `error`, and `notify` lines written after the answer. A run whose arguments match the turn's `when_argv` takes them, each once, in order, before the default answer |

The fake Claude CLI's `--help` lacks the stream-json input flags, and process workers enroll their harnesses with
`transport = "exec"`, so v1 drives one process per turn. The fake Codex CLI offers `app-server` only when a turn names
`app-server` in `when_argv`.

`[provider_help.<cli>]` adds `lines` to a fake's help (Claude's `--help`, Codex's `exec --help`) and, for Codex,
`features` that `codex features list` prints as `name stable true`. With the stream-json input flags in its help
(`--input-format`, `--replay-user-messages`, `--session-id`) and a harness enrolled with `transport = "auto"`, the
fake Claude CLI runs a whole session per process: each user message on standard input picks and replays a turn
(echoed back with `isReplay` under `--replay-user-messages`), and each control request takes its `on_request` answer.

A fake's runs are readable as a JSON array with `get = "fake:<cli>"` in an `[[expect]]` or a `wait`: each run has
`argv`, `cwd`, `turn`, `stdin_bytes`, `violations` and, for `report_env`, `env`. `len = 0` asserts the CLI never ran.

## Router scripts

A `[[router_script]]` entry starts the fake external router and is one answer, in order (the last answer repeats).
`${router_url}` is its endpoint, for `[fixture.controller] router = { enabled = true, endpoint = "${router_url}" }`.

| `answer` | Reply |
|---|---|
| `choice` | A typed choice of candidate `choice` (by position in the request's sorted candidate keys) with `probability` (default 0.9) |
| `low_confidence` | A choice with a nearly uniform distribution |
| `delay` | A choice after `delay_ms` |
| `error` | HTTP `status` (default 500) |
| `malformed` | A truncated body |

## Steps

Each `[[step]]` has exactly one action.

| Action | Keys |
|---|---|
| HTTP request | `path`; `method` (default `POST` with a body, else `GET`); `as` (`admin`, the default; `worker:<id>`; `brain:<name>`; `none`; or `bearer:<token>`); `body` or `raw_body`; `headers`; `status` (expected, default 200); `expect` (assertions on the response); `save` (variable to JSON pointer); `id` (so `[[expect]]` can refer to the response) |
| `advance_clock = "95s"` | Moves the shared clock (`ms`, `s`, `m`, `h`, `d`, combinable: `1h30m`). `keep_fresh = ["<id>"]` names scripted workers that keep polling meanwhile: the clock then moves in steps of at most 30 s and each of them heartbeats after every step, so a background tick never sees them as gone |
| `tick = true` | Runs one controller tick now (v1 also ticks every two seconds of real time) |
| `kill_worker = "<id>"` | Kills a process worker; a scripted worker stops heartbeating (requests made as it still work, for late-call checks) |
| `restart_controller = true` | Stops the controller and starts it again on the same data and address |
| `move_destination = { repo, branch, files, message, save_head }` | Commits on a branch of a fixture repository's origin, as another contributor would |
| `wait = { get, as, timeout, until = [...] }` | Polls a GET (every 200 ms, default timeout 60 s) until every assertion holds; for process workers, which run in real time |

### The clock rule

Every system under test reads one clock: the file named by `KORDLET_TEST_CLOCK_FILE`, which holds one decimal integer,
the offset from the real wall clock in microseconds. The runner writes it; v1's `time.time` and the `datetime.now` its
modules use read it through the shim.

The clock jumps freely only while no lease is live (a running step whose lease has not ended and whose worker was not
killed). Otherwise it advances in steps of at most 30 s and a heartbeat is driven between steps: the runner heartbeats
for scripted workers, and waits for a process worker's own heartbeat. One `advance_clock` may cover at most 10 minutes
over a live lease; a longer jump fails with a message that names the lease. Complete the step or `kill_worker` first.

## Assertions

An assertion has a `pointer` and one or more checks: `equals`, `not_equals`, `exists` (`false` also matches `null`),
`contains` (substring, array element, or object subset), `not_contains`, `len`, `one_of`, `gte`, `lte`, `starts_with`.
TOML has no `null`: write `exists = false`.

Pointers are RFC 6901 with two extensions. `*` selects every element of an array (or value of an object), and
`[key=value]` selects the array elements whose `key` field equals `value` as text. After a selection, a number (or
`-1`, the last) picks one element and any other segment maps over all of them:

```
/jobs/*/stage                          ["plan", "implement", "test"]
/jobs/[stage=implement]/0/attempt      the first implementation step's attempt
/jobs/[stage=implement]/*/attempt      every implementation step's attempt
/events/[kind=route.selected]          the matching events (use `len`)
```

A final `[[expect]]` checks either the response a step saved (`step = "<id>"`) or a GET made after the last step
(`get`, with optional `as` and `status`).

## Variables

`${name}` in a path, body, header or expected value is replaced by a variable. A string that is exactly one variable
takes the variable's JSON value; otherwise the variable is inserted as text. `$${` is a literal `${`. Built in:
`python`, `workdir`, `base_url`, `repo.<name>`, `origin.<name>`, `head.<name>` (the first head of a fixture
repository) and `router_url`; `save` adds more (`save = { whole = "" }` saves the whole response).

## Forbidden strings

After the last step the runner reads the snapshot, every run, the events, the board and the live view, and then
looks for every forbidden string in every response the scenario received and in every file of the controller's
state directories. A report names the string by its position only.

## The differential harness

`kordlet_testkit::pyfunc::differential(function, strategy, rust_fn)` sends every proptest-generated request to v1's
function through `python/pure_shim.py` and to the Rust port, and requires equal decisions: `{"value": ...}`, or
`{"raises": "<exception class>"}`. Requests are `{"args": [...], "kwargs": {...}}`, or an adapter's fields for v1
functions that need a controller (`controller.eligible`, `ci_recovery.validate_destination`,
`ci_recovery.caught_up_mechanically` take `state`, `now`, `run_id`, `job_id` and, for validation, `result`).
`KORDLET_PYFUNC_CASES` sets the number of cases (default 64).

## Systems under test

| `--sut` | Controller | Worker |
|---|---|---|
| `python` | v1 | v1 |
| `rust-controller` | Rust | v1 |
| `rust-worker` | v1 | Rust |
| `rust` | Rust | Rust |

The Python system under test needs `python3` (or `KORDLET_PYTHON`) and `git` on the path.

`conformance/matrix.toml` says which areas each system runs and which scenarios it skips: a `[[flagged-difference]]`
(v1's behaviour is the defect), an `[[open-gap]]` (a known parity defect), a `[[flag-difference]]` (skipped while the
named flag is on) and a `[[flag-only]]` (a behaviour that exists only behind flags: it runs only against a system with
the Rust controller, or the `systems` it names, and only with every one of its `flags` on, as in
`cargo xtask conformance --sut rust-controller --area publication --flags effect_reconcile,waits_stops`).

## Drills

`--drill flip` and `--drill handback` run every selected scenario across an authority move (`ARCHITECTURE.md` 11.5,
"Drills"); they run with `--sut rust-controller` (the process workers are v1's Python worker) or `--sut rust` (they
are the Rust worker, `kordlet worker run`), and combine with `--flags`, `--filter`, `--jobs` and `--keep`. With
`--sut rust` the runner starts the Rust workers itself against the first controller, with that controller's
credentials and clock file; they keep running across the move and speak the v1 protocol with capacity 1 on both
sides, which is how a handback after M3 leaves them. A flip with Rust workers is the re-flip after such a handback.

| Drill | Starts on | Moves with | Finishes on |
|---|---|---|---|
| `flip` | v1's controller | `kordlet admin flip --exec-hooks` (its `stop_v1`, `start_v1` and `bind_rust` hooks call back into the runner) | the Rust controller, on v1's port and imported data |
| `handback` | the Rust controller, holding authority | pause, stop, `kordlet admin handback --install-to <v1 data dir>` | v1's controller, on the installed mirror and the same port |

A handback drill's Rust controller starts as a flipped one: before its first start the runner journals what the
flip's acquire step does (`system.authority_acquired`, epoch 1, by `admin:flip`), so the services that run only under
authority run, and the handback releases that epoch and runs the mirror maps' `at_handback` of every flag that is on.
Before either move the runner waits (up to 60 s) until every process worker that still runs has registered with the
first controller, as a fleet has before an owner moves authority: v1's worker registers once and exits when that
finds no controller, which its service restarts in production but the runner does not.

The move happens at one step boundary: before step `i` for `i` in `1..=steps`, or after the last step, before the
final expectations. The boundary comes from the seed and the scenario's name, so one seed moves different scenarios
at different steps and replays exactly. `--seed <n>` sets it; without one the run draws a seed from the clock and
prints it. Every scenario prints the boundary chosen, and a failed one adds a line with the procedure's notes and the
command that replays it. The process workers keep running across the move, and the two controllers share one clock.
Both procedures pause the controller (v1 records `controller.paused` and `controller.resumed` events); the runner
resumes it afterwards unless the scenario had paused it itself. A boundary where a job is in its publication or
deploy critical section (a merge or deploy step runs) is passed over, because the flip waits for such a job, the
handback refuses while one runs, and a scripted worker cannot finish it while the runner waits; the move happens at
the next boundary without one, and the report says so. A drill skips every `[[flag-only]]` scenario and reports it:
part of each drilled scenario runs on v1's controller, which has none of their behaviours. A scenario whose
steps rely on state v1's controller keeps only in memory (its authentication rate windows, which any restart of
either controller clears) names them with `memory_steps = [first, last]`; a boundary before any step from `first + 1`
to `last` moves to the one before step `last + 1`.

The runner reads `KORDLET_CONFORMANCE_DRILL` (`flip` or `handback`) and `KORDLET_CONFORMANCE_DRILL_SEED`, which
`cargo xtask conformance` sets.
