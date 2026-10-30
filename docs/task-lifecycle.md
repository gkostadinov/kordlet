# Trash and task restoration

Choose **Delete** on a normal card, then confirm **Move to Trash**. The card
leaves the board and ordinary recent-work lists, but its task, conversation,
source receipts and execution evidence remain available from project-scoped
Trash.

Queued jobs are cancelled and active workers receive a stop request. The
interface says **Cancellation requested** until the worker acknowledges its
outcome; moving a card does not prove that an external process has stopped.
Late worker results cannot resume the deleted task. Deleting a prerequisite
also cancels affected dependent work and blocks continuation with a reason.

Imported Agent Hub and session-history cards use **Hide**. This changes their
visibility in Kordlet only. It does not delete the original provider session,
agent hub task, private conversation archive, repository, worktree, pull request or
remote artifact. Normal Delete does not purge these resources either. There
is no irreversible purge action in this workflow.

## Restore without restarting

Open **Trash** for the selected project and choose **Restore**. A normal card
returns with **Restored · paused**, Auto off and its previous run still linked.
Edits, follow-up execution and automatic recovery cannot resume that old run.
Choose **Restart with a new Plan** when ready: the controller creates a new
manual run and keeps the old one in history. Normal policy and source checks
apply again. Enable Auto separately if subsequent stages should continue
unattended.

Restoring an external card reveals its metadata again without starting source
work. Where a historical session has context-only questions enrolled, a new
explicit question is permitted; cancelled answers are not resurrected.

Draft Brainstorming conversations are separate from executable cards and do
not currently use the card Trash actions.

## API and scope

| Route | Result |
| --- | --- |
| `GET /api/v1/trash?project=demo` | `{cards, total}` for readable projects |
| `POST /api/v1/cards/<id>/delete` | Confirmed public card with `deleted_at` and `deletion` |
| `POST /api/v1/cards/<id>/restore` | Confirmed public card, normally with `restore_paused: true` |
| `POST /api/v1/cards/<id>/move` with `{"lane":"plan"}` | Explicit restart of a restored normal task |

Delete and Restore require owner authentication and a body containing an
`idempotency_key`. Reuse that same key after an uncertain response; start a new
key only for a new, deliberate lifecycle action. These actions retain durable
receipts and survive controller restarts. Public deletion metadata distinguishes
`cancellation_requested` from `hidden` and lists the active job identities still
awaiting acknowledgement.

Scoped brains may read Trash with `runs:read`, but both records and `total` are
filtered to their authorized projects. A project outside their scope is denied.
Delete and Restore remain owner-only even when a brain has all task and
publication scopes; the MCP bridge exposes only `list_trash`.

Deleting or restoring a card does not grant permission to publish or bypass
authentication, test, review or branch-protection requirements. Automatic CI
repair respects the same task lifecycle fences and cannot revive deleted or
restored-paused work.
