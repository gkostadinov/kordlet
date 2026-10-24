"""Explicit node enrollment/draining and provider usage observations."""
from __future__ import annotations

from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import secrets
import time

from .config import identifier
from .config import redact
from .store import now


def publication_scopes(value):
    """Public authorization metadata only; private commands never cross this boundary."""
    from .github_api import branch_name
    from .projects import normalize_repo
    if not isinstance(value, list) or len(value) > 32:
        raise ValueError("Invalid publication scopes")
    clean, seen = [], set()
    for item in value:
        if not isinstance(item, dict) or set(item) != {"repo", "branches", "policy"}:
            raise ValueError("Publication scopes accept only repository, branches and policy")
        repo = item["repo"]
        if not isinstance(repo, str) or normalize_repo(repo) != repo or len(repo) > 201:
            raise ValueError("Invalid publication repository")
        repo = repo.casefold()
        branches = item["branches"]
        if (repo in seen or not isinstance(item["policy"], str) or item["policy"] not in {"pull_request", "protected_pr"}
                or not isinstance(branches, list) or not 1 <= len(branches) <= 100):
            raise ValueError("Invalid publication scope")
        branches = list(dict.fromkeys(branch_name(branch) for branch in branches))
        clean.append({"repo": repo, "branches": branches, "policy": item["policy"]})
        seen.add(repo)
    return clean


def publication_scope(worker, repo, policy=None):
    """Return the exact repository's private enrollment, never a global capability."""
    if "github-pr-merge-v1" not in worker.get("capabilities", []):
        return None
    try:
        scopes = publication_scopes(worker.get("publication_scopes", []))
    except (ValueError, TypeError):
        return None
    return next((item for item in scopes if item["repo"] == str(repo).casefold()
                 and (policy is None or item["policy"] == policy)), None)


