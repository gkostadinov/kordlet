"""Provision owner-enrolled repositories without touching personal checkouts."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import threading
import time
import uuid

from .config import commands, identifier
from .procs import NO_WINDOW
from .source_sync import _remote_repo, policy


class ManagedProjects:
    def __init__(self, worker):
        self.worker = worker
        options = worker.config.get("managed_projects", {})
        self.enabled = options is True or isinstance(options, dict) and options.get("enabled") is True
        self.options = options if isinstance(options, dict) else {}
        self.root = worker.worktrees.parent.resolve() / "managed-sources" / worker.id
        self.cache = worker.state / "managed-projects.json"
        self.status = {}
        self.managed = {}
        self.lock = threading.Lock()
        self.last_sync = 0.0
        self.thread = None
        if self.enabled and self.cache.is_file() and not self.cache.is_symlink():
            try:
                saved = json.loads(self.cache.read_text())
                for name, entry in saved.items():
                    self._local(entry)
                    if name == entry["id"] and self._owned(entry):
                        self.managed[name] = entry
                # A saved manifest is a local cache, not current authorization.
                # Publish only after the live owner manifest is reconciled.
            except (OSError, ValueError, TypeError, KeyError):
                self.managed = {}

    def _path(self, entry):
        return self.root / identifier(entry["id"], "project")

    def _owned(self, entry):
        root = self._path(entry)
        marker = root / ".git" / "kordlet-owner.json"
        if root.is_symlink() or not (root / ".git").is_dir() or (root / ".git").is_symlink() or not marker.is_file() or marker.is_symlink():
            return False
        try:
            return json.loads(marker.read_text()) == {"project": entry["id"], "github_repo": entry["github_repo"]}
        except (ValueError, OSError):
            return False

    def _local(self, entry):
        if not isinstance(entry, dict):
            raise ValueError("Invalid project manifest")
        identifier(entry.get("id"), "project")
        settings = policy(entry)
        if not settings or entry.get("completion_action") not in {"verify", "merge"} or entry.get("auto_deploy") or entry.get("deploy_commands"):
            raise ValueError("Managed project requires verification or separately enrolled PR publication")
        publishing = entry.get("completion_action") == "merge"
        if publishing and (entry.get("merge_policy") not in {"pull_request", "protected_pr"}
                           or entry.get("merge_commands") != [["@adapter:github-merge"]]):
            raise ValueError("Managed publication requires the fixed PR adapter")
        if not publishing and entry.get("merge_commands"):
            raise ValueError("Verification enrollment cannot contain publication commands")
        checks = commands(entry.get("test_commands", []))
        auto_install = entry.get("auto_install_dependencies", True)
        if not isinstance(auto_install, bool):
            raise ValueError("Invalid managed dependency policy")
        evidence = entry.get("evidence_globs", ["*.png", "*.json"])
        if evidence != ["*.png", "*.json"]:
            raise ValueError("Managed evidence collection accepts only private PNG and JSON outputs")
        local = {"root": str(self._path(entry)), "managed": True,
                "github_repo": settings["github_repo"], "github_metadata": True,
                "source_sync": dict(entry["source_sync"]), "test_commands": checks,
                "completion_action": "verify", "auto_deploy": False, "merge_policy": "never",
                "merge_commands": [], "deploy_commands": [], "environment": {"CI": "true"},
                "auto_install_dependencies": auto_install, "evidence_globs": list(evidence),
                **({"hub_resource": "kordlet:managed:{worker_id}:{project_id}"} if self.worker.config.get("hub") else {})}
        if publishing:
            local["completion_action"] = "merge"
            # Controller enrollment alone cannot authorize a local publisher.
            registry = self.options.get("publication", {})
            private = next((value for repo, value in (registry.items() if isinstance(registry, dict) else [])
                            if isinstance(repo, str) and isinstance(value, dict)
                            and repo.casefold() == settings["github_repo"].casefold()), {})
            if private:
                branches = private.get("branches", [])
                if (not isinstance(branches, list) or not branches or not set(branches) <= set(settings["branches"])
                        or private.get("policy") not in {"pull_request", "protected_pr"}):
                    raise ValueError("Invalid private publication enrollment")
                from .github_api import branch_name
                branches = [branch_name(branch) for branch in branches]
                command = commands([private.get("command")])[0]
                if private["policy"] == entry["merge_policy"]:
                    allowed = [branch for branch in entry.get("merge_branches", []) if branch in branches]
                    local.update(merge_enabled=bool(allowed), merge_policy=private["policy"], merge_branches=allowed,
                                 merge_commands=[["@adapter:github-merge"]],
                                 command_adapters={"github-merge": list(command)})
                    # Pushing straight to a non-default branch needs this machine's own enrollment too.
                    if private.get("direct_push") is True and entry.get("direct_push") is True and isinstance(entry.get("default_branch"), str):
                        local.update(direct_push=True, default_branch=entry["default_branch"])
        return local

    def _publish(self):
        static = {key: value for key, value in self.worker.projects.items() if not value.get("managed")}
        static.update({key: self._local(value) for key, value in self.managed.items()})
        self.worker.projects = static

    def _save(self):
        temp = self.cache.with_suffix(".tmp")
        with temp.open("w", encoding="utf-8") as stream:
            if os.name != "nt":
                os.chmod(temp, 0o600)
            json.dump(self.managed, stream)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temp, self.cache)

    def _clone(self, entry):
        target = self._path(entry)
        if target.exists():
            if not self._owned(entry):
                raise ValueError("managed_source_conflict")
            return
        self.root.mkdir(parents=True, exist_ok=True)
        if self.root.resolve() != self.root:
            raise ValueError("managed_source_conflict")
        temporary = self.root / (".provision-" + uuid.uuid4().hex)
        env = dict(os.environ, GIT_TERMINAL_PROMPT="0", GH_PROMPT_DISABLED="1")
        cli = self.options.get("github_cli", "gh")
        binary = shutil.which(cli) if isinstance(cli, str) else None
        command = ([binary, "repo", "clone", "https://github.com/" + entry["github_repo"], str(temporary), "--", "--no-checkout"] if binary
                   else ["git", "-c", "credential.interactive=false", "-c", "http.followRedirects=false", "clone",
                         "--no-checkout", "--", "https://github.com/" + entry["github_repo"] + ".git", str(temporary)])
        try:
            result = subprocess.run(command, creationflags=NO_WINDOW, env=env, capture_output=True, timeout=180)
            if result.returncode:
                raise ValueError("repository_access_required")
            result = subprocess.run(["git", "-C", str(temporary), "remote", "get-url", "--all", "origin"], creationflags=NO_WINDOW,
                                    env=env, capture_output=True, text=True, timeout=15)
            if result.returncode or _remote_repo(result.stdout.strip()) != entry["github_repo"].casefold():
                raise ValueError("repository_remote_mismatch")
            marker = temporary / ".git" / "kordlet-owner.json"
            if not marker.parent.is_dir() or marker.parent.is_symlink():
                raise ValueError("managed_source_conflict")
            marker.write_text(json.dumps({"project": entry["id"], "github_repo": entry["github_repo"]}))
            if target.exists():
                raise ValueError("managed_source_conflict")
            os.replace(temporary, target)
        finally:
            if temporary.is_dir() and not temporary.is_symlink():
                shutil.rmtree(temporary)

    def _sync(self):
        try:
            response = self.worker._request("/api/v1/workers/" + self.worker.id + "/projects")
            entries = response.get("projects", [])
            if not isinstance(entries, list) or len(entries) > 100:
                raise ValueError("Invalid managed project response")
            approved = {}
            for entry in entries:
                self._local(entry)
                approved[entry["id"]] = entry
            # Revocation removes dispatch eligibility; retained owned sources are
            # never deleted automatically.
            self.managed = {key: value for key, value in self.managed.items() if key in approved}
            with self.lock:
                self.status = {key: value for key, value in self.status.items() if key in approved}
            for key, entry in approved.items():
                with self.lock:
                    self.status[key] = {"status": "connecting", "reason": "cloning_repository"}
                try:
                    self._clone(entry)
                    self.managed[key] = entry
                    with self.lock:
                        self.status[key] = {"status": "ready", "reason": ""}
                except (OSError, ValueError, subprocess.SubprocessError) as error:
                    self.managed.pop(key, None)
                    reason = str(error) if str(error) in {"repository_access_required", "repository_remote_mismatch", "managed_source_conflict"} else "repository_connection_failed"
                    with self.lock:
                        self.status[key] = {"status": "error", "reason": reason}
            self._publish()
            self._save()
            self.worker._advertise()
        except Exception:
            # Operational status never contains CLI stderr, URLs with credentials,
            # or provider streams. Existing enrolled work remains available.
            return

    def sync(self):
        if not self.enabled or time.monotonic() - self.last_sync < 30 or self.thread and self.thread.is_alive():
            return
        self.last_sync = time.monotonic()
        self.thread = threading.Thread(target=self._sync, daemon=True, name="project-enrollment")
        self.thread.start()

    def observations(self):
        with self.lock:
            return {key: dict(value) for key, value in self.status.items()}
