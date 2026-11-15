# Follow-ups of the adapters, live, evidence and private_history inventories

Every v1 test function of the sixteen ported test files is listed in `adapters.toml`, `live.toml`, `evidence.toml` or
`private_history.toml`, either with the scenarios that cover it or with a reason it has none. A reason that matters to
a later package starts with a fixed word, so that nothing is lost between the oracle and the Rust port:

| Starts with | Meaning |
|---|---|
| `BLOCKED D-n` | A scenario is possible once the change D-n below is applied to a file this package may not edit (rule R2). The follow-up slice F-n then writes the scenarios. Until then the behaviour has no oracle. |
| `HAND-OFF <package>` | The behaviour has no black-box surface in a running scenario. The named package ports the v1 test as a Rust test of its own module; the plan lists the v1 file among that package's tests. |
| `GOLDEN <file>` | A pure function. `conformance/fixtures/golden/<file>.json` holds v1's inputs and decisions, and the named package turns them into a test. |
| anything else | Nothing can cover it, and the text says why. |

`cargo test -p kordlet-testkit --test p0_13_golden_cases` fails when a `BLOCKED`, `HAND-OFF` or `GOLDEN` reason names
nothing from this file, when a golden file is not named by an inventory, and when v1 no longer decides what a golden
file records (it runs `conformance/fixtures/golden/golden.py --check`).

## Changes for the orchestrator (D-n), all in the files of P0-05

The fake provider CLIs and the scenario format are P0-05's. Each change is additive: a scenario that does not use it
behaves as before. All four are applied (`conformance/SCHEMA.md`), and every entry that named one now has scenarios
or a hand-off below; no `BLOCKED` entry is left.

The worker-side checks the F-1 scenarios cannot reach, because v1's controller never issues such a lease, are P2-10's
unit tests: the refusal of a context-only lease with another stage, no allowed worker, an expired deadline, a wrong
checksum, a checkout, project commands or extra context; the removal of the answer directory; the cancellation of
the process at a tool event; that `context_only_enabled` is read before any binary or help probe; and the refusal of
an opted-out context-only command. P2-01 unit-tests that the interactive lane leaves the main job's runtime and
dependency state alone, and the refusal of an invalid resume or of user arguments beside the worker's session name.

