# Brainstorming and editable plans

Open any normal task to see its recorded Plan as a summary, task descriptions
and dependencies. The plan stays available with the conversation and execution
evidence. Historical structured planner results can supply this view when the
run did not originally store a plan; the client does not invent missing tasks.

Choose **Brainstorm** in the browser or **Brainstorm first** on mobile when the
idea needs discussion before work begins. Enter the idea and choose Codex or
Claude; the project supplies the default lead agent. The Brainstorming lane
contains these drafts, while the ordinary quick **Start task** and **Add to To
do** actions keep their existing behavior.

## One conversation workspace

Opening work keeps its conversation, questions, plan and progress together.
The composer stays available below one scrolling feed. Opening a conversation
shows its latest content; sending or choosing **Back to latest** resumes
following. Scrolling up, inspecting the plan or editing an inline answer pauses
following so polling and incoming messages preserve what you are reading.
Unread replies remain discoverable through **Back to latest**. The same policy
applies to task and brainstorming conversations on desktop and mobile.

The plan starts as a readable outline. Expand it to edit, while task settings
and evidence remain in Details. The Board is the project overview; opening a
task keeps its original planning conversation within reach.

## Discuss, edit, then approve

The selected main brain can inspect relevant source read-only and propose a
plan. It cannot implement, run the implementation's checks, delegate, merge or
deploy from a draft. It asks only material clarifications, with at most three
new questions in a round. A clear idea can produce a plan without questions.

Questions use text, single-choice or multiple-choice answers. Required answers
remain bound to stable question IDs; a later reply cannot silently remove or
reinterpret them. The conversation displays answer labels, while the plan
allows editing its summary, task titles, instructions, acceptance criteria and
dependencies. Plans contain at most 12 tasks and must form a valid dependency
graph.

This is one durable logical conversation with the selected lead harness.
Individual provider session IDs are recorded per completed round; continuity
does not claim that every round resumes the same provider process or session.
The controller supplies bounded recent context, current questions, answers and
plan to each round. A waiting worker or failed round stays visible.

Known infrastructure failures can retry that same read-only round on an
eligible machine using the selected harness. Questions, answers, the prompt and
draft revision stay unchanged. Retries respect the project recovery switch and
attempt limit, capped at three attempts, with a 15-second backoff and a
15-minute worker wait budget. Invalid output, changed source or missing
authority stops the round for attention. Expired leases reject late results;
the retry history remains recorded. Recovery never commits a draft or starts
implementation.

After approval, this same conversation remains the hub for the created tasks.
It shows their current states, dependency waits, recovery and recorded
completion. Ask about the group here without opening each task separately.
These follow-ups are read-only: the approved plan and answers stay immutable,
and questions cannot create work, change a lane or request publication. Short
status questions use recorded facts immediately; other questions use an
explicitly enrolled context-only answer worker, with recorded evidence as the
fallback when that worker is unavailable.

The conversation shows reply activity immediately after Send, then follows the
controller's queued, preparing, responding or retrying state. A running worker
does not imply the provider has started; responding begins only after its
session-start receipt. A temporary connection error retains the last known
activity and the unconfirmed request rather than silently sending a second one.

Failed replies appear as Kordlet notices with expandable diagnostic details.
For eligible failures, the owner's **Retry reply** starts a new bounded
read-only round from the saved human context. It retains the original failed
job, questions, answers and plan, without adding a fabricated user message.
Repeating an unconfirmed retry uses its original revision and idempotency key.
An expired automatic-recovery window does not prevent a deliberate owner retry;
source-integrity or authority failures still require attention.

Only **Add N tasks to To do** creates executable cards. The owner must use this
action explicitly after required answers and a valid saved plan are ready and
the current brain round has finished. One atomic commit creates the whole set
of cards and dependency links. Committed drafts remain readable.

**After adding: Manual** is the default. Cards wait in To do for an explicit
Plan move. Choosing **Auto** makes eligible cards available to the ordinary
scheduler after the same explicit Add action. Changing this setting or saving
a plan never starts implementation. The draft's **Auto-fix CI** choice follows
the committed tasks; it defaults to the project setting, or enabled when none
is configured.

## Dependencies carry verified work

