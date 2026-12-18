# Providers and routing

## Providers are data

A provider is an entry in one registry, not code spread across the system. Each entry names its kind (an agent CLI,
or an API speaking messages, chat or responses), its driver, its capabilities (native steering, token deltas,
resume, subagents, structured output, sandbox modes, efforts), where its usage comes from, its cost basis
(`subscription`, `metered` or `local`), its transport, and the roles it may take.

## Computer-use reports

Each provider spec describes desktop and browser support as data: session on/off arguments, token-free requirements,
and the live tool names that must accompany a capture. Codex desktop requires both `computer_use` and the
`computer-use@openai-bundled` plugin; its browser level requires `browser_use`. Claude has browser support only,
through `--chrome`/`--no-chrome`, with the Chrome extension installed and its connection verified. Paseo reports
each configured provider's daemon-advertised level. An unknown feature or connection never counts as working.

At startup and at most daily otherwise, workers check the GUI login session, non-prompting macOS Screen Recording
and Accessibility permissions, and provider requirements. CLI/config or launch-context changes invalidate cached
passes. Probes and live sessions use the card-session launch context and sandbox. Registration and link beats
carry each agent's result; only a validated non-blank screenshot plus passed prerequisites establishes a level.
The shared `COMPUTER_USE_STALE_S` limit is 36 hours, measured from the actual live check, not a token-free refresh.

A live check runs only when the owner chooses **Check again** on Machines, never on a schedule. Its session holds the
display's screen lease like a card's session granted computer use (SCREEN-GUARD-01): it does not start while the owner
is at the machine or the screen is locked, unless the owner lent the screen, and the owner's input stops it. Checks
never change which ordinary sessions run with computer use. Both apps show Desktop, Browser only or Not available, the
failure reason and last check time.

## Computer-use requests

