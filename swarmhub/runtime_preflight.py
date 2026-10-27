"""Existing-only toolchain selection. No installs, profile edits or project code probes.

Local owner settings, never job/model fields, supply optional ``node_path`` /
``python_path`` pins or candidate ``*_paths`` / ``*_roots``. The caller may cache
results and route a job only when ``ready``; setup failures never request code
repair. Installed npm's semver implementation evaluates JSON data, not code.
"""
from __future__ import annotations

from dataclasses import dataclass, field
import hashlib
from itertools import islice
import json
import math
import os
from pathlib import Path
import platform as host_platform
import re
import shutil
import sys
import tempfile
import time

from .adapters import run_process
from .dependencies import DependencyError, _file, _package_roots
from .procs import console_python

MAX_CANDIDATES = 24
MAX_RANGES = 128
_NAME = re.compile(r"(?:@[A-Za-z0-9_.-]+/)?[A-Za-z0-9_][A-Za-z0-9_.-]{0,159}\Z")
_VERSION = re.compile(r"v?(\d{1,5})\.(\d{1,5})\.(\d{1,5})(?:-[A-Za-z0-9.-]{1,80})?(?:\+[A-Za-z0-9.-]{1,80})?\Z")
_NODE_PROBE = 'JSON.stringify({version:process.versions.node,arch:process.arch,platform:process.platform})'
_PYTHON_PROBE = ('import sys,platform,json,importlib.util;print(json.dumps({"version":".".join(map(str,sys.version_info[:3])), '
                 '"arch":platform.machine(),"platform":sys.platform,"venv":importlib.util.find_spec("venv") is not None,'
                 '"ensurepip":importlib.util.find_spec("ensurepip") is not None}))')
_SEMVER = r"""const fs=require('node:fs'),s=require(process.argv[1]);
const q=JSON.parse(fs.readFileSync(0,'utf8'));
function analyze(rs){
  let states=[''],limited=false;
  for(const r of rs){
    const next=new Set();
    for(const old of states)for(const clause of new s.Range(r).set){
      const joined=[...new Set((old+' '+clause.map(c=>c.value).join(' ')).trim().split(/\s+/))].sort().join(' ');
      const low=s.minVersion(joined);
      if(low && [low.version,low.version.split('-')[0]].some(v=>rs.every(x=>s.satisfies(v,x))))next.add(joined);
      else if(low && s.satisfies(low,joined))next.add(joined);
      if(next.size>128){limited=true;break;}
    }
    if(limited)return {contradictory:false,limited:true};
    states=[...next];if(!states.length)return {contradictory:true,limited:false};
  }
  // A prerelease admitted by a combined range must also satisfy every original.
  const possible=states.some(r=>{const v=s.minVersion(r);return v && [v.version,v.version.split('-')[0]].some(x=>rs.every(a=>s.satisfies(x,a)))});
  return {contradictory:!possible,limited:false};
}
try{
 const all=[...q.node,...q.npm,...(q.npm_node?[q.npm_node]:[])];
 if(all.some(r=>typeof r!=='string'||r.length>256||s.validRange(r)===null))throw Error();
 console.log(JSON.stringify({valid:true,node:analyze(q.node),npm:analyze(q.npm),
   compatible:q.node.every(r=>s.satisfies(q.node_version,r))&&(!q.npm_node||s.satisfies(q.node_version,q.npm_node)),
   npm_compatible:q.npm.every(r=>s.satisfies(q.npm_version,r))}));
}catch{console.log(JSON.stringify({valid:false}));}
"""


class PreflightError(ValueError):
    def __init__(self, reason, *, category="configuration"):
        super().__init__(reason)
        self.reason, self.category = reason, category


@dataclass(frozen=True)
class Requirements:
    tools: frozenset[str]
    node_ranges: tuple[str, ...] = field(default=(), repr=False)
    npm_ranges: tuple[str, ...] = field(default=(), repr=False)
    python_ranges: tuple[str, ...] = field(default=(), repr=False)
    root: Path | None = field(default=None, repr=False)
    executables: tuple[str, ...] = field(default=(), repr=False)
    manager_pins: tuple[str, ...] = field(default=(), repr=False)
    runtime_pins: tuple[tuple[str, str], ...] = field(default=(), repr=False)

    @property
    def fingerprint(self):
        return hashlib.sha256(json.dumps([sorted(self.tools), self.node_ranges, self.npm_ranges, self.python_ranges, self.executables, self.manager_pins, self.runtime_pins],
                                         separators=(",", ":")).encode()).hexdigest()