A dependent card cannot start simply because an earlier card has a plan or is
reported complete. It waits for the prerequisite's exact trusted Test and
independent Review evidence. Verification-only tasks carry checked source
bundles from compatible bases and branch contexts. Merge/deploy tasks require
each prerequisite's actual GitHub merge into the same target branch, then
require those merge commits in the synchronized source ancestry. Missing proof,
conflicting source, deleted prerequisites or different target branches keep the
dependent card blocked with a reason.

## API and authorization

| Route | Purpose |
| --- | --- |
| `GET /api/v1/brainstorms?project=demo` | List permitted drafts |
| `POST /api/v1/brainstorms` | Create a draft and queue one read-only round |
| `GET /api/v1/brainstorms/<id>` | Read its conversation, questions, answers and plan |
| `POST /api/v1/brainstorms/<id>/messages` | Send text or structured answers |
| `POST /api/v1/brainstorms/<id>/attachments?name=` | Owner-only upload of one image or PDF (raw bytes) |
| `GET /api/v1/brainstorms/<id>/attachments/<attachment>` | Owner-only details of an attachment, never its bytes |
| `GET /api/v1/brainstorms/<id>/attachments/<attachment>/file` | Owner-only bytes of an attachment, for a preview |
| `POST /api/v1/brainstorms/<id>/retry` | Owner-only retry of an eligible failed reply |
| `POST /api/v1/brainstorms/<id>` | Save the plan or permitted draft settings |
| `POST /api/v1/brainstorms/<id>/commit` | Owner-only atomic creation of To do cards |

Create uses `project`, `idea`, optional `brain_harness` and an
`idempotency_key`. Mutations of an existing draft require its `revision` and an
`idempotency_key`. Messages accept `text` and an `answers` map from question IDs
to text/option IDs. Commit accepts only `revision` and `idempotency_key`.

## Attaching images and PDFs

The owner can attach PNG, JPEG, WebP and GIF images and PDF files to a reply.
An upload is the raw file with its declared type as `Content-Type`, at most
10 MB. The type is read from the first bytes and must be the declared one; an
empty file, any other type (a PDF must start with `%PDF-`) or a mismatch is
refused. A JPEG is stored without its Exif and XMP segments (location, camera).
A PDF is stored byte for byte, metadata included, and the answer and the upload
screens say so. The bytes go to the content store under their SHA-256; the
journal records the attachment (`attachment-<32 hex>`, project, draft, checksum,
type, size, a name of at most 160 characters with secrets redacted, uploader).
A draft takes at most 100 uploads in all (sent or not), so a stuck client
cannot fill the store.

A reply may carry up to eight attachments of its own draft in `attachments`
(together at most 20 MB); the draft shows them as references (id, name, type,
size, checksum), never as bytes. Each planning round carries the references of
the whole conversation, newest first, at most 12 files and 20 MB. The worker
fetches each under the round's lease, checks identity, project, checksum, size
and file type, and writes it to a private `context-inputs/<attempt>` directory;
the prompt lists the paths as untrusted visual context from the owner, to be
opened with the agent's own file tool (a PDF may need a text-extraction tool).
A missing or changed attachment fails the round with an evidence failure; it is
never skipped. Attachments are data, never authorization. A new brainstorm
starts from text; attach files in the conversation.

When the plan is added to To do, every card it makes inherits the files the
conversation's messages carried, each once, by reference: the card's
`attachments` list names the same attachment record and checksum (with
`source: "brainstorm"`, the `draft_id` and `pinned: true`), and no byte is
copied. From then on the cards hold them: the card routes serve them without
reading the draft, so they stay available after the draft is moved to Trash.
See [Files on a card](kanban.md#files-on-a-card) for what the card's stage jobs
receive.

After an uncertain response, retry the exact original body and key; do not
substitute a newer revision. A confirmed revision conflict requires reloading
and deliberately reconciling local edits. The interfaces retain unsaved edits
and unconfirmed requests in memory across navigation; they do not promise to
recover unsaved work after closing the app.

Scoped brains need `runs:read`, `runs:create` or `runs:message` for the matching
operation and an explicitly authorized project. They can discuss and edit a
draft plan, but cannot commit it or change owner-only execution settings even
with merge/deploy scopes. The MCP bridge exposes draft reads, messages and plan
saves; it deliberately has no commit tool. The server checks owner identity
again at commit and derives terminal permissions from trusted authorization,
never from model output or caller-supplied permission fields.