A card asks for computer use with a level and the apps and sites its sessions may use (COMPUTER-USE-REQUEST-01; see
[API](api.md#computer-use-requests) and [Security](security.md)). Each level's on and off arguments are data on the
spec. A session for a request gets only the requested level's on arguments and every other level's off arguments, so a
browser request keeps desktop control off.

Whether an agent can approve apps and sites ahead of time is data too: a level's `settle_apps` and `settle_sites` name
a file in the session's private CLI home, its format (`json` or `toml`) and the key path of a list the worker writes
the approved apps or sites to before taking the screen lease or starting the session. These lists replace earlier
grants, including clearing an empty list in a reused private home; shared CLI homes stay untouched. The built-in
Codex, Claude Code, omp and Paseo specs have none, because none of these CLIs documents a way to pre-approve apps or
sites in a private CLI home, so they take only
requests whose app and site lists are empty. A provider configured as data with a way to settle them can take the
others. A worker reports, per agent, whether it can settle apps and sites (`computer_use_settle`); an agent whose
session could not write its approvals stops being reported until the worker restarts. Paseo never takes a
computer-use step.

The current in-session site handler answers Claude in Chrome navigation permission requests against the card's sites:
when the request lists sites, an unlisted site is declined immediately, noted in the transcript and posted to the card
while the session continues. A request that lists no site (and an older `computer_use: true` step) limits no site, as
computer use did before requests existed.
The pinned Codex app-server schema (`0.153.4`) contains command and file approvals, but no app/site approval request
type. Supporting such a request requires a documented protocol registration; Kordlet does not guess a wire shape or
invent a CLI flag. This handler does not make an agent with no documented preapproval setting eligible for listed
apps or sites.

A plan can say that a task needs computer use (DESKTOP-AGENTS-01): it lists `computer_use` in the task's
`requirements.capabilities`, and the task then goes only to an agent that has computer use on the machine, also after a
failover or a repair. An agent has it when its worker's check says so, or when you name it for a worker that reports no
check, such as the Python worker: `POST /api/v1/nodes/<id>` with only `{"desktop_agents": ["codex"]}` (`null` clears
it). This grants nothing; it only says which agent to pick. An agent you choose on the card itself is kept, and while no
machine has such an agent the task goes where any task would.

## What a validation finds

A task that changed no source, such as a test round, and whose approved review lists defects labelled [P0] to [P2],
leaves one new task in To do with those findings (VALIDATION-FINDINGS-01); its own summary says so. The new task has
Auto off and does not start by itself: findings are an agent's words, so you decide. Tasks of an idea, repairs and tasks
that came from findings create none.

## Drivers

| Driver | Transport | Used for |
|---|---|---|
| `claude-cli` | Claude Code stream-json in and out | Lead sessions, reviewers |
| `codex-appserver` | JSON-RPC over stdio: threads and turns, steer, interrupt, deltas, rate limits | Lead sessions, reviewers |
| `codex-exec` | One process per turn | Fallback |
| `omp-rpc` | An oh-my-pi style agent harness over RPC | Agents configured as `omp` |
| `paseo-bridge` | A Node bridge to the local Paseo daemon, JSON lines in and out | Agents configured as `paseo` |
| `api-loop` | Kordlet's own tool loop over an Anthropic or OpenAI-compatible API | Controller roles (answers, judges, summaries); agents configured as `api-loop` on a local model |

Every driver maps its output into one vocabulary of transcript entries and passes a conformance suite before it is
used: capability probes that fail closed, isolation arguments per phase, event mapping from recorded transcripts,
failure codes, usage, steering, redaction canaries, exactly-once sends and bounded streams. Installing a kit must
leave `git status` clean and the provider's global configuration and login files byte-identical.

An agent whose approvals happen outside Kordlet (an executor that asks its owner through a channel of its own) is
configured on the worker's harness with `approvals = "external"`. Kordlet then never answers such an approval on the
owner's behalf and records none.

### Native subagents

A step may use its harness's own subagents unless its job says `"subagents": false` (the run's, else the project's
`publication.subagents`, default on; `docs/v2/ideas.md`, Subagents). A brainstorm and a context-only answer never get
them. Each driver uses its CLI's own switch:

| Driver | Subagents on | Subagents off |
|---|---|---|
| `claude-cli` | A plan and a review get `Task` beside their read-only tools (`--tools Read,Grep,Glob,Task`); the session's plan mode and tool list bind the subagents too. Writing stages have `Task` already. | `--disallowedTools Task` on a stage that would have it. |
| `codex-appserver`, `codex-exec` | `--enable multi_agent_v2` (or `multi_agent` on an older CLI), only when `codex features list` names it. The session's sandbox binds the subagents. | `--disable` for each listed multi-agent feature. |
| `omp-rpc` | A writing stage keeps omp's own setting (its `task` tool). A read-only stage lists its tools without `task`, because omp's bundled subagents may change files. | The session's private settings overlay adds `task.maxRecursionDepth: 0`. |
| `paseo-bridge` | The agent Paseo runs keeps its own setting; Kordlet does not switch it. | Not switched. |
| `api-loop` | None: Kordlet's own loop has no subagents. | None. |

A session whose step allows subagents but whose CLI has none for that stage (a Codex CLI that lists no multi-agent
feature or whose listing cannot be read, an omp read-only stage) runs without them, and its transcript starts with a
system entry `subagents` saying why. The implement prompt asks for subagents only when the step may use them: the
domain appends the paragraph `kordlet_domain::pipeline::IMPLEMENT_SUBAGENTS` to the task, so every kit's implement
template places it where it places `{{task}}`.

### Paseo

A `paseo` harness runs its agent (Claude Code, Codex or oh-my-pi) in the owner's local Paseo daemon, so the agent
shows in the Paseo apps and stays there after the session. Kordlet's session process is only a small Node bridge that
uses the installed Paseo client and the daemon's local credential; it never starts, stops or reconfigures the daemon.
The daemon, not Kordlet, runs the agent, so no sandbox of Kordlet's confines it: the registry marks the provider
`agent_host = "external_daemon"`, the session's sandbox profile reads `external_daemon:<mode>`, and the harness runs
only where the owner declared sessions unconfined (a project enrolled with `sandbox = "bypass"`, or a machine in
bypass mode: `run_mode = "bypass"`, the older `sandbox_default = "bypass"`, or the owner's switch on the Machines
page). A writing stage runs in the provider's unattended mode, a read-only stage in its planning mode (a provider
without one cannot take it; on a machine in bypass mode every stage runs unattended). Permission requests are denied by the bridge and shown
declined, or with `approvals = "external"` left to the owner in Paseo.

