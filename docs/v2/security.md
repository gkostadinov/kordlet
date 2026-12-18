# Security

Kordlet runs agents that change code and machines on your behalf. This page says what it protects, how, and what
it does not protect. Report vulnerabilities privately; see [`SECURITY.md`](../../SECURITY.md).

## Trust model

- **One owner.** The owner signs in with a passkey verified by Kordlet's own WebAuthn code. Sessions are opaque
  tokens stored hashed, in an `HttpOnly`, `SameSite=Strict` cookie that is also `Secure` when the controller is
  served over HTTPS, which is how it should be reached from anywhere but loopback. Every state-changing `/api/v2` request
  must carry the exact configured `Origin` and an `Idempotency-Key`.
- **Everything an agent produces is data.** Task text, retrieved documents, model output, transcripts, peer
  messages and hub messages never grant authority. A planner cannot change authorization, enroll a machine, supply
  a command, or approve anything.
- **Trusted commands come from configuration.** Test, evidence, merge and deploy commands are argv arrays in the
  private project profile. No shell; model output never becomes a command.
- **Credentials are scoped.** Workers, brains (automation clients) and MCP participants each have their own
  token. Brain and participant tokens are limited to projects and capabilities; a participant token works only on
  the MCP endpoint and cannot approve, publish, merge, deploy, delete or change machines. No token appears in a URL.

## Execution security

**Session screenshot evidence (COMPUTER-USE-EVIDENCE-01).** Only a session granted computer use collects inline
images returned by its own computer-use or browser tools. Codex app-server, Claude stream-json and omp extract
these bytes before transcript normalization replaces images with `[image]`. Kordlet never takes a screenshot for
this collection, follows an image URL, or reads a tool-supplied image path. Ordinary sessions collect nothing.
A tool counts as a computer-use or browser tool only by whole words of its name (split at every character that is not
an ASCII letter or digit): one word must be `browser`, `computer` or `screenshot`, and no word may name code, a shell
or files (`eval`, `exec`, `repl`, `js`, `javascript`, `script`, `code`, `shell`, `node`, `file`, `upload`, `image` and
the like). Substrings never count, so `mcp__retrieval__search` or `evaluate_report` are not screen tools. A
code-running tool can return any local image, so its result is never collected, even when it drives a browser or the
desktop: Codex's REPL-based browser and computer-use plugins (`node_repl`, `cua_repl`) and omp's `eval` yield no
session screenshots; their MCP browser tools (`playwright.browser_take_screenshot`, `mcp__<server>_<tool>`) do.

Only PNG session images are kept: the worker decodes no other format, so a JPEG, WebP, GIF or other non-PNG image
(by its bytes' signature or its media type) is skipped as `unsupported_format` before any judging and never written
to disk. The worker judges each PNG with the existing screenshot judge, dropping blank or corrupt images.
It accepts at most 8 MiB per image and keeps at most 24 images and 96 MiB per step attempt. A bounded private disk
spool selects the first, last and evenly spaced intermediate observations; when the spool reaches 96 MiB or 4,096
files it progressively thins observations across the session, preserving the first and newest. No session-long
collection of image bytes is held in memory. Seen, kept and skipped counts include rejected images and upload
failures, with one `skipped_reasons` entry per skipped image. Collection errors or no images do not fail the step,
and never change its outcome: a cancel stays a cancel when its head cannot be read, and a session whose result is
rejected afterwards (a read-only stage that changed its checkout, a nested repository) still uploads what it kept.

As with other evidence, session privacy restrictions remain in force. Tool metadata passes the session's secret
redactor; image payloads containing recognizable textual secrets are withheld, and PNG ancillary metadata is
removed before storage. This is not OCR or pixel masking: secrets visibly rendered in pixels cannot be reliably
identified by the textual redactor. Screenshots remain private evidence under the existing artifact access and
retention rules; no second image store, transcript copy, shared-hub upload or public export is created. The private
spool lives in the worker's own state directory (`<state>/session-screenshots/<attempt>-<nonce>`), which a confined
session's profile denies, never in the attempt's evidence directory, which an implement session may write. It is
created 0700, and before every write, read and removal the worker checks it is still that directory (not a symlink,
the same device and inode, owned by the worker, 0700) and reaches its files without following a link, so a spool
replaced by a symlink is refused and never written through or deleted. The spool is removed when its attempt
finishes.

Each stored image has a content-addressed `screenshot` receipt labelled `live_capture`, identifying its session
time, tool, requested computer-use level, attempt and resulting source head. Later heads make it stale. Owner
input (`screen_unavailable`) and cancellation preserve images already collected for that attempt. Review receives
current-head session images alongside capture inputs, explicitly marked as the agent's own session and advisory;
they do not establish an independent capture, passing tests or correctness.

- **Sandboxed by default; bypass is an explicit enrollment.** A new enrollment runs read-only phases with no write
  access and implement phases in a workspace-write sandbox with a constructed environment. One sandbox layer is
  used per session, either the agent CLI's own tool sandbox or Kordlet's OS profile (Seatbelt on macOS, Landlock on
  Linux), and the attestation records which. Bypass (no sandbox) is opted into per project and machine, at tier 3,
  shown as a badge on every card that uses it, and recorded on every attempt. Windows runs no phase that requires a
  sandbox until its hardening lands.
- **A machine runs in `bypass` or `system` mode.** The worker's `run_mode` (`"system"` by default; the older
  `sandbox_default = "bypass"` means `run_mode = "bypass"`, `"sandboxed"` means `"system"`) names it, its registration
  states it, and the owner can override it per machine from the Machines page (`POST /api/v2/machines/<worker>/run-mode`
  `{"mode": "bypass" | "system" | null}`, owner only, journaled as `system.machine_run_mode`; null clears the
  override). No worker, brain, MCP participant or hub principal can change it. The controller sends the owner's mode
  with each claim of that worker (`machine_run_mode`, with the override's revision `machine_run_mode_rev`, raised by
  every change, a clear included) and the worker applies it without a restart. Each job runs in the mode of its own
  claim (the owner's mode it carries, else the configured one), decided once when the job starts and used for every
  session and every Git check of that job, so jobs running side by side never change each other's mode and a
  read-only stage's head check and its session's permission mode always agree. What the machine attests follows the
  newest override it has seen: a claim whose revision is older than one already seen changes nothing. In `system` mode everything on this page holds. In `bypass` mode every stage of every project on that
  machine runs with its CLI's bypass mode (Claude Code `bypassPermissions`, Codex
  `--dangerously-bypass-approvals-and-sandbox` or `danger-full-access`, full access for omp and Paseo), read-only stages
  included (a plan, review or answer gets every tool; a brainstorm keeps its isolation), with no Kordlet OS profile,
  no egress proxy and no deny rule of Kordlet's in the CLI's settings, and its trusted commands run unconfined;
  provider keys are still stripped from the environment. What does not depend on the CLI's permission mode stays: a
  read-only stage that left changes or moved its head is rejected, evidence and tests are judged by the worker and
  the controller, review still judges the change, and merge and deploy stay the worker's own steps. What needs
  Kordlet's profile is never run unconfined on such a machine: a model call's workspace and an API-loop session are
  refused there with the reason, and the scheduler offers them, and a replay's session on a worker's own login, only to
  machines in system mode. A context-only answer does run on a bypass machine (owner, 2026-11-27): its CLI keeps the
  read-only permission mode and gets no tools, no repository and no MCP servers, so it reads only the context it is
  given; what it lacks there is only the OS profile's second line of defence. A private-history answer is the exception: its prompt carries an archive excerpt that the
  CLI's own user configuration (hooks, settings) would see without the private CLI home only Kordlet's profile brings,
  so it still waits for a machine in system mode, and the worker refuses it on a bypass machine. A replay always runs under its own profile, whatever the machine's mode. The route
  attestation of a bypass machine says so (`bypass: true`, no layer, no canary), the session record reads
  `none:bypass`, and the Machines page badges it. A prompt-injected session on a bypass machine can do whatever the
  worker's OS user can, push included.