@dataclass
class PreflightResult:
    ready: bool
    environment: dict = field(default_factory=dict, repr=False)
    tools: dict = field(default_factory=dict, repr=False)
    versions: dict = field(default_factory=dict)
    reason: str | None = None
    category: str | None = None
    requirements_sha256: str | None = None
    findings: list = field(default_factory=list)
    install_request: dict | None = None

    def public(self):
        return {"ready": self.ready, "versions": dict(self.versions), "reason": self.reason,
                "category": self.category, "repair_code": False, "requirements_sha256": self.requirements_sha256,
                "findings": list(self.findings), "install_request": self.install_request,
                "tools": sorted(k for k in self.tools if k in {"node", "npm", "npx", "corepack", "pnpm", "yarn", "python"})}

    def command(self, argv):
        """Resolve only known tool prefixes; never invoke cmd/sh/PowerShell shims."""
        if not self.ready or not argv:
            raise PreflightError("runtime_not_ready", category="runtime")
        name = _tool(argv[0])
        if name == "corepack" and len(argv) > 1 and argv[1] in {"pnpm", "yarn"} and argv[1] in self.tools:
            return [*self.tools[argv[1]], *argv[2:]]
        if name not in self.tools:
            return list(argv)
        if Path(argv[0]).is_absolute(): _assert_pin(name, argv[0], self.tools)
        return [*self.tools[name], *argv[1:]]

    @property
    def path_prefixes(self):
        return list(dict.fromkeys(str(Path(self.tools[name][0]).parent) for name in ("node", "python") if name in self.tools))

    def failure_result(self):
        if self.ready:
            raise ValueError("A ready runtime has no failure receipt")
        reason = self.reason or "runtime_probe_failed"
        if self.category == "configuration":
            normalized = "config_conflict" if "conflict" in reason or "contradictory" in reason or reason == "runtime_pin_incompatible" else "configuration_invalid"
        elif reason == "runtime_cancelled": normalized = "cancelled"
        elif reason == "runtime_probe_timeout": normalized = "timeout"
        elif "missing" in reason: normalized = "runtime_missing"
        elif "mismatch" in reason or reason in {"runtime_pin_incompatible", "runtime_command_pin_conflict"}: normalized = "runtime_incompatible"
        else: normalized = "runtime_probe_failed"
        failure = {"category": self.category or "runtime", "reason": normalized, "runtime_reason": reason,
                   "repair_code": False, "requirements_sha256": self.requirements_sha256}
        if self.category == "configuration" or reason == "runtime_pin_incompatible":
            failure["configuration_scope"] = "owner_runtime_policy" if reason.startswith("runtime_") or "adapter" in reason else "project_declaration"
        return {"ok": False, "error": normalized, "summary": "Worker runtime preflight did not complete: " + reason + ".",
                "data": {"runtime": self.public(), "failure": failure}}


def _tool(value):
    name = str(value).replace("\\", "/").rsplit("/", 1)[-1].lower()
    name = name.removesuffix(".cmd").removesuffix(".exe").removesuffix(".bat")
    return "python" if name == "@python" or re.fullmatch(r"python(?:3(?:\.\d+)?)?", name) else name


def _assert_pin(tool, value, tools):
    if tool not in tools: return
    path = Path(value)
    if tool in {"node", "python"}:
        equal = path.absolute() == Path(tools[tool][0]).absolute() if tool == "python" else path.resolve() == Path(tools[tool][0]).resolve()
    elif tool in {"npm", "npx", "corepack", "pnpm", "yarn"}:
        if path.suffix.lower() in {".cmd", ".bat"}:
            if tool in {"pnpm", "yarn"}: raise PreflightError("runtime_command_pin_conflict")
            relative = "corepack/dist/corepack.js" if tool == "corepack" else "npm/bin/" + ("npm-cli.js" if tool == "npm" else "npx-cli.js")
            path = path.parent / "node_modules" / relative
        equal = len(tools[tool]) > 1 and path.resolve() == Path(tools[tool][1]).resolve()
    else: return
    if not equal: raise PreflightError("runtime_command_pin_conflict")


def _range(value):
    if not isinstance(value, str) or not value.strip() or len(value) > 256 or any(ord(c) < 32 for c in value):
        raise PreflightError("project_engine_invalid")
    return value.strip()


def _json(path, root):
    try:
        value = json.loads(_file(path, root))
    except (OSError, ValueError, DependencyError):
        raise PreflightError("project_manifest_invalid") from None
    if not isinstance(value, dict):
        raise PreflightError("project_manifest_invalid")
    return value