```toml
[harnesses.paseo]
binary = "/absolute/path/to/node"           # the Node the Paseo CLI runs on
package_dir = "/absolute/path/to/paseo-cli" # holds node_modules/@getpaseo
home = "~/.paseo"                           # optional: the daemon's home
provider = "claude"                         # claude, codex or omp; a model "omp/<model>" picks its own
model = "sonnet"                            # optional
mode = "bypassPermissions"                  # optional: a writing stage's mode
thinking = "high"                           # optional: when the job sets no reasoning effort
archive_on_close = false                    # optional: archive the agent in Paseo when the session ends
```

### The API loop as a worker's agent

An `api-loop` harness runs a plan, implement, review or answer stage through Kordlet's own tool loop instead of an
agent CLI. The worker asks the model for one tool call per turn and runs it itself in the session's checkout: `read`
and `search` for every stage, `edit` and `run` for an implementation only. The `edit` tool never writes the
checkout's Git metadata (a path with a `.git` component); a `run` command reaches Git directories only as the
session's OS profile allows, which keeps every Git directory read-only, and the worker checks the worktree's Git
administration after the session as for any confined session. Every `run` command goes through the sandbox helper
under the same OS profile any confined session of that stage gets, with the session's own environment, so an
implementation runs only on a node where Kordlet's OS sandbox applies; elsewhere it is refused before any request. An
implementation ends only through a `finish` that names commands it ran with `run` after the workspace last changed
and that exited 0. The workspace changes with an edit and with any command that changes its files (the loop
fingerprints the files, `.git` aside, before and after each `run` and before a finish), so a check run before a
`sed -i` or a `git apply` no longer counts. A command that shows nothing about the work does not count: a no-op or a
print (`true`, `echo`), a read-only inspection (`ls`, `cat`, `grep`, any `git` command, a `--version`), a file
operation, an interpreter running a trivial snippet (`python3 -c pass`), or a shell script whose exit status is masked
(`make test || true`, `make test; true`, `make test | tail`, `make test &`). When the project enrolls `test_commands`,
the finish must name one of them (the model is told which; one that shows nothing is never demanded). A
model that claims success without one is told so and, if it keeps claiming, ends at its turn budget with
`policy.budget_exhausted` and no result. Responses the loop cannot apply (cut off at the output limit, several tool
calls at once, a tool the stage does not offer, prose without a tool call) end the session with
`model.output_invalid`. Each model turn reports its tokens (and its cost when the provider says) as the CLIs'
sessions do, and the transcript shows the model's text and each tool call.

It is off unless the owner enrolls it. Reached directly, it runs on a local model only: the `openai-compatible` preset
at cost basis `local`, on a server on this machine (`127.0.0.1` or `[::1]`) or a host on the owner's network allowed
with `allow_http`. A metered provider's key never reaches a worker: an enrollment that names one with an endpoint or a
key file is refused and not offered; it runs through the controller's credential broker instead (below). A key
file, when the server needs one, is read by the worker process for each turn, must be the worker user's private file,
and is denied to the session's commands by their profile. The stage's role must be in `roles_allowed`: the preset allows `reader` (answer) and none of the
coding roles, which the owner adds one by one: `architect` (plan), `implementer` and `reviewer`. The worker offers the
harness in its registration only when the enrollment is taken, and its route is attested by a real micro-request (one
turn of at most 64 output tokens offering `finish` only), so it takes work only while the model answers.

```toml
[harnesses.api-loop]
endpoint = "http://127.0.0.1:8080"          # the server's base; /v1/chat/completions is appended
model = "local-coder"                       # the model asked for
loopback_unauthenticated = true             # or key_file = "/absolute/path/to/private.key"
# allow_http = true                         # for a host on the owner's network over plain HTTP
roles_allowed = ["reader", "reviewer", "implementer"]
max_turns = 40                              # optional, at most 60
timeout_s = 120                             # optional: the longest one model turn may take
max_tokens = 4096                           # optional: the output limit of a turn
```

