"""Fixed dependency setup policy for explicitly enrolled isolated worktrees."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import time
import uuid

from .adapters import redact, run_process
from .procs import console_python


class DependencyError(RuntimeError):
    def __init__(self, reason, message):
        super().__init__(message)
        self.reason = reason


def _file(path, root):
    if path.is_symlink() or not path.is_file() or not path.resolve().is_relative_to(root):
        raise DependencyError("dependency_scope", "Dependency manifest must be a regular file inside the isolated worktree")
    if path.stat().st_size > 8 * 1024 * 1024:
        raise DependencyError("dependency_manifest_limit", "Dependency manifest exceeds the setup limit")
    return path.read_bytes()


def _directory(root, value):
    target = (root / value).resolve()
    if not target.is_relative_to(root):
        raise DependencyError("dependency_scope", "Dependency package path is outside the isolated worktree")
    return target


def resolve_command(argv, *, platform=None):
    """Windows npm/Corepack shims are JavaScript, never shell command strings."""
    platform = platform or os.name
    argv = list(argv)
    name = Path(argv[0]).name.lower()
    tool = name.removesuffix(".cmd").removesuffix(".exe")
    if tool not in {"npm", "npx", "corepack"}:
        return argv
    binary = shutil.which(argv[0])
    if platform != "nt":
        if not binary:
            raise DependencyError("dependency_tool_missing", tool + " is not installed on this worker; configure its Node.js runtime")
        return [binary, *argv[1:]]
    node = shutil.which("node") or shutil.which("node.exe")
    if not node:
        raise DependencyError("dependency_tool_missing", "Node.js is not installed on this worker")
    roots = [Path(node).parent]
    if binary:
        roots.insert(0, Path(binary).parent)
    suffix = ("node_modules/corepack/dist/corepack.js" if tool == "corepack" else
              "node_modules/npm/bin/" + ("npx-cli.js" if tool == "npx" else "npm-cli.js"))
    for root in roots:
        script = root / suffix
        if script.is_file() and not script.is_symlink():
            return [node, str(script), *argv[1:]]
    raise DependencyError("dependency_tool_missing", tool + " CLI is missing from the worker's installed Node.js runtime")


def _package_roots(root, commands):
    selected = []
    for argv in commands:
        if not isinstance(argv, list) or not argv:
            continue
        name = Path(argv[0]).name.lower().removesuffix(".cmd").removesuffix(".exe")
        if name not in {"npm", "npx", "pnpm", "yarn", "corepack"}:
            continue
        path = root
        for index, arg in enumerate(argv[1:], 1):
            if arg in {"--prefix", "--cwd", "--dir", "-C"} and index + 1 < len(argv):
                path = _directory(root, argv[index + 1])
            elif any(arg.startswith(prefix) for prefix in ("--prefix=", "--cwd=", "--dir=")):
                path = _directory(root, arg.split("=", 1)[1])
        if (path / "package.json").exists():
            selected.append(path)
    if selected:
        return list(dict.fromkeys(selected))
    if commands and all(argv and (argv[0] == "@python" or Path(argv[0]).name.lower().startswith(("python", "pytest"))) for argv in commands):
        return []
    # Bounded source-only walk. Never traverse dependency/build trees or symlinks.
    found = []
    ignored = {".git", "node_modules", ".venv", ".kordlet-dependencies", "vendor", "target", "build", "dist", ".yarn"}
    visited = 0
    for current, directories, files in os.walk(root, followlinks=False):
        visited += 1
        here = Path(current)
        depth = len(here.relative_to(root).parts)
        directories[:] = sorted(name for name in directories if name not in ignored and not (here / name).is_symlink()) if depth < 3 else []
        if visited > 150 or len(found) >= 12:
            break
        if "package.json" in files:
            manifest = json.loads(_file(here / "package.json", root))
            if manifest.get("dependencies") or manifest.get("devDependencies") or manifest.get("workspaces"):
                found.append(here)
    return found


def _javascript(root, package):
    manifest_path = package / "package.json"
    manifest = json.loads(_file(manifest_path, root))
    manager = manifest.get("packageManager")
    files = [manifest_path]
    if manager is not None and (not isinstance(manager, str) or not re.fullmatch(r"(?:npm|pnpm|yarn)@\d+\.\d+\.\d+(?:[-+][A-Za-z0-9.+-]+)?", manager)):
        raise DependencyError("dependency_manager_unpinned", "packageManager must declare an exact npm, pnpm or yarn version")
    if manager and not manager.startswith("npm@"):
        name, version = manager.split("@", 1)
        lock = package / ("pnpm-lock.yaml" if name == "pnpm" else "yarn.lock")
        files.append(lock); _file(lock, root)
        if name == "pnpm":
            argv = ["corepack", "pnpm", "install", "--frozen-lockfile", "--ignore-scripts", "--ignore-pnpmfile", "--prefer-offline"]
        elif int(version.split(".", 1)[0]) == 1:
            argv = ["corepack", "yarn", "install", "--frozen-lockfile", "--ignore-scripts"]
        else:
            argv = ["corepack", "yarn", "install", "--immutable"]
        if name == "yarn":
            for config_name in (".yarnrc", ".yarnrc.yml"):
                configuration = package / config_name
                if configuration.exists():
                    text = _file(configuration, root).decode()
                    if re.search(r"(?im)^\s*(?:plugins|yarnPath|yarn-path)\s*[: ]", text):
                        raise DependencyError("dependency_hooks_policy", "Automatic Yarn setup does not execute repository plugins or a custom yarnPath")
                    files.append(configuration)
        artifact = package / ("node_modules" if name == "pnpm" or version.startswith("1.") else ".yarn/install-state.gz")
        return files, argv, artifact, name
    lock = package / ("npm-shrinkwrap.json" if (package / "npm-shrinkwrap.json").exists() else "package-lock.json")
    if not lock.exists():
        raise DependencyError("dependency_lock_missing", "Automatic npm setup requires a declared package-lock.json; it will not generate or change one")
    contents = json.loads(_file(lock, root)); files.append(lock)
    # Local dependencies must not escape the enrolled isolated source.
    def inspect(value):
        if isinstance(value, dict):
            if value.get("link") is True and isinstance(value.get("resolved"), str):
                _directory(root, str(package.relative_to(root) / value["resolved"]))
            for item in value.values(): inspect(item)
        elif isinstance(value, list):
            for item in value: inspect(item)
        elif isinstance(value, str) and value.startswith("file:"):
            _directory(root, str(package.relative_to(root) / value[5:]))
    inspect(manifest); inspect(contents)
    # --prefer-offline: packages the lockfile pins by integrity come from the worker's shared cache without revalidation.
    argv = ["npm", "ci", "--include=dev", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline", "--global=false", "--prefix", str(package)]
    return files, argv, package / "node_modules", "npm"


def prepare(cwd, trusted_commands, state, *, cancelled=lambda: False, emit=lambda *_: None, env=None, secrets=(), runner=None,
            command_resolver=None, python_executable=None):
    """Install declared dependencies once per manifest digest in one worktree."""
    runner = runner or run_process
    root = Path(cwd).resolve(); state = Path(state)
    git_marker = root / ".git"
    if not git_marker.is_file() or git_marker.is_symlink() or git_marker.stat().st_size > 8192 or not git_marker.read_text().startswith("gitdir: "):
        raise DependencyError("dependency_scope", "Automatic dependency setup requires a worker-created isolated Git worktree")
    state.mkdir(parents=True, exist_ok=True, mode=0o700)
    record = state / (hashlib.sha256(str(root).encode()).hexdigest() + ".json")
    try:
        saved = json.loads(record.read_text()) if record.is_file() and not record.is_symlink() else {}
    except (OSError, ValueError):
        saved = {}
    environment = dict(os.environ if env is None else env)
    for variable in ("PIP_TARGET", "PIP_PREFIX", "PIP_USER", "PYTHONHOME", "PYTHONPATH"):
        environment.pop(variable, None)
    environment.update(CI="true", npm_config_cache=str(state / "npm-cache"), COREPACK_HOME=str(state / "corepack-cache"),
                       COREPACK_ENABLE_DOWNLOAD_PROMPT="0", YARN_ENABLE_SCRIPTS="false", YARN_CACHE_FOLDER=str(state / "yarn-cache"), YARN_ENABLE_GLOBAL_CACHE="false",
                       PIP_CONFIG_FILE=os.devnull, PIP_REQUIRE_VIRTUALENV="true", PIP_DISABLE_PIP_VERSION_CHECK="1")
    setup = []
    try:
        for package in _package_roots(root, trusted_commands):
            manifest = json.loads(_file(package / "package.json", root))
            if not any(manifest.get(key) for key in ("dependencies", "devDependencies", "optionalDependencies", "workspaces")):
                continue
            files, command, artifact, name = _javascript(root, package)
            setup.append((package, files, command, artifact, name))
        requirements = root / "requirements.txt"
        python_commands = any(argv and (Path(argv[0]).name.lower().startswith(("python", "pytest")) or argv[0] == "@python") for argv in trusted_commands)
        if requirements.exists() and python_commands:
            text = _file(requirements, root).decode()
            lines = [line.split("#", 1)[0].strip() for line in text.splitlines() if line.split("#", 1)[0].strip()]
            if any(not re.fullmatch(r"[A-Za-z0-9_.-]+(?:\[[A-Za-z0-9_,.-]+\])?==[A-Za-z0-9_.+!-]+", line) for line in lines):
                raise DependencyError("dependency_requirements_policy", "Automatic Python setup supports pinned package==version requirements without executable/path/index directives")
            if lines:
                python = root / ".kordlet-dependencies/python" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
                setup.append((root, [requirements], [str(python), "-m", "pip", "install", "--only-binary=:all:", "--no-input", "-r", str(requirements)], python, "python"))
        results = []; current = {}; started = time.monotonic()
        for package, files, command, artifact, manager in setup:
            before = {str(path.relative_to(root)): hashlib.sha256(_file(path, root)).hexdigest() for path in files}
            digest = hashlib.sha256(json.dumps(before, sort_keys=True).encode()).hexdigest()
            key = str(package.relative_to(root)) + ":" + manager
            if artifact.is_symlink() or artifact.exists() and not artifact.resolve().is_relative_to(root):
                raise DependencyError("dependency_scope", "Dependency runtime directory must stay inside the isolated worktree")
            if saved.get(key) == digest and artifact.exists():
                current[key] = digest
                results.append({"manager": manager, "path": str(package.relative_to(root)), "status": "cached", "lock_sha256": digest})
                continue
            if cancelled():
                raise DependencyError("dependency_cancelled", "Dependency setup was cancelled before execution")
            emit("command.started", {"stage": "dependencies", "manager": manager, "path": str(package.relative_to(root))})
            tail = []
            def line(channel, text):
                tail.append(redact(text, secrets)[:700]); del tail[:-6]
            if manager == "python" and not artifact.is_file():
                outcome = runner([console_python(python_executable), "-m", "venv", str(root / ".kordlet-dependencies/python")], root,
                    env=environment, timeout_s=120, cancelled=cancelled, on_line=line)
                if outcome["returncode"] or outcome["error"]:
                    raise DependencyError("dependency_install_failed", "Python environment setup failed. " + "\n".join(tail))
            if manager == "npm":
                command += ["--cache", str(state / "npm-cache")]
            elif manager == "pnpm":
                command += ["--store-dir", str(state / "pnpm-store")]
            executable = command if manager == "python" else command_resolver(command) if command_resolver else resolve_command(command)
            if time.monotonic() - started >= 600:
                raise DependencyError("dependency_timeout", "Dependency setup exceeded its bounded time budget")
            remaining = max(1, 600 - (time.monotonic() - started))
            outcome = runner(executable, package, env=environment, timeout_s=remaining, cancelled=cancelled, on_line=line)
            emit("command.completed", {"stage": "dependencies", "manager": manager, "returncode": outcome["returncode"], "error": outcome["error"]})
            after = {str(path.relative_to(root)): hashlib.sha256(_file(path, root)).hexdigest() for path in files}
            if after != before:
                raise DependencyError("dependency_lock_changed", "Dependency installer changed a declared manifest/lockfile; source verification stopped")
            if outcome["returncode"] or outcome["error"]:
                reason = "dependency_cancelled" if outcome["error"] == "cancelled" else "dependency_install_failed"
                raise DependencyError(reason, "Declared dependency installation failed. " + "\n".join(tail))
            if not artifact.exists():
                raise DependencyError("dependency_install_incomplete", "Dependency installer returned success without its declared runtime files")
            current[key] = digest
            results.append({"manager": manager, "path": str(package.relative_to(root)), "status": "installed", "lock_sha256": digest,
                            "argv": command, "returncode": outcome["returncode"], "duration_s": outcome["duration_s"], "scripts": "disabled"})
        temporary = record.with_name(record.name + "." + uuid.uuid4().hex + ".tmp")
        fd = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        try:
            with os.fdopen(fd, "w") as stream:
                json.dump(current, stream); stream.flush(); os.fsync(stream.fileno())
            os.replace(temporary, record)
        finally:
            temporary.unlink(missing_ok=True)
        return {"packages": results, "python": str(root / ".kordlet-dependencies/python" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")) if any(item[4] == "python" for item in setup) else None}
    except DependencyError:
        raise
    except (OSError, ValueError, TypeError, KeyError) as error:
        raise DependencyError("dependency_manifest_invalid", "Declared dependency setup could not be prepared") from None
