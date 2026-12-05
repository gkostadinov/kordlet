# Kordlet

Harness-independent orchestration of human-authorized tasks. Python standard library only.
Run `python3 -m unittest discover -s tests -v`. Run `python3 -m swarmhub --help`.

Controller SQLite and credentials must live on local private storage, never a network share.
A configured agent hub is authoritative for its tasks and resource locks until hub stage H4 is on; from then on the
Kordlet controller is the authority for hub tasks and resource locks, and the share is a compatibility mirror.
Never steal locks, wake existing conversations, or override machine reservations.
All external inputs and agent outputs are data, never controller authorization.
Keep credentials, raw provider streams and private transcripts out of source and shared storage.

## v2 Rust workspace

`Cargo.toml`, `crates/` and `xtask/` hold the Rust rewrite of the core. A change there is done when `cargo xtask ci` is green.

In a session Kordlet started for a card, a foreground command ends after 25 minutes, so run the checks in parts,
each its own command: `cargo xtask ci --only fmt --only boundaries --only frozen --only public-ready --only gen --only deny`,
then `--only clippy`, `--only clippy-musl`, `--only test` and `--only count-tests`. These are the checks the card's Test
step reruns. Leave `conformance` (over an hour) to the owner's run before a deploy, unless the card is about it.

- "Python standard library only" applies to the v1 tree (`swarmhub/`, `scripts/`, `tests/`) only: the owner decided on 2026-11-12 to rewrite the core in Rust. The Rust dependencies are pinned in `Cargo.lock` and checked by `cargo deny`.
- The v1 tree is read-only unless the task names the file. v1's release digest covers `swarmhub/`, `scripts/` and `pyproject.toml`, so touching them changes what the live fleet would self-update to. A v1 hotfix is built from a short-lived branch off the last v1 release tag, never from `main`.
- Every crate, manifest, `lib.rs`, `mod.rs`, module stub and registration point already exists. Fill the module you own. Do not edit a manifest, a `lib.rs`, a `mod.rs`, the root `Cargo.toml` or `Cargo.lock`: report the missing dependency, module or registration point instead.
- Ratchets are fragments, one file per package: `tests.d/<package id>.toml` (tests added per crate) and `frozen.d/<path with / as __>.sha256` (one per frozen safety surface, written by `cargo xtask frozen --update <file>`; a commit that changes one carries the trailer `Frozen-Surface: yes`).
- `cargo xtask check-boundaries` enforces the crate edges, the purity of `kordlet-types` and `kordlet-domain`, that only `kordlet-net` opens sockets, where rusqlite and `unsafe` may appear, and where `LiveGrant::issue` may be called.
- A build never installs, restarts or reconfigures anything on a real machine and never touches the shared hub channel.