**A metered provider through the credential broker.** An enrollment that names `custody_provider` runs its turns
through the controller: each turn goes up the worker's link v2 to the controller's model-turn route of the step,
bound to the step's lease, and the controller relays it to its custody process (`kordlet fx`), which attaches the key
from its custody store, checks the model and the spend cap, and calls the provider. The worker names no endpoint and no
key file (an enrollment that does is refused), needs no egress to the provider, and sees only the turn's content. It
needs link v2. Since no key is lent before a step is claimed, its route is attested by asking the controller whether it
could broker the route now (custody isolated, the provider's production terms, the model on its allowlist, the custody
process answering), with no model turn; the step's first turn is the model's own check.

```toml
[harnesses.api-loop]
preset = "openrouter"                       # anthropic-api, openrouter or openai-compatible: the wire
custody_provider = "openrouter"             # a [custody.providers.<id>] of the controller with production terms
model = "vendor/coder-model"                # on that provider's models allowlist
roles_allowed = ["reader", "reviewer", "implementer"]
max_turns = 40                              # optional, at most 60
```

The controller relays production turns only where the owner turned them on for that provider, only while custody is
`isolated`, and only with its custody process configured (`[custody] fx_socket`, `fx_config`, `fx_seal_key`,
`store_dir`); otherwise each turn ends the session with the reason and the owner's action (`policy.scope_denied`).

```toml
# kordlet.toml (the controller)
[custody.providers.openrouter]
slot = "metered/openrouter"                 # the custody store's slot of the key
usd_per_mtok_in = 0.5
usd_per_mtok_out = 2.0
max_spend_cap_usd = 5.0                     # the most one attempt may spend
models = ["vendor/coder-model"]

[custody.providers.openrouter.production]   # off unless present
account = "openrouter-main"                 # the controller account the spend is recorded against
step_cap_usd = 5.0                          # optional (default 5): one step, all its attempts
card_cap_usd = 25.0                         # optional (default 25): one card run, all its steps
day_cap_usd = 50.0                          # optional: the account per UTC day
month_cap_usd = 500.0                       # optional: the account per UTC month
max_turns = 60                              # optional (1 to 60): turns one attempt relays
```

Each attempt's lease gets the lowest of what is left of these caps (the account's own `card`, `day` and `month`
`spend_caps` apply too when they are lower) and of `max_spend_cap_usd`; a spent cap ends the session with
`quota.spend_cap_reached`, a used turn budget with `policy.budget_exhausted`. What each attempt spent is journaled on
its step with its account, and the account's day, month and total move with it; a session settled after midnight (or
the month's end) gives back only what it charged in the new day (or month). Leases of one account are computed one at
a time, and the journal's writer refuses a lease past a cap, so two steps starting at once never both get what was
left. An attempt keeps the provider and the model its first turn names (its lease allows that model only), and each
relayed turn is journaled, so a controller restart neither refills its turn budget nor ends the step: the restarted
controller takes the open session back while the custody process still holds it, and when the custody process
restarted too, the lost session counts its whole cap against the step and the account and the next turn opens a new
one with what is left. A worker checks its brokered route at most six times a minute.

A project takes it like omp and Paseo: name `api-loop` in its allowed agents or as its lead.

### Choosing omp or Paseo for a project

The controller accepts `codex`, `claude`, `omp`, `paseo` and `api-loop` wherever it takes an agent: in a worker's registration
(its harnesses, evidence harnesses and local profiles), in a project's `allowed_harnesses`, as its lead
(`planner_harness`), on a card and in retry failover. A project allows Codex and Claude unless the owner chose
otherwise, so omp and Paseo take work only in projects that allow them; choosing one as a managed project's lead adds
it to the allowed agents. Fallback between agents stays inside the project's allowed list. The owner's workspace
defaults and per-machine execution profiles cover Codex and Claude; an omp or Paseo session runs with the worker's
own `[harnesses.<name>]` settings, and the Machines view shows that mode (full access unless the worker reported
another) and counts it toward the bypass badge. A step that failed on a sandbox, or ran in a mode stricter than full
access, never fails over or recovers onto omp or Paseo. A project that allows only agents no online machine runs is not
ready, and a step left waiting past the ten-minute rehome window for such an agent says so on its card.

v1 does not understand omp or Paseo projects: before a `kordlet admin handback`, switch every project that leads with
or allows omp or Paseo back to Codex and Claude.

A worker that registers with an older controller, which knows only Codex and Claude and refuses the registration
over another harness, registers once more without the harnesses that controller does not know, and logs which it
left out.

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
  A key sent that way crosses the network in cleartext; `kordlet doctor` warns about it.

