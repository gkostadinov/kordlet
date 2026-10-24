"""Real HTTP authorization checks; isolated state and deterministic brain receipts."""
import json
from pathlib import Path
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

from swarmhub.board import get_board
from swarmhub.brainstorm import get_brainstorms
from swarmhub.controller import Controller
from swarmhub.server import Server
from swarmhub.task_management import get_tasks


class BrainstormAPISecurityTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name)
        self.keys = {role: "isolated-api-test-credential-" + role for role in ("owner", "brain", "empty", "worker")}
        files = {}
        for role, value in self.keys.items():
            path = root / (role + ".key")
            path.write_text(value)
            path.chmod(0o600)
            files[role] = str(path)
        scopes = ["runs:read", "runs:create", "runs:message", "cards:merge", "runs:deploy", "nodes:manage", "usage:read"]
        self.config = {"data_dir": str(root / "state"), "token_file": files["owner"],
            "worker_tokens": {"fixture-worker": files["worker"]},
            "brain_tokens": {
                "brain": {"token_file": files["brain"], "projects": ["allowed"], "scopes": scopes},
                "empty": {"token_file": files["empty"], "projects": [], "scopes": scopes}},
            "projects": {name: {"authorization": "Isolated HTTP security fixture", "allowed_harnesses": ["codex"],
                "completion_action": "verify", "test_commands": [["python3", "-m", "unittest"]]}
                for name in ("allowed", "private")}}
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.c.register_worker({"id": "fixture-worker", "machine": "fixture", "projects": ["allowed", "private"],
            "harnesses": ["codex"]}, "fixture-worker")
        self.server = Server(("127.0.0.1", 0), self.c)
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base = "http://127.0.0.1:" + str(self.server.server_port) + "/api/v1/"

    def call(self, path, body=None, role="owner"):
        request = urllib.request.Request(self.base + path,
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Authorization": "Bearer " + self.keys[role], "Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=3) as response:
                return response.status, json.load(response)
        except urllib.error.HTTPError as response:
            with response:
                return response.code, json.load(response)

    def ready(self, project="allowed"):
        status, draft = self.call("brainstorms", {"project": project, "idea": "Discuss an isolated feature", "idempotency_key": "draft-" + project})
        self.assertEqual(status, 200)
        job = self.c.claim("fixture-worker")["job"]
        self.assertEqual(job["stage"], "brainstorm")
        self.c.complete("fixture-worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": True, "summary": "Deterministic test response", "session_id": "test-round-one",
            "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, "brainstorm": {
                "summary": "Ready for owner approval", "questions": [], "plan": {"summary": "One feature", "tasks": [
                    {"id": "feature", "title": "Implement the feature", "prompt": "Make the approved change", "depends_on": []}]}}}}})
        return get_brainstorms(self.c).get(draft["id"])

    def test_ready_board_and_draft_capabilities_do_not_advertise_owner_commit_to_a_brain(self):
        ready = self.ready()
        self.assertTrue(ready["can_commit"])
        for route, extract in (("board", lambda value: value["brainstorms"][0]),
                               ("brainstorms", lambda value: value["drafts"][0]),
                               ("brainstorms/" + ready["id"], lambda value: value)):
            with self.subTest(route=route):
                status, value = self.call(route, role="brain")
                self.assertEqual(status, 200)
                self.assertFalse(extract(value)["can_commit"])
                self.assertTrue(extract(value)["commit_requires_owner"])
        before = len(self.c.store.all("jobs"))
        status, _ = self.call("brainstorms/" + ready["id"] + "/commit",
            {"revision": ready["revision"], "idempotency_key": "all-scopes-cannot-commit"}, "brain")
        self.assertEqual(status, 403)
        self.assertEqual(get_board(self.c).board()["cards"], [])
        self.assertEqual(len(self.c.store.all("jobs")), before)

    def test_owner_commit_creates_manual_cards_without_starting_a_second_run(self):
        ready = self.ready()
        body = {"revision": ready["revision"], "idempotency_key": "owner-commit"}
        status, receipt = self.call("brainstorms/" + ready["id"] + "/commit", body)
        self.assertEqual(status, 200)
        card = receipt["created_cards"][0]
        self.assertEqual(card["lane"], "backlog")
        self.assertIsNone(card["run_id"])
        self.assertFalse(card["autopilot"])
        self.assertEqual(card["terminal_permissions"], {"merge": True, "deploy": True})
        self.assertEqual(len(self.c.store.all("runs")), 1)
        self.assertTrue(all(job["stage"] == "brainstorm" for job in self.c.store.all("jobs")))
        self.assertEqual(self.call("brainstorms/" + ready["id"] + "/commit", body), (200, receipt))

    def test_draft_settings_and_foreign_plans_cannot_be_written_with_all_brain_scopes(self):
        ready = self.ready()
        for field, value in (("autopilot", True), ("ci_autofix", False), ("title", "Changed"), ("target_branch", "another")):
            with self.subTest(field=field):
                status, _ = self.call("brainstorms/" + ready["id"],
                    {field: value, "revision": ready["revision"], "idempotency_key": "denied-" + field}, "brain")
                self.assertEqual(status, 403)
        self.assertEqual(get_brainstorms(self.c).get(ready["id"])["revision"], ready["revision"])
        private = self.ready("private")
        for role in ("brain", "empty", "worker"):
            status, _ = self.call("brainstorms/" + private["id"],
                {"plan": ready["plan"], "revision": private["revision"], "idempotency_key": "foreign-" + role}, role)
            self.assertEqual(status, 403)
        self.assertEqual(self.call("board", role="empty")[1]["brainstorms"], [])

    def test_direct_run_terminal_authority_is_derived_from_authenticated_identity(self):
        self.server.brain_tokens["brain"]["scopes"] = ["runs:read", "runs:create"]
        for role, supplied, expected in (("owner", False, True), ("brain", True, False)):
            with self.subTest(role=role):
                status, result = self.call("runs", {"project": "allowed", "idea": "Authority fixture " + role,
                    "idempotency_key": "run-" + role, "_terminal_permissions": {"merge": supplied, "deploy": supplied}}, role)
                self.assertEqual(status, 200)
                self.assertEqual(self.c.store.get("runs", result["id"])["terminal_permissions"],
                                 {"merge": expected, "deploy": expected})

    def test_trash_counts_and_records_are_filtered_before_the_response(self):
        cards = []
        for project in ("allowed", "private"):
            card = get_board(self.c).create_card({"project": project, "description": "Retained " + project,
                "autopilot": False, "start_immediately": False})
            get_tasks(self.c).delete(card["id"], {"idempotency_key": "delete-" + project})
            cards.append(card)
        status, value = self.call("trash", role="brain")
        self.assertEqual(status, 200)
        self.assertEqual(value["total"], 1)
        self.assertEqual([card["id"] for card in value["cards"]], [cards[0]["id"]])
        self.assertFalse(value["cards"][0]["can_restore"])
        self.assertEqual(self.call("trash", role="empty"), (200, {"cards": [], "total": 0}))
        self.assertEqual(self.call("trash?project=private", role="brain")[0], 403)
        self.assertEqual(self.call("trash", role="worker")[0], 403)
        for action in ("delete", "restore"):
            for role in ("brain", "worker"):
                self.assertEqual(self.call("cards/" + cards[0]["id"] + "/" + action,
                    {"idempotency_key": action + "-" + role}, role)[0], 403)
        self.assertEqual(self.call("trash")[1]["total"], 2)


if __name__ == "__main__":
    unittest.main()