- **The screen is the owner's unless they are away or lend it (SCREEN-GUARD-01).** Every session starts with screen
  control off through its own per-session flags (Codex's computer-use, browser-use and in-app-browser features and
  its bundled computer-use plugin disabled; Claude Code without Chrome), unless its step is granted computer use (by
  its card's request, below) and the session holds its machine display's screen lease, one per display, taken before
  the session starts and released when it ends, is cancelled or crashes, or the worker restarts. The worker grants the lease only while the console is unlocked and the owner's hardware input has
  been idle for at least the machine's threshold (600 s unless the owner set 60 to 86400 s) or the owner lent the
  screen (until a time at most 7 days ahead, or until taken back); a locked screen is never used, lent or not, and a
  machine that cannot read its console state or idle time grants nothing. Real input during a session stops its
  computer use at once: the worker cancels the session (its work kept as other cancellations keep it), releases the
  lease and reports `screen_unavailable`, and the controller puts the step back in the queue with the reason "The
  owner is using the screen", spending no attempt and starting no recovery; a merge, a deploy or a step that may have
  published is never requeued so. A step requeued so is held back up to 10 minutes (its `recovery_not_before`, which
  every claim honours) and given back early by a beat of one of its project's machines that reports its screen
  `free`; whichever machine takes it, its own guard still decides, and at most one session per display holds the
  lease. Only the owner lends, takes back or sets the threshold (`POST /api/v2/machines/<worker>/screen`, which
  refuses every caller but the owner before it submits the owner's command, journaled as `system.machine_screen`); no
  worker, brain, MCP participant or hub principal can. The worker reads the settings with its own credential
  (`GET /api/v2/workers/<worker>/screen`) and treats its screen as not lent when it cannot. What the worker reports about its
  screen is its own claim, checked for shape only: a worker's credential could report `free` falsely, so the guard
  trusts enrolled workers as the rest of this page does. All live workers use one fixed machine-local private lease
  scope, independent of their state roots. Another OS user fails closed on that scope's ownership check; changing
  the worker's OS user requires the owner or administrator to clear the old scope after its sessions have ended.
  Paseo exposes no per-session feature/plugin flags and runs the agent outside the worker's process tree, so Kordlet
  can neither switch screen control off for one Paseo session nor bind computer use to its screen lease: a step
  granted computer use is refused on Paseo before startup (use a directly supervised Codex, Claude Code or omp
  harness for it), and a Paseo session not granted computer use runs under the daemon's own configuration, as before
  the screen guard; keep screen control disabled in the Paseo daemon to keep the screen the owner's.
- **A step is granted computer use only by its card's request in force (COMPUTER-USE-REQUEST-01).** A card's request
  names a level (`none`, `browser` or `desktop`) and the macOS apps (desktop only) and sites its sessions may use; a
  step's older `computer_use: true` without a structured request reads as desktop with no apps and no sites. A
  malformed structured request or explicit `none` grants nothing. The request in force is copied to every
  step the card's run queues but a merge or a deploy, which drive no screen. Such a step goes only to a machine whose
  agent has a checked level that covers it (stale, missing or malformed reports cover nothing), never to Paseo, and
  only to a worker that understands request settlement. Trusted command steps without an agent still settle app
  approvals before running commands; they have no agent level or CLI home. An agent session gets only the requested
  level's flags turned on; every other level's stay off (a browser request keeps
  desktop control off), and the screen lease above is still needed.
- **The owner settles every request and every app before a session starts (COMPUTER-USE-REQUEST-01).** The owner's own
  request is in force at once. A request set or changed by anyone else (a brain, an MCP participant, a hub principal)
  grants nothing: it waits as a tier 2 approval of kind `computer_use_request` in the approvals inbox, and comes into
  force only when the owner approves exactly that level, app list and site list; any later change needs approval
  again, and a declined or expired one is dropped. Each machine has an app allow-list that only the owner sets
  (`POST /api/v2/machines/<worker>/apps`, owner only, journaled as `system.machine_apps`); no worker, brain, MCP
  participant or hub principal can change it. An app the request lists that is not on the machine's allow-list needs
  the owner's approval for that card on that machine before the session starts (kind `computer_use_app`: Approve once,
  Approve and allow on this machine, or Decline). Meanwhile the step goes back to the queue without taking the screen
  lease and without spending an attempt, held up to an hour and given back as soon as the owner decides; a declined app
  sends it to another machine. Settlement precedes reservation commands, Git and preflight. The approved apps and
  sites replace earlier grant lists exactly in the session's private CLI home, including empty lists, before the screen
  lease is taken; they never change the shared `~/.codex` or `~/.claude`. An agent that cannot approve a listed app or
  site ahead of time is refused before anything starts, and that machine is not offered the step again; none of the built-in agents can today (see
  [Providers](providers.md#computer-use-requests)), so they take only requests that list no apps and no sites. Inside
  the session, supported computer-use permission requests are matched against the request. The current driver handles
  Claude in Chrome navigation prompts: when the request lists sites, an unlisted site is declined, noted in the
  transcript and recorded on the card (`card.computer_use_noted`); a request that lists none limits no site. The
  session goes on, and nothing waits for the owner on the screen. A changed or revoked request reaches every step of
  the card's run but merges and deploys, whatever its status, so a retried or requeued step never runs with the old
  one; a session already running keeps what it started with, and a worker whose claim no longer matches the
  controller's request starts nothing (`request_changed`). Whether a worker's
  agent can approve apps and sites ahead of time (`computer_use_settle`) is the worker's own
  claim, checked for shape only: the controller routes by it, but an app is still used only after the owner's
  approval or under the owner's allow-list, and a worker that could not write a session's approvals stops claiming it
  for that agent.
- **A private CLI home per confined session.** Under Kordlet's OS profile a session never runs its CLI in the
  CLI's shared home (`~/.claude`, `~/.claude.json`, `~/.codex`): what a session could write there (hooks, settings,
  MCP servers, a notify command, instructions) a later unconfined session, or the owner's own sessions, would run,
  and the shared home holds every project's transcripts. Each session instead gets a temporary directory of its own
  (named by `TMPDIR`, `TMP`, `TEMP` and `CLAUDE_CODE_TMPDIR`, with private caches in it named by `XDG_CACHE_HOME` and
  `npm_config_cache`) and a private CLI home (`CLAUDE_CONFIG_DIR` and `CLAUDE_SECURESTORAGE_CONFIG_DIR`, or
  `CODEX_HOME`), both 0700 under the worker's state directory. With its workspace and an implementation's evidence
  directory, they are the only places a session writes (a read-only session: only the first two). The session can change what is inside them but never remove, rename or replace the
  directories themselves (nor a workspace-write session its workspace), and the worker reaches what is inside a home
  only without following a link and only while it is the directory made for the session.
- **The login a confined session gets.** The worker puts in the home only the login part of the CLI's credential
  (Claude Code's `claudeAiOauth`, read on macOS from the keychain item the CLI keeps, never the tokens of its MCP
  servers; Codex's tokens or API key) and its own minimal settings (the model and reasoning effort the CLI's settings
  name, nothing else). The refresh token stays out whenever the access token outlives the session's deadline with ten
  minutes to spare (Claude Code refreshes five minutes before `expiresAt`, in milliseconds; Codex when its access
  token's `exp` passes or its `last_refresh` is eight days old): the CLI then treats the login as one it cannot
  refresh, a session can neither rotate the owner's login nor sign it into another account, and nothing is copied
  back at all. Neither CLI has a command that refreshes a login without a model request, and the providers document
  no endpoint to check a token's account, so a session that would outlive its access token (a short-lived token, a
  four-hour stage) still gets the refresh token, but only one live session per login holds it at a time (recorded
  under a lock shared by the worker's sessions): two sessions with the same refresh token would race to refresh it,
  and the one that rotated it second would hold a spent token. Another session that would outlive its access token
  then runs without the refresh token, its deadline cut to when the access token stops serving it (it ends as a
  timeout and is retried); one the access token would serve for less than five minutes does not start, but waits up to
  ten for the holder to end (it then takes the refresh token, or the fresher login the holder merged back) and
  otherwise fails as a transient login problem (`login_busy`) that recovery retries without a code repair. The holder
  is known to the worker process itself, so a holder whose record could not be removed when it ended holds nothing. For that session alone, when it ends, only the refresh fields of its
  login (Claude Code's access and refresh token, `expiresAt` and `refreshTokenExpiresAt`; Codex's tokens and refresh
  time) are merged into the owner's login as it is then, keeping its other keys (`rateLimitTier`,
  `subscriptionTypeSource`, ...), under a lock shared by the worker's sessions. The owner wins: the merge happens only
  while the owner's refresh token is still the one the session got, and only for the same login (Claude Code: the same
  plan and at least the same scopes in any order, OAuth tokens by their prefixes, an access token expiry between an
  hour ago and 30 days ahead and a refresh token expiry within 400 days; Codex: the same ChatGPT account and user as its
  ID and access tokens name them, the same API key, a refresh time no earlier than the one it started from). A new
  refresh token without its own expiry drops the old token's. A refused merge of a refresh token the session rotated
  is logged as an error with its reason (never a token), since the owner's CLI may then have to sign in again. That
  session could still hand back another account's login that passes these checks (Claude Code's tokens are opaque,
  Codex's are not signature-checked); it is the residual risk of a session that outlives its access token.
- **What a confined session keeps between turns.** A read-only session's home goes when it ends. An implementation's
  is kept for its worktree, without the copy of the login between turns, and each turn of the card's lead session gets
  a home of a new name (so a process an earlier turn left running keeps no grant on it) into which only the resumed
  session's saved transcript is carried (Claude Code's `projects/<worktree>/<id>.jsonl`, Codex's rollout naming the
  thread; at most 16 files and 256 MiB), never settings, instructions, memory or environment. A home's name is taken
  under a lock; a home goes when its worktree does, and the worker's start removes what a stopped worker left.