def read_requirements(cwd, trusted_commands):
    """Read bounded declarations only. No script, .npmrc, log or credential reads."""
    root = Path(cwd).resolve()
    if (not isinstance(trusted_commands, list) or len(trusted_commands) > 64 or
            any(not isinstance(a, list) or not a or len(a) > 100 or
                any(not isinstance(v, str) or len(v) > 4096 or "\0" in v for v in a) for a in trusted_commands)):
        raise PreflightError("trusted_commands_invalid")
    names = {_tool(a[0]) for a in trusted_commands}
    tools = names & {"node", "npm", "npx", "corepack", "pnpm", "yarn", "python", "pytest"}
    nodes, npms, pythons, pins = [], [], [], []
    try:
        packages = _package_roots(root, trusted_commands)
    except (ValueError, OSError, DependencyError):
        raise PreflightError("project_package_scope_invalid") from None
    # A root can declare engines without dependencies (for example a trusted
    # Node-only check). Installer discovery intentionally skips that manifest;
    # runtime discovery must still honor its constraints.
    if (root / "package.json").exists() and root not in packages:
        packages.insert(0, root)
    pin_directories = {root, *packages}
    for package in packages:
        manifest = _json(package / "package.json", root)
        tools.add("node")
        engines = manifest.get("engines", {})
        if not isinstance(engines, dict):
            raise PreflightError("project_engine_invalid")
        if "node" in engines:
            nodes.append(_range(engines["node"]))
        if "npm" in engines:
            npms.append(_range(engines["npm"])); tools.add("npm")
        volta = manifest.get("volta", {})
        if not isinstance(volta, dict):
            raise PreflightError("project_engine_invalid")
        if "node" in volta:
            nodes.append(_range(volta["node"]))
        manager = manifest.get("packageManager")
        local_managers = {_tool(a[0]) for a in trusted_commands if _tool(a[0]) in {"pnpm", "yarn"}
                          and package in _package_roots(root, [a])}
        if manager:
            match = re.fullmatch(r"(npm|pnpm|yarn)@(\d+\.\d+\.\d+(?:[-+][A-Za-z0-9.+-]+)?)", str(manager))
            if not match:
                raise PreflightError("project_package_manager_unpinned")
            pins.append(manager)
            if local_managers - {match[1]}:
                raise PreflightError("project_package_manager_conflict")
            if match[1] == "npm":
                npms.append(match[2]); tools.add("npm")
            else:
                tools.add(match[1])
        elif local_managers:
            raise PreflightError("project_package_manager_unpinned")
        elif any(manifest.get(k) for k in ("dependencies", "devDependencies", "optionalDependencies")):
            tools.add("npm")
        direct = {}
        for key in ("dependencies", "devDependencies"):
            entries = manifest.get(key, {})
            if not isinstance(entries, dict) or len(entries) > 256:
                raise PreflightError("project_dependencies_invalid")
            direct.update(entries)
        lock = next((package / n for n in ("npm-shrinkwrap.json", "package-lock.json") if (package / n).exists()), None)
        locked = _json(lock, root).get("packages", {}) if lock else {}
        if not isinstance(locked, dict):
            raise PreflightError("project_lock_invalid")
        for name in direct:
            if not _NAME.fullmatch(name) or ".." in name.split("/"):
                raise PreflightError("project_dependencies_invalid")
            metadata = locked.get("node_modules/" + name)
            installed = package / "node_modules" / name / "package.json"
            if metadata is None and installed.is_file():
                metadata = _json(installed, root)
            if isinstance(metadata, dict) and "engines" in metadata:
                if not isinstance(metadata["engines"], dict):
                    raise PreflightError("project_engine_invalid")
                if "node" in metadata["engines"]:
                    nodes.append(_range(metadata["engines"]["node"]))
    for directory in pin_directories:
        for name in (".nvmrc", ".node-version"):
            path = directory / name
            if path.exists():
                nodes.append(_range(_file(path, root).decode().strip())); tools.add("node")
    pyproject = root / "pyproject.toml"
    if pyproject.exists():
        text = _file(pyproject, root).decode()
        section = re.search(r"(?ms)^\[project\]\s*\n(.*?)(?=^\[|\Z)", text)
        if section and "requires-python" in section[1]:
            declaration = re.search(r'''(?m)^requires-python\s*=\s*(["'])([^\r\n]*?)\1\s*(?:#.*)?$''', section[1])
            if not declaration:
                raise PreflightError("python_constraint_unsupported")
            pythons.append(_range(declaration[2])); tools.add("python")
    if (root / "requirements.txt").exists():
        tools.add("python_bootstrap")
    if "python_bootstrap" in tools or "pytest" in tools:
        tools.add("python")
    if "python" in tools:
        pythons.append(">=3.10")
        pin = root / ".python-version"
        if pin.exists():
            pythons.append("==" + _range(_file(pin, root).decode().strip()))
    if len(nodes) + len(npms) + len(pythons) > MAX_RANGES:
        raise PreflightError("project_constraint_limit")
    supported = {"node", "npm", "npx", "corepack", "pnpm", "yarn", "python"}
    if (root / "requirements.txt").exists(): supported.add("pytest")  # Declared dependency bootstrap supplies its console script.
    executables = tuple(dict.fromkeys(a[0] for a in trusted_commands if _tool(a[0]) not in supported))
    if any(a.startswith("@adapter:") for a in executables):
        raise PreflightError("command_adapter_expansion_required")
    runtime_pins = tuple(dict.fromkeys((_tool(a[0]), a[0]) for a in trusted_commands
                                      if _tool(a[0]) in {"node", "python", "npm", "npx", "corepack", "pnpm", "yarn"} and Path(a[0]).is_absolute()))
    return Requirements(frozenset(tools), tuple(dict.fromkeys(nodes)), tuple(dict.fromkeys(npms)), tuple(dict.fromkeys(pythons)), root, executables, tuple(dict.fromkeys(pins)), runtime_pins)