## API-loop providers for background roles

The controller's memory consolidator and the eval role's improver run as `api-loop` sessions. Each provider they may
use is one entry of a `model_providers` table: in `kordlet.toml` under `[policy.model_providers.<id>]` for the
controller, and in the eval configuration under `[model_providers.<id>]`. An entry becomes an `api-loop` provider
of the registry with its roles and cost basis, so role selection sees it.

| Key | Meaning |
|---|---|
| `preset` | `anthropic-api` (the Messages wire), `openrouter` or `openai-compatible` (the chat wire). Required |
| `endpoint` | The base address; the wire's route (`/v1/messages` or `/v1/chat/completions`) is appended. Required |
| `model` | The model asked for. Required |
| `roles_allowed` | The roles the provider may hold, for example `["consolidator"]` or `["improver"]`. Required |
| `key_file` | The file that holds the credential: a private regular file with one line, owned by the user Kordlet runs as, on a path without symlinks. Required unless `loopback_unauthenticated` is set. Relative paths in `kordlet.toml` are resolved against its directory; the eval configuration takes absolute paths |
| `loopback_unauthenticated` | `true` lets a provider on a literal loopback address (`127.0.0.1` or `[::1]`) run without a `key_file`. Default `false` |
| `allow_http` | `true` lets plain HTTP reach the endpoint's host when it is not loopback. Default `false` |
| `account` | The controller account a metered improver's spend is charged to. Required for a metered provider named by `improver`; a local one needs none |
| `cost_basis` | `local` or `metered`; the preset's when absent (`openai-compatible` is `local`, the others `metered`) |
| `timeout_s` | The longest one turn may take, 1 to 600. Default 120 |
| `max_tokens` | The model's output limit per turn, 1 to 65536. Default 4096 |

The endpoint must be HTTPS, or HTTP on loopback, or HTTP to the host named with `allow_http`, without credentials,
a query or a fragment. Only the literal addresses `127.0.0.1` and `[::1]` count as loopback: `localhost` or another
name is resolved like any host, so over plain HTTP it needs `allow_http`. The port is pinned, the scheme's default
when the endpoint names none. Redirects are never followed; a request is at most 4 MiB and an answer at most 4 MiB. The
credential file is read for each turn and refused when others can read it, when another user owns it, or when its
path passes through a symlink (name its real path); a refused file means no request is sent. With `allow_http` the
key is sent in cleartext: that is allowed for a network the owner trusts, and `kordlet doctor` warns about each such
provider.

**Loopback without a key.** Any process on the host can open a loopback port, so an unauthenticated local server
answers whoever reaches it, and whatever listens on that port answers the controller. A loopback endpoint therefore
needs a `key_file` like any other, or the owner's explicit `loopback_unauthenticated = true`, which accepts that any
local process could serve or read these turns. Use it only on a host where every local user is trusted.

**Which account pays.** A local provider (`cost_basis = "local"`) costs no account and runs the improver without an
eval budget. A metered improver must name its controller account with `account`; its usage is charged to that
account's eval budget alone, never to another account the controller holds, and a metered provider without one is
refused when the configuration is read.
The provider's reported usage (tokens, and the cost when it reports one) is logged for consolidation and goes to the
eval budget for the improver.

The consolidator uses the cheapest configured provider allowed the `consolidator` role, a local one before a metered
one. Without one it runs its deterministic steps only, as it did before. The eval role uses the provider its
configuration names with `improver = "<id>"`, which must be allowed the `improver` role. Without that key the
improver is skipped for want of a model. Either way the improver runs only where it ran before: in a scope set to
`shadow` or `auto`, on a custody-isolated host.

```toml
# kordlet.toml
[policy.model_providers.local-small]
preset = "openai-compatible"
endpoint = "http://127.0.0.1:8080"
model = "example-small-model"
roles_allowed = ["consolidator"]
loopback_unauthenticated = true

[policy.model_providers.hosted]
preset = "anthropic-api"
endpoint = "https://api.example.com"
model = "example-model"
key_file = "keys/provider.key"
roles_allowed = ["consolidator", "improver"]
timeout_s = 120
max_tokens = 4096
```