- **What a confined session reads and starts.** Besides the standard denies, the profile denies every relocated CLI
  home and Kordlet place (`$CODEX_HOME`, `$CLAUDE_CONFIG_DIR`, `$CLAUDE_SECURESTORAGE_CONFIG_DIR`, `gh`, `gcloud` and
  `kordlet` under `$XDG_CONFIG_HOME`, `kordlet` under `$XDG_DATA_HOME`), every other tool's credential the worker's
  environment relocates (`$GH_CONFIG_DIR`, `$DOCKER_CONFIG`, `$AWS_SHARED_CREDENTIALS_FILE`, `$AWS_CONFIG_FILE`, each
  file of `$KUBECONFIG`, `$GNUPGHOME`, `$CLOUDSDK_CONFIG`, `$AZURE_CONFIG_DIR`, `$NETRC`; never one naming the root,
  the home directory or a directory above it), the worker's token file and managed projects' sources, the worker's whole state directory and its whole worktree root (also outside the state directory). Below
  them the session gets back only its own worktree, the Git directories that worktree uses when they lie inside the
  project's mirror or enrolled root (a rewritten `.git` file pointing anywhere else is not followed), the empty hooks
  directory and what the worker made for this session alone (its kit, its review or integration inputs, its evidence
  directory, the dependency environment it is told to use): never another card's worktree, inputs or evidence,
  another project's mirror, a model call's or a private answer's directory, the worker's receipts, spool or locks, or
  another session's places. Nothing comes back below a denied path unless one of the worker's own roots lies between
  them, so the worker's state directory may sit below a standard deny (`~/.config/kordlet/worker-state`). Every Git
  directory stays read-only, the worktree's own included: a session can inspect, but neither stage nor commit, merge
  or stash inside the sandbox, and a step whose instructions ask for that (several parallel steps merged with
  conflicts) is asked only to resolve them: the worker records that merge, merges each other step's head itself and
  gives the session one more turn for each conflict that leaves (a session without Kordlet's profile keeps v1's
  instructions to commit and merge itself). A session that could write the worktree's Git directory could point
  `commondir` at a repository of its own, whose configuration (a clean filter, a textconv, a merge driver) the
  worker's own Git commands would run after it, or move `HEAD` and `MERGE_HEAD`. So for a session under Kordlet's
  profile, when it ends and before any Git command of the worker's runs in the worktree, the worker checks the
  worktree's Git directory from its own record of the `.git` file it made: the shape `<common>/worktrees/<name>`, a
  `commondir` and a `gitdir` that lead back to the project's repository and the worktree, no sequencer, rebase,
  cherry-pick, revert or bisection state, and the same `HEAD` and `config.worktree` and no `MERGE_HEAD` it did not
  leave; otherwise the stage is refused with the reason and nothing is staged or committed (a timed-out stage too:
  its unfinished work stays in the kept worktree, uncommitted). From then on every Git command of the worker's in
  that worktree names the checked Git directory, common directory and work tree outright (`GIT_DIR`,
  `GIT_COMMON_DIR`, `GIT_WORK_TREE`), and a nested repository the session left is never recorded as a submodule entry
  the base did not have. A session without Kordlet's profile (bypass, the CLI's own tool sandbox) keeps exactly v1's
  check of the `.git` file, and its own commits, branch switches and merges stay its own. A job's worktree is pinned
  as soon as the worker makes or takes it (a new worktree, a lead turn's reclaimed path, a warm card's worktree, a
  worktree in the owner's checkout), for the whole job: its Git directory is checked from the repository's side, and
  every Git command of the job there names it outright, the bundles' merge, the integration and the checks before the
  session included, so a process an earlier confined session left running that rewrites the `.git` file of a reused
  worktree steers none of them; the job is refused when its `.git` no longer names that directory. Every worker Git
  command in a job, owner-checkout or warm worktree after a session (retention, reclaiming, a warm card's reuse,
  finishing's clean of ignored files) runs only through one check of the worktree (`PinnedGit::check`): its `.git` must name
  `<repository>/worktrees/<name>` of a repository the worker made it from (the one its registry entry records, the
  owner checkout it names, a project mirror), with a `commondir` and a `gitdir` that lead back; that Git directory and
  the worktree are then named outright, with no hook and no filesystem monitor, and a worktree that fails the check
  is kept with no Git command run in it. The check before and after a confined session is the same one, with the
  snapshot above added. During a confined session's job the worker's own Git commands in its worktree also run
  without a process inside a submodule (`core.fsmonitor=false`, `diff.ignoreSubmodules=dirty`,
  `submodule.recurse=false`, `status.submoduleSummary=false`), so a nested repository's own configuration never runs
  there while a moved submodule pointer still shows, and so does a read-only stage's check of its checkout after a
  confined session (`git status --porcelain --ignore-submodules=dirty`); retention's status runs with
  `--ignore-submodules=dirty` for every worktree and checks a filled submodule's own work without its configuration.
  Every other in-job Git command, an unconfined read-only stage's check included, keeps v1's submodule handling. The
  worker stops a session's whole process tree when it ends: its process group, every descendant it saw while tracking
  the tree (every quarter second), wherever it moved to, with the descendants of those it saw (a daemon the session
  started, such as a terminal multiplexer's server, goes with what it started since), and the members of the process
  groups they started, so a process started moments before the stop, which stays in its parent's group, goes when the
  stop kills that parent; each group is read again before it is signalled, and one that emptied, or whose id names
  another process, is never signalled again. Tracking forgets a process once it exits, so a session that has started
  thousands of short-lived ones over hours still records a new one (up to 1024 live at once; the worker logs a warning
  past that). On Linux the session's first process is also a child subreaper (`PR_SET_CHILD_SUBREAPER`), so a process
  its tools orphan or detach into a session of their own (`setsid`) stays below it while it runs and is seen and stopped
  with it. What survives is a process that left the tree within the last tracking interval before the session's first
  process exited (on Linux), or left it by starting a session or group of its own (`setsid`, `setpgid`) and being
  orphaned between two readings (on macOS, which has no subreaper): it keeps writing the workspace under the same
  profile, though never a Git directory; the pinned commands and the submodule settings are what keep its later changes
  from steering the worker's Git. The instruction files a CLI looks for
  above its worktree (`CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md`, `AGENTS.override.md`) read as missing in those
  denied directories; on macOS any other file there reads as refused (`EPERM`, not `ENOENT`), which a tool that
  searches upward for its own configuration may report, while on Linux a missing one reads as missing. On macOS no
  confined session reaches the keychain's services, so a tool that keeps a secret there does not find it:
  `git-credential-osxkeychain`, `gh` with its token in the keychain, `docker` and `npm` credential helpers, and the
  `security` command all fail inside the sandbox. Nor can a confined session start anything outside it: Launch
  Services' opening (`open`, an application, a `.command` file), its registering of applications and default handlers
  (`com.apple.lsd.modifydb`) and Apple events are denied, while its database stays readable for developer tools.
  Nor does it reach a Unix socket but those in its own places, since every such socket of the worker's user (the
  systemd user manager and the D-Bus session bus, so `systemd-run --user`; a tmux or screen server; an SSH or GPG
  agent; Docker's socket; launchd's listeners) would run code outside the sandbox or speak for the user. On Linux, where
  Landlock does not govern a connection to a socket bound to a path, a seccomp filter lets `socket` make only a TCP
  stream (IPv4 or IPv6, protocol TCP: not SCTP or MPTCP, which Landlock's TCP rules do not cover) or a netlink routing
  socket (the kernel's routing and device tables, which the C library reads for the interface list and which reach
  nothing off the host) and refuses `io_uring_setup` (a socket pair stays), so a
  tool there cannot use a Unix socket of its own either, nor UDP (Landlock does not filter it: a DNS query or any
  datagram to any host), ICMP or a raw socket; where the kernel has Landlock ABI 6 abstract Unix sockets and signals are scoped to the session too. On
  macOS the profile denies every Unix socket but those in the session's temporary directory, private CLI home and
  evidence directory and a workspace-write session's workspace, and every signal to a process outside the sandbox;
  neither CLI needs another (they reach their provider through the egress proxy on loopback TCP, which resolves the
  host name, so not even the system's resolver or log socket is reached). Such a session's environment names none of
  the user's sockets (`DBUS_SESSION_BUS_ADDRESS`, `DBUS_SYSTEM_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `SSH_AUTH_SOCK`,
  `SSH_AGENT_PID`, `GPG_AGENT_INFO`, `TMUX`, `TMUX_PANE`, `STY`). On macOS Claude Code's own cache (`~/Library/Caches/claude-cli-nodejs`) stays
  unwritable; the CLI runs without it. Bypass and the CLI's own tool sandbox are unchanged.
- **The CLI's own deny rules never cover a session's own places.** A Claude Code session on a kit gets the frozen
  credential rule as `permissions.deny` in its kit's settings. No rule covers the session's worktree, its session
  directory (the kit) or anything else the worker hands it (its inputs, evidence directory, the Git directories its
  worktree uses, its checkout's root): a credential directory that holds one of them, such as `~/.config/kordlet`
  with a worker's `state_dir = "~/.config/kordlet/worker-state"` below it, is denied around them, and only the
  directories on the way to the granted ones stay readable. In each directory on that way every entry there when the
  kit is installed gets its own rule (`keys/`, the token files, `worker.toml`, `hub.toml`, another card's worktree,
  the CLI homes; the worker makes its per-job state directories first), and pattern rules hold for what is made there
  later: `keys/**`, `cli-homes/**`, `*.toml`, `*.key`, `*.token`, `*.pem`, and every name but the ones on the way.
  Claude Code's deny always wins and its globs have no portable negation, so "every name but the session's own card"
  is spelled with positive bracket ranges, prefix by prefix (a name of letters, digits, `.`, `_` and `-`; a sibling
  that differs from the session's own only in letter case is denied only where the CLI ignores case). The way is
  followed by the granted paths' names, through a symlinked state directory as through a real one, and no rule that
  could cover a granted directory is written. A state directory below a credential directory is not refused, but the
  worker logs a warning when it checks its configuration and its route attestation carries the note (`notes`); a state
  directory elsewhere keeps the frozen rule whole. A permission prompt routed to Kordlet judges a path inside the
  session's own working directory by its part below it, so the session's own files are never taken for credentials; a
  path in any other root of the envelope is judged whole, and every path is judged as written and as resolved, so a
  link in the worktree that leads into a credential directory names that credential. Codex has no deny rules of its
  own; its sessions rely on the OS profile.
- **Trusted commands run under the same profile.** A project's test commands, evidence commands, dependency setup
  and runtime probes run the code a session wrote (a `conftest.py`, a test script, a planted `node_modules/.bin`),
  so on an enrollment whose sessions run under Kordlet's OS profile they run under it too: writes only in the job's
  worktree, a temporary directory of the job's own (named by `TMPDIR`, `TMP`, `TEMP`, with private caches named by
  `XDG_CACHE_HOME` and `npm_config_cache`), its evidence directory and its project's own package-manager caches
  (`dependency-cache/confined/<project>`, never another project's, nor the ones an unconfined job's installs use);
  every deny a session gets (the CLI homes, the worker's token file, state directory and other worktrees, relocated
  homes and credentials); the worktree's Git directories read-only; and network only through an egress proxy of the
  job's own for the project's package mirrors (`egress.mirrors`), else loopback only, so an install that needs the
  registry needs its mirror listed. They get a session's Unix-socket rules too: on macOS a project's test suite can
  bind and reach Unix sockets only inside its worktree, its temporary directory and its other own places, and on
  Linux it cannot open a Unix socket at all (a `socketpair` still works), so a suite that talks to a database, a
  container engine or another server over a Unix socket outside them fails there. Nor are they told where the
  user's sockets are (the variables a confined session loses, `SSH_AUTH_SOCK`, `XDG_RUNTIME_DIR`, the D-Bus buses,
  ...). The worktree is pinned to its checked Git directory from the moment the worker makes or takes it, like
  every job's; from the start of a confined job its Git commands there also run as after a confined session (no
  filesystem monitor, no process inside a submodule), since such a command could fill a nested repository. Otherwise
  the command's environment, argv and receipts are v1's, except that on macOS it does not inherit
  `NODE_USE_SYSTEM_CA` (Node would ask the keychain, which the profile keeps out of reach, and stop). Imported and
  bypass enrollments, and one whose sessions run under the CLI's own tool sandbox, keep v1's unconfined commands: an
  owner whose project's suite needs sockets, other networks or caches outside these places opts that project out by
  enrolling it unconfined (`sandbox = "bypass"` on the project's enrollment on that worker, badged and recorded as
  every bypass is), which unconfines its sessions too. Merge and deploy commands are never confined: they need the
  owner's credentials and network.
- **Constructed environment.** Agent processes start from an empty environment plus an allowlist (`PATH`, locale,
  the project's declared variables, `KORDLET_*` metadata). Provider keys and other key-shaped variables are removed.
- **Egress.** Each phase gets a host allowlist enforced by a loopback CONNECT proxy, because OS sandboxes cannot
  filter by host name. Each confined session gets its own proxy, which asks for a random credential that only that
  session's environment carries (the proxy URL's userinfo), so another session on the same host cannot use it by
  connecting alone. A confined session with network connects only to its own profile's loopback ports, its proxy's and
  its Kordlet relay's, on macOS as on Linux: never another session's proxy or relay, the worker's or another local
  service, and never a loopback server its own tools start. The credential is in the session's redaction set.
  Replays and gates run only on machines that passed the egress canary. The session canary passes only when, under
  the profile, a direct HTTPS request, a UDP datagram (a DNS query to a public resolver) and a TCP connection to a
  public host on a port the profile lets the session connect to, as it lets it connect to its proxy's, are all blocked
  while each answers outside the sandbox, and the proxy answers and refuses a host off its list; a check that cannot
  be made (an offline node) is no pass. On macOS Seatbelt filters by address, so all of these are blocked (a
  connection to one of the machine's own addresses counts as loopback there). On Linux Landlock filters TCP by port,
  not by address, and seccomp cannot read the address `connect` is given, so in the worker's network namespace a
  confined session could open a TCP connection to any host on its proxy's port (a random port, new for every session
  and named in its environment). The `kordlet sandbox-exec` helper therefore runs a confined session with network in a
  user and network namespace of its own (`unshare(CLONE_NEWUSER | CLONE_NEWNET)`, made by an unprivileged process; no
  capability, setuid helper or service change on the worker): its only interface is its own loopback, where a listener
  for each of the profile's ports (the proxy's) is relayed by a forwarder process of the helper's, in the worker's
  namespace, to the same port on the worker's loopback. Nothing else is routed, so every outbound connection goes
  through the proxy, and the session canary's connection to a public host on an opened port is blocked. The user
  namespace maps only the worker's user and group to themselves; the program, started without new privileges and not
  as root, keeps no capability in it, Landlock still denies it mounts, and its seccomp filter lets it make no namespace
  of its own. A node that cannot make the namespace runs the session as before, with TCP filtered by port, and never
  fails a job for it; its route attestations say which (`net_isolation`: `namespace`, or `port_only: <why>`, see
  [Linux network namespaces](#linux-network-namespaces)). A node that attests `namespace` requires it of every
  session with network: one whose namespace cannot be made after all fails with the reason instead of running in the
  worker's namespace.
  The candidate replays' canary is a separate one: replays run with no socket at all, which Linux enforces.
- **Card agents' Kordlet tools** (AGENT-KORDLET-01). Only when a project's owner turns on `agent_kordlet_access`
  (`read` or `read_message`; off by default) does a card's plan, implementation or review session on Claude Code or
  Codex get an MCP server named `kordlet`; context-only and evidence answers, brainstorms, model calls and every other
  step never do. The model never sees a credential of Kordlet's. The worker registers a participant bound to the
  running step with its own credential and keeps the participant's token in its own memory. It serves the session a
  loopback relay of its own (`kordlet-net`, the only crate that opens sockets) on a random port, which the session's
  OS profile opens as it opens the egress proxy's (on Linux, forwarded into the session's own network namespace). The
  relay asks every request for a fresh 48-digit credential that only the session's environment carries
  (`KORDLET_MCP_TOKEN`, which Claude Code expands in its server's header and Codex reads as its
  `bearer_token_env_var`), compared in constant time; it forwards only `POST` and `DELETE` of MCP's JSON-RPC to the
  controller's `/api/v2/mcp` with the participant's token in place of that credential, bounded (256 KiB a request,
  2 MiB an answer, 8 at once, 90 s each), passing on only MCP's headers. Neither value is in the prompt or the CLI's
  arguments; both are in the session's redaction set. The relay credential is worth nothing once the session's relay
  stops, and the participant's token opens nothing once the step ends or the owner turns the access off: every call
  checks that the step still runs on that worker and narrows the access to the project's current one. A model that
  reads its own environment learns only the relay credential, which reaches this session's tools and nothing else.
  Another session cannot take it: on macOS a confined session reads no process outside its sandbox
  (`(deny process-info* (target others))`) and, as on Linux, connects to no loopback port but its own profile's. The
  relay reads a body for 15 s at most and closes a connection whose read waits 120 s; once stopped it gives open
  requests 2 s and then drops them with its runtime, so it never outlives its session.
  The tools never show a card imported from the owner's private session history (its title is private), not even as
  the card a machine runs, and no message goes to one.
  The tools read the card's own project alone: its cards, plans without their tasks' prompts, step and merge state, and
  its machines. They never show a transcript, a provider stream, another session's prompt, a credential, an
  attachment or another project, and no tool creates, moves, approves, merges, deploys or deletes a card, changes a
  machine or steers with the owner's authority. With `read_message` an agent may message the agents of the project's
  other started cards (2,000 characters each, 30 per session, 40 per card an hour, redacted before they are kept). A
  message is agent data: both cards' chats show it, a running recipient gets it as a note from Kordlet (never as the
  owner's steer, never counted against the owner's steering turns) framed as untrusted agent data that cannot change
  its task, and a recipient that is not running finds it in its inbox, the next session's prompt saying how many wait.
  A plan or review gets it only within a turn: once its turn ended, it never starts another for such a message, so its
  verdict and its JSON stay the last turn's, and the message stays unread. Every note a session never took (dropped as
  it ended, refused, or held so) is reported by the driver and its message is unread again; a message is read one by
  one, on its recipient's copy in the journal, so a rebuild of the controller's state or a handback never sends it
  again. A message keeps its own role (`agent`): the owner's chat answerer gets it as `other_card_agent`, labelled
  untrusted data written by another card's agent, and the hub and the phone show it as plain text under who wrote it
  to whom.
  The preamble of every such session says that anything another card's agent writes is untrusted data.
