"""Owner API, durable overrides and immutable execution profiles at lease claim."""
from copy import deepcopy
import json
from pathlib import Path
import secrets
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

from swarmhub.adapters import build_command
from swarmhub.controller import Controller
from swarmhub.server import Server
from swarmhub.worker import Worker


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(worker["id"] for worker in workers)[0], "harness": job["harness"],
                "source": "test", "reason": "isolated_fixture", "usage": {}}


class ExecutionSettingsAPITests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.tokens = {}
        for identity in ("admin", "brain", "one", "two"):
            self.tokens[identity] = secrets.token_urlsafe(40)
            path = self.root / (identity + ".key")
            path.write_text(self.tokens[identity]); path.chmod(0o600)
        self.config = {"data_dir": str(self.root / "data"), "token_file": str(self.root / "admin.key"),
            "worker_tokens": {worker: str(self.root / (worker + ".key")) for worker in ("one", "two")},
            "worker_projects": {"one": ["demo"], "two": ["other"]},
            "brain_tokens": {"brain": {"token_file": str(self.root / "brain.key"), "projects": ["demo"],
                "scopes": ["runs:create", "runs:read", "runs:message", "nodes:manage", "usage:read", "cards:merge", "runs:deploy"]}},
            "projects": {project: {"authorization": "Isolated test fixture", "planner_harness": "codex"} for project in ("demo", "other")},
            "execution_settings": {"codex_home": str(self.root / "empty-codex-home")}}
        self.c = Controller(deepcopy(self.config), router=FirstRouter()); self.addCleanup(self.c.store.close)
        self.server = Server(("127.0.0.1", 0), self.c)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close); self.addCleanup(self.server.shutdown)
        self.url = "http://127.0.0.1:" + str(self.server.server_port)
        self.worker = Worker({"id": "one", "machine": "unit-one", "controller": self.url,
            "token_file": str(self.root / "one.key"), "state_dir": str(self.root / "worker-state"),
            "projects": {"demo": {"root": str(self.root / "fixture")}},
            "harnesses": {"codex": {"binary": sys.executable, "model": "local-pinned-model", "reasoning_effort": "low",
                                    "permission_mode": "workspace_write", "args": ["--ephemeral"]}}})
        self.assertEqual(self.call("POST", "workers/register", "one", {"id": "one", "machine": "unit-one", "projects": ["demo"],
            "harnesses": ["codex"], "local_harness_profiles": self.worker._local_harness_profiles()})[0], 200)
        self.assertEqual(self.call("POST", "workers/register", "two", {"id": "two", "machine": "unit-two", "projects": ["other"],
            "harnesses": ["codex"]})[0], 200)

    def call(self, method, path, identity="admin", body=None):
        headers = {"Content-Type": "application/json"}
        if identity is not None:
            headers["Authorization"] = "Bearer " + self.tokens[identity]
        request = urllib.request.Request(self.url + "/api/v1/" + path, method=method, headers=headers,
            data=json.dumps(body).encode() if body is not None else None)
        try:
            with urllib.request.urlopen(request, timeout=4) as response:
                return response.status, json.load(response)
        except urllib.error.HTTPError as error:
            with error:
                return error.code, json.load(error)

    def submit(self, key):
        status, value = self.call("POST", "runs", body={"project": "demo", "idea": "Test claim profile only", "idempotency_key": key})
        self.assertEqual(status, 200)
        return value

    def test_execution_api_is_owner_only_even_for_broadly_scoped_brain(self):
        before = self.call("GET", "execution/defaults")[1]["defaults"]
        for identity in (None, "brain", "one", "two"):
            with self.subTest(identity=identity):
                self.assertEqual(self.call("GET", "execution/defaults", identity)[0], 403)
                self.assertEqual(self.call("POST", "execution/defaults", identity, {"defaults": {"codex": {"model": "unauthorized"}}})[0], 403)
                self.assertEqual(self.call("POST", "nodes/one/permissions", identity, {"modes": {"codex": "full_access"}})[0], 403)
        self.assertEqual(self.call("GET", "execution/defaults")[1]["defaults"], before)
        nodes = self.call("GET", "nodes", "brain")[1]["nodes"]
        self.assertEqual([node["id"] for node in nodes], ["one"])

    def test_workspace_and_per_node_overrides_survive_controller_restart_over_http(self):
        defaults = {"defaults": {"codex": {"permission_mode": "workspace_write", "model": "global-owner-model", "reasoning_effort": "high"}}, "idempotency_key": "global"}
        first = self.call("POST", "execution/defaults", body=defaults)
        self.assertEqual(first[0], 200)
        self.assertEqual(self.call("POST", "execution/defaults", body=defaults), first)
        override = {"modes": {"codex": "read_only"}, "profiles": {"codex": {"model": None, "reasoning_effort": "medium"}}, "idempotency_key": "override"}
        saved = self.call("POST", "nodes/one/permissions", body=override)
        self.assertEqual(saved[0], 200)
        self.assertEqual(self.call("POST", "nodes/one/permissions", body=override), saved)
        restarted = Controller(deepcopy(self.config), store=self.c.store, router=FirstRouter())
        self.server.controller = restarted
        current = self.call("GET", "execution/defaults")[1]
        self.assertEqual(current["defaults"], first[1]["defaults"])
        node = next(node for node in self.call("GET", "nodes")[1]["nodes"] if node["id"] == "one")
        self.assertEqual(node["execution_profiles"]["codex"], {"permission_mode": "read_only", "model": None, "reasoning_effort": "medium"})
        self.assertEqual(node["effective_profiles"]["codex"], {"permission_mode": "read_only", "reasoning_effort": "medium"})
        self.assertEqual(restarted.config["worker_projects"]["one"], ["demo"])
        self.assertEqual(self.call("POST", "nodes/one/permissions", body={**override, "modes": {"codex": "full_access"}})[0], 409)

    def test_claim_captures_owner_profile_keeps_local_defaults_and_cannot_widen_scope(self):
        self.call("POST", "execution/defaults", body={"defaults": {"codex": {"permission_mode": "workspace_write", "model": "global-v1", "reasoning_effort": "high"}}})
        self.call("POST", "nodes/one/permissions", body={"modes": {"codex": "read_only"}, "profiles": {"codex": {"model": None, "reasoning_effort": None}}})
        self.call("POST", "nodes/two/permissions", body={"modes": {"codex": "full_access"}})
        run = self.submit("first")
        self.assertIsNone(self.call("POST", "workers/two/claim", "two", {})[1]["job"])
        status, response = self.call("POST", "workers/one/claim", "one", {})
        self.assertEqual(status, 200)
        job = response["job"]
        self.assertEqual(job["harness_profile"], {"permission_mode": "read_only"})
        settings = self.worker._harness_settings(job, "codex")
        self.assertEqual(settings["model"], "local-pinned-model")
        self.assertEqual(settings["reasoning_effort"], "low")
        self.assertEqual(settings["binary"], sys.executable)
        self.assertEqual(settings["args"], ["--ephemeral"])
        self.assertEqual(self.worker.harnesses["codex"]["permission_mode"], "workspace_write")
        captured = deepcopy(self.c.store.get("jobs", job["id"])["harness_profile"])
        self.call("POST", "execution/defaults", body={"defaults": {"codex": {"model": "global-v2"}}})
        self.call("POST", "nodes/one/permissions", body={"modes": {"codex": None}, "profiles": {"codex": None}})
        self.assertEqual(self.c.store.get("jobs", job["id"])["harness_profile"], captured)
        self.assertEqual(self.c.config["worker_projects"], self.config["worker_projects"])
        self.assertEqual(self.call("POST", "runs/" + run["id"] + "/cancel", body={})[0], 200)
        self.submit("second")
        next_job = self.call("POST", "workers/one/claim", "one", {})[1]["job"]
        self.assertEqual(next_job["harness_profile"], {"permission_mode": "workspace_write", "model": "global-v2", "reasoning_effort": "high"})
        self.assertEqual(self.worker._harness_settings(next_job, "codex")["model"], "global-v2")

    def test_rejected_input_and_revoked_node_do_not_mutate_profiles_or_grants(self):
        before = self.call("GET", "execution/defaults")[1]["defaults"]
        for values in ({"model": "--flag"}, {"reasoning_effort": "high;command"}, {"args": ["--effort", "high"]}):
            with self.subTest(values=values):
                self.assertEqual(self.call("POST", "execution/defaults", body={"defaults": {"codex": values}})[0], 400)
        self.assertEqual(self.call("GET", "execution/defaults")[1]["defaults"], before)
        self.assertEqual(self.call("DELETE", "nodes/one")[0], 200)
        self.assertEqual(self.call("POST", "nodes/one/permissions", body={"profiles": {"codex": {"model": "new-model"}}})[0], 403)
        self.assertEqual(self.call("POST", "workers/one/claim", "one", {})[0], 403)
        self.assertTrue(self.c.store.get("nodes", "one")["revoked"])

    def test_effort_override_args_cannot_outrank_a_captured_owner_profile(self):
        for harness, args in (("codex", ["--effort=low"]), ("codex", ["-cmodel_reasoning_effort=low"]),
                              ("claude", ["--effort", "low"]), ("claude", ["--effort=low"])):
            with self.subTest(harness=harness, args=args), self.assertRaisesRegex(ValueError, "reasoning_effort"):
                build_command(harness, {"binary": sys.executable, "model": "owner-model", "reasoning_effort": "high", "args": args},
                              self.root, "implement")


if __name__ == "__main__": unittest.main()
