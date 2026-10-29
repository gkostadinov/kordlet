"""Explicit source repair preserves exact checkpoints and never replays publication."""
import base64
from copy import deepcopy
import hashlib
import json
from pathlib import Path
import secrets
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

from swarmhub.board import get_board
from swarmhub.controller import Conflict, Controller
from swarmhub.store import now
from swarmhub.server import Server


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "fixture", "usage": {}}


class OperatorRepairTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.keys = {}
        for identity in ("admin", "brain", "worker"):
            self.keys[identity] = secrets.token_urlsafe(40)
            key = self.root / (identity + ".key"); key.write_text(self.keys[identity]); key.chmod(0o600)
        self.project = {"authorization": "Repair only this isolated fixture", "allowed_harnesses": ["codex", "claude"],
            "planner_harness": "codex", "repair_harness": "claude", "review_harness": "codex", "max_repairs": 2,
            "github_repo": "owner/repo", "source_sync": {"remote": "origin", "branches": ["main", "preview"], "default_branch": "main"},
            "test_commands": [["@python", "-m", "unittest"]], "completion_action": "verify", "merge_policy": "never"}
        self.config = {"data_dir": str(self.root / "data"), "token_file": str(self.root / "admin.key"),
            "worker_tokens": {"worker": str(self.root / "worker.key")},
            "brain_tokens": {"brain": {"token_file": str(self.root / "brain.key"), "projects": ["demo"],
                "scopes": ["runs:create", "runs:read", "runs:message", "nodes:manage", "cards:merge", "runs:deploy"]}},
            "projects": {"demo": self.project}}
        self.c = Controller(self.config, router=FirstRouter()); self.addCleanup(lambda: self.c.store.close())
        self.c.register_worker({"id": "worker", "machine": "fixture", "projects": ["demo"], "harnesses": ["codex", "claude"]}, "worker")

    def failed(self, stage="review", lane=False):
        run = self.c.submit({"project": "demo", "idea": "Implement the original human feature", "idempotency_key": "original",
            "base_commit": "a" * 40, "external_plan": {"summary": "Original approved plan", "tasks": [
                {"id": "feature", "title": "Feature", "prompt": "Implement the feature", "harness": "codex", "depends_on": []}]}})
        with self.c.lock, self.c.store.transaction():
            implementation = next(job for job in self.c.store.all("jobs", run["id"]) if job["stage"] == "implement")
            implementation.update(cycle=2, status="succeeded", attempt=1, result={"ok": True, "summary": "Original implementation",
                "data": {"git": {"base_commit": "a" * 40, "head": "b" * 40}}})
            self.c.store.put("jobs", implementation)
            saved = self.c.store.get("runs", run["id"])
            saved.update(cycle=2, status="failed", target_branch="preview", summary="Review rejected the current source")
            test = self.c._job(saved, "test", "Trusted fixture tests", depends_on=[implementation["id"]])
            raw = b"unit-fixture exact checkpoint bytes"
            artifact_id = "artifact-exact-test"
            metadata = {"id": artifact_id, "run_id": run["id"], "project": "demo", "job_id": test["id"],
                "sha256": hashlib.sha256(raw).hexdigest(), "kind": "git_bundle", "suffix": ".bundle", "size": len(raw)}
            (self.c.artifacts_dir / (artifact_id + ".bundle")).write_bytes(raw)
            (self.c.artifacts_dir / (artifact_id + ".json")).write_text(json.dumps(metadata))
            bundle = {"id": artifact_id, "sha256": metadata["sha256"], "base_commit": "a" * 40, "head": "b" * 40}
            test.update(status="failed" if stage == "test" else "succeeded", attempt=1,
                result={"ok": stage != "test", "summary": "Recorded test receipt", "data": {
                    "git": {"base_commit": "a" * 40, "head": "b" * 40, "bundle": bundle},
                    "commands": [{"argv": ["@python", "-m", "unittest"], "returncode": 0 if stage != "test" else 1}]}})
            self.c.store.put("jobs", test)
            failed = test
            if stage == "review":
                failed = self.c._job(saved, "review", "Review exact source", harness="codex", depends_on=[test["id"]])
                failed.update(status="failed", attempt=1, result={"ok": False, "summary": "The design system and narrow-screen layout are wrong",
                    "data": {"git": {"base_commit": "a" * 40, "head": "b" * 40}}})
                self.c.store.put("jobs", failed)
                saved.update(tested_commit="b" * 40, tested_job_id=test["id"])
            if lane:
                card = {"id": "card-fixture", "project": "demo", "title": "Feature", "description": saved["idea"],
                    "lane": stage, "status": "failed", "run_id": saved["id"], "revision": 0, "created_at": now(),
                    "autopilot": True, "assignment_explicit": True, "assignee": {"harness": "claude", "worker_id": "worker"},
                    "target_branch": "preview", "completion_action": "verify"}
                get_board(self.c)._put(card)
                saved.update(execution_mode="lane", card_id=card["id"], autopilot=True,
                             assignee=card["assignee"], requested_lane="review")
            self.c.store.put("runs", saved)
        return self.c.store.get("runs", run["id"]), failed, test, bundle

    def request(self, run, job, **fields):
        return self.c.repair(run["id"], {"job_id": job["id"], "idempotency_key": "repair", **fields})

    def test_review_repair_uses_exact_test_bundle_and_preserves_old_rows_and_branch_context(self):
        run, failed, test, bundle = self.failed()
        before = deepcopy(self.c.store.all("jobs", run["id"]))
        response = self.request(run, failed, instructions="Follow DESIGN_SYSTEM and fix the portable UI guard")
        job = self.c.store.get("jobs", response["job_id"])
        self.assertEqual(response["new_cycle"], 3)
        self.assertEqual(job["stage"], "implement")
        self.assertEqual(job["harness"], "claude")
        self.assertEqual(job["attempt"], 0)
        self.assertEqual(job["repair_bundle"], bundle)
        self.assertEqual(job["repair_checkpoint_job_id"], test["id"])
        self.assertEqual(job["depends_on"], [])
        for original in before:
            self.assertEqual(self.c.store.get("jobs", original["id"]), original)
        saved = self.c.store.get("runs", run["id"])
        for field in ("base_commit", "source_context", "target_branch", "idea"):
            self.assertEqual(saved[field], run[field])
        self.assertEqual(self.project["max_repairs"], 2)
        self.assertEqual(self.c._workspace(job, saved)["bundles"], [bundle])
        self.assertIn(run["idea"], job["prompt"])
        self.assertIn("DESIGN_SYSTEM.md", job["prompt"])
        self.assertIn("AGENTS.md", job["prompt"])
        self.assertIn("Do not weaken", job["prompt"])
        self.assertIn("merge, push, deploy", job["prompt"])

    def test_failed_test_repair_and_current_card_assignment_are_honored(self):
        run, failed, _, bundle = self.failed(stage="test", lane=True)
        self.project["repair_harness"] = "codex"
        response = self.request(run, failed)
        job = self.c.store.get("jobs", response["job_id"])
        self.assertEqual(job["harness"], "claude")
        self.assertEqual(job["requirements"]["worker_id"], "worker")
        self.assertEqual(job["repair_bundle"], bundle)
        card = get_board(self.c).card(run["card_id"])
        self.assertEqual((card["run_id"], card["lane"], card["autopilot"]), (run["id"], "implement", True))

    def test_repair_receipt_is_idempotent_after_restart_and_cannot_change_instructions(self):
        run, failed, _, _ = self.failed()
        first = self.request(run, failed, instructions="Fix exactly the recorded findings")
        self.c.store.close()
        self.c = Controller(self.config, router=FirstRouter())
        self.assertEqual(self.request(run, failed, instructions="Fix exactly the recorded findings"), first)
        repairs = [job for job in self.c.store.all("jobs", run["id"]) if job.get("operator_repair")]
        self.assertEqual(len(repairs), 1)
        with self.assertRaises(Conflict): self.request(run, failed, instructions="Different scope")

    def test_manual_repair_does_not_inherit_an_old_request_to_advance_to_review(self):
        run, failed, _, bundle = self.failed(lane=True)
        with self.c.lock, self.c.store.transaction():
            saved = self.c.store.get("runs", run["id"]); saved["autopilot"] = False
            self.c.store.put("runs", saved)
            board = get_board(self.c); card = board._raw(run["card_id"]); card["autopilot"] = False; board._put(card)
        response = self.request(run, failed)
        job = self.c.claim("worker")["job"]
        self.assertEqual(job["id"], response["job_id"])
        self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": True, "summary": "Source inspected", "data": {"git": {
                "base_commit": "a" * 40, "head": "b" * 40, "bundle": bundle}}}})
        saved = self.c.get_run(run["id"])
        self.assertEqual(saved["status"], "implemented")
        self.assertEqual(saved["requested_lane"], "implement")
        self.assertFalse(any(j["stage"] == "test" and j["cycle"] == 3 for j in saved["jobs"]))

    def test_bad_body_old_cycle_unstarted_failure_and_cycle_budgets_are_rejected(self):
        run, failed, _, _ = self.failed()
        for body in ({"job_id": failed["id"]}, {"job_id": failed["id"], "idempotency_key": "a", "harness": "claude"},
                     {"job_id": failed["id"], "idempotency_key": "a", "instructions": "x" * 12001}):
            with self.subTest(body_keys=list(body)), self.assertRaises(ValueError): self.c.repair(run["id"], body)
        original = deepcopy(failed)
        for fields in ({"stage": "implement"}, {"cycle": 1}, {"status": "succeeded"}, {"attempt": 0}):
            with self.subTest(fields=fields):
                self.c.store.put("jobs", {**original, **fields})
                with self.assertRaises(Conflict): self.request(run, original)
        self.c.store.put("jobs", original)
        saved = self.c.store.get("runs", run["id"])
        saved["operator_repair_counts"] = {failed["id"]: 3}; saved["operator_repair_origin_job_id"] = failed["id"]
        self.c.store.put("runs", saved)
        with self.assertRaisesRegex(Conflict, "three"): self.request(run, failed)
        saved.update(cycle=10, operator_repair_counts={}); self.c.store.put("runs", saved)
        self.c.store.put("jobs", {**original, "cycle": 10})
        with self.assertRaisesRegex(Conflict, "cycle limit"): self.request(run, failed)

    def test_active_workflow_publication_and_missing_checkpoint_are_rejected(self):
        run, failed, test, _ = self.failed()
        with self.c.store.transaction():
            extra = self.c._job(run, "implement", "Active source work", harness="codex")
        with self.assertRaisesRegex(Conflict, "active"): self.request(run, failed)
        extra.update(stage="merge", status="failed", attempt=1); self.c.store.put("jobs", extra)
        with self.assertRaisesRegex(Conflict, "Publication"): self.request(run, failed)
        extra.update(status="cancelled", attempt=0); self.c.store.put("jobs", extra)
        changed = deepcopy(test); changed["result"]["data"]["git"].pop("bundle")
        self.c.store.put("jobs", changed)
        with self.assertRaisesRegex(Conflict, "bundle"): self.request(run, failed)

    def test_checkpoint_checksum_failure_is_rejected_without_mutating_workflow(self):
        run, failed, _, bundle = self.failed()
        before = deepcopy(self.c.store.all("jobs", run["id"]))
        (self.c.artifacts_dir / (bundle["id"] + ".bundle")).write_bytes(b"changed bytes")
        with self.assertRaisesRegex(Conflict, "checksum"): self.request(run, failed)
        self.assertEqual(self.c.store.all("jobs", run["id"]), before)
        self.assertEqual(self.c.store.get("runs", run["id"])["cycle"], 2)

    def test_readonly_question_is_not_cancelled_or_rewritten(self):
        run, failed, _, _ = self.failed()
        with self.c.store.transaction():
            question = self.c._job(run, "answer", "Existing owner question", harness="codex", evidence_only=True)
        self.request(run, failed)
        self.assertEqual(self.c.store.get("jobs", question["id"]), question)

    def test_owner_http_authorization_rejects_worker_and_broad_brain(self):
        run, failed, _, _ = self.failed()
        server = Server(("127.0.0.1", 0), self.c)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        url = "http://127.0.0.1:" + str(server.server_port) + "/api/v1/runs/" + run["id"] + "/repair"
        def call(identity):
            headers = {"Content-Type": "application/json"}
            if identity: headers["Authorization"] = "Bearer " + self.keys[identity]
            req = urllib.request.Request(url, data=json.dumps({"job_id": failed["id"], "idempotency_key": "http-repair"}).encode(), headers=headers)
            try:
                with urllib.request.urlopen(req, timeout=3) as response: return response.status, json.load(response)
            except urllib.error.HTTPError as error:
                with error: return error.code, json.load(error)
        try:
            for identity in (None, "worker", "brain"):
                self.assertEqual(call(identity)[0], 403)
            self.assertEqual(len([job for job in self.c.store.all("jobs", run["id"]) if job.get("operator_repair")]), 0)
            status, response = call("admin")
            self.assertEqual(status, 200)
            self.assertEqual(response["new_cycle"], 3)
            self.assertEqual(call("admin"), (status, response))
        finally:
            server.shutdown(); server.server_close()

    def test_new_implementation_runs_trusted_tests_then_independent_review(self):
        run, failed, _, _ = self.failed()
        self.request(run, failed)
        implementation = self.c.claim("worker")["job"]
        self.assertEqual((implementation["stage"], implementation["cycle"]), ("implement", 3))
        def git_for(job):
            metadata = self.c.upload_artifact("worker", {"job_id": job["id"], "lease_token": job["lease_token"],
                "name": "repaired.bundle", "data": base64.b64encode(b"new exact source fixture").decode()})
            return {"base_commit": "a" * 40, "head": "c" * 40, "bundle": {
                "id": metadata["id"], "sha256": metadata["sha256"], "base_commit": "a" * 40, "head": "c" * 40}}
        self.c.complete("worker", {"job_id": implementation["id"], "lease_token": implementation["lease_token"],
            "result": {"ok": True, "summary": "Repaired actual findings", "data": {"git": git_for(implementation)}}})
        test = self.c.claim("worker")["job"]
        self.assertEqual((test["stage"], test["cycle"]), ("test", 3))
        self.c.complete("worker", {"job_id": test["id"], "lease_token": test["lease_token"], "result": {
            "ok": True, "summary": "Trusted checks passed", "data": {"git": git_for(test),
                "commands": [{"argv": ["@python", "-m", "unittest"], "returncode": 0}]}}})
        review = self.c.claim("worker")["job"]
        self.assertEqual((review["stage"], review["cycle"], review["harness"]), ("review", 3, "codex"))


if __name__ == "__main__": unittest.main()