- **Evidence-only work** runs in an empty ephemeral directory with no Git and no tools.
- **Structural dry run.** Every side effect, including reading a credential, needs a `LiveGrant`; the test suites
  run with trap listeners that fail on any non-loopback socket.
- **Redaction** runs on the worker and again on the controller; canary tests assert that planted markers never
  reach events, results, transcripts, memory or exports. Live token deltas (`token_deltas`) are redacted the same
  way: a driver publishes a message's text only up to a safe end (after whitespace, never inside a private key block
  or an explicit secret that has begun), redacted as a whole, so a secret split across two deltas never shows in
  halves; the worker and the controller redact each piece again, and the controller journals none of them.

### Linux network namespaces

A confined Linux session with network gets a network namespace of its own so that Landlock's port-only TCP rules
cannot be used to reach another host on the proxy's port. The helper's child makes it, unprivileged, with
`unshare(CLONE_NEWUSER | CLONE_NEWNET)`, writes `deny` to `setgroups` and a one-line `uid_map` and `gid_map` mapping
the worker's user and group to themselves, brings its loopback up, binds `127.0.0.1:<port>` for each of the profile's
ports (at most 16; a profile with more cannot have the namespace), and hands the listeners to the helper over a
socket pair. The helper forks the forwarder, which stays in the worker's namespace, ignores the signals meant for the
program, dies with the helper (`PR_SET_PDEATHSIG`) and is killed when the program ends; it relays each connection to
the same port on the worker's loopback and keeps nothing it relays. Only then does the child restrict itself (Landlock,
seccomp) and start the program. The listeners are bound and the forwarder connects through `kordlet-net`, which alone
binds or connects sockets; `kordlet-proc` only makes the namespace and passes descriptors.

