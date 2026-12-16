# Kordlet interface review

The primary workspace is a project Kanban board. A task can start from one field; assignment, branch and manual staging are optional controls. The board, central task thread, job receipts, machine registry and passkey settings use one visual system.

## Product references and decisions

The review used the actual product screenshots and workflow documentation for [Linear boards](https://linear.app/docs/board-layout), [GitHub Projects board layouts](https://docs.github.com/en/issues/planning-and-tracking-with-projects/customizing-views-in-your-project/customizing-the-board-layout), and [Things](https://culturedcode.com/things/). The useful patterns were stable title/metadata hierarchy, predictable status columns, a keyboard alternative to dragging, compact desktop navigation and readable full-width phone content. The resulting layout is implemented locally without a UI kit or runtime network dependencies.

- A single type scale of 12, 13, 14, 16 and 20 px, a 4 px spacing scale, consistent controls and one outline icon family replace the earlier mixed visual treatments. Inter is self-hosted from the official [rsms/inter source](https://github.com/rsms/inter); its OFL license ships beside the font. System fonts remain the fallback.
- Neutral white surfaces, gray lanes and an ink navigation rail establish hierarchy. Blue identifies navigation; copper identifies actual processing. Status meaning also appears in text. The route-shaped K mark is a local SVG.
- The quick task field remembers the current project for the browser session. Enter starts Auto work; Shift+Enter inserts a newline. “Add to To do” creates a manual card without starting work. The optional editor exposes agent, machine, branch and mode. The controller supplies the real branch default; unavailable discovery remains explicit and never invents a branch.
- To do, Plan, Implement, Test, Review and Done are persisted server lanes. Moves use the server's `available_transitions`, including an accessible native select. Dragging and mobile swipes are supplementary. A merging task remains in Review until the controller confirms completion.
- Processing, starting an agent, waiting for a worker, stage complete and stopped are distinct. A current-stage start requires a recorded action from its actual active lease. The first-ever action timestamp is a separate receipt and cannot make a later queued stage appear active.
- The central thread displays persisted conversation and preserves unsent follow-ups within the tab. Progress stages open their recorded jobs. Job/event disclosures retain expansion across polling. Captures include their recorded machine and filename; they do not imply a successful test merely because an image exists.
- Machine enrollment, allowing new work, draining and revocation remain separate from run cancellation. Account limits appear only when providers report them; the observation time is visible. Job token counts never become estimated account quota.
- Phones use full-width cards and a single-lane picker with bottom navigation. Task evidence opens in a native modal sheet. Advanced task options open as a full-width editor. Inputs use 16 px type and primary controls use touch-sized targets.

## Authentication and private data

Passkeys are the primary sign-in mechanism. The collapsed setup-token form bootstraps registration. WebAuthn options and credentials use native JSON helpers where available and explicit ArrayBuffer/base64url conversion otherwise. The browser verifies that registration/login produced a server session before discarding the bootstrap token.

Normal access uses an HttpOnly same-origin session cookie. JavaScript neither reads nor stores that cookie. Temporary token access remains supported in sessionStorage for controllers without configured passkeys; it is never placed in a URL. Logout revokes the server session where present and clears private DOM, drafts, cached image object URLs and the temporary token.

The PWA caches only `/`, the `/hub/` shell modules and stylesheet, `/manifest.webmanifest`, `/icon.svg` and the public Inter font. API requests, conversations, images, account observations and credentials never enter Cache Storage. An offline interface explicitly distinguishes last-observed state from a live controller. Authenticated captures use same-origin cookie requests or an Authorization-bearing fetch followed by a temporary object URL.

## Architecture findings addressed during implementation

- Run details now return the latest bounded event window instead of permanently showing only the first 500 events.
- Worker snapshots include enrollment state, avoiding a fresh heartbeat making a drained node appear ready.
- Routing-provider work moved outside controller transactions, followed by atomic eligibility revalidation before claiming.
- Card creation uses a durable idempotency key, and current-stage activity is derived from actual active jobs and fenced action timestamps. The public projection excludes lease tokens and prompts.
- Review, trusted command evidence, exact source identity, uncertain deployment outcomes and external-brain capabilities remain backend enforcement responsibilities. The interface does not certify success from agent prose.
