# User services

`scripts/install_service.py` generates and installs a supervised controller,
worker or SSH tunnel under the current user's service manager. It uses Linux
systemd user units, macOS LaunchAgents, or Windows Task Scheduler with an
interactive user token and least privilege. It does not request administrator
access or store a password.

Preview first; the default prints only paths and manager argument lists, creates
no files, and does not read private config contents:

```sh
python3 scripts/install_service.py \
  --kind controller --name kordlet-controller \
  --source /absolute/path/to/Kordlet \
  --config /private/path/controller.json \
  --python /absolute/path/to/venv/bin/python
```

Append `--install` to write private service files and activate the service.
Use the same options with `--remove` to stop and remove a service created by this
utility. Removal retains logs, config, state, repositories and credentials. It
refuses to overwrite/remove an unrelated or manually changed service definition.
An installation receipt tracks the exact managed definition and successful
activation. Inspect failed installations before retrying an ambiguous operation.

Use `--kind worker --name kordlet-worker` with the machine's private worker config.
Each worker retains its own harness authentication, repository enrollment,
reservations and controller credential file. The service definition and private
runner contain file references, never credential values. The Python executable
must be absolute and its environment must contain the required package extras.
The source checkout must contain `swarmhub/__main__.py`.

## Runtime behavior

The manager restarts continuous services after exit and starts them on user
login. Linux user services persist after logout/boot only when the host already
permits user lingering; this utility does not change that host policy. macOS
LaunchAgents and Windows InteractiveToken tasks require a logged-in user. An
always-on Linux controller is the natural durable coordinator for sleeping
laptops or logged-out worker machines.

A replacement worker waits up to five seconds for the prior process to release
its private state lock. Stop cancels that wait before registration or execution.
An active owner keeps the lock; the replacement never removes or takes it.

Service state and append logs live in a private per-service directory:

| Platform | Location |
| --- | --- |
| Linux | `~/.local/state/kordlet/services/<name>/` |
| macOS | `~/Library/Application Support/Kordlet/services/<name>/` |
| Windows | `%USERPROFILE%\AppData\Local\Kordlet\services\<name>\` |

Linux/macOS files are private to the current user. Windows uses the current
profile's normal ACLs. The runner redirects stdout/stderr into `service.log`;
initial manager errors remain available through the platform manager. Configure
normal log rotation if needed. No full shell environment or secret environment
variables are copied into definitions. The installer preserves only PATH and
known concurrency settings when present, including CARGO_BUILD_JOBS and
ACME_VITEST_MAX_WORKERS. Install from the machine's normal configured shell.

Installed controllers hold an OS file lock in their data directory for their
entire lifetime. Another installed controller using that directory exits before
opening the server. Keep the standard one-controller migration procedure; the
lock does not coordinate two different machines or network SQLite files.

## Private SSH tunnels

A tunnel service reads a private config such as:

```json
{
  "ssh_target": "user@approved-private-host",
  "local_port": 8787,
  "remote_host": "127.0.0.1",
  "remote_port": 8787
}
```

Install with `--kind tunnel` and a distinct name. Optional `ssh_binary` and
`identity_file` are file references; existing SSH configuration can select keys
and host aliases. The utility uses noninteractive SSH, strict known-host
verification, bounded keepalives, exit-on-forward-failure and a fixed loopback
listener. The host must already be trusted and noninteractive authentication
must already work. No host-key prompt is accepted by the service.

Point local clients/workers at the loopback forwarded address. The TLS/RP domain
for a mobile passkey web app remains a separate stable HTTPS deployment concern.

## Inspect services

Drain a worker and wait for its active job to finish before reinstalling its
service. Updating a receipt-owned Windows task stops its previous instance before
starting the new runner; Task Scheduler's IgnoreNew policy would otherwise keep
the old process. A new installation never stops an unowned task.

- Linux: `systemctl --user status kordlet-controller.service`
- macOS: `launchctl print gui/$(id -u)/kordlet-controller`
- Windows: `schtasks.exe /Query /TN kordlet-controller /V /FO LIST`

Generated plist/XML and argument escaping are covered by offline tests. Actual
service-manager installation still needs verification on the target operating
system; generating a definition does not establish that a host's login/session
policy permits unattended startup.

Primary references:

- [systemd service configuration](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html)
- [Apple LaunchAgent guidance](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html)
- [Microsoft Task Scheduler schema](https://learn.microsoft.com/en-us/windows/win32/taskschd/task-scheduler-schema)

Trusted command arrays may use `@python` as their first argument to select the worker interpreter. Logical argv must match controller and worker enrollment exactly. No shell or arbitrary executable substitution is involved. This keeps a project portable across Windows, macOS and Linux.

Windows tasks use the actual current-user SID rather than SSH shell workgroup variables. Interactive user services require that user login session; use an appropriate Linux service host for the always-on controller.