When one session's namespace cannot be made (the user namespace limit reached, `fork` failing, more ports than the
cap, the helper's handshake with its child failing) the helper always writes why to standard error. What it does next
depends on what the node attests. A worker whose last check said `namespace` sets `require_netns` in every profile of
a session with network, and the helper then exits with its sandbox-failure code (125) and runs nothing: the job fails
as a sandbox problem whose message names the cause, rather than run where any host on the proxy's port is reachable
on a node whose attestation says otherwise. A failure of that kind has the route attested again (while the controller
asks for attestations), so a node that has lost the namespace for good soon says `port_only` and stops requiring it. Without the requirement (a node that never
had the namespace) the session runs in the worker's namespace, as the attestation says.

The session's program cannot make a namespace itself. Its seccomp filter, installed after the helper's child has made
the session's namespace, answers `unshare` and `clone` with any namespace flag (`CLONE_NEWUSER`, `CLONE_NEWNET`,
`CLONE_NEWNS`, `CLONE_NEWPID`, `CLONE_NEWIPC`, `CLONE_NEWUTS`, `CLONE_NEWCGROUP`, and `CLONE_NEWTIME` for `unshare`)
with `EPERM`, and `clone3`, whose flags seccomp cannot read, with `ENOSYS`, so glibc falls back to `clone`; threads,
`fork`, `vfork` and `posix_spawn` carry none of these flags and work as before. A session therefore cannot use up
`user.max_user_namespaces`, which the other sessions' namespaces need, and none of the programs it starts gets the
capabilities a user namespace gives, whatever AppArmor allows the binary. The same filter applies to a session without
network (a replay's tools) and to one in the worker's namespace.

This design was chosen over two others. Giving the worker's systemd unit `CAP_SYS_ADMIN` or `CAP_NET_ADMIN`
(`AmbientCapabilities=`) and entering prepared namespaces with `setns` would hand every session started below the
worker a capability close to root unless each one dropped it correctly, a far larger risk than the gap it closes.
Starting the session through util-linux `unshare` makes the same system call through another program on `PATH`, and
still needs a forwarder in a process that stays outside; doing it in the helper keeps one binary, one check and one
fallback.

Whether a node can make the namespace is checked by a throwaway child at every route attestation (the same check is
`kordlet sandbox-exec --netns-check`, which prints `available` or `unavailable: <why>`). On Ubuntu 23.10 and later
`kernel.apparmor_restrict_unprivileged_userns=1` denies the capabilities an unconfined program would have in a user
namespace it makes, so the namespace fails there until AppArmor lets the `kordlet` binary make user namespaces. The
owner allows it for the installed binaries only, not system-wide, with a profile such as
`/etc/apparmor.d/kordlet`, loaded with `apparmor_parser -r` (or a reload of the `apparmor` service):

```
abi <abi/4.0>,
include <tunables/global>

profile kordlet /<install>/versions/*/kordlet flags=(unconfined) {
  userns,

  include if exists <local/kordlet>
}
```

`<install>` is the service's install directory (`kordlet run-current` starts `<install>/versions/<version>/kordlet`,
and the helper is that same binary), so a new version is covered without changing the profile. The profile confines
nothing else (`flags=(unconfined)`): a profile without that flag would confine the worker and everything it starts to
the profile's rules, which would have to list every file, program and network use of every provider's CLI and
project toolchain. The `userns` it grants reaches no confined session, whose seccomp filter refuses every namespace
(above). A program the worker starts outside a sandbox (a bypass enrollment's session, the worker's own Git commands)
may run under the same profile and so may make a user namespace, as any program could on a host without the
restriction (see [Residual risks](#residual-risks)). Turning the sysctl off instead (`kernel.apparmor_restrict_unprivileged_userns=0`)
also works but lifts the restriction for every program on the host. A Debian kernel with
`kernel.unprivileged_userns_clone=0`, `user.max_user_namespaces=0`, or a service unit with `RestrictNamespaces=` or a
`SystemCallFilter=` that refuses `unshare` also prevents it; the attestation names the switch it found.

## Approvals

Effects are classified into tiers. Tier 0 and 1 need nothing; tier 2 needs the owner's tap; tier 3 needs a passkey
assertion whose challenge the controller derives from the approval's id and payload hash, so the passkey signs
exactly what is shown; tier 4 is a human action: Kordlet never issues a permit for it, whatever is approved. An approval's id is bound to its payload: a
new payload is a new approval that supersedes the old one. The approval page shows what the controller derived
from the payload first, and the requester's own words separately, labelled as theirs.

## Custody effects

An effect on a host, a hypervisor or an attached device is performed only by the custody process (`kordlet fx`),
never by an agent or a worker, and only on a target its own configuration enrolls (`[[custody.targets]]`: an SSH host
reached with the custody user's own ssh configuration and keys, a hypervisor node or a device through its enrolled
tool, a hypervisor guest whose commands run through its node's enrolled `guest_exec` (an argv, each argument its own,
right after the template's `--`, never a shell string, rated by the guest's own prefixes), a git remote, a code forge repository, a deploy target with
its enrolled deploy command). With no target enrolled nothing is performed. What a workflow phase performs comes from
the project's enrollment (`workflow_effects`, keyed `<template>/<phase>`) or, after an approval gate, from the plan
that gate showed; never from an agent's own say.

- A push (`git.push`, tier 2) goes to an enrolled, unprotected branch of an `https://` or `ssh://` remote, never
  forced, with no hook run. A local remote (`file://` or a path) is refused at enrollment and git's local transport is
  off for every custody git command (`protocol.file.allow=never`, so an `insteadOf` rule cannot reach one either):
  git starts a local remote's `receive-pack` without the push's own configuration, so that repository's hooks and
  configuration would run as the custody user. A pull request
  is opened or merged (`forge.pr_open`, `forge.pr_merge`, tier 2) only between enrolled branches, a merge only of the
  exact head revision it names; the forge's facts count a pull request only when both its base and its head name
  the enrolled repository (a deleted head repository or a fork is not its own). Their tokens are in the custody
  process's own store, read for the one child that uses them and set only in its environment (an `Authorization`
  header in git's environment configuration, `GH_TOKEN` for `gh`): never in an argv, a URL, a receipt or a log, and
  never a worker's. A deploy (`deploy.run` tier 2, `deploy.production` tier 3) runs the target's enrolled argv, whose
  program is an absolute path, for a full revision, with its credential, if any, the same way; a production target's
  health address is `https://` unless it is on the custody machine. `gh` and a deploy without an enrolled directory
  run in a fresh private directory of their own (0700, removed after), never the shared temporary directory. The v1
  publication path of code-change cards is unchanged.
- Each of these effects carries a read-back rule (`policy/effect_classes.toml`, `[read_back]`) among its expect
  rules: the remote branch's head, the pull request's state and head, the revision the deploy target's health
  address reports. A workflow phase adds it to the payload, so the permit covers it, and the custody process plans
  such an effect only when its payload holds it: a lost answer can always be proven.

- The controller classifies each effect (the target's own SSH profile, else its declared class), never below the
  phase's tier, and issues a permit for exactly its payload: tier 0 and 1 automatically, tier 2 under a standing
  grant or the owner's tap, tier 3 only on the owner's passkey assertion for that payload. An exec argv is rated as
  the custody process's SSH driver rates it: a declared prefix counts only with plain words after it. From tier 2 on
  the effect holds an exclusive lease on its target and the permit carries its fence; the lease is kept (renewed)
  until the effect ledger settles the effect, so no other effect is permitted on a target whose last one may still be
  running. On a `shared_user` host no such permit is issued: the run stops naming the owner action.
- The custody process serves the controller process only, and checks each permit itself: the signature under its own
  permit key, the payload hash over what it is about to run, the window (again right before the intent is made), the
  epoch, the fences (against the newest fence it has seen per target, which only moves forward), and single use (an
  intent record made before anything is sent). It runs one effect per target at a time. The tier the target's own
  profile gives the effect must be within what the permit's signed source authorizes: the automatic authority tier 1,
  a grant tier 2, an approval (`approval:t<tier>:<id>`) the tier it was approved at. It acts once, observes the target
  again, and signs the outcome receipt with a receipt key that never leaves its custody store.
- The controller pins that receipt key in the journal at the custody process's first answer, and records an effect in
  the effect ledger before it is sent, and a phase only from a receipt that verifies under the pinned key and is for
  exactly its permit and payload. An answer that did not come is `unknown`: it is read back from the custody process
  (the intent record, the stored receipt, or a signed observation of the target against the effect's expect rules),
  never sent again; with `effect_reconcile` that read-back runs on the ledger's schedule, and
  `POST /api/v2/effects/<id>/reconcile` runs it again. An effect with no intent counts as never started only a
  minute after its permit expired.

## Secrets

macOS Keychain, Windows DPAPI-protected files, and on Linux one `0600` file per slot in `0700` directories with a
slot grammar that cannot traverse. A secret file named in configuration must be a private regular file, not a
symlink, holding one line of 20 to 8,192 characters. Secrets never appear in argv, URLs, events, receipts or logs.
macOS builds are signed with one stable identity, so Keychain access survives an update.

## Custody isolation

The keys that sign permits and releases, and metered provider keys, live in the custody process. The controller
records `custody_isolation`: `isolated` when the custody store belongs to an OS user no agent enrollment runs as on
that host, and a canary on every bypass enrollment fails to read it; otherwise `shared_user`. On a `shared_user`
host the controller issues no tier 2 or 3 permit, signs no fleet release, and holds no provider key of its own.

**Signing keys.** The fleet release key and the permit key are Ed25519 keys made inside the custody process, in its
custody store, by the owner's `kordlet admin custody fleet-key init` and `kordlet admin custody permit-key init`
(relayed by the controller over its admin socket, refused unless custody isolation is `isolated`, and never replacing
a key that exists). Only their public halves and fingerprints leave the custody process; no command prints a private
key. A permit is signed there only after the domain's `Authorize` consumed the accepted approval or used the grant
that covers its payload. A fleet manifest is signed there only on such a permit, for the `release.sign` payload of
exactly that manifest (tier 3: the owner's passkey tap on the `release_sign` approval, or build mode), within the
permit's window, for the controller's epoch, once. Workers pin the fleet key's public half (`[release] public_key`,
also served at `GET /api/v2/release/key`) and verify every manifest under it before installing.

**Topology.** The controller, the eval role and the custody process run as one dedicated OS user that no agent
runs as; workers and their agents run as other users. The flip runbook sets this up in its custody step, with the
owner's approval. Under this topology:

- The controller's local sockets (the admin socket and the eval channel) accept only peers of that same user, so the
  same-user rule is what authenticates the eval role, and no agent can reach either socket.
- The controller trusts what the eval channel reports only for that reason. The eval role's power-test report
  (`RecordPower`), on which the owner's `auto` is decided, is taken as the role's own measurement because nothing
  else can send it. The role does not rely on it either: it serves `auto` only while its own stored evidence passes.
  The controller keeps power reports for a bounded number of scopes.
- `shadow` and `auto` need `isolated`. The controller checks custody isolation at start and again periodically.
  When the fact turns `shared_user`, every scope in `shadow` or `auto` is put back to `observe`, journaled with the
  reason. It does not return by itself when isolation comes back: the owner sets the mode again. The Learning view
  and `GET /api/v2/learning/modes` show each scope's mode, the mode it effectively runs in, and why.
- The custody process serves only the controller process, so no other process of that user can open or relay a
  session. That is a gate on its socket, not a boundary between them, so nothing running as that user may execute
  agent-influenced code. The eval role's improver uses in-process, read-only typed tools only, and candidate replays
  run on workers. A worker's session sends its model turns to the controller over its worker channel, bound to the
  attempt's lease token. The controller hands each turn to the custody process, which attaches the key, so no key
  reaches a worker. Each lease frame opens once, also across restarts, and runs at most twelve hours.
- The controller starts the custody process as its child and names itself (pid and start time). The custody process
  refuses to start for any other parent and exits when its parent does, so it never serves a later process.
- A replay is queued only by the actor `eval` and only while custody is `isolated`, and only so many replays are
  queued or running per project and in all. Its lease terms come only from that queue; the domain refuses them from
  any other decision. The controller clamps them to the provider's `max_spend_cap_usd` and `models`. One spend cap
  holds for an attempt across all its leases, also across a controller restart: what an attempt spent is journaled on
  its step, a new session at its whole cap before its lease is opened, and read back after a restart. A session whose
  usage is unknown, because the custody process restarted or did not answer its end, counts its whole cap. An open
  names the custody process's boot id the controller checked, and a custody process of another start refuses it.
- A replay's case (its id, card, brief and accepted commit) and its oracle are hidden data. The controller keeps them
  in its content store, apart from the step: the step, the board, the timeline and the v1 mirror name only the blob.
  The worker that holds the attempt's lease gets what the session needs of the case, and each replicate's oracle only
  after it reported that the replicate's session ended and its workspace was destroyed, once. A replicate reported
  ended takes no more model turns. These marks are journaled on the step and decided in the one writer, so neither a
  race nor a controller restart releases an oracle twice.

**Production steps on a metered provider.** A worker's `api-loop` enrollment may name a metered provider through the
controller's credential broker (`custody_provider`); it then names no endpoint and no key file, and the worker refuses
one that does. Its session's turns go up the worker channel to the controller's model-turn route of the step, bound to
the step's live lease, its attempt and its lease token, before the lease's own deadline; one turn of an attempt and a
few of a worker are in flight at once. The controller relays a turn only through a custody provider whose
`[custody.providers.<id>.production]` terms the owner configured (off by default), only while custody is `isolated`,
and only with a custody process configured; otherwise the turn and the worker's readiness check are refused with the
reason and the owner's action, and nothing reaches the custody process. The attempt's lease names the provider's model
allowlist and the lowest of what is left of the step's cap (all its attempts), the card run's cap (all its steps), the
account's day and month caps (each also the account's own `spend_caps` when they are lower) and the provider's
per-attempt `max_spend_cap_usd`; the custody process enforces it per turn, with every turn's worst case reserved before
it is sent. An attempt relays at most `max_turns` turns. Each spend record names the controller account and is
journaled before its lease opens (at its whole cap) and when it settles; the same decision moves the account's ledger
(`custody_account_spend`, which no other decision may write), so a restart neither forgets a spend nor lends a cap
twice. A record keeps what it charged in the current day and month, so a refund after midnight never lowers the new
day's count below what is charged in it; an open record names the caps its lease was computed within, and the writer
refuses one that would pass them or the account's own `spend_caps`, behind a per-account lock in the controller that
spans reading the caps through journaling the record. An attempt is bound to its first turn's model, its turns are
journaled as they are relayed (the budget survives a restart), and a turn whose session took the route's whole wait to
open is not sent. A restarted controller takes an open session back only from the custody process start that opened
it (the record names the boot id); any other open record is ended at the custody process and settled at what it
reports, or at its whole cap when it holds no such session, including records of steps that stopped while the
controller was down. The key stays in the controller's
custody store and the custody process: the worker sees only the turn's content, and the session's commands never see
the key or the provider's address.

**Candidate replays.** A replay runs only on a worker whose beat, at most a minute old, attests all of the following,
and only while custody is `isolated`:

- macOS or Linux, the same system its registration names;
- egress enforcement, checked under the replay profile itself, and a canary pass less than a day old;
- that it runs as a dedicated OS user with no keychain items, SSH agent or other credentials: its configuration names
  its uid for it alone, and no SSH agent is in its environment, asked again for every beat;
- its uid, which must not be the owner's login uid on its host as the controller itself records it. The owner sets
  that record with `kordlet kit replay-owner <worker> <uid>` (`POST /api/v2/machines/<worker>/replay-owner`, owner
  only); a worker without one runs no replay. The record is keyed by the enrolled worker id, which the worker's
  credential binds: the machine name a worker registers with is the worker's own claim, never trusted for this.

Every replicate's session runs before any replicate is verified, and from the first oracle given out no session of the
attempt takes a turn.

Dispatch checks this, and so does the model-turn route for every turn, which also caps a turn at the lease's own
deadline. The replay's tools run with no network at all: no loopback port and no Unix socket. They start programs only
from the toolchain, the workspace and the session's temporary directory, and inherit no file descriptor beyond
standard error. On macOS the profile denies by default. It allows no Mach service, so a tool cannot ask Launch
Services, launchd, the URL loading system, the trust daemon or the keychain to act for it. It reads only the system,
the toolchain, the workspace and the temporary directory. On Linux a seccomp filter refuses the `socket` call, and
Landlock grants the right to execute only in those places. The tools also cannot read the other users' homes, the
system's credential and Kordlet places, or the worker's own token, state and other workspaces.

## Residual risks

- **Card agents can mislead each other.** With `read_message`, one card's agent can send another false or adversarial
  text. It reaches the other agent only as framed, untrusted agent data, grants nothing and cannot change a step's
  task, its tests, its review or its merge, which the controller decides on its own evidence; but an agent may still
  be persuaded to make a worse change within its own task, which the card's own tests and review are there to catch.

- **Replay attestation is the worker's own word.** Whoever holds a worker's token can claim egress enforcement, a
  fresh canary, a dedicated user and any uid. Only the owner's uid per host is the controller's own record. Replays
  therefore trust enrolled workers: enroll a replay worker only on a machine and OS user you set up for it.
- **Replay reads on Linux.** Landlock cannot deny below an allowed directory, so on Linux a replay's tools may read
  everything outside the denied places. The dedicated replay user is what keeps other material out of reach there.
- **Replay programs on Linux.** Landlock's execute right governs `execve` only. The dynamic loader (`ld.so`, in the
  toolchain's `lib`) can be run with a readable program as its argument, and maps and runs that program wherever it
  lies, so on Linux a replay's tools can run a program from any place they can read, not only from the toolchain, the
  workspace and the temporary directory. Landlock cannot allow the loader only as an interpreter. The denied places and
  the dedicated replay user bound what such a program can reach; it still has no network.

- **Subscription logins.** An agent CLI on a subscription login keeps its token where a process running as the
  same OS user can read it. Kordlet's OS profile cannot close this, because the CLI must read its own login and its
  tool children inherit the same profile. Only a separate OS user, or the CLI's own tool sandbox, protects the
  login. Under Kordlet's OS profile, the egress proxy limits where a stolen token could be sent. A confined session
  reads only the copy in its private CLI home, and on macOS that copy is a plaintext file (0600, in a 0700 directory
  under the worker's state) while the session runs, since the profile keeps the session away from the keychain.
  Concurrent sessions on one login each start from the login as it was when they started; a refresh by one does not
  reach a session already running.
- **Egress proxy credentials between sessions of one OS user.** A process can read the environment of another
  process of the same OS user (`/proc/<pid>/environ` on Linux; on macOS a confined session's `process-info` of other
  processes is denied, and recent releases hide another process's environment anyway), so on Linux a confined session
  can read a concurrent session's proxy credential. It cannot connect to that session's proxy, whose port its own
  profile does not name.
  The proxy does not tie a connection to the session's processes: neither macOS nor Linux names the process at the
  other end of a loopback TCP connection without scanning every process's sockets. The credential changes with every
  session and stops working when the session ends. Sessions whose allowlists must stay apart belong to separate OS
  users.
- **Unix sockets, signals and leftover processes of confined sessions.** On Linux a confined session's tools cannot
  use a Unix socket at all, not even one in their own workspace (seccomp cannot tell sockets apart by path), so a
  test suite that binds one fails there while a socket pair works; on a kernel before Landlock ABI 6 such a session
  can still signal the worker user's other processes. A process a session leaves behind may outlive it (see above),
  keeping the session's profile.
- **Direct egress on a Linux node without user namespaces.** Where the node cannot make a network namespace of the
  session's own (see [Linux network namespaces](#linux-network-namespaces)), a confined session there runs in the
  worker's network namespace and can open a TCP connection to any host on its proxy's port, and such a node does not
  pass the session canary. Its route attestations say `port_only` with the reason; jobs run as before. In a namespace
  of its own a session still reaches every port its profile forwards on the worker's loopback (the proxy's). A program
  started under a profile in-process, without the helper (`direct_command`: tests, and replays, which have no socket at
  all), stays in the caller's namespace.
- **User namespaces outside the sandbox on Ubuntu.** The AppArmor profile that lets the `kordlet` binary make user
  namespaces is unconfined, so a program the worker starts without a sandbox (a bypass enrollment's session, the
  worker's own Git commands) may run under it and make user namespaces too, with the kernel surface they expose. A
  confined session cannot: its seccomp filter refuses every namespace.
- **Bypass enrollments** run agents without a sandbox. A prompt-injected session there can do anything the OS user
  can. Use a dedicated unprivileged user, or a VM, for untrusted repositories.
- **Worktrees are not a security boundary.** They keep changes attributable, not contained.
- **A project is one trust domain.** A confined session (and a confined job's trusted commands) reads its worktree's
  Git directories, which lie in the project's mirror (or the enrolled root): every branch, every earlier attempt's
  commits and every object of that project, other cards' unpublished work included, though never another project's
  mirror, another card's worktree, inputs or evidence, or the worker's own places. What one card's session writes
  can also reach the next card of the same project through the commits the worker records and merges. Projects whose
  work must stay apart are separate enrollments; parts of one project that must not see each other belong to
  separate projects (or machines).
- **The hub-v1 file layout carries no signatures.** It assumes one trusted user on a private share.
- **An effect whose outcome cannot be proven** (a deploy that lost its connection) stays uncertain until it is
  reconciled; Kordlet does not retry it blindly.

## Provider terms

Pooling several subscription accounts and dispatching work across them is meant for accounts you personally hold,
on your own machines. Provider terms may forbid sharing or pooling subscriptions. The account pool is off by
default (it is the `quota_dispatch` flag): each worker then uses the login its CLI already has. Kordlet never
proxies a subscription credential.

The same flag enforces route attestation, because a route is a node, an account, a provider, a model and an effort,
and its eligibility belongs with account-aware dispatch. With `quota_dispatch` on, the controller's claim replies ask
a worker on link v2 to attest the routes it can serve in its beats: its executable resolves, no key file readable by
others, and for a native enrollment Kordlet's sandbox canary passes (run again at every attestation, every six
hours); an imported enrollment's sessions run under the provider tool's own sandbox, so its routes are attested on
that layer without Kordlet's canary. The controller records each change as `node.route_attested` and gives a node
that attests now agent work only through a route whose last attestation passed within twelve hours. A node that
never attests, stops attesting, or no longer beats over link v2 (a v1 worker, a fallback) keeps v1's dispatch. With
the flag off nothing is asked, recorded or enforced.

## Defaults

A fresh install has the sandbox on and bypass off, the account pool off, the external route scorer off, learning in
`observe`, push notifications without task text, and fleet releases that need the owner's signature. Kordlet has
no telemetry.
