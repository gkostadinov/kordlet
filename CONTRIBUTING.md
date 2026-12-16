# Contributing

## The Rust workspace (v2)

Rust (the version in `rust-toolchain.toml`), `zig` and `cargo-zigbuild` for the cross-target lints, and Node for the
web client's checks. A change is done when `cargo xtask ci` is green; see [`docs/v2/README.md`](docs/v2/README.md) for
the crate boundaries, the module stubs, the ratchets and frozen safety surfaces. Web changes also need
`npm --prefix web test`, `npm --prefix web run typecheck`, and for browser flows the Playwright tests run through
`cargo test -p kordlet-testkit --test web_core_loop --test web_card --test web_approvals`. No test may need
credentials, paid model calls, live deployments or a real machine.

## v1

Python3.10+ and Git are required for controller/worker development. The backend has no third-party runtime dependencies. Run `python3 -m unittest discover -s tests -v`; tests use isolated repositories, fixtures and stubbed harnesses. No test should require credentials, paid model calls, live deployments or a real machine reservation.

The browser UI is plain HTML/CSS/JavaScript with no remote assets. The hub lives in `hub/` as ES modules (no build step; the files it serves at the site root are in `hub/root/`); check each module with `node --input-type=module --check < hub/<file>.js` (plain `node --check` does not validate ES modules), preview live/transcript views with `/?demo=1`, and verify desktop and phone layouts, keyboard navigation, failure states and genuine API behavior. Native mobile instructions live in `docs/mobile.md`.

Preserve authorization boundaries, lease fencing, idempotent ingress, exact source revision checks and explicit uncertain outcomes. Never weaken gates to make a test pass. Changes to persisted state need an explicit migration and backup compatibility test. Provider-specific behavior belongs in adapters; router, planner and controller policy are separate.

Run `python3 scripts/check_public_ready.py` before submitting a change. Keep personal paths, machine identities, keys, private snapshots and logs outside the source tree. Public examples must use placeholders and fail clearly until enrolled locally.
