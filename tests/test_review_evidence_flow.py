"""An unavailable review input blocks the workflow without changing its source."""
import base64
from copy import deepcopy
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.controller import Controller
from swarmhub.worker import ControllerError, Worker


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "fixture"}


class ReviewEvidenceFlowTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.repo = self.root / "source"; self.repo.mkdir()
        for args in (("init", "-b", "main"), ("config", "user.name", "Review fixture"),
                     ("config", "user.email", "fixture@example.invalid")):
            self.git(*args)
        (self.repo / "source.txt").write_text("Exact reviewed source\n")
        self.git("add", "."); self.git("commit", "-m", "Fixture")
        self.base = self.git("rev-parse", "HEAD")
        self.command = ["@python", "-m", "unittest"]
        self.config = {"data_dir": str(self.root / "controller"), "projects": {"demo": {
            "authorization": "Review only this isolated source fixture", "allowed_harnesses": ["codex"],
            "planner_harness": "codex", "review_harness": "codex", "max_repairs": 2,
            "max_attempts": 2, "test_commands": [self.command], "completion_action": "verify"}}}
        self.c = Controller(self.config, router=FirstRouter())
        self.addCleanup(lambda: self.c.store.close())
        self.c.register_worker({"id": "worker", "machine": "fixture", "projects": ["demo"], "harnesses": ["codex"]}, "worker")
        key = self.root / "worker.key"; key.write_text("fixture-private-worker-key-123456789"); key.chmod(0o600)
        self.worker = Worker({"id": "worker", "machine": "fixture", "controller": "http://127.0.0.1:1",
            "token_file": str(key), "state_dir": str(self.root / "worker-state"),
            "harnesses": {"codex": {"binary": sys.executable}}, "projects": {"demo": {"root": str(self.repo)}}})

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.repo), *args], check=True, capture_output=True, text=True).stdout.strip()

    def finish(self, job, result):
        return self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def review(self, raw=b'\x89PNG\r\n\x1a\nfixture', name="fixture.png"):
        run = self.c.submit({"project": "demo", "idea": "Inspect the exact implementation and its visual receipt",
            "base_commit": self.base, "idempotency_key": "source", "external_plan": {"summary": "One change", "tasks": [
                {"id": "change", "title": "Change", "prompt": "Implement fixture", "harness": "codex", "depends_on": []}]}})
        impl = self.c.claim("worker")["job"]
        artifact = self.c.upload_artifact("worker", {"job_id": impl["id"], "lease_token": impl["lease_token"],
            "name": name, "data": base64.b64encode(raw).decode()})
        self.finish(impl, {"ok": True, "summary": "Implemented fixture", "artifacts": [artifact],
            "data": {"git": {"base_commit": self.base, "head": self.base}}})
        tests = self.c.claim("worker")["job"]
        self.finish(tests, {"ok": True, "summary": "Trusted checks passed", "data": {
            "git": {"base_commit": self.base, "head": self.base}, "commands": [{"argv": self.command, "returncode": 0}]}})
        review = self.c.claim("worker")["job"]
        self.assertEqual(review["stage"], "review")
        receipts = {item["id"]: item for item in review["context"]}
        self.assertEqual(receipts[tests["id"]]["commands"], [{"returncode": 0, "argv": self.command}])
        self.assertEqual(receipts[impl["id"]]["artifacts"][0]["id"], artifact["id"])
        return run, impl, tests, review

    def assert_blocked_without_repair(self, run, impl, tests, review, result):
        before = {job["id"]: deepcopy(self.c.store.get("jobs", job["id"])) for job in (impl, tests)}
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "review_evidence_unavailable")
        self.assertEqual(result["data"]["failure"]["category"], "evidence")
        self.finish(review, result)
        state = self.c.get_run(run["id"])
        self.assertEqual((state["status"], state["cycle"]), ("blocked", 0))
        self.assertEqual([job["stage"] for job in state["jobs"]], ["plan", "implement", "test", "review"])
        self.assertFalse(any(event["kind"] == "repair.queued" for event in self.c.events(run_id=run["id"])["events"]))
        for job_id, original in before.items():
            self.assertEqual(self.c.store.get("jobs", job_id), original)
        self.c.store.close(); self.c = Controller(self.config, router=FirstRouter())
        self.assertEqual(self.c.get_run(run["id"])["status"], "blocked")
        self.assertIsNone(self.c.claim("worker")["job"])

    def test_download_transport_failure_never_invokes_reviewer_or_queues_code_repair(self):
        run, impl, tests, review = self.review()
        with patch.object(self.worker, "_request", side_effect=ControllerError("Fixture transport unavailable")), \
                patch("swarmhub.worker.run_harness") as harness:
            result = self.worker.execute(review)
        harness.assert_not_called()
        self.assert_blocked_without_repair(run, impl, tests, review, result)

    def test_deep_json_parse_failure_is_an_evidence_failure_not_a_code_finding(self):
        # Upload accepts bounded UTF-8 receipts; a parser resource failure still
        # belongs to the evidence boundary rather than implementation repair.
        raw = ("[" * 1500 + "0" + "]" * 1500).encode()
        run, impl, tests, review = self.review(raw, "nested.json")
        reference = next(item["artifacts"][0] for item in review["context"] if item.get("artifacts"))
        response = self.c.download_artifact(reference["id"], "worker")
        with patch.object(self.worker, "_request", return_value=response), \
                patch("swarmhub.review_evidence.json.loads", side_effect=RecursionError("Fixture parser depth limit")), \
                patch("swarmhub.worker.run_harness") as harness:
            result = self.worker.execute(review)
        harness.assert_not_called()
        self.assert_blocked_without_repair(run, impl, tests, review, result)


if __name__ == "__main__":
    unittest.main()
