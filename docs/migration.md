# Moving the controller

The controller needs Python 3.10+, its code, and one private state directory. Workers run separately and retain local harness authentication, repository checkouts, reservations and build tools. No model login or build toolchain belongs in the controller container.

Configuration paths resolve relative to the configuration file. Keep the controller database, immutable Git bundles, controller credential, worker credentials and router credential under one private directory. The SQLite database must be on local disk, never SMB/NAS. Source code and state are independent.

## Consistent backup and restore

1. `python3 -m swarmhub pause --config /private/swarmhub/controller.json` stops new claims. Let active jobs finish; inspect `status` until none are running.
2. `python3 -m swarmhub backup --config /private/swarmhub/controller.json --output /private/swarmhub-backup.tgz` creates a private archive, preserving run IDs, chat, audit events, Git bundles and credentials. It refuses active jobs and existing destinations. The archive contains credentials; keep it private and transfer using SSH.
3. Stop the old controller service. Never run the old controller and a restored copy simultaneously.
4. On the new machine, run `python3 -m swarmhub restore --archive /private/swarmhub-backup.tgz --directory /private/restored-swarmhub`. Restore accepts only a new directory and validates archive paths. Configuration in the backup uses relative paths.
5. Update only host/port/optional router endpoint in restored `controller.json`. Start the controller, point worker `controller` addresses or SSH tunnels at it, and verify `/health`, retained run history and worker heartbeats.
6. `python3 -m swarmhub resume --config /private/restored-swarmhub/controller.json` resumes scheduling after verification. Backups preserve the paused state.

An interrupted job remains a recorded uncertain outcome. Migration does not silently reassign it or repeat a deployment. Finish or reconcile active work before moving. Worker state remains on each worker; do not copy Claude/Codex credentials into the controller archive.

## Docker

The image contains only controller code, no state or secrets. Restore the state directory on a local Docker volume. Make it readable/writable only by the container's UID/GID 10001, and set `host` to `0.0.0.0` in its controller config. The supplied Compose publishes only host loopback `127.0.0.1:8787`; use SSH tunneling or your TLS reverse proxy for clients.

```sh
SWARMHUB_STATE_DIR=/private/restored-swarmhub docker compose up --build -d
```

Container restarts preserve SQLite, Git bundles and configuration in `/state`. No Docker socket, host repository mount or model credentials are needed. Controller upgrades replace the image while preserving the volume. The current version is schema v1; future schema changes must add explicit migrations and preserve backward-readable backups.

## Stable worker addresses

A stable private DNS name or existing SSH tunnel endpoint avoids editing workers on every move. Every worker uses one configurable `controller` address and its own scoped token file. HTTP is accepted on loopback; remote connections use TLS or a loopback SSH tunnel. Changing a router endpoint is separate from moving the controller. Confirm router credentials never follow an untrusted redirect.

## Private TLS and passkeys

Backups retain browser credentials/device sessions, enrolled node credentials, configured GitHub credential files and private worker-listener TLS files. A stable HTTPS origin keeps passkey RP identity independent of the controller host. Update private DNS/reverse-proxy routing on a move; issue a matching certificate if transport hostnames change. Pinned worker CAs still require normal certificate verification.

This is a single durable controller with supervisor recovery, not an active-active SQLite cluster. A standby must fence or stop the former controller before restoring and admitting work. There is no automatic split-brain promotion or shared NAS database.
