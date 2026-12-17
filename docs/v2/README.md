# Kordlet v2

Kordlet v2 is the Rust orchestration core that replaced v1, a Python controller. This directory holds its
documentation; the code is in the Cargo workspace at the repository root.

## Documents

| Document | What it covers |
|---|---|
| [Architecture](architecture.md) | Processes, the core loop, the journal, crates, memory and self-improvement |
| [Security](security.md) | The trust model, sandboxing, approvals, secrets, residual risks and provider terms |
| [Configuration](configuration.md) | How `kordlet.toml` fits together; every key is in the [generated reference](configuration-reference.md) |
| [API](api.md) | `/api/v2`, the event stream, MCP and participants; the typed routes are in [`openapi.json`](openapi.json) |
| [Agents](agents.md) | The agents a worker runs (Claude Code, Codex, Paseo, omp, the API loop) and MCP participants: how to enroll each, and how run modes apply |
| [Providers](providers.md) | Providers, drivers, attested routes, keys, quota and routing |
| [Hub compatibility](hub-compat.md) | How Kordlet keeps and takes over the agent-hub v1 contract |
| [Migration](migration.md) | Moving a v1 installation to the Rust controller: import, flip, workers, flags |

## Layout

| Path | What it holds |
|---|---|
| `crates/kordlet-*` | The library crates, the `kordlet` binary (`kordlet-cli`) and the development-only test kit (`kordlet-testkit`) |
| `hub/`, `web/`, `mobile/` | The hub UI the controller serves at `/` (built into the binary), the web client at `/app/`, and the phone app |
| `xtask/` | Repository tasks: `cargo xtask ci` and the checks it runs |
| `conformance/`, `kits/builtin/`, `templates/`, `policy/`, `packaging/`, `examples/` | Scenarios, the built-in kit, workflow templates, policy tables, packaging and example configuration |
| `frozen.d/`, `tests.d/` | Ratchet fragments, one file per frozen surface and per work package |

The crates form one dependency order. A crate may depend only on crates to its left, and only on the ones listed for
it in `xtask/src/boundaries.rs`; `cargo xtask check-boundaries` rejects any other edge:

```
types  domain  proc  journal  net  hub  secrets  kit  exec  targets  sim  memory  eval
controller  worker  api  compat-v1  cli          (testkit: a dev-dependency only)
```

`kordlet-types` and `kordlet-domain` do no I/O and read no clock. Only `kordlet-net` opens sockets. Only
`kordlet-journal` opens SQLite connections (and only through `kordlet_journal::db`). Only `kordlet-proc` and
`kordlet-secrets` contain `unsafe`. A `LiveGrant` is issued in the binary's role entry points and handed down.

## Working in the workspace

```
cargo build --workspace --locked   # build everything
cargo xtask ci                     # the trusted command: a change is done when this is green
cargo xtask ci --list              # the steps; select with --only <step> and --skip <step>
```

`cargo xtask ci` runs, cheapest first: format, the boundary check, the frozen-surface check, public readiness, the
generated-file drift check, clippy with warnings denied (for the host, and for `x86_64-pc-windows-gnu` and
`x86_64-unknown-linux-musl` through zig), `cargo deny`, the tests, the test-count ratchet and the conformance
scenarios that are in scope. The cross-target lints need `zig` and `cargo-zigbuild`; the toolchain file lists the
two targets.

The test step runs every test target even after one fails (`--no-fail-fast`), so a failure names all the failed tests.
Each failed target's failed tests then run again alone, in the same workspace build (one thread, exact names). When
every one of them passes, on its own `ok` line from the binary that failed it, the failures came from running beside
the rest of the suite: the step passes and prints them on a `ci: flaky:` line. A test that fails again or does not run
when named fails the step, and so do, without a rerun: a run cargo did not end as a test failure (a build error, a
kill), a failed-target count the output does not match, a target that stopped before printing its result or whose
result counts other failures than it named (a crash), a doc test and a name that reads as an option. Output is read
until ten seconds after `cargo test` exits, so a process a test left behind cannot hold the step open.

In a card's Test step, the worker puts the failed tests the runner named (libtest, nextest, `go test`, pytest, TAP and
`node --test`, Jest, Vitest, XCTest) on the failure's second line, before the last lines of output, and in
`data.failed_tests`, so the repair starts from them.

### Adding code

Every crate, manifest, `lib.rs`, `mod.rs` and module stub exists already, and so does every registration point: the
route assembly, the controller's service start-up, the engine's `decide`, `apply` and `react` dispatch, the index
and projection registries, the clap command tree and the worker's stage dispatch. To add a route, a service, an
event family, an index, a projection or a stage, fill the stub of the module that owns it. A stub carries a module
doc comment that says "Not built yet" and, where another module compiles against it, the signature with a `todo!()`
body. Remove the comment and the `allow` attributes when you fill it.

A change that needs a new dependency, a new module or a new registration point is a change to a manifest or a
central file. Those are made on their own, in one small commit, so that parallel work never meets in one file.

### Ratchets

* `tests.d/<package id>.toml` records how many Rust tests a work package added per crate:

  ```toml
  package = "P0-01"

  [added]
  xtask = 24
  ```

  `cargo xtask count-tests` requires every crate to have at least the sum over all fragments. `cargo xtask count-tests
  --print` prints the current counts.
* `frozen.d/<path with / as __>.sha256` holds the hash of one frozen safety surface. Write it with
  `cargo xtask frozen --update <file>`. `cargo xtask frozen --check` fails when a fragment is stale, and when a frozen
  file or a fragment changed relative to `origin/main` without a commit trailer `Frozen-Surface: yes`.

### Continuous integration

The workflows in `.github/workflows/` run only when started by hand (`workflow_dispatch`). `rust.yml` runs
`cargo test --workspace --locked` on GitHub-hosted Ubuntu, Windows and macOS, and its macOS job also runs
`cargo xtask ci`. Day to day, run `cargo xtask ci` locally.

## Licence

`MIT OR Apache-2.0` for the Rust workspace: see `LICENSE` and `LICENSE-APACHE`.
