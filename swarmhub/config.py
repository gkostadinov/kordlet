"""Trusted local configuration and secret-file handling."""
from __future__ import annotations

import json
import os
from pathlib import Path
import re
import stat


class ConfigError(ValueError):
    pass


def read_secret(path: str) -> str:
    p = Path(path).expanduser()
    if p.is_symlink() or not p.is_file():
        raise ConfigError("Secret must be a regular file")
    if os.name != "nt" and stat.S_IMODE(p.stat().st_mode) & 0o077:
        raise ConfigError("Secret file must be private (chmod 600)")
    value = p.read_text(encoding="utf-8").strip()
    if not 20 <= len(value) <= 8192 or "\n" in value:
        raise ConfigError("Invalid secret file")
    return value


def identifier(value: object, name: str = "id") -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,95}", value):
        raise ConfigError(f"Invalid {name}")
    return value


def commands(value: object) -> list[list[str]]:
    if not isinstance(value, list) or len(value) > 30:
        raise ConfigError("Commands must be an array of argument arrays")
    for cmd in value:
        if not isinstance(cmd, list) or not cmd or len(cmd) > 100 or any(
            not isinstance(arg, str) or not arg or "\x00" in arg or len(arg) > 8192 for arg in cmd
        ):
            raise ConfigError("Each command must be a nonempty argv array")
    return value


def load(path: str, kind: str | None = None) -> dict:
    p = Path(path).expanduser().resolve()
    try:
        c = json.loads(p.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise ConfigError(f"Cannot read config {p.name}") from exc
    if not isinstance(c, dict):
        raise ConfigError("Config must be an object")
    def local_path(value):
        child = Path(value).expanduser()
        return str((child if child.is_absolute() else p.parent / child).resolve())
    for key in ("data_dir", "state_dir", "worktree_dir", "token_file", "ca_file"):
        if key in c:
            c[key] = local_path(c[key])
    for key in ("cert_file", "key_file"):
        if c.get("worker_listener", {}).get(key):
            c["worker_listener"][key] = local_path(c["worker_listener"][key])
    c["worker_tokens"] = {k: local_path(v) for k, v in c.get("worker_tokens", {}).items()}
    c["brain_tokens"] = {k: {**v, "token_file": local_path(v["token_file"])} for k, v in c.get("brain_tokens", {}).items()}
    for section in ("jev", "router"):
        if c.get(section, {}).get("key_file"):
            c[section]["key_file"] = local_path(c[section]["key_file"])
        for endpoint in c.get(section, {}).get("endpoint_options", {}).values():
            if endpoint.get("key_file"):
                endpoint["key_file"] = local_path(endpoint["key_file"])
    if kind == "controller":
        if not c.get("token_file") or not c.get("data_dir"):
            raise ConfigError("Controller requires token_file and data_dir")
        read_secret(c["token_file"])
        for worker, token_path in c.get("worker_tokens", {}).items():
            identifier(worker, "worker id")
            read_secret(token_path)
        for name, settings in c.get("brain_tokens", {}).items():
            identifier(name, "brain identity")
            read_secret(settings["token_file"])
        for project_id, project in c.get("projects", {}).items():
            identifier(project_id, "project")
            if not isinstance(project, dict) or not project.get("authorization", "").strip():
                raise ConfigError("Project requires the human-authorized scope")
            if project.get("github_token_file"):
                project["github_token_file"] = local_path(project["github_token_file"])
                read_secret(project["github_token_file"])
            if project.get("completion_action", "merge") not in {"verify", "merge", "deploy"}:
                raise ConfigError("Unknown project completion action")
            stage_workers = project.get("stage_workers", {})
            if not isinstance(stage_workers, dict) or not set(stage_workers) <= {"plan", "implement", "test", "review", "merge", "deploy", "answer"}:
                raise ConfigError("Invalid stage worker policy")
            for worker in stage_workers.values():
                identifier(worker, "stage worker")
            for key in ("test_commands", "deploy_commands", "merge_commands"):
                commands(project.get(key, []))
            if project.get("auto_deploy") and (
                not project.get("test_commands") or not project.get("deploy_commands") or not project.get("health_url")
            ):
                raise ConfigError("Auto deployment requires tests, deploy commands and health_url")
            if not set(project.get("allowed_harnesses", ["codex", "claude"])) <= {"codex", "claude"}:
                raise ConfigError("Unsupported harness")
    return c


def redact(value: object) -> object:
    """Defense in depth for bounded operational events, never a transcript exporter."""
    if isinstance(value, dict):
        return {str(k)[:120]: ("[redacted]" if isinstance(v, str) and re.search(r"token|secret|password|authorization|api.?key", str(k), re.I)
                              else redact(v)) for k, v in list(value.items())[:100]}
    if isinstance(value, list):
        return [redact(v) for v in value[:100]]
    if isinstance(value, str):
        value = re.sub(r"(?i)(bearer\s+)[\w.\-+/=]+", r"\1[redacted]", value)
        value = re.sub(r"\b(?:sk-|ts_live_|ts_test_)[A-Za-z0-9_\-]{12,}", "[redacted]", value)
        return value[:12000]
    if value is None or isinstance(value, (bool, int, float)):
        return value
    return str(value)[:1000]