def _arch(value):
    value = str(value).lower()
    return {"x86_64": "x64", "amd64": "x64", "aarch64": "arm64", "i386": "ia32", "i686": "ia32"}.get(value, value)


def _paths(settings, kind, home, platform, excluded):
    pin = settings.get(kind + "_path")
    explicit = settings.get(kind + "_paths", [])
    roots = settings.get(kind + "_roots", [])
    if (not isinstance(explicit, list) or len(explicit) > 16 or not isinstance(roots, list) or len(roots) > 16):
        raise PreflightError("runtime_settings_invalid")
    if pin is not None:
        explicit = [pin]; roots = []
    values = list(explicit)
    executable = "node.exe" if kind == "node" and platform == "win32" else "python.exe" if platform == "win32" else kind
    for entry in roots:
        if not isinstance(entry, (str, Path)):
            raise PreflightError("runtime_settings_invalid")
        root = Path(entry).expanduser()
        if not root.is_absolute():
            raise PreflightError("runtime_settings_invalid")
        values.extend([root / executable, root / "bin" / executable])
        for pattern in ("*/bin/" + executable, "*/" + executable):
            values.extend(sorted(islice(root.glob(pattern), MAX_CANDIDATES)))
    search = settings.get("search_known_roots", True)
    if not isinstance(search, bool):
        raise PreflightError("runtime_settings_invalid")
    if pin is None and search:
        if kind == "node":
            patterns = [".nvm/versions/node/*/bin/node", ".volta/tools/image/node/*/bin/node", ".local/share/mise/installs/node/*/bin/node",
                        ".local/share/fnm/node-versions/*/installation/bin/node", ".config/kordlet/runtime/node/*/bin/node"]
            if platform == "win32":
                patterns += ["AppData/Roaming/nvm/*/node.exe", "AppData/Local/Volta/tools/image/node/*/node.exe",
                             "AppData/Local/mise/installs/node/*/node.exe", ".config/kordlet/runtime/node/*/node.exe"]
                if Path("C:/Program Files/nodejs/node.exe").is_absolute():
                    values += [Path("C:/Program Files/nodejs/node.exe")]
            else:
                values += [Path(p) for p in ("/usr/bin/node", "/usr/local/bin/node", "/opt/homebrew/bin/node")]
                for base in (Path("/opt/homebrew/opt"), Path("/usr/local/opt")):
                    values.extend(sorted(islice(base.glob("node*/bin/node"), MAX_CANDIDATES)))
        else:
            patterns = [".local/share/uv/python/*/bin/python3*", ".pyenv/versions/*/bin/python3*", ".config/kordlet/runtime/python/*/bin/python3*"]
            values.append(Path(console_python()))
            if platform == "win32":
                patterns += ["AppData/Local/Programs/Python/Python*/python.exe", "AppData/Roaming/uv/python/*/python.exe",
                             ".config/kordlet/runtime/python/*/python.exe"]
                if Path("C:/").is_absolute():
                    values.extend(islice(Path("C:/").glob("Python3*/python.exe"), MAX_CANDIDATES))
            if platform != "win32":
                values += [Path("/usr/bin/python3"), Path("/usr/local/bin/python3"), Path("/opt/homebrew/bin/python3")]
                values.extend(sorted(islice(Path("/opt/homebrew/opt").glob("python@*/bin/python3.*"), MAX_CANDIDATES)))
        for pattern in patterns:
            values.extend(sorted(islice(home.glob(pattern), MAX_CANDIDATES), reverse=True))
    clean = []
    for item in values:
        if not isinstance(item, (str, Path)):
            raise PreflightError("runtime_settings_invalid")
        path = Path(item).expanduser()
        if not path.is_absolute():
            raise PreflightError("runtime_settings_invalid")
        if not path.is_file() or path.name.endswith("-config"):
            continue
        try:
            resolved = path.resolve()
        except (OSError, RuntimeError):
            continue
        if excluded is not None and resolved.is_relative_to(excluded):
            continue
        if all(existing.resolve() != resolved for existing in clean):
            clean.append(path)
        if len(clean) == MAX_CANDIDATES:
            break
    return clean


