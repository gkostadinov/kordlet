# Conformance scenarios

A conformance scenario is a black-box description of one guarantee of the controller and worker. The scenarios were
written against v1, the Python controller and worker this workspace replaced, which was their oracle until it left the
repository: each scenario's expectations are what v1 did. They run against the Rust controller with Rust workers. The
runner lives in `crates/kordlet-testkit` (`scenario.rs`); this file is the reference for authors.

```
cargo xtask conformance --sut rust --area core                # run one area
cargo xtask conformance --sut rust --area core --filter lease --keep
cargo xtask conformance --sut rust --area publication --flags effect_reconcile,waits_stops
cargo xtask conformance --in-scope                            # every area of conformance/matrix.toml
cargo xtask conformance --pure recovery                       # differential tests of one policy
```

`--keep` keeps each scenario's working directory (the system under test's configuration, data, logs, fixture
repositories and fake CLI logs) and prints where it is. `--jobs <n>` runs that many scenarios at the same time.

## Layout

| Path | What it holds |
|---|---|
| `scenarios/<area>/<name>.toml` | One scenario; `name` equals the file stem and `area` the directory |
| `inventory/<area>.toml` | The v1 test functions the area draws from, each with the scenarios that cover it or the area that converts it |
| `fixtures/recorded/<function>.jsonl` | v1's recorded decisions for the differential tests, and `v1_definitions.jsonl`, the definitions of the v1 files that scenarios and inventories name |
| `matrix.toml` | The areas the system under test runs and the scenarios it skips, each with its reason |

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

[fixture.projects.demo]                # project configuration in v1's JSON keys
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
entries are inventoried. Both must name a definition recorded in `fixtures/recorded/v1_definitions.jsonl`.

## Fixture

| Key | Meaning |
|---|---|
| `[fixture.controller]` | Extra controller configuration keys, merged into the generated configuration (for example `router`, `worker_projects`) |
| `[fixture.projects.<id>]` | Project configuration in v1's keys, which the runner translates as `kordlet admin import` does |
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
`transport = "exec"`, so the worker drives one process per turn. The fake Codex CLI offers `app-server` only when a turn names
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
| `tick = true` | Runs one controller tick now (the controller also ticks every two seconds of real time) |
| `kill_worker = "<id>"` | Kills a process worker; a scripted worker stops heartbeating (requests made as it still work, for late-call checks) |
| `restart_controller = true` | Stops the controller and starts it again on the same data and address |
| `move_destination = { repo, branch, files, message, save_head }` | Commits on a branch of a fixture repository's origin, as another contributor would |
| `wait = { get, as, timeout, until = [...] }` | Polls a GET (every 200 ms, default timeout 60 s) until every assertion holds; for process workers, which run in real time |

### The clock rule

Every system under test reads one clock: the file named by `KORDLET_TEST_CLOCK_FILE`, which holds one decimal integer,
the offset from the real wall clock in microseconds. The runner writes it; the controller (built with the `test-clock`
feature and started with `--test-clock`) and the workers read it.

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

`kordlet_testkit::recorded::differential(name, function, port)` replays v1's recorded decisions: every line of
`fixtures/recorded/<name>.jsonl` holds a request that was sent to v1's `function` and v1's reply, `{"value": ...}` or
`{"raises": "<exception class>"}`, and the Rust port must give the same decision for the same request. Requests are
`{"args": [...], "kwargs": {...}}`, or an adapter's fields for v1 functions that needed a controller
(`controller.eligible`, `ci_recovery.validate_destination`, `ci_recovery.caught_up_mechanically` take `state`, `now`,
`run_id`, `job_id` and, for validation, `result`). A line may carry `request_sha256` in place of a large request that
a test builds itself (`recorded::reply`).

## The system under test

`--sut rust` is the only one: the Rust controller (`kordlet`, built with the `test-clock` feature) with Rust workers
(`kordlet worker run`), each a process the runner starts. It needs `git` on the path, and `python3` (or
`KORDLET_PYTHON`) for scenarios whose commands use `@python`.

`conformance/matrix.toml` says which areas it runs and which scenarios it skips: a `[[flagged-difference]]`
(v1's behaviour is the defect), an `[[open-gap]]` (a known parity defect), a `[[flag-difference]]` (skipped while the
named flag is on) and a `[[flag-only]]` (a behaviour that exists only behind flags: it runs only with every one of its
`flags` on, as in `cargo xtask conformance --sut rust --area publication --flags effect_reconcile,waits_stops`).