```toml
# the eval configuration
improver = "hosted"

[model_providers.hosted]
preset = "anthropic-api"
endpoint = "https://api.example.com"
model = "example-model"
key_file = "/path/to/keys/provider.key"
roles_allowed = ["improver"]
account = "example-account"
```

## Model calls on a worker's login

Without a provider key, the consolidator and the improver can run on a worker's existing harness login (a Codex
subscription). The controller never runs a harness itself, since that would run an agent as the controller's own OS
user. It queues a `model_call` step instead, and only a worker the owner allowlisted takes it.

- `answer` mode sends a prompt and an optional JSON schema. The worker runs Codex non-interactively in a fresh, empty,
  private directory with no repository and no tools (the isolation of a context-only answer). It checks the answer
  against the schema and returns the JSON.
- `workspace` mode also sends a bundle of text files (at most 1000 files and 4 MiB). The worker writes them read-only
  under `input/`, gives the session one writable `out/` directory and returns `out/result.json` only (at most 64 KiB,
  read without following a link). A session that changed anything outside `out/` is refused.

Every call runs with no saved session (`--ephemeral`), no execution rules and no user configuration, so nothing of it
stays in the worker's Codex history. A workspace session runs only under Kordlet's OS profile; a worker that cannot
apply it runs none. The profile lets the session write its own directory and nothing else, not even `/tmp`. Under the
home directory it reads only its directory, Codex's login store and the Codex installation. It cannot read the
worker's state, the other calls' and worktrees' directories or any project. Codex must read its own login, so the
session could read it too. An output that holds a credential-shaped key, a secret-shaped value or any value of the
login file is therefore refused whole. The worker removes leftover call directories when it starts.

The payload stays in the controller's content store, and the step names only its digest. The worker that claims the
step receives the payload with its claim and nothing else.

A call is offered only to a worker that meets all of these conditions:

- `[policy.model_calls] workers` names it.
- It opted in locally (`model_calls = true` in its own configuration).
- It offers the harness and is online.
- Its link beat, at most a minute old, attests the OS user it runs as and its host's boot identity. Model-call workers
  therefore need link v2.
- It does not run as root, and not as the controller's own OS user on the controller's host. The controller records its
  own user and boot identity at start, and compares hosts by boot identity, not by name. A worker whose `machine` is
  `controller_machine` also counts as on the controller's host.

