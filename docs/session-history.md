# Session history and follow-up questions

This feature is optional. It needs a conversation archive, a separate local
service (not part of this repository) that answers read-only requests on
`http://127.0.0.1:8785` with a reader credential. Enable it on each worker in
its `worker.toml`:

```toml
[private_history]
enabled = true
token_file = "/private/archive-reader-token"
node = "studio-pc"
```

`node` is the machine's name in the archive. List the same name for each worker
in the controller's `kordlet.toml` under `[policy.session_history.worker_nodes]`,
keyed by worker ID. The controller refuses a worker's registration when its
`node` is missing or differs from that entry, and reads no history for a worker
that has no entry.

Earlier Codex and Claude sessions can appear in their project's **Done** lane as
**Imported history · unverified**. This placement organizes historical work; it
does not certify that the session finished its task. Kordlet has not inferred
successful tests, review, merge, or deployment from the conversation.

A history card shows the original provider, machine, session ID, project
directory, and last recorded activity. It contains metadata, not a transcript.
History cards cannot be edited, moved, or switched to Auto. Their original
sessions are not resumed by importing them.

The board keeps imported sessions collapsed initially. **Browse completed
sessions** opens the newest ten; **Load 10 older sessions** fetches another page
only when requested. **Collapse completed sessions** clears loaded history.
Ordinary refreshes preserve explicitly loaded pages; changing projects resets
the view. Web lanes have their own scroll areas so history cannot stretch the board.
The native app retains one natural page scroll.

Search covers approved card metadata across the selected project, including
unloaded history. It searches titles, descriptions, providers, machines and
session IDs on the controller; it never searches raw archived conversation
bodies. Results load ten sessions at a time and show the matching total. Clearing
a search restores the previous collapsed or expanded history view.

Choose **Ask about this session** to open its separate question thread. Questions
use privately retrieved context through an evidence-only answer worker. They do
not change source code or resume the original provider session. The answering
provider can differ from the original provider; the original session metadata
remains visible. Original transcript messages are not returned through the
operations API or copied into this interface.

Questions have durable request identities. A queued question stays visible with
its dispatch reason, and an interrupted submission keeps its draft and identity
for retry. If the original context or an eligible reader is unavailable, the
interface explains that condition. It does not imply that an agent has started
or that missing context has been recovered. No resume command is inferred from
an archived session ID.

## Projects discovered from history

A catalog project can have session history before it has an enrolled source
repository. It appears in the normal project selector. **Start task** / **Start
swarm** remains disabled until repository access and verification checks are
configured; **Add to To do** can save future work without starting an agent.

On the web, the pencil beside the project selector explains what remains to be
connected. On mobile, use the project picker or **Connect repository**. These
entries are catalog projects, not controller test fixtures.

## Refresh and import times

**History last imported** describes the upstream history scan. **Synced** (or a
manual refresh) describes the interface reading the controller's latest records.
Refreshing the interface does not guarantee that a new upstream scan has just
completed. An unavailable importer keeps the last recorded metadata visible.

The web refreshes controller state approximately every four seconds while
visible and every fifteen seconds while hidden. The native app polls its focused
screen only while foregrounded. Agent Hub task observation uses its own interval
(default thirty seconds); session-history scanning is a separate process.

## API distinction

History cards have `origin.source: "session_history"`, `status:
"imported_history"`, `completion: {action: "imported_history", verified: false}`,
and no execution `run_id`. An optional `followup` object links to an evidence-only
conversation through `followup.run_id`, with `mode: "recorded_context"`,
`available`, and an optional unavailable reason.

That conversation has `kind: "session_history"`, `source_card_id`, and the
original metadata. Its terminal metadata status is not a verified-work receipt.
Only answer jobs belong to it; delivery stages, first-agent timing, commits,
artifacts, and publication results are absent. The interface does not manufacture
an initial user request from the session title or description.
