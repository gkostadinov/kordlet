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

- **Sandboxed by default; bypass is an explicit enrollment.** A new enrollment runs read-only phases with no write
  access and implement phases in a workspace-write sandbox with a constructed environment. One sandbox layer is
  used per session, either the agent CLI's own tool sandbox or Kordlet's OS profile (Seatbelt on macOS, Landlock on
  Linux), and the attestation records which. Bypass (no sandbox) is opted into per project and machine, at tier 3,
  shown as a badge on every card that uses it, and recorded on every attempt. Windows runs no phase that requires a
  sandbox until its hardening lands. Under Kordlet's OS profile, read-only and workspace-write sessions alike also
  write a private temporary directory of their own (under the worker's state, named by `TMPDIR`, `TMP`, `TEMP` and
  `CLAUDE_CODE_TMPDIR`, removed when the session ends) and their own CLI's state (Claude Code's configuration
  directory, `~/.claude.json` and caches, Codex's home): never the home directory as a whole, another CLI's state or the
  worker's own files. A settings file is granted as a file, so on Linux the CLI writes it in place.
- **Constructed environment.** Agent processes start from an empty environment plus an allowlist (`PATH`, locale,
  the project's declared variables, `KORDLET_*` metadata). Provider keys and other key-shaped variables are removed.
- **Egress.** Each phase gets a host allowlist enforced by a loopback CONNECT proxy, because OS sandboxes cannot
  filter by host name. Each confined session gets its own proxy, which asks for a random credential that only that
  session's environment carries (the proxy URL's userinfo), so another session on the same host, which on macOS can
  reach every loopback port, cannot use it by connecting alone. The credential is in the session's redaction set.
  Replays and gates run only on machines that passed the egress canary.
- **Evidence-only work** runs in an empty ephemeral directory with no Git and no tools.
- **Structural dry run.** Every side effect, including reading a credential, needs a `LiveGrant`; the test suites
  run with trap listeners that fail on any non-loopback socket.
- **Redaction** runs on the worker and again on the controller; canary tests assert that planted markers never
  reach events, results, transcripts, memory or exports. Live token deltas (`token_deltas`) are redacted the same
  way: a driver publishes a message's text only up to a safe end (after whitespace, never inside a private key block
  or an explicit secret that has begun), redacted as a whole, so a secret split across two deltas never shows in
  halves; the worker and the controller redact each piece again, and the controller journals none of them.

## Approvals

Effects are classified into tiers. Tier 0 and 1 need nothing; tier 2 needs the owner's tap; tier 3 needs a passkey
assertion whose challenge the controller derives from the approval's id and payload hash, so the passkey signs
exactly what is shown; tier 4 is a human action: Kordlet never issues a permit for it, whatever is approved. An approval's id is bound to its payload: a
new payload is a new approval that supersedes the old one. The approval page shows what the controller derived
from the payload first, and the requester's own words separately, labelled as theirs.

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
  login. Under Kordlet's OS profile, the egress proxy limits where a stolen token could be sent.
- **Egress proxy credentials between sessions of one OS user.** A process can read the environment of another
  process of the same OS user (`ps eww`, `KERN_PROCARGS2` on macOS, `/proc/<pid>/environ` on Linux), so a confined
  session can read a concurrent session's proxy credential and reach that session's allowlisted hosts through it.
  The proxy does not tie a connection to the session's processes: neither macOS nor Linux names the process at the
  other end of a loopback TCP connection without scanning every process's sockets. The credential changes with every
  session and stops working when the session ends. Sessions whose allowlists must stay apart belong to separate OS
  users.
- **Bypass enrollments** run agents without a sandbox. A prompt-injected session there can do anything the OS user
  can. Use a dedicated unprivileged user, or a VM, for untrusted repositories.
- **Worktrees are not a security boundary.** They keep changes attributable, not contained.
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