A call that waits past its deadline (its session's bound plus `queue_wait_s`) is failed by the controller and holds no
place in the queue.

| Key | Meaning |
|---|---|
| `workers` | The worker ids a model call may run on. Required |
| `controller_machine` | The controller's host, as workers name their `machine`: also treated as the controller's host. Optional |
| `harness` | `codex` (the only harness for now). Default `codex` |
| `max_per_hour`, `max_per_day` | Calls queued per rolling hour and day, whatever became of them. Default 20 and 100 |
| `max_concurrent` | Calls running at once. Default 1 |
| `backoff_s`, `backoff_max_s` | After a usage or rate limit, no call is queued or started for `backoff_s`. Each further limit in a row doubles the pause, up to `backoff_max_s`. A success resets the count. Default 1800 and 21600 |
| `queue_wait_s` | How long a call may wait for a worker before the controller fails it unrun. Default 1800 |
| `replay_max_per_hour`, `replay_max_per_day` | Candidate replay sessions on the login queued per rolling hour and day, counted per replicate ([below](#candidate-replays-on-a-workers-login)). Default 6 and 40 |

The subscription is shared with the owner's own use, so the caps are conservative. Spend counts as subscription use,
never dollars. Each call's token usage is in its step result. The admin socket's `model-calls` op shows the caps,
what was used and any backoff.

The consolidator uses model calls when they are configured and no `model_providers` entry is allowed the role. The
improver uses them with `improver = "codex-login"` in the eval configuration, which also needs `controller_run_dir`.
Each improver attempt is one `workspace` call. The files are the trace tree the improver may read: the dev split, the
archive and the weaknesses, never a gate or sealed case. The worker returns the proposal in the JSON shape
`kit_propose` takes, and it then goes through the same checks. The eval role never waits for a call: a pass queues it,
later passes collect it, and a rejected proposal is queued again with the reasons, up to three attempts. A call still
in flight after `[model_calls] wait_s` is dropped. As before, the improver runs only in `shadow` or `auto` on a
custody-isolated host, so `observe` and `off` issue no call.

```toml
# kordlet.toml
[policy.model_calls]
workers = ["worker-ubuntu"]
max_per_hour = 20
max_per_day = 100
max_concurrent = 1

# the worker's configuration
model_calls = true

# the eval configuration
improver = "codex-login"
controller_run_dir = "/path/to/controller/run"
[model_calls]
wait_s = 3600
```

### Candidate replays on a worker's login

The eval role's gate pass replays each candidate and its champion on the scope's gate cases. By default a replay
runs the API loop on a provider key that the controller leases per attempt through its custody process, and the
eval role budgets it as metered spend. With `route = "codex-login"` in the eval configuration's `[replay]` section,
each replicate runs instead as one Codex session on an allowlisted model-call worker's own login. No lease is opened
and no key is used.

- **Who runs it.** A replay on the login is offered only to a worker that passes every check a replay worker passes
  (custody isolated, a dedicated OS user that is not the owner's, egress enforcement, a fresh canary, macOS or Linux)
  and every check a model-call worker passes (named in `[policy.model_calls] workers`, `model_calls = true` locally,
  offering Codex, a fresh attestation of its user and host, and not root or the controller's own user on the
  controller's host). Each attempt route checks this again. The worker also needs `[replay]` settings and the
  project enrolled, since the session's repository is built from the project's mirror.
- **The session.** It runs as Kordlet's `model_call` stage: ephemeral, with no rules, no user configuration and no
  MCP servers. It runs only under Kordlet's OS profile, writes only the replay's fresh repository at the case's base,
  and reaches only the provider's hosts through the egress proxy. Under the home directory it reads only that
  repository, the session's kit, and Codex's login and installation. It cannot read the worker's state, worktrees or
  project roots, the mirror, the verifier lane, the base copy or the other replicates' directories; it may read the
  toolchain the replay profile allows. The model and the reasoning effort are pinned to `[replay] model` and
  `[replay] effort` for both arms. The worker takes the patch under the replay profile, reports the session's end and
  the workspace's destruction, and only then gets the oracle. The verifier lane scores it as before.
- **The arm's kit, on both routes.** The controller names the kit each arm runs on: the layers a card's
  implementation step of the project runs on (the global, executor, project and project-on-executor champions), with
  the arm in its scope's place, merged over the builtin kit as a card's are and named by the merged hash. The worker
  fetches it for its lease and checks it. The session's task is the case's brief rendered from the kit's
  `implement` template, through the renderer a card's step is rendered by. The kit's always-on text (guardrails,
  playbook, tool notes) is added as every session's composed prompt carries it. On the login route the kit is also
  installed through the Codex surface for that session alone (skills and subagents). The API-loop route has no
  surface, so it applies the template and the always-on text only.
- **What can be gated.** Before a gate run the eval role compares the candidate's merged kit with its champion's.
  If nothing a replayed session is given differs (the implement template, the always-on files, and on the login route
  skills and subagents), the proposal ends inconclusive, spending no shot and no query. If the change touches only
  what no replay applies (another stage's prompt, the review rubric, routing, recovery, memory, retrieval or hooks),
  the proposal is rejected as not gateable, with the files named. A run whose arms recorded a different model, effort
  or harness version for a case is inconclusive too.
- **The patch, on both routes.** The patch is taken against the case's base commit by its hash, from a fresh
  temporary index filled from the base tree, with replace refs and excludes off and the repository's configuration,
  attributes and excludes put back first. A session that committed, amended, reset, moved `HEAD` or set index bits
  still hands back exactly what its working tree holds.
- **Hidden material.** The case's brief and accepted commit stay in the controller's content store. The worker that
  holds the lease receives them only for the session. The brief reaches the session's prompt and nothing else: the
  session is private (no transcript, delta or text is emitted, only its start record), a failure carries its category
  but never the session's text, the step names the case by the step's id, and the oracle goes out only after the
  workspace is gone. Nothing of the case reaches the journal in clear, `eval.db` or the board.
- **Caps and backoff.** Replays on the login have their own caps, counted per replicate session when queued:
  `replay_max_per_hour` (default 6) and `replay_max_per_day` (default 40) in `[policy.model_calls]`. They share
  `max_concurrent` with model calls (by default one session on the login at a time) and they share the backoff: a usage
  limit that any call or replay hits pauses both. A waiting model call takes the freed slot before a waiting replay.
  After a session hits a limit, the replay's later replicates are not run. A queued replay or call waits at most
  `queue_wait_s` (a call also its session's bound) while the slot is free: nothing expires while every session on the
  login is busy, and the wait counts again from when the slot frees. The eval role keeps at most
  `[replay] max_in_flight` replays of a run queued and unfinished (1 by default), so the next is queued when one
  finishes. A replay with more replicates than either cap is refused as malformed.
- **Accounting.** The subscription pays. No dollar is charged and the role's metered ledger is never read or written,
  so these replays run even at `metered_eval_usd = 0`. `replay-result` answers every record at cost 0, and `settled` as
  `{cost_usd: 0, cost_basis: "subscription"}`. The token usage of each replicate is in the step's result. The gate's
  one-shot rule (G6), inconclusive runs (an arm with no scored replicate spends no shot) and `observe`/`off` (nothing
  queued) are unchanged.

| `[replay]` key | Meaning |
|---|---|
| `route` | `custody` (default: the API loop on a custody-leased key) or `codex-login` |
| `model` | The model every session of both arms runs on. Required |
| `effort` | The reasoning effort every session of both arms runs with. Required with `codex-login`, refused otherwise |
| `max_in_flight` | With `codex-login`, the most replays of one run queued and unfinished at once, 1 to 64. Default 1 |
| `provider`, `wire`, `account`, `max_tokens`, `turn_timeout_s` | The custody route only; refused with `codex-login` (`max_tokens` and `turn_timeout_s` are ignored there) |
| `case_usd` | The custody route's dollar budget per replicate (required there); optional with `codex-login`, where a replay costs nothing |
| `case_wall_s`, `replicates`, `max_cases` | As on the custody route |

```toml
# kordlet.toml
[policy.model_calls]
workers = ["worker-ubuntu"]
replay_max_per_hour = 6
replay_max_per_day = 40

# the eval configuration
controller_run_dir = "/path/to/controller/run"
[replay]
route = "codex-login"
model = "example-codex-model"
effort = "medium"
replicates = 2
```

## The concierge (T1 answers)

`GET /api/v2/ask` answers every question at once with the T0 card, a projection of live state. The card's `deeper`
says which tier answers what the card cannot, on which route, and why. A client that asks with
`Accept: text/event-stream` gets the card as the first event and then the concierge's session under it.

The concierge is a short tool loop (at most 8 turns on a provider, 3 on a worker's login). It starts from a live digest
of at most 3,000 tokens, ordered from stable to volatile: projects, machines, cards in flight, running steps, waits.
Its tools are read-only and form a closed list: `state_query`, `card_timeline`, `explain_wait` and
`transcript_search`. A call to any other name ends the session and nothing runs. Tool output is redacted. Actions it
proposes come back as chips the owner may tap (`open_card`, `retry_step`, `steer_card` and a few others). Each chip
says `executed: false`, and the concierge never acts. At most two sessions run at once.

The route, in this order:

1. A `model_providers` entry with the `concierge` role, local before metered, on a key the controller holds. This route
   is used only when the controller's custody check says `isolated`. On a `shared_user` host, or before the first
   check, it is skipped and the reason says so. A project whose privacy list does not name the provider is withheld
   from the digest and the tools.
2. Model calls on a worker's login (`[policy.model_calls]`). Each turn is one `answer` call: a fresh, empty directory,
   no repository, no tools. The controller runs the read-only tools between calls. A project whose privacy list does
   not allow the harness is withheld from the digest and the tools.
3. Neither: T1 is skipped. A question that needs more goes to an evidence-only answer in the project's workspace
   conversation (`POST /api/v1/ask`, v1's isolation), which `deeper.t2` names.

```toml
# kordlet.toml: T1 on a provider key, used only where custody is isolated
[policy.model_providers.hosted]
preset = "anthropic-api"
endpoint = "https://api.example.com"
model = "example-small-model"
key_file = "keys/provider.key"
roles_allowed = ["concierge"]
```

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
