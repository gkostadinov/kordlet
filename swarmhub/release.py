"""Self-updating installs: the controller publishes the code it runs; workers follow it.

The version is a digest of the package files, so every host running the same code
reports the same version. A worker that sees a different controller version
downloads that exact bundle (checked against its SHA-256), stages it beside its
install, proves it imports, swaps the code directories, and exits so its service
manager restarts it on the new code. Local state, configs and virtualenvs are
never touched. Git checkouts never self-update.
"""
from __future__ import annotations

from functools import lru_cache
import gzip
import hashlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import time

from .procs import NO_WINDOW, console_python

ENTRIES = ("swarmhub", "scripts", "pyproject.toml")
MAX_BUNDLE = 48 * 1024 * 1024


def source_root() -> Path:
    return Path(__file__).resolve().parent.parent


def _files(root: Path):
    for entry in ENTRIES:
        path = root / entry
        if path.is_file():
            yield entry, path
        elif path.is_dir():
            for item in sorted(path.rglob("*")):
                relative = item.relative_to(root).as_posix()
                if item.is_file() and "__pycache__" not in item.parts and item.suffix not in {".pyc", ".pyo"}:
                    yield relative, item


def compute_version(root: Path) -> str:
    digest = hashlib.sha256()
    for relative, path in sorted(_files(root)):
        digest.update(relative.encode() + b"\0" + hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


@lru_cache(maxsize=1)
def version() -> str:
    return compute_version(source_root())


@lru_cache(maxsize=1)
def bundle() -> tuple[bytes, str]:
    """A reproducible tar.gz of the running code and its SHA-256."""
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as archive:
        for relative, path in sorted(_files(source_root())):
            data = path.read_bytes()
            info = tarfile.TarInfo(relative)
            info.size, info.mtime, info.mode = len(data), 0, 0o755 if os.access(path, os.X_OK) else 0o644
            archive.addfile(info, io.BytesIO(data))
    compressed = io.BytesIO()
    with gzip.GzipFile(fileobj=compressed, mode="wb", mtime=0) as stream:
        stream.write(raw.getvalue())
    value = compressed.getvalue()
    return value, hashlib.sha256(value).hexdigest()


def info() -> dict:
    data, digest = bundle()
    return {"version": version(), "bundle_sha256": digest, "size": len(data)}


def self_update_blocker(root: Path | None = None) -> str | None:
    root = root or source_root()
    if (root / ".git").exists():
        return "source is a git checkout"
    if not os.access(root, os.W_OK):
        return "install directory is not writable"
    return None


def _extract(data: bytes, destination: Path):
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive.getmembers():
            name = member.name
            if (name.startswith(("/", "\\")) or ".." in Path(name).parts or ":" in name
                    or not (member.isfile() or member.isdir()) or name.split("/")[0] not in ENTRIES):
                raise ValueError("Release bundle contains an unexpected path")
        if hasattr(tarfile, "data_filter"):
            archive.extractall(destination, filter="data")
        else:  # pragma: no cover - Python < 3.12
            archive.extractall(destination)


def install(data: bytes, expected_sha256: str, expected_version: str, root: Path | None = None) -> Path:
    """Stage, verify and swap a release into `root`; returns the folder holding the previous code."""
    root = (root or source_root()).resolve()
    if len(data) > MAX_BUNDLE or hashlib.sha256(data).hexdigest() != expected_sha256:
        raise ValueError("Release bundle does not match its published digest")
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    staging = root.parent / ("kordlet-update-" + expected_version[:12] + "-" + stamp)
    previous = root.parent / ("kordlet-previous-" + version()[:12] + "-" + stamp)
    shutil.rmtree(staging, ignore_errors=True)
    staging.mkdir(parents=True)
    try:
        _extract(data, staging)
        if compute_version(staging) != expected_version:
            raise ValueError("Release bundle does not contain the published version")
        probe = subprocess.run([console_python(), "-c", "import swarmhub.worker, swarmhub.server, swarmhub.adapters"],
                               cwd=str(staging), stdin=subprocess.DEVNULL, capture_output=True, timeout=120,
                               env={**os.environ, "PYTHONPATH": str(staging), "PYTHONDONTWRITEBYTECODE": "1"}, creationflags=NO_WINDOW)
        if probe.returncode:
            raise ValueError("Release bundle failed its import check")
        previous.mkdir(parents=True)
        for entry in ENTRIES:
            if (root / entry).exists():
                shutil.move(str(root / entry), str(previous / entry))
        for entry in ENTRIES:
            if (staging / entry).exists():
                shutil.move(str(staging / entry), str(root / entry))
    except BaseException:
        # A failure mid-swap restores every entry that was moved aside.
        for entry in ENTRIES:
            if (previous / entry).exists():
                target = root / entry
                if target.is_dir():
                    shutil.rmtree(target)
                elif target.exists():
                    target.unlink()
                shutil.move(str(previous / entry), str(target))
        raise
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    prune(root.parent)
    return previous


def prune(parent: Path, keep: int = 3):
    """Keep the newest few previous installs for rollback; drop older copies and stale staging folders."""
    older = sorted(parent.glob("kordlet-previous-*"), key=lambda path: path.stat().st_mtime, reverse=True)[keep:]
    for path in older + list(parent.glob("kordlet-update-*")):
        shutil.rmtree(path, ignore_errors=True)