def _script(node, package, relative, excluded=None):
    # Fixed installed runtime locations only, including native Windows layouts.
    locations = [node.parent / "node_modules" / package, node.parent.parent / "lib/node_modules" / package,
                 node.resolve().parent / "node_modules" / package, node.resolve().parent.parent / "lib/node_modules" / package]
    if str(node).startswith(("/opt/homebrew/", "/usr/local/")):
        locations.extend([Path("/opt/homebrew/lib/node_modules") / package, Path("/usr/local/lib/node_modules") / package])
    for root in locations:
        target = root / relative
        if target.is_file() and (excluded is None or not target.resolve().is_relative_to(excluded)):
            return target.resolve(), root.resolve()
    return None, None


class _Probes:
    def __init__(self, settings, environment, runner, cancelled):
        self.environment = dict(environment)
        for key in list(self.environment):
            if (key.upper().startswith(("NODE_", "NPM_CONFIG_", "DYLD_")) or
                    key.upper() in {"LD_PRELOAD", "LD_AUDIT", "LD_LIBRARY_PATH"}):
                self.environment.pop(key)
        self.environment["COREPACK_ENABLE_NETWORK"] = "0"
        self.runner, self.cancelled = runner or run_process, cancelled
        timeout = settings.get("timeout_s", 20)
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or not math.isfinite(timeout):
            raise PreflightError("runtime_settings_invalid")
        self.deadline = time.monotonic() + min(20, max(1, timeout))

    def run(self, argv, cwd, *, stdin=""):
        if self.cancelled():
            raise PreflightError("runtime_cancelled", category="runtime")
        remaining = self.deadline - time.monotonic()
        if remaining <= 0:
            raise PreflightError("runtime_probe_timeout", category="runtime")
        lines = []
        def line(channel, value):
            if channel == "stdout":
                lines.append(value[:16384])
        try:
            # npm rejects user/global configs sharing a pathname. Separate
            # empty private files also avoid reading credentials or hook config.
            with tempfile.TemporaryDirectory(prefix="kordlet-runtime-probe-") as directory:
                environment = dict(self.environment)
                for name, variable in (("user.npmrc", "npm_config_userconfig"), ("global.npmrc", "npm_config_globalconfig")):
                    path = Path(directory) / name; path.touch(mode=0o600)
                    environment[variable] = str(path)
                result = self.runner([str(a) for a in argv], cwd, stdin=stdin, timeout_s=min(3, remaining), env=environment,
                                     cancelled=self.cancelled, on_line=line, max_bytes=65536)
        except OSError as error:
            if getattr(error, "errno", None) == 8 or getattr(error, "winerror", None) == 193:
                raise PreflightError("runtime_architecture_mismatch", category="runtime") from None
            raise PreflightError("runtime_probe_failed", category="runtime") from None
        except ValueError:
            raise PreflightError("runtime_probe_failed", category="runtime") from None
        if result.get("returncode") or result.get("error"):
            raise PreflightError("runtime_" + ("cancelled" if result.get("error") == "cancelled" else "probe_timeout" if result.get("error") == "timeout" else "probe_failed"), category="runtime")
        return "\n".join(lines).strip()

    def json(self, argv, cwd, **kwargs):
        raw = self.run(argv, cwd, **kwargs)
        try:
            value = json.loads(raw)
            if not isinstance(value, dict):
                raise ValueError()
            return value
        except (ValueError, TypeError):
            raise PreflightError("runtime_probe_invalid", category="runtime") from None


