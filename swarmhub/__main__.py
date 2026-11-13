from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import ssl
import sys
from urllib.parse import urlsplit
import urllib.error
import urllib.request
import uuid

from .config import ConfigError, load, read_secret
from .procs import NO_WINDOW


def request(config, path, body=None):
    base = config.get("controller") or config.get("url") or f"http://127.0.0.1:{config.get('port', 8787)}"
    p = urlsplit(base)
    if p.username or p.password or p.query or p.fragment or p.scheme not in {"http", "https"}:
        raise ValueError("Invalid controller address")
    if p.scheme == "http" and p.hostname not in {"127.0.0.1", "localhost", "::1"} and not config.get("allow_insecure_http"):
        raise ValueError("Use TLS or an SSH tunnel for a remote controller")
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base.rstrip("/") + path, data=data, headers={"Authorization": "Bearer " + read_secret(config["token_file"]), "Content-Type": "application/json"})
    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *args):
            return None
    try:
        handlers = [NoRedirect()]
        if config.get("ca_file"):
            handlers.append(urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=config["ca_file"])))
        with urllib.request.build_opener(*handlers).open(req, timeout=45) as response:
            return json.load(response)
    except urllib.error.HTTPError as exc:
        try:
            error = json.loads(exc.read(2048)).get("error", "Controller request rejected")
        except ValueError:
            error = "Controller request rejected"
        raise ValueError(error) from None


def initialize(directory: str):
    root = Path(directory).expanduser().resolve()
    if root.exists():
        raise ValueError("Initialization requires a new directory")
    root.mkdir(parents=True, mode=0o700)
    keys = root / "keys"
    keys.mkdir(mode=0o700)
    for name in ("controller", "worker-local"):
        fd = os.open(keys / (name + ".key"), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(secrets.token_urlsafe(48) + "\n")
    config = {"host": "127.0.0.1", "port": 8787, "data_dir": "data", "token_file": "keys/controller.key",
              "worker_tokens": {"worker-local": "keys/worker-local.key"}, "projects": {},
              "router": {"provider": "deterministic", "enabled": False}}
    p = root / "controller.json"
    fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(config, f, indent=2)
    return {"ok": True, "config": str(p), "next": "Enroll a project and worker in private configuration"}


def main(argv=None):
    os.umask(0o077)
    parser = argparse.ArgumentParser(prog="swarmhub", description="Portable personal agent swarm controller and workers")
    sub = parser.add_subparsers(dest="command", required=True)
    init = sub.add_parser("init", help="Create private controller state and scoped credentials")
    init.add_argument("--directory", required=True)
    for name in ("controller", "worker", "doctor", "submit", "status", "pause", "resume", "backup"):
        p = sub.add_parser(name)
        p.add_argument("--config", required=True)
        if name == "submit":
            p.add_argument("--project", required=True)
            p.add_argument("--idea", required=True, help="Idea text, or - to read stdin")
            p.add_argument("--brain", choices=["codex", "claude"])
            p.add_argument("--idempotency-key", default=None)
        elif name == "status":
            p.add_argument("--run")
        elif name == "worker":
            p.add_argument("--once", action="store_true")
        elif name == "backup":
            p.add_argument("--output", required=True)
    restore = sub.add_parser("restore")
    restore.add_argument("--archive", required=True)
    restore.add_argument("--directory", required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "init":
            result = initialize(args.directory)
        elif args.command == "restore":
            from .portable import restore as restore_state
            result = restore_state(args.archive, args.directory)
        else:
            c = load(args.config, args.command if args.command in {"controller", "worker"} else None)
            if args.command == "controller":
                from .server import serve
                serve(c)
                return 0
            if args.command == "worker":
                from . import handover
                handover.maybe_run(c, args.config)
                from .worker import Worker
                worker = Worker(c)
                worker.run(once=args.once)
                # 75 asks the service manager to start the freshly installed release.
                return 75 if worker.restart_requested else 0
            if args.command == "submit":
                idea = sys.stdin.read(20001) if args.idea == "-" else args.idea
                result = request(c, "/api/v1/runs", {"project": args.project, "idea": idea, "source": "cli",
                                 "brain_harness": args.brain, "idempotency_key": args.idempotency_key or str(uuid.uuid4())})
            elif args.command == "status":
                result = request(c, "/api/v1/runs/" + args.run if args.run else "/api/v1/snapshot")
            elif args.command in {"pause", "resume"}:
                result = request(c, "/api/v1/control", {"paused": args.command == "pause"})
            elif args.command == "backup":
                from .portable import backup
                result = backup(c, args.output)
            elif args.command == "doctor":
                result = {"python": sys.version.split()[0], "git": bool(shutil.which("git")), "harnesses": {}}
                from .adapters import resolve_binary
                for harness in ("codex", "claude"):
                    try:
                        binary = resolve_binary(harness, c.get("harnesses", {}).get(harness, {}))
                        probe = subprocess.run([binary, "--version"], creationflags=NO_WINDOW, capture_output=True, text=True, timeout=15)
                        result["harnesses"][harness] = {"available": probe.returncode == 0, "binary": binary,
                                                         "version": probe.stdout.strip()[:160] if probe.returncode == 0 else "unavailable"}
                    except (ValueError, OSError, subprocess.SubprocessError):
                        result["harnesses"][harness] = {"available": False}
                result["credentials"] = {"controller": bool(read_secret(c["token_file"]))}
        print(json.dumps(result, indent=2))
        return 0
    except (ConfigError, ValueError, OSError) as exc:
        print(json.dumps({"error": str(exc)[:500]}), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