class Management:
    def nodes(self) -> dict:
        with self.lock, self.store.transaction():
            enrolled = {n["id"]: n for n in self.store.all("nodes")}
            workers = {w["id"]: w for w in self.store.all("workers")}
            jobs = self.store.all("jobs")
            ids = sorted(set(enrolled) | set(workers) | set(self.config.get("worker_tokens", {})))
            nodes = []
            for node_id in ids:
                n = enrolled.get(node_id, {})
                w = workers.get(node_id, {})
                nodes.append({"id": node_id, "machine": w.get("machine", n.get("machine", node_id)),
                    "status": "revoked" if n.get("revoked") else "disabled" if n.get("enabled") is False else "enabled" if w else "pending",
                    "enabled": n.get("enabled", True) and not n.get("revoked", False),
                    "online": time.time() - w.get("last_seen", 0) < 45,
                    "publication_scopes": publication_scopes(w.get("publication_scopes", [])),
                    "last_seen": w.get("last_seen"), "harnesses": w.get("harnesses", []),
                    "projects": w.get("projects", n.get("projects", self.config.get("worker_projects", {}).get(node_id, []))),
                    "active_jobs": sum(j["status"] == "running" and j["worker_id"] == node_id for j in jobs),
                    "created_at": n.get("created_at", w.get("registered_at"))})
            return {"nodes": nodes}

    def enroll_node(self, body: dict, actor="operator") -> dict:
        node_id = identifier(body.get("id"), "node id")
        machine = identifier(body.get("machine"), "machine")
        projects = body.get("projects", [])
        if not isinstance(projects, list) or not projects or any(p not in self.config.get("projects", {}) for p in projects):
            raise ValueError("Select enrolled projects for the node")
        with self.lock, self.store.transaction():
            if self.store.get("nodes", node_id) or node_id in self.config.get("worker_tokens", {}):
                from .controller import Conflict
                raise Conflict("Node already exists; use a new id for a new enrollment")
            root = Path(self.config["data_dir"]) / "node-credentials"
            root.mkdir(mode=0o700, exist_ok=True)
            path = root / (node_id + ".key")
            token = secrets.token_urlsafe(48)
            fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            with os.fdopen(fd, "w") as f:
                f.write(token + "\n")
                f.flush()
                os.fsync(f.fileno())
            node = {"id": node_id, "machine": machine, "projects": sorted(set(projects)), "enabled": True,
                    "revoked": False, "credential_hash": hashlib.sha256(token.encode()).hexdigest(),
                    "created_at": now(), "created_by": str(actor)[:100]}
            self.store.put("nodes", node)
            self.store.event("node.enrolled", {"node_id": node_id, "machine": machine, "projects": projects, "actor": actor})
            return {"node": {k: v for k, v in node.items() if k != "credential_hash"},
                    "credential_path": str(path), "instructions": "Transfer this credential file privately to the node. "
                    "Use its own token_file, controller URL, enrolled project roots and existing harness authentication. "
                    "Start the worker; it will register automatically. No credential contents are returned by this API."}

    def set_node(self, node_id: str, body: dict, actor="operator") -> dict:
        identifier(node_id, "node id")
        if not isinstance(body.get("enabled"), bool):
            raise ValueError("enabled must be boolean")
        with self.lock, self.store.transaction():
            node = self.store.get("nodes", node_id)
            if node is None and node_id in self.config.get("worker_tokens", {}):
                node = {"id": node_id, "created_at": now(), "revoked": False}
            if not node:
                raise KeyError("Unknown node")
            if node.get("revoked"):
                raise ValueError("Revoked nodes require a fresh enrollment id")
            node["enabled"] = body["enabled"]
            self.store.put("nodes", node)
            self.store.event("node.enabled" if body["enabled"] else "node.draining", {"node_id": node_id, "actor": actor})
            return {"ok": True, "enabled": body["enabled"]}

    def deregister_node(self, node_id: str, actor="operator") -> dict:
        identifier(node_id, "node id")
        with self.lock, self.store.transaction():
            node = self.store.get("nodes", node_id)
            if node is None and node_id in self.config.get("worker_tokens", {}):
                node = {"id": node_id, "created_at": now()}
            if not node:
                raise KeyError("Unknown node")
            if any(j["status"] == "running" and j["worker_id"] == node_id for j in self.store.all("jobs")):
                from .controller import Conflict
                raise Conflict("Stop new work and wait for active jobs before deregistering")
            node.update(enabled=False, revoked=True, revoked_at=now())
            self.store.put("nodes", node)
            self.store.event("node.revoked", {"node_id": node_id, "actor": actor})
            return {"ok": True, "revoked": True}

    def node_identity(self, token: str) -> str | None:
        digest = hashlib.sha256(token.encode()).hexdigest()
        with self.lock, self.store.transaction():
            for node in self.store.all("nodes"):
                if not node.get("revoked") and secrets.compare_digest(node.get("credential_hash", ""), digest):
                    return node["id"]
        return None

    def _node_allows(self, worker_id, project=None):
        node = self.store.get("nodes", worker_id)
        if node and (node.get("revoked") or node.get("enabled") is False):
            return False
        return not project or not node or project in node.get("projects", self.config.get("projects", {}))

    def save_accounts(self, worker_id: str, observations: object):
        if not isinstance(observations, list) or len(observations) > 8:
            raise ValueError("Invalid account observations")
        clean = []
        for item in observations:
            if not isinstance(item, dict) or item.get("provider") not in {"codex", "claude"} or item.get("availability") not in {"available", "unavailable"}:
                raise ValueError("Invalid provider observation")
            observed = item.get("observed_at", now())
            if not isinstance(observed, str) or len(observed) > 50:
                raise ValueError("Invalid observation time")
            try:
                age = (datetime.now(timezone.utc) - datetime.fromisoformat(observed.replace("Z", "+00:00"))).total_seconds()
                if age < -60 or age > 3600:
                    raise ValueError("Observation time is outside allowed range")
            except (TypeError, ValueError):
                raise ValueError("Invalid or stale observation time") from None
            entry = {"provider": item["provider"], "worker_id": worker_id, "availability": item["availability"],
                     "observed_at": observed, "reason": redact(str(item.get("reason", ""))[:300]), "limits": []}
            source = item.get("source", "supported_reader")
            if source not in {"harness_stream", "supported_reader", "configured_reader"}:
                raise ValueError("Invalid observation source")
            entry["source"] = source
            for field in ("fresh_until", "last_observed_at"):
                if field not in item:
                    continue
                value = item[field]
                try:
                    if not isinstance(value, str) or len(value) > 50:
                        raise ValueError("Invalid account freshness")
                    delta = (datetime.fromisoformat(value.replace("Z", "+00:00")) - datetime.fromisoformat(observed.replace("Z", "+00:00"))).total_seconds()
                    if (field == "fresh_until" and not 0 <= delta <= 900) or (field == "last_observed_at" and delta > 0):
                        raise ValueError("Invalid account freshness")
                except (TypeError, ValueError):
                    raise ValueError("Invalid account freshness") from None
                entry[field] = value
            limits = item.get("limits", [])
            if not isinstance(limits, list) or len(limits) > 12 or (item["availability"] == "available" and not limits):
                raise ValueError("Invalid quota windows")
            for limit in limits:
                if not isinstance(limit, dict):
                    raise ValueError("Invalid limit observation")
                used = limit.get("used_percent")
                if isinstance(used, bool) or not isinstance(used, (int, float)) or not math.isfinite(used) or not 0 <= used <= 100:
                    raise ValueError("Invalid used percentage")
                reset = limit.get("reset_at")
                minutes = limit.get("window_minutes")
                for value, low, high in ((reset, 0, 10**12), (minutes, 1, 10**8)):
                    if value is not None and (isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value) or not low <= value <= high):
                        raise ValueError("Invalid quota window")
                entry["limits"].append({"name": redact(str(limit.get("name", "window"))[:100]), "used_percent": used,
                    "reset_at": reset, "window_minutes": minutes})
            if item.get("account_ref"):
                ref = item["account_ref"]
                if not isinstance(ref, str) or not ref.startswith("acct-") or len(ref) != 21 or any(c not in "0123456789abcdef" for c in ref[5:]):
                    raise ValueError("Account reference must be a pseudonym")
                entry["account_ref"] = ref
            clean.append(entry)
        from .usage import merge_account_observations
        merged = merge_account_observations(self.store.setting("accounts:" + worker_id, []), clean)
        self.store.set_setting("accounts:" + worker_id, [{**item, "worker_id": worker_id} for item in merged])

    def save_github(self, worker_id: str, observations: object):
        worker = self.store.get("workers", worker_id)
        if not worker or not isinstance(observations, dict) or len(observations) > 8:
            raise ValueError("Invalid GitHub observations")
        for project_id, item in observations.items():
            if project_id not in worker["projects"] or not isinstance(item, dict) or item.get("repo") != self.project(project_id).get("github_repo"):
                raise PermissionError("GitHub observation is outside worker project scope")
            branches = item.get("branches")
            default = item.get("default_branch")
            observed = item.get("observed_at")
            if not isinstance(default, str) or not 1 <= len(default) <= 240 or not isinstance(branches, list) or len(branches) > 500:
                raise ValueError("Invalid GitHub branch metadata")
            try:
                age = (datetime.now(timezone.utc) - datetime.fromisoformat(observed.replace("Z", "+00:00"))).total_seconds()
                if not -60 <= age <= 3600:
                    raise ValueError("Stale metadata")
            except (AttributeError, TypeError, ValueError):
                raise ValueError("Invalid GitHub observation time") from None
            clean = []
            for branch in branches:
                name = branch.get("name") if isinstance(branch, dict) else None
                if not isinstance(name, str) or not 1 <= len(name) <= 240 or any(ord(c) < 32 for c in name) or not isinstance(branch.get("protected"), bool):
                    raise ValueError("Invalid branch")
                clean.append({"name": name, "protected": branch["protected"]})
            self.store.set_setting("github:" + project_id, {"repo": item["repo"], "default_branch": default, "branches": clean,
                "observed_at": observed, "worker_id": worker_id, "source": "worker_github_api", "truncated": bool(item.get("truncated"))})

    def usage(self, projects=None) -> dict:
        with self.lock, self.store.transaction():
            accounts = []
            for worker in self.store.all("workers"):
                if projects is not None and not set(worker["projects"]) <= set(projects):
                    continue
                saved = self.store.setting("accounts:" + worker["id"], [])
                from .usage import merge_account_observations
                saved = [{**item, "worker_id": worker["id"]} for item in merge_account_observations(saved, [])]
                accounts.extend(saved or [{"provider": h, "worker_id": worker["id"], "observed_at": None,
                    "availability": "unavailable", "limits": [], "reason": "No supported account-limit observation has been received"}
                    for h in worker["harnesses"]])
            totals = {h: {"harness": h, "input_tokens": 0, "output_tokens": 0, "jobs": 0, "observed_jobs": 0} for h in ("codex", "claude")}
            # Each attempt appears once in immutable completion events, including retries.
            for row in self.store.db.execute("SELECT data FROM events WHERE kind IN ('job.succeeded','job.failed')"):
                event = json.loads(row[0])
                job = self.store.get("jobs", event.get("job_id", ""))
                if projects is not None and (job or {}).get("project") not in projects:
                    continue
                harness = event.get("harness") or (job or {}).get("harness")
                if harness not in totals:
                    continue
                total = totals[harness]
                total["jobs"] += 1
                usage = event.get("usage", {})
                if isinstance(usage, dict) and any(k in usage for k in ("input_tokens", "output_tokens")):
                    total["observed_jobs"] += 1
                    for key in ("input_tokens", "output_tokens"):
                        value = usage.get(key, 0)
                        if isinstance(value, (int, float)) and not isinstance(value, bool) and value >= 0 and math.isfinite(value):
                            total[key] += int(value)
                    cost = usage.get("cost_usd")
                    if isinstance(cost, (int, float)) and not isinstance(cost, bool) and cost >= 0 and math.isfinite(cost):
                        total["cost_usd"] = total.get("cost_usd", 0) + cost
            return {"accounts": accounts, "totals": list(totals.values()), "observed_at": now(),
                    "note": "Task tokens and provider-reported costs are observations, not subscription remaining limits."}
