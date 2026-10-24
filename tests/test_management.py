"""Boundary tests for project-scoped brain credentials and portable enrollment."""
import json
from datetime import datetime, timedelta, timezone
from pathlib import Path
import secrets
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

from swarmhub.config import load, read_secret
from swarmhub.controller import Controller
from swarmhub.portable import backup, restore
from swarmhub.server import Server
from swarmhub.store import now


class ManagementTests(unittest.TestCase):
    def test_explicit_retry_requires_admin_and_is_idempotent_over_http(self):
        run = self.c.submit({"project": "alpha", "idea": "Recover a stage", "idempotency_key": "retry-fixture"})
        with self.c.lock, self.c.store.transaction():
            job = self.c.store.all("jobs", run["id"])[0]
            job.update(status="failed", attempt=1, worker_id="static", result={"ok": False, "summary": "Startup failed"})
            self.c.store.put("jobs", job)
            saved = self.c.store.get("runs", run["id"])
            saved["status"] = "failed"
            self.c.store.put("runs", saved)
        body = {"job_id": job["id"], "idempotency_key": "http-retry"}
        route = "runs/" + run["id"] + "/retry"
        self.assertEqual(self.call("POST", route, "brain", body)[0], 403)
        self.assertEqual(self.call("POST", route, "worker", body)[0], 403)
        status, first = self.call("POST", route, "admin", body)
        self.assertEqual(status, 200)
        self.assertEqual(first["next_attempt"], 2)
        self.assertEqual(self.call("POST", route, "admin", body), (200, first))

    def test_genuine_account_source_survives_partial_completion_and_unavailable_poll(self):
        observed = now()
        codex = {"provider": "codex", "availability": "available", "observed_at": observed,
                 "source": "supported_reader", "limits": [{"name": "week", "used_percent": 12}]}
        claude = {"provider": "claude", "availability": "available", "observed_at": observed,
                  "source": "harness_stream", "limits": [{"name": "five_hour", "used_percent": 82}]}
        with self.c.lock, self.c.store.transaction():
            self.c.save_accounts("static", [codex])
            self.c.save_accounts("static", [claude])
            self.c.save_accounts("static", [{"provider": "claude", "availability": "unavailable",
                                              "observed_at": now(), "reason": "no_reader"}])
        values = self.c.store.setting("accounts:static")
        self.assertEqual([item["provider"] for item in values], ["codex", "claude"])
        self.assertEqual(values[1]["source"], "harness_stream")
        self.assertEqual(values[1]["availability"], "available")
        self.assertEqual(values[1]["observed_at"], observed)
        self.assertIn("fresh_until", values[1])
        for bad in ({"source": "private-auth-body"},
                    {"fresh_until": (datetime.now(timezone.utc) + timedelta(days=30)).isoformat()},
                    {"limits": {}}, {"limits": []}):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                with self.c.lock, self.c.store.transaction():
                    self.c.save_accounts("static", [{**claude, **bad}])

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.tokens = {}
        for name in ("admin", "brain", "worker"):
            path = self.root / (name + ".key")
            self.tokens[name] = secrets.token_urlsafe(40)
            path.write_text(self.tokens[name])
            path.chmod(0o600)
        self.config = {"data_dir": str(self.root / "data"), "token_file": str(self.root / "admin.key"),
                       "worker_tokens": {"static": str(self.root / "worker.key")},
                       "worker_projects": {"static": ["alpha"]},
                       "brain_tokens": {"brain": {"token_file": str(self.root / "brain.key"), "projects": ["alpha"],
                           "scopes": ["runs:create", "runs:read", "runs:message", "nodes:manage", "usage:read"]}},
                       "projects": {p: {"authorization": "Local test fixture only"} for p in ("alpha", "beta")}}
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.server = Server(("127.0.0.1", 0), self.c)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.url = "http://127.0.0.1:" + str(self.server.server_port)

    def call(self, method, path, token="admin", body=None):
        auth = self.tokens.get(token, token)
        req = urllib.request.Request(self.url + "/api/v1/" + path, method=method,
                                     headers={"Authorization": "Bearer " + auth, "Content-Type": "application/json"},
                                     data=json.dumps(body).encode() if body is not None else None)
        try:
            with urllib.request.urlopen(req, timeout=3) as response:
                return response.status, json.load(response)
        except urllib.error.HTTPError as error:
            with error:
                return error.code, json.load(error)

    def enroll(self, node_id, projects):
        status, result = self.call("POST", "nodes", body={"id": node_id, "machine": node_id, "projects": projects})
        self.assertEqual(status, 200)
        return result

    def test_dynamic_node_enrollment_returns_private_path_and_respects_projects(self):
        result = self.enroll("dynamic", ["alpha"])
        token = read_secret(result["credential_path"])
        self.assertNotIn(token, json.dumps(result))
        self.assertEqual(Path(result["credential_path"]).stat().st_mode & 0o077, 0)
        status, _ = self.call("POST", "workers/register", token, {"id": "dynamic", "machine": "dynamic", "harnesses": ["codex"], "projects": ["beta"]})
        self.assertEqual(status, 403)
        status, _ = self.call("POST", "workers/register", token, {"id": "dynamic", "machine": "dynamic", "harnesses": ["codex"], "projects": ["alpha"]})
        self.assertEqual(status, 200)

    def test_project_scoped_brain_cannot_toggle_an_unrelated_or_shared_node(self):
        self.enroll("beta-node", ["beta"])
        self.enroll("shared-node", ["alpha", "beta"])
        for node in ("beta-node", "shared-node"):
            with self.subTest(node=node):
                status, _ = self.call("POST", "nodes/" + node, "brain", {"enabled": False})
                self.assertEqual(status, 403)

    def test_project_scoped_brain_cannot_revoke_unrelated_node(self):
        self.enroll("beta-node", ["beta"])
        status, _ = self.call("DELETE", "nodes/beta-node", "brain")
        self.assertEqual(status, 403)

    def test_project_scoped_node_discovery_does_not_reveal_unrelated_projects(self):
        self.enroll("alpha-node", ["alpha"])
        self.enroll("beta-node", ["beta"])
        status, result = self.call("GET", "nodes", "brain")
        self.assertEqual(status, 200)
        self.assertNotIn("beta-node", [n["id"] for n in result["nodes"]])

    def test_brain_run_scope_and_operator_control_are_enforced(self):
        status, _ = self.call("POST", "runs", "brain", {"project": "beta", "idea": "No", "idempotency_key": "out"})
        self.assertEqual(status, 403)
        run = self.c.submit({"project": "beta", "idea": "Private beta", "idempotency_key": "beta"})
        self.assertEqual(self.call("GET", "runs/" + run["id"], "brain")[0], 403)
        self.assertEqual(self.call("POST", "control", "brain", {"paused": True})[0], 403)

    def test_disabled_node_drains_but_revocation_invalidates_its_existing_token(self):
        enrolled = self.enroll("dynamic", ["alpha"])
        token = read_secret(enrolled["credential_path"])
        self.call("POST", "workers/register", token, {"id": "dynamic", "machine": "dynamic", "harnesses": ["codex"], "projects": ["alpha"]})
        self.c.submit({"project": "alpha", "idea": "Test drain", "idempotency_key": "drain"})
        claimed = self.call("POST", "workers/dynamic/claim", token, {})[1]["job"]
        self.assertIsNotNone(claimed)
        self.assertEqual(self.call("POST", "nodes/dynamic", body={"enabled": False})[0], 200)
        self.assertIsNone(self.call("POST", "workers/dynamic/claim", token, {})[1]["job"])
        self.assertEqual(self.call("DELETE", "nodes/dynamic")[0], 409)
        self.assertEqual(self.call("POST", "workers/dynamic/complete", token, {"job_id": claimed["id"], "lease_token": claimed["lease_token"], "result": {"ok": False, "summary": "Stopped for test"}})[0], 200)
        self.assertEqual(self.call("DELETE", "nodes/dynamic")[0], 200)
        self.assertEqual(self.call("POST", "workers/dynamic/heartbeat", token, {})[0], 403)

    def test_invalid_quota_metadata_is_not_persisted(self):
        for key, value in (("used_percent", True), ("used_percent", -1), ("reset_at", {"private": "raw"}),
                           ("window_minutes", "unbounded text"), ("window_minutes", -10)):
            limit = {"name": "week", "used_percent": 25, "reset_at": 1800000000, "window_minutes": 10080, key: value}
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                self.c.save_accounts("static", [{"provider": "codex", "availability": "available", "observed_at": now(), "limits": [limit]}])

    def test_backup_preserves_dynamic_credentials_and_endpoint_specific_keys(self):
        enrolled = self.enroll("dynamic", ["alpha"])
        original_node_key = read_secret(enrolled["credential_path"])
        provider_key = self.root / "provider.key"
        provider_key.write_text(secrets.token_urlsafe(40))
        provider_key.chmod(0o600)
        endpoint = "https://api.typesafe.ai/v1/systemone"
        self.config["router"] = {"enabled": False, "endpoint": endpoint, "endpoint_options": {endpoint: {"key_file": str(provider_key), "name": "jev"}}}
        self.c.control({"paused": True})
        archive = self.root / "backup.tgz"
        backup(self.config, str(archive))
        restored = restore(str(archive), str(self.root / "restored"))
        restored_config = load(restored["config"], "controller")
        restored_key = Path(restored_config["router"]["endpoint_options"][endpoint]["key_file"])
        self.assertTrue(restored_key.is_relative_to((self.root / "restored").resolve()))
        self.assertEqual(read_secret(str(restored_key)), read_secret(str(provider_key)))
        self.assertEqual(read_secret(str(self.root / "restored/data/node-credentials/dynamic.key")), original_node_key)


if __name__ == "__main__":
    unittest.main()
