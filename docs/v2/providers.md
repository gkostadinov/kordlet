# Providers and routing

## Providers are data

A provider is an entry in one registry, not code spread across the system. Each entry names its kind (an agent CLI,
or an API speaking messages, chat or responses), its driver, its capabilities (native steering, token deltas,
resume, subagents, structured output, sandbox modes, efforts), where its usage comes from, its cost basis
(`subscription`, `metered` or `local`), its transport, and the roles it may take.

## Drivers

| Driver | Transport | Used for |
|---|---|---|
| `claude-cli` | Claude Code stream-json in and out | Lead sessions, reviewers |
| `codex-appserver` | JSON-RPC over stdio: threads and turns, steer, interrupt, deltas, rate limits | Lead sessions, reviewers |
| `codex-exec` | One process per turn | Fallback |
| `omp-rpc` | An oh-my-pi style agent harness over RPC | Agents configured as `omp` |
| `api-loop` | Kordlet's own tool loop over an Anthropic or OpenAI-compatible API | Controller roles (answers, judges, summaries) |

Every driver maps its output into one vocabulary of transcript entries and passes a conformance suite before it is
used: capability probes that fail closed, isolation arguments per phase, event mapping from recorded transcripts,
failure codes, usage, steering, redaction canaries, exactly-once sends and bounded streams. Installing a kit must
leave `git status` clean and the provider's global configuration and login files byte-identical.

An agent whose approvals happen outside Kordlet (an executor that asks its owner through a channel of its own) is
configured on the worker's harness with `approvals = "external"`. Kordlet then never answers such an approval on the
owner's behalf and records none.

## Attested routes

A route is a machine, an account, a provider, a model and an effort. It becomes eligible only after a real
micro-request succeeds in the phase's sandbox mode. Attestation runs at enrollment, when a CLI version changes,
every six hours while idle, and after an `auth`, `model` or `env` failure. "Logged in" is not readiness.

## Keys

- Agents never see provider keys. Subscription CLIs use their own login stores, which Kordlet observes and never
  modifies.
- Roles the controller runs itself use controller-held keys.
- Metered keys for worker sessions go through a broker in the custody process: released per session, held in
  memory, limited to a model allowlist and a spend cap.
- Endpoints must be HTTPS or loopback; plain HTTP to another host needs an explicit `allow_http` on that provider.

## Accounts and quota

Each account has quota windows (five-hour, seven-day, requests or tokens per minute, credits). Headroom is read
from the provider where it reports it, accounted locally in between, and learned from rejections. Unknown stays
unknown: an account without a reading is admitted at low concurrency. A step is offered to an account only if its
reservation fits under the window, the safety margin and the owner's reserve; an exhausted window makes work wait
for its reset or move to another account, without spending a retry. Subscriptions are shown as quota windows,
never in money; only metered accounts carry spend caps. See [security](security.md#provider-terms) about pooling
subscriptions.

## Roles and routing

Routing answers which provider, model and effort a role gets on a card. It is a versioned table in the kit, changed
only through the evaluation gate. Roles include `reader`, `concierge`, `judge`, `consolidator`, `router`,
`implementer`, `senior`, `architect` and `reviewer`; a reviewer prefers a different provider than the lead. Pins in
a project's policy are never overridden, a model with no tool isolation never gets an effect phase, and a refusal
is a failure code that reroutes. An optional external route scorer can rank candidates; it is off by default and
has no authority.
