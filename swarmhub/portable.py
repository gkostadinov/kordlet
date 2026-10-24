"""Consistent controller snapshots and strict restore into a new directory."""
from __future__ import annotations

import io
import json
import os
from pathlib import Path, PurePosixPath
import sqlite3
import tarfile
import tempfile
import time
import urllib.request

from .config import read_secret


def backup(config: dict, output: str):
    """Pause admission, wait for active jobs, snapshot SQLite, copy immutable bundles."""
    target = Path(output).expanduser().resolve()
    if target.exists():
        raise ValueError("Backup destination already exists")
    data = Path(config["data_dir"])
    database = data / "controller.sqlite3"
    if not database.is_file():
        raise ValueError("Controller database does not exist")
    db = sqlite3.connect(database, timeout=10)
    try:
        db.execute("BEGIN IMMEDIATE")
        rows = [json.loads(row[0]) for row in db.execute("SELECT data FROM jobs WHERE status='running'")]
        if rows:
            raise ValueError("Pause controller and wait for active jobs to finish before backup")
        with tempfile.TemporaryDirectory() as temp:
            snapshot = Path(temp) / "controller.sqlite3"
            # Backup from a separate reader while the writer lock excludes new claims/artifacts.
            reader = sqlite3.connect(database, timeout=10)
            dest = sqlite3.connect(snapshot)
            try:
                reader.backup(dest)
            finally:
                reader.close()
                dest.close()
            portable = dict(config)
            portable["data_dir"] = "data"
            portable["token_file"] = "keys/controller.key"
            portable["worker_tokens"] = {w: "keys/" + w + ".key" for w in config.get("worker_tokens", {})}
            portable["brain_tokens"] = {name: {**settings, "token_file": "keys/brain-" + name + ".key"}
                                         for name, settings in config.get("brain_tokens", {}).items()}
            portable["projects"] = {name: {**settings, **({"github_token_file": "keys/github-" + name + ".key"}
                if settings.get("github_token_file") else {})} for name, settings in config.get("projects", {}).items()}
            if config.get("worker_listener"):
                portable["worker_listener"] = {**config["worker_listener"], "cert_file": "keys/worker-listener.crt",
                                                "key_file": "keys/worker-listener.key"}
            for section in ("router", "jev"):
                portable[section] = dict(config.get(section, {}))
                if portable[section].get("key_file"):
                    portable[section]["key_file"] = "keys/" + section + ".key"
                portable[section]["endpoint_options"] = {url: dict(options) for url, options in config.get(section, {}).get("endpoint_options", {}).items()}
                for index, options in enumerate(portable[section]["endpoint_options"].values()):
                    if options.get("key_file"):
                        options["key_file"] = "keys/" + section + "-endpoint-" + str(index) + ".key"
            fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            try:
                with os.fdopen(fd, "wb") as stream, tarfile.open(fileobj=stream, mode="w:gz") as archive:
                    def add_bytes(name, value):
                        info = tarfile.TarInfo(name)
                        info.size = len(value)
                        info.mode = 0o600
                        info.mtime = int(time.time())
                        archive.addfile(info, io.BytesIO(value))
                    add_bytes("manifest.json", json.dumps({"schema": "swarmhub.backup.v1", "version": "0.1.0"}).encode())
                    add_bytes("controller.json", json.dumps(portable, indent=2).encode())
                    add_bytes("data/controller.sqlite3", snapshot.read_bytes())
                    add_bytes("keys/controller.key", (read_secret(config["token_file"]) + "\n").encode())
                    if config.get("worker_listener"):
                        for field, name in (("cert_file", "worker-listener.crt"), ("key_file", "worker-listener.key")):
                            p = Path(config["worker_listener"][field])
                            if p.is_symlink() or not p.is_file() or p.stat().st_size > 65536:
                                raise ValueError("Invalid private TLS transport file")
                            add_bytes("keys/" + name, p.read_bytes())
                    for worker, path in config.get("worker_tokens", {}).items():
                        add_bytes("keys/" + worker + ".key", (read_secret(path) + "\n").encode())
                    for name, settings in config.get("brain_tokens", {}).items():
                        add_bytes("keys/brain-" + name + ".key", (read_secret(settings["token_file"]) + "\n").encode())
                    for name, settings in config.get("projects", {}).items():
                        if settings.get("github_token_file"):
                            add_bytes("keys/github-" + name + ".key", (read_secret(settings["github_token_file"]) + "\n").encode())
                    for section in ("router", "jev"):
                        if config.get(section, {}).get("key_file"):
                            add_bytes("keys/" + section + ".key", (read_secret(config[section]["key_file"]) + "\n").encode())
                        for index, options in enumerate(config.get(section, {}).get("endpoint_options", {}).values()):
                            if options.get("key_file"):
                                add_bytes("keys/" + section + "-endpoint-" + str(index) + ".key", (read_secret(options["key_file"]) + "\n").encode())
                    artifacts = data / "artifacts"
                    if artifacts.exists():
                        for p in sorted(artifacts.iterdir()):
                            if p.is_file() and not p.is_symlink() and p.suffix in {".json", ".payload", ".bundle", ".png", ".jpg", ".jpeg", ".webp", ".txt"}:
                                add_bytes("data/artifacts/" + p.name, p.read_bytes())
                    node_keys = data / "node-credentials"
                    if node_keys.exists():
                        for p in sorted(node_keys.glob("*.key")):
                            if p.is_file() and not p.is_symlink():
                                add_bytes("data/node-credentials/" + p.name, (read_secret(str(p)) + "\n").encode())
                    tls_dir = data / "tls"
                    if tls_dir.exists():
                        for p in sorted(tls_dir.iterdir()):
                            if p.is_file() and not p.is_symlink() and p.suffix in {".key", ".crt", ".pem"} and p.stat().st_size <= 65536:
                                add_bytes("data/tls/" + p.name, p.read_bytes())
            except BaseException:
                target.unlink(missing_ok=True)
                raise
    finally:
        db.rollback()
        db.close()
    return {"ok": True, "archive": str(target)}


def restore(archive_path: str, directory: str):
    target = Path(directory).expanduser().resolve()
    if target.exists():
        raise ValueError("Restore requires a new destination directory")
    with tarfile.open(Path(archive_path).expanduser(), "r:gz") as archive:
        members = archive.getmembers()
        if len(members) > 100000 or sum(m.size for m in members) > 8 * 1024**3:
            raise ValueError("Backup exceeds restore limits")
        names = set()
        for m in members:
            p = PurePosixPath(m.name)
            if not m.isfile() or p.is_absolute() or ".." in p.parts or "\\" in m.name or m.name in names:
                raise ValueError("Backup contains an unsafe entry")
            if m.name not in {"manifest.json", "controller.json", "data/controller.sqlite3"} and not m.name.startswith(("keys/", "data/artifacts/", "data/node-credentials/", "data/tls/")):
                raise ValueError("Unexpected backup entry")
            names.add(m.name)
        if not {"manifest.json", "controller.json", "data/controller.sqlite3", "keys/controller.key"} <= names:
            raise ValueError("Incomplete backup")
        manifest = json.load(archive.extractfile("manifest.json"))
        if manifest.get("schema") != "swarmhub.backup.v1":
            raise ValueError("Unsupported backup format")
        target.mkdir(mode=0o700, parents=True)
        for m in members:
            p = target / m.name
            p.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "wb") as stream:
                source = archive.extractfile(m)
                while chunk := source.read(1024 * 1024):
                    stream.write(chunk)
    return {"ok": True, "config": str(target / "controller.json")}