def _python_terms(expression):
    terms = []
    for token in expression.split(","):
        match = re.fullmatch(r"\s*(>=|<=|==|!=|~=|>|<)\s*(\d{1,4})\.(\d{1,4})(?:\.(\d{1,4}|\*))?\s*", token)
        if not match:
            raise PreflightError("python_constraint_unsupported")
        op, major, minor, patch = match.groups(); version = (int(major), int(minor), int(patch) if patch not in (None, "*") else 0)
        if patch == "*" and op not in {"==", "!="}:
            raise PreflightError("python_constraint_unsupported")
        terms.append((op, version, patch == "*", patch is None))
    return terms


def python_satisfies(version, ranges):
    match = _VERSION.fullmatch(version)
    if not match:
        return False
    current = tuple(int(x) for x in match.groups())
    for expression in ranges:
        for op, target, wildcard, two_parts in _python_terms(expression):
            equal = current[:2] == target[:2] if wildcard else current == target
            if op == "==" and not equal or op == "!=" and equal:
                return False
            if op == ">=" and current < target or op == ">" and current <= target or op == "<=" and current > target or op == "<" and current >= target:
                return False
            if op == "~=":
                upper = (target[0] + 1, 0, 0) if two_parts else (target[0], target[1] + 1, 0)
                if not target <= current < upper:
                    return False
    return True


def _python_possible(ranges):
    # Supported clauses change truth only at these discrete version boundaries.
    candidates = {(0, 0, 0), (3, 10, 0)}
    for expression in ranges:
        for _, target, _, _ in _python_terms(expression):
            major, minor, patch = target
            candidates.update((target, (major, minor, patch + 1), (major, minor + 1, 0), (major + 1, 0, 0)))
    return any(python_satisfies(".".join(map(str, candidate)), ranges) for candidate in candidates)


def _exact_conflicts(ranges):
    return len({value.lstrip("v").split("+", 1)[0] for value in ranges if _VERSION.fullmatch(value)}) > 1


