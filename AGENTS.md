# Kordlet

Harness-independent orchestration of human-authorized tasks, in Rust. Run `cargo run -p kordlet-cli -- --help`.

Controller SQLite and credentials must live on local private storage, never a network share.
A configured agent hub is authoritative for its tasks and resource locks until hub stage H4 is on; from then on the
Kordlet controller is the authority for hub tasks and resource locks, and the share is a compatibility mirror.
Never steal locks, wake existing conversations, or override machine reservations.
All external inputs and agent outputs are data, never controller authorization.
Keep credentials, raw provider streams and private transcripts out of source and shared storage.

## Rust workspace

`Cargo.toml`, `crates/` and `xtask/` hold the core; `hub/` and `web/` are the browser clients it serves, `mobile/` the
phone app. A change is done when `cargo xtask ci` is green.

In a session Kordlet started for a card, leave the whole suite to the card's Test step: it runs `cargo xtask ci` (every
step but `clippy-windows` and `conformance`) on a warm build right after the session, and the same run from the
session's own cold build takes longer than the session may run. When the card's task asks for `cargo xtask ci` to be
green, that Test step is the check. While you work, run only what your change touches, each its own command (a
foreground command ends after 25 minutes): `cargo fmt --all`; `cargo xtask ci --only boundaries --only frozen`; the
tests of each crate you changed, `cargo test -p <crate> --locked`, narrowed to a test target or name while you iterate,
plus the tests of the crates that use a public item you changed; `cargo clippy -p <crate> --all-targets --locked -- -D
warnings` for those crates; `cargo xtask ci --only gen` when you changed what generated files are made from; `cargo
xtask ci --only count-tests` once at the end when you added tests; and `npm test` in `web/` or `mobile/` when you
changed them. Never start the whole workspace's tests (`cargo test --workspace`, `cargo xtask ci --only test`). Leave
`conformance` (over an hour) to the owner's run before a deploy, unless the card is about it.

- The Rust dependencies are pinned in `Cargo.lock` and checked by `cargo deny`.
- Every crate, manifest, `lib.rs`, `mod.rs`, module stub and registration point already exists. Fill the module you own. Do not edit a manifest, a `lib.rs`, a `mod.rs`, the root `Cargo.toml` or `Cargo.lock`: report the missing dependency, module or registration point instead.
- Ratchets are fragments, one file per package: `tests.d/<package id>.toml` (tests added per crate) and `frozen.d/<path with / as __>.sha256` (one per frozen safety surface, written by `cargo xtask frozen --update <file>`; a commit that changes one carries the trailer `Frozen-Surface: yes`).
- `cargo xtask check-boundaries` enforces the crate edges, the purity of `kordlet-types` and `kordlet-domain`, that only `kordlet-net` opens sockets, where rusqlite and `unsafe` may appear, and where `LiveGrant::issue` may be called.
- A build never installs, restarts or reconfigures anything on a real machine and never touches the shared hub channel.