**D-1, per-scenario CLI help and feature lists (slice F-1).** v1 offers context-only answers on a worker only when the
CLI's help lists the isolation flags and, for Codex, `features list` names the integrations it must disable
(`swarmhub/adapters.py:139-201`). The fake CLIs print a fixed help. Add an optional scenario table
`[provider_help.<cli>]` with `lines` (extra lines appended to the fake's `--help`, which for Codex is `exec --help`)
and, for Codex, `features` (names printed one per row by `codex features list`, in the form `name stage true`).
`scenario.rs` writes them into `<cli>.script.json` (fields `help_lines` and `features`, empty by default) and
`fake_cli/claude.rs` and `fake_cli/codex.rs` print them. The scenarios list what v1 probes: for Claude `--tools`,
`--strict-mcp-config`, `--mcp-config`, `--safe-mode`, `--restricted`, `--no-chrome`, `--disable-slash-commands`,
`--no-session-persistence` and, for the session name, a line `  -n, --name`; for Codex `--ignore-user-config`,
`--ignore-rules`, `--ephemeral`, `--strict-config`, `--disable`, and the eighteen names of `EVIDENCE_CODEX_FEATURES`.
F-1 ports the entries that name D-1: `test_context_capability.py` (6), `test_worker_evidence.py` (10),
`test_live_worker.py::test_concurrent_context_only_answer_leaves_main_job_state_alone` and
`test_live_worker.py::test_resume_argv_validation_and_session_name_scope`, each with a positive control that the same
worker without the flag lines does not advertise.

**D-2, stateful fake Codex app server and stream-json fake Claude (slice F-2).** The Codex fake replays one recorded
turn at once; v1's native-session tests need `turn/steer`, `turn/interrupt`, a `thread/start` that is refused, and
rate-limit reads. The Claude fake lists no stream-json input flags, so v1 never selects that mode. Add per-turn
`[[provider_script.on_request]]` entries (`method`, `result` or `error`, and `notify` lines) for the Codex app server,
and for Claude an optional `help_lines` that lists `--input-format`, `--include-partial-messages` and
`--replay-user-messages` (D-1) plus a stream-json mode that reads user and control messages from standard input and
answers `interrupt`. F-2 ports the entries that name D-2 in `adapters.toml`.

**D-3, padded provider lines (slice F-3).** A provider line of more than 3 MiB cannot be written inline. Add an
optional `pad_bytes` to a provider script turn: the fake appends that many filler characters inside the last line's
text field. F-3 ports `test_agent_streams_skip_one_oversized_message_instead_of_stopping`.

**D-4, the environment a fake CLI started with (slice F-4).** Add an optional `report_env = ["NAME", ...]` to a
provider script turn; the fake records which of those variables were set, and their values, in the run's
`<cli>.log.jsonl` entry, and the runner exposes the log to `[[expect]]`. F-4 ports the four entries of
`test_adapter_job_env.py`; for the three refusals the log must hold no invocation at all.

## Hand-offs

**Question evidence, P1-09.** `tests/test_question_evidence.py` has fifteen tests. Ten have scenarios in area evidence
(linked actions, a merged follow-up, a publication wait, failed checks, a failed merge, a CI repair in progress and a
published one, and the four-action limit; the last covers only the limit). The other five drive the fact builder with a state the controller cannot write through its API: a private setting rewritten, a
stored job result altered, an altered run passed in, twenty duplicate action messages, a project's test commands changed
after the fact, a `ci_recovery` record with invalid types. P1-09's tests port them as Rust tests of
`evidence_q::run_facts` and `status_text`; the facts record stays within 8,000 characters (idea and summary halved
first), every text field is cut and redacted, and only the listed fields are copied. No scenario reaches the `Original task completion: verified; that historical receipt did not publish changes.` line of `status_text`: it needs a board task completed as verify-only and a merge follow-up of the same project, and a project's completion policy cannot change during a scenario (a card created under a merge policy would merge itself). P1-09 tests that line too. Nothing here depends on P0-11's
fake forge: the controller-side flows are driven by scripted workers and the scripted `gh` reads of a process worker,
exactly as P0-11's own scenarios do.

**Review evidence, P2-07.** The worker-side checks of `tests/test_review_evidence.py` (foreign or tampered artifacts,
the newer capture of a repeated name, bounded JSON, a symlinked output directory, temporary fetch errors) have no
controller surface; the plan lists the file among P2-07's tests.

**The worker's live-feed internals, P2-01.** Buffer coalescing, the steering inbox, the command feed, the job wrapper,
the interactive lane and the main loop of `tests/test_live_worker.py` are tests of `transcript_buf.rs`,
`steer_inbox.rs`, `interactive.rs` and `run_loop.rs`; the entries name which one.

**Private history, P1-20 (the controller's reader) and P2-10 (the worker's context-only answer).** v1 hard-codes the
archive reader's address, a loopback port that a local reader may own, so no scenario stands a fake reader in, and none
may point at a real one. The Rust reader address is configurable. P1-20 and P2-10 test the guarantees below against a
fake reader behind a trap listener, with planted canary text in the archive. The inventory names the v1 test of each.

1. The reader client calls only its loopback address, authenticates in a header and never in a URL, follows no redirect
   and uses no proxy; a redirect, a transport error or an oversize reply is reported without copying any of the response.
2. A bound context is read only for the exact bound session identity, never for an unrelated session, and only when the
   live grant approves the session's directory (both the old and the new path after a move within the project).
3. The context is the latest bounded data, an older observation is labelled as older and never as lost messages, and the
   public proof of it holds hashes only.
4. Missing context, tool output as context, a missing opt-in, a missing reference digest or scope, an unapproved current
   directory and a cancellation during the read all fail closed: the provider is never called, and the error says what
   happened truthfully. A transient archive failure is never classified as a provider authentication or runtime failure.
5. The bound context is in the model's standard input only: never in its arguments, environment, files, events, results
   or transcripts. The result's provenance holds no body.
6. A provider failure's diagnostic never quotes the context. Only the answer's own summary may hold a relevant fact, and
   an echo of 240 or more exact characters of the archive is withheld from the summary, the metadata and the events.
7. A normal (checkout) stage lease that carries a private-history reference is refused as not context-only.

**Job environment metadata, P2-10.** `implementation-child-gets-job-metadata-only-where-evidence-is-enrolled` (F-4)
shows what a running worker gives an agent CLI: the four `KORDLET_*` variables for an implementation step of a project
with evidence collection, added to the worker's own environment, and none for another project or a review step. v1's
worker builds that metadata itself, so two tests of `tests/test_adapter_job_env.py` have no black-box surface:
`test_illegal_keys_types_and_values_fail_before_child_execution` (a missing or non-object table, a key outside the
four, a non-text, empty or over-long value, or one with a control character) and
`test_readonly_and_evidence_stages_reject_metadata_before_execution` (metadata offered to a plan, review, answer,
context-only, test, deploy or merge stage). P2-10 ports both as Rust tests of the worker's job environment: each case
fails the step as `process_start_failed` and no child process is ever started.

**Golden cases.** `golden/session_links.json` (P2-02, `session_links.rs`), `golden/private_history_reference.json`
(P1-20, `private_history.rs`: the reference digest, project path normalisation and grant matching) and
`golden/quote_guard.json` (P2-10, `execute/evidence_answer.rs`). A case is `{name, args | kwargs, expect}` under a
function name of v1, and `expect` is `{"value": ...}` or `{"raises": "<exception class>"}`; the Rust port must decide
the same value or refuse the same input. `python3 conformance/fixtures/golden/golden.py --write` regenerates them.

## Wire fixtures

`conformance/fixtures/wire/<cli>/<version>/` is named for the CLI version whose help was probed, and each `VERSION` file
says which version the event shapes come from (`shapes_from`). The shapes are v1's, recorded with Claude Code 2.1.310 and
codex-cli 0.164; no harmless live session was available to re-record them. Open item for the orchestrator: supply one
recorded harmless session of each installed CLI (Claude Code 2.1.312, codex-cli 0.153.4) and replace the fixtures. The
installed Codex is older than the version v1 cites; its help still lists every flag v1 passes.