def assess(requirements, settings=None, *, env=None, runner=None, home=None, platform=None, arch=None, cancelled=lambda: False):
    """Select existing compatible tools; the returned environment is per job only."""
    settings = dict(settings or {}) if isinstance(settings, (dict, type(None))) else settings
    environment = dict(os.environ if env is None else env)
    result = PreflightResult(False, environment=environment, requirements_sha256=requirements.fingerprint)
    platform = platform or sys.platform; arch = _arch(arch or host_platform.machine()); home = Path(home or Path.home())
    bins = []
    try:
        if not isinstance(settings, dict):
            raise PreflightError("runtime_settings_invalid")
        for tool in {"node", "python"}:
            pins = {str(Path(path).absolute() if tool == "python" else Path(path).resolve())
                    for kind, path in requirements.runtime_pins if kind == tool}
            if len(pins) > 1:
                raise PreflightError("runtime_command_pin_conflict")
        for tool, path in requirements.runtime_pins:
            if tool not in {"node", "python"}:
                continue
            if requirements.root is not None and Path(path).resolve().is_relative_to(requirements.root):
                raise PreflightError("project_runtime_pin_forbidden")
            prior = settings.get(tool + "_path")
            equal = lambda a, b: (Path(a).absolute() == Path(b).absolute() if tool == "python" else Path(a).resolve() == Path(b).resolve())
            if prior and not equal(prior, path):
                raise PreflightError("runtime_pin_incompatible", category="runtime")
            settings[tool + "_path"] = path
        if _exact_conflicts(requirements.node_ranges) or _exact_conflicts(requirements.npm_ranges):
            raise PreflightError("project_constraints_contradictory")
        if requirements.python_ranges and not _python_possible(requirements.python_ranges):
            raise PreflightError("project_constraints_contradictory")
        probes = _Probes(settings, environment, runner, cancelled)
        need_node = bool(requirements.tools & {"node", "npm", "npx", "corepack", "pnpm", "yarn"})
        need_corepack = "corepack" in requirements.tools
        if need_node:
            selected = None; reason = "node_missing"
            for node in _paths(settings, "node", home, platform, requirements.root):
                try:
                    metadata = probes.json([node, "-p", _NODE_PROBE], node.parent)
                    version = metadata.get("version", "")
                    if not isinstance(version, str) or not _VERSION.fullmatch(version):
                        raise PreflightError("runtime_probe_invalid", category="runtime")
                    if metadata.get("platform") != platform or _arch(metadata.get("arch")) != arch:
                        reason = "runtime_architecture_mismatch"; continue
                    npm, npm_root = _script(node, "npm", "bin/npm-cli.js", requirements.root)
                    if npm is None:
                        reason = "npm_missing"; continue
                    semver = npm_root / "node_modules/semver/index.js"
                    if not semver.is_file() or requirements.root is not None and semver.resolve().is_relative_to(requirements.root):
                        reason = "npm_semver_missing"; continue
                    npm_version = probes.run([node, npm, "--version"], node.parent)
                    if not _VERSION.fullmatch(npm_version):
                        reason = "npm_probe_invalid"; continue
                    manifest = npm_root / "package.json"
                    if manifest.stat().st_size > 1024 * 1024:
                        raise PreflightError("runtime_metadata_invalid", category="runtime")
                    own_manifest = json.loads(manifest.read_text())
                    if not isinstance(own_manifest, dict) or not isinstance(own_manifest.get("engines", {}), dict):
                        raise PreflightError("runtime_metadata_invalid", category="runtime")
                    own_engine = own_manifest.get("engines", {}).get("node")
                    if own_engine is not None and not isinstance(own_engine, str):
                        raise PreflightError("runtime_metadata_invalid", category="runtime")
                    verdict = probes.json([node, "-e", _SEMVER, semver], node.parent,
                        stdin=json.dumps({"node": requirements.node_ranges, "npm": requirements.npm_ranges,
                                          "node_version": version, "npm_version": npm_version, "npm_node": own_engine}))
                    if verdict.get("valid") is not True:
                        raise PreflightError("project_engine_unsupported")
                    if any(verdict.get(k, {}).get("contradictory") for k in ("node", "npm")):
                        raise PreflightError("project_constraints_contradictory")
                    if not verdict.get("compatible") or not verdict.get("npm_compatible"):
                        reason = "node_engine_mismatch"; continue
                    # An absolute npm/npx/Corepack enrollment is a CLI pin too.
                    for tool, pinned in requirements.runtime_pins:
                        if tool not in {"npm", "npx"}:
                            continue
                        expected = npm if tool == "npm" else npm.parent / "npx-cli.js"
                        pinned_path = Path(pinned)
                        pinned_js = (pinned_path.parent / "node_modules/npm/bin" / expected.name
                                     if pinned_path.suffix.lower() in {".cmd", ".bat"} else pinned_path)
                        if pinned_js.resolve() != expected.resolve():
                            raise PreflightError("runtime_command_pin_conflict", category="runtime")
                    corepack, _ = _script(node, "corepack", "dist/corepack.js", requirements.root)
                    if need_corepack:
                        if corepack is None:
                            reason = "corepack_missing"; continue
                        for tool, pinned in requirements.runtime_pins:
                            if tool == "corepack":
                                path = Path(pinned)
                                expected = path.parent / "node_modules/corepack/dist/corepack.js" if path.suffix.lower() in {".cmd", ".bat"} else path
                                if expected.resolve() != corepack.resolve():
                                    raise PreflightError("runtime_command_pin_conflict", category="runtime")
                        corepack_version = probes.run([node, corepack, "--version"], node.parent)
                        if not _VERSION.fullmatch(corepack_version):
                            reason = "corepack_probe_invalid"; continue
                        result.versions["corepack"] = corepack_version
                    selected = (node, version, npm, npm_version, corepack); break
                except PreflightError as error:
                    if error.category == "configuration" or error.reason == "runtime_cancelled":
                        raise
                    reason = error.reason
            if selected is None:
                pinned = settings.get("node_path") and reason == "node_engine_mismatch"
                raise PreflightError("runtime_pin_incompatible" if pinned else reason, category="runtime")
            node, version, npm, npm_version, corepack = selected
            result.tools.update(node=[str(node)], npm=[str(node), str(npm)])
            npx = npm.parent / "npx-cli.js"
            if "npx" in requirements.tools and not npx.is_file():
                raise PreflightError("npx_missing", category="runtime")
            if npx.is_file(): result.tools["npx"] = [str(node), str(npx)]
            if corepack and need_corepack:
                result.tools["corepack"] = [str(node), str(corepack)]
            registry = settings.get("manager_paths", {})
            if not isinstance(registry, dict) or len(registry) > 16:
                raise PreflightError("runtime_settings_invalid")
            for manager in requirements.tools & {"pnpm", "yarn"}:
                pins = {pin for pin in requirements.manager_pins if pin.startswith(manager + "@")}
                if len(pins) != 1:
                    raise PreflightError("project_package_manager_conflict")
                pin = next(iter(pins)); cli = registry.get(pin)
                if not isinstance(cli, str) or not Path(cli).is_absolute() or not Path(cli).is_file():
                    raise PreflightError("pinned_manager_missing", category="runtime")
                if requirements.root is not None and Path(cli).resolve().is_relative_to(requirements.root):
                    raise PreflightError("project_runtime_pin_forbidden")
                actual = probes.run([node, cli, "--version"], Path(cli).parent)
                if actual != pin.split("@", 1)[1].split("+", 1)[0]:
                    raise PreflightError("pinned_manager_mismatch", category="runtime")
                result.tools[manager] = [str(node), str(Path(cli).resolve())]; result.versions[manager] = actual
            result.versions.update(node=version, npm=npm_version, arch=arch)
            bins.append(str(node.parent))
        if "python" in requirements.tools:
            for expression in requirements.python_ranges:
                _python_terms(expression)
            chosen = None; reason = "python_missing"
            for python in _paths(settings, "python", home, platform, requirements.root):
                try:
                    metadata = probes.json([python, "-I", "-S", "-c", _PYTHON_PROBE], python.parent)
                    version = metadata.get("version", "")
                    if metadata.get("platform") != platform or _arch(metadata.get("arch")) != arch:
                        reason = "runtime_architecture_mismatch"; continue
                    if not python_satisfies(version, requirements.python_ranges):
                        reason = "python_engine_mismatch"; continue
                    if "python_bootstrap" in requirements.tools and (not metadata.get("venv") or not metadata.get("ensurepip")):
                        reason = "python_bootstrap_missing"; continue
                    chosen = (python, version); break
                except PreflightError as error:
                    if error.reason == "runtime_cancelled": raise
                    reason = error.reason
            if chosen is None:
                pinned = settings.get("python_path") and reason == "python_engine_mismatch"
                raise PreflightError("runtime_pin_incompatible" if pinned else reason, category="runtime")
            python, version = chosen; result.tools["python"] = [str(python)]; result.versions["python"] = version; bins.append(str(python.parent))
        if bins:
            separator = ";" if platform == "win32" else os.pathsep
            result.environment["PATH"] = separator.join([*dict.fromkeys(bins), environment.get("PATH", "")])
        for executable in requirements.executables:
            if platform == "win32" and executable.lower().endswith((".cmd", ".bat")):
                raise PreflightError("command_adapter_required")
            if "/" in executable or "\\" in executable:
                target = Path(executable)
                if not target.is_absolute():
                    if requirements.root is None:
                        raise PreflightError("project_command_scope_invalid")
                    target = (requirements.root / target).resolve()
                    if not target.is_relative_to(requirements.root):
                        raise PreflightError("project_command_scope_invalid")
                resolved = str(target) if target.is_file() and (platform == "win32" or os.access(target, os.X_OK)) else None
            else:
                resolved = shutil.which(executable, path=result.environment.get("PATH", ""))
            if not resolved:
                raise PreflightError("runtime_executable_missing", category="runtime")
            result.tools[_tool(executable)] = [str(Path(resolved).absolute())]
        for tool, pinned in requirements.runtime_pins:
            try: _assert_pin(tool, pinned, result.tools)
            except PreflightError:
                raise PreflightError("runtime_pin_incompatible", category="runtime") from None
        result.ready = True
    except (PreflightError, OSError, ValueError, DependencyError) as error:
        result.reason = error.reason if isinstance(error, PreflightError) else "runtime_metadata_invalid"
        result.category = error.category if isinstance(error, PreflightError) else "configuration"
        result.findings = [{"category": result.category, "reason": result.reason}]
        result.tools = {}; result.versions = {}
        adapter = settings.get("install_adapter") if isinstance(settings, dict) else None
        installable = {"node_missing", "npm_missing", "npm_semver_missing", "npx_missing", "corepack_missing", "python_missing",
                       "python_bootstrap_missing", "node_engine_mismatch", "python_engine_mismatch", "runtime_architecture_mismatch",
                       "runtime_executable_missing", "pinned_manager_missing", "pinned_manager_mismatch"}
        if result.category == "runtime" and result.reason in installable and isinstance(adapter, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}", adapter):
            result.install_request = {"adapter": adapter, "requirements_sha256": requirements.fingerprint,
                                      "tools": sorted(requirements.tools & {"node", "npm", "npx", "corepack", "pnpm", "yarn", "python"}), "max_attempts": 1}
    return result


def preflight(cwd, trusted_commands, settings=None, **kwargs):
    try:
        requirements = read_requirements(cwd, trusted_commands)
    except (PreflightError, DependencyError, OSError, ValueError) as error:
        reason = error.reason if isinstance(error, PreflightError) else "project_manifest_invalid"
        return PreflightResult(False, reason=reason, category="configuration", findings=[{"category": "configuration", "reason": reason}])
    return assess(requirements, settings, **kwargs)
