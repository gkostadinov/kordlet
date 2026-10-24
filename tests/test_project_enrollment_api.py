"""Managed enrollment remains scoped and reconciles durable worker caches."""
from copy import deepcopy
import json
from pathlib import Path
import secrets
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch
import urllib.error
import urllib.request

from swarmhub import projects
from swarmhub.controller import Controller
from swarmhub.server import Server
from swarmhub.worker import Worker


class ProjectEnrollmentAPITests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.tokens = {}
        for name in ("admin", "one", "two", "read", "usage"):
            token = secrets.token_urlsafe(40)
            path = self.root / (name + ".key")
            path.write_text(token); path.chmod(0o600)
            self.tokens[name] = token
        self.config = {"data_dir": str(self.root / "controller"), "token_file": str(self.root / "admin.key"),
            "worker_tokens": {key: str(self.root / (key + ".key")) for key in ("one", "two")},
            "worker_projects": {"one": ["fixture"], "two": ["fixture"]},
            "brain_tokens": {"read": {"token_file": str(self.root / "read.key"), "projects": ["fixture"], "scopes": ["runs:read"]},
                             "usage": {"token_file": str(self.root / "usage.key"), "projects": ["fixture"], "scopes": ["usage:read"]}},
            "projects": {"fixture": {"authorization": "Isolated test fixture"}}}
        self.c = Controller(deepcopy(self.config))
        self.addCleanup(self.c.store.close)
        self.server = Server(("127.0.0.1", 0), self.c)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.url = "http://127.0.0.1:" + str(self.server.server_port)
        metadata = {"github_repo": "owner/repo", "name": "repo", "default_branch": "main", "available": True,
                    "branches": [{"name": "main", "protected": True}]}
        with patch("swarmhub.projects.preview", return_value=metadata):
            self.project = projects.create(self.c, {"github_repo": "owner/repo", "idempotency_key": "enroll", "worker_ids": ["one"], "test_command": "npm test"})["project"]["id"]

    def call(self, method, path, identity="admin", body=None):
        request = urllib.request.Request(self.url + "/api/v1/" + path, method=method,
            headers={"Authorization": "Bearer " + self.tokens[identity], "Content-Type": "application/json"},
            data=json.dumps(body).encode() if body is not None else None)
        try:
            with urllib.request.urlopen(request, timeout=4) as response:
                return response.status, json.load(response)
        except urllib.error.HTTPError as error:
            with error:
                return error.code, json.load(error)

    def worker_config(self, **changes):
        value = {"id": "one", "machine": "fixture-node", "state_dir": str(self.root / "worker"),
            "controller": self.url, "token_file": str(self.root / "one.key"),
            "harnesses": {"codex": {"binary": sys.executable}}, "usage": {"enabled": False},
            "projects": {"fixture": {"root": str(self.root / "fixture")}}, "managed_projects": {"enabled": True}}
        value.update(changes)
        return value

    def test_explicit_managed_opt_in_boots_without_static_project_or_evidence_access(self):
        worker = Worker(self.worker_config(projects={}))
        self.assertEqual(worker.projects, {})
        self.assertTrue(worker.managed_projects.enabled)
        self.assertFalse(worker.evidence_answers)

    def test_managed_source_requires_hub_only_when_worker_has_enrolled_bridge(self):
        worker = Worker(self.worker_config())
        entry = projects.manifests(self.c, "one")["projects"][0]
        self.assertNotIn("hub_resource", worker.managed_projects._local(entry))
        worker.config["hub"] = {"command": ["operator-enrolled-bridge"]}
        self.assertEqual(worker.managed_projects._local(entry)["hub_resource"], "kordlet:managed:{worker_id}:{project_id}")

    def test_heartbeat_omits_removed_project_metadata_and_bounds_observations(self):
        worker = Worker(self.worker_config())
        worker._github_records = {self.project: {"repo": "owner/repo"}}
        body = worker._heartbeat_body()
        self.assertNotIn(self.project, body.get("github", {}))
        worker.projects = {"repo-" + str(index): {"root": str(self.root / str(index))} for index in range(10)}
        worker._github_records = {key: {"repo": "owner/" + key} for key in worker.projects}
        self.assertLessEqual(len(worker._heartbeat_body().get("github", {})), 8)

    def test_project_discovery_requires_read_scope_and_filters_projects(self):
        status, value = self.call("GET", "projects", "read")
        self.assertEqual(status, 200)
        self.assertEqual([row["id"] for row in value["projects"]], ["fixture"])
        self.assertEqual(self.call("GET", "projects", "usage")[0], 403)
        self.assertEqual(self.call("POST", "projects/preview", "read", {"github_repo": "owner/repo"})[0], 403)
        self.assertEqual(self.call("POST", "projects/" + self.project, "read", {"name": "Escalated"})[0], 403)
        self.assertEqual(self.call("GET", "projects", "one")[0], 403)

    def test_manifest_scope_and_node_revocation_remain_strict(self):
        status, value = self.call("GET", "workers/one/projects", "one")
        self.assertEqual(status, 200)
        self.assertEqual([item["id"] for item in value["projects"]], [self.project])
        self.assertEqual(self.call("GET", "workers/one/projects", "two")[0], 403)
        self.assertEqual(self.call("GET", "workers/one/projects", "read")[0], 403)
        self.c.deregister_node("one")
        self.assertEqual(self.call("GET", "workers/one/projects", "one")[0], 403)
        self.assertEqual(self.call("POST", "workers/one/heartbeat", "one", {"project_enrollment": {}})[0], 403)

    def test_controller_restart_restores_project_and_selected_worker_grant(self):
        restarted = Controller(deepcopy(self.config), store=self.c.store)
        self.server.controller = restarted
        status, value = self.call("GET", "projects")
        self.assertEqual(status, 200)
        managed = next(row for row in value["projects"] if row["id"] == self.project)
        self.assertTrue(managed["managed"])
        self.assertEqual(managed["selected_workers"], ["one"])
        self.assertEqual(managed["completion_action"], "verify")
        self.assertEqual(managed["test_command"], "npm test")
        self.assertIn(self.project, restarted.config["worker_projects"]["one"])
        status, value = self.call("GET", "workers/one/projects", "one")
        self.assertEqual(status, 200)
        self.assertEqual([row["id"] for row in value["projects"]], [self.project])
        self.assertEqual(self.call("GET", "workers/two/projects", "two")[1]["projects"], [])

    def test_deselection_does_not_make_inflight_stale_status_fatal(self):
        status, _ = self.call("POST", "workers/register", "one", {"id": "one", "machine": "fixture-node", "projects": ["fixture", self.project], "harnesses": ["codex"]})
        self.assertEqual(status, 200)
        projects.update(self.c, self.project, {"worker_ids": []})
        status, value = self.call("POST", "workers/one/heartbeat", "one", {
            "project_enrollment": {self.project: {"status": "ready", "reason": ""}}})
        self.assertEqual(status, 200, value)
        self.assertNotIn(self.project, self.c.store.setting("project_enrollment:one", {}))
        self.assertEqual(self.call("GET", "workers/one/projects", "one")[1]["projects"], [])

    def test_restart_reconciles_removed_project_before_advertising_old_cache(self):
        worker_config = self.worker_config()
        worker = Worker(worker_config)
        manager = worker.managed_projects
        entry = projects.manifests(self.c, "one")["projects"][0]
        owned = manager._path(entry)
        (owned / ".git").mkdir(parents=True)
        (owned / ".git" / "kordlet-owner.json").write_text(json.dumps({"project": self.project, "github_repo": "owner/repo"}))
        manager.managed[self.project] = entry
        manager._save()
        projects.update(self.c, self.project, {"worker_ids": []})
        restarted = Worker(worker_config)
        self.assertNotIn(self.project, restarted.projects, "Disk cache is not live controller authorization")
        # Paused controller + --once: no model or command execution occurs.
        self.c.control({"paused": True})
        try:
            restarted.run(once=True)
        finally:
            if restarted.managed_projects.thread:
                restarted.managed_projects.thread.join(5)
                self.assertFalse(restarted.managed_projects.thread.is_alive())
        self.assertNotIn(self.project, restarted.projects)
        self.assertNotIn(self.project, self.c.store.get("workers", "one")["projects"])
        saved = json.loads(restarted.managed_projects.cache.read_text())
        self.assertNotIn(self.project, saved)


if __name__ == "__main__":
    unittest.main()
