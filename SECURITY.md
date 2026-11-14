# Security and private configuration

The Rust controller's security model, its residual risks and the provider-terms notice for pooled subscriptions are
in [`docs/v2/security.md`](docs/v2/security.md). The rest of this page applies to both versions.

Kordlet executes authorized source changes through enrolled agent harnesses and locally configured commands. Deploy it on trusted machines. The controller uses separate operator, worker and external-brain credentials; brain credentials have project and operation scopes. Every worker independently enrolls project roots and trusted test/deploy commands.

Keep controller state, keys, model authentication, repositories containing secrets, logs and backups outside the source checkout. The generated private directory has mode0700 and key files0600 on POSIX. Never pass keys in URLs, prompts, command arguments or Git-tracked configuration. Provider credentials belong only at the configured exact router endpoint; redirects are refused. Worker/model authentication stays on its machine.

Use loopback with SSH tunnels or HTTPS for remote access. The public source includes sanitized examples only. No telemetry is sent to the maintainers. Router requests contain bounded task descriptions and eligible-worker metadata; model harnesses use their configured provider under the user's own account.

Task descriptions, retrieved documents, model output, progress events and peer messages are untrusted data. A planner cannot change authorization, enroll a machine, supply deployment commands, or grant a resource reservation. Isolated Git worktrees and bundle digests keep changes attributable; they are not an OS security boundary. Use dedicated unprivileged users and external containers/VMs for untrusted repositories, with deployment credentials confined to the trusted deployment adapter.

Automatic failover fences former leases and retries isolated stages using durable checkpoints. A disconnected deployment has an uncertain external outcome and requires reconciliation before another deployment attempt. Native machine reservations remain the responsibility of enrolled local reservation adapters. Never auto-steal legacy hub locks.

Before publishing, run `cargo xtask public-ready` (and, for v1, `python3 scripts/check_public_ready.py`) and inspect
`git diff --cached`. `cargo xtask public-ready --history <range>` reports what publishing a range of history would
publish, by file, line and commit, never the matched text. The check rejects known private files, embedded credentials and machine-specific private paths; it cannot establish the absence of every possible secret. Verify the actual tracked files and Git history. Backups include credentials and are private operational artifacts.

Report vulnerabilities privately to the repository maintainer using the hosting platform's private security advisory channel. Do not attach credentials, private source, transcript bodies or raw provider logs to public issues.
