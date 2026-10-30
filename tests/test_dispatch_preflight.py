"""Invalid workspace policy blocks visibly before routing or leasing execution."""
import json
from pathlib import Path
import secrets
import tempfile
import threading
import unittest
from unittest.mock import patch
import urllib.request

from swarmhub.controller import Controller, Conflict
from swarmhub.server import Server


class Router:
    def choose(self, job, workers):
        return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "fixture", "usage": {}}


class DispatchPreflightTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.keys = {}
        for name in ("admin", "worker"):
            self.keys[name] = secrets.token_urlsafe(40)
            path = self.root / (name + ".key"); path.write_text(self.keys[name]); path.chmod(0o600)
        self.project = {"authorization": "Offline source preflight fixture", "parallel_steps": True, "allowed_harnesses": ["codex"],
            "github_repo": "owner/repo", "source_sync": {"remote": "origin", "branches": ["main", "preview"], "default_branch": "main"},
            "max_attempts": 2, "test_commands": [["@python", "-m", "unittest"]]}
        self.config = {"data_dir": str(self.root / "data"), "token_file": str(self.root / "admin.key"),
            "worker_tokens": {"worker": str(self.root / "worker.key")}, "projects": {"demo": self.project}}
        self.c = Controller(self.config, router=Router()); self.addCleanup(self.c.store.close)
        self.c.register_worker({"id": "worker", "machine": "fixture", "projects": ["demo"], "harnesses": ["codex"],
                               "evidence_answers": True, "evidence_harnesses": ["codex"]}, "worker")

    def prepare(self, parallel=False):
        names = ("first", "second") if parallel else ("first",)
        run = self.c.submit({"project": "demo", "idea": "Preserve the exact source", "idempotency_key": "source",
            "base_commit": "a" * 40, "external_plan": {"summary": "Approved offline plan", "tasks": [
                {"id": name, "title": name, "prompt": name, "harness": "codex", "depends_on": []} for name in names]}})
        jobs = [job for job in self.c.store.all("jobs", run["id"]) if job["stage"] == "implement"]
        return run, jobs

    def remove_source(self):
        self.project["source_sync"] = {"remote": "origin", "branches": ["preview"], "default_branch": "preview"}

    def restore_source(self):
        self.project["source_sync"] = {"remote": "origin", "branches": ["main", "preview"], "default_branch": "main"}

    def test_source_enrollment_change_returns_http200_and_blocks_before_routing_or_lease(self):
        run, jobs = self.prepare(); job = jobs[0]
        with self.c.store.transaction():
            job["routing_pending"] = {"id": "old-pending", "until": 10**15}
            job["result"] = {"ok": False, "summary": "Earlier checkpoint", "data": {"git": {"base_commit": "a" * 40, "head": "b" * 40}}}
            self.c.store.put("jobs", job)
        self.remove_source()
        server = Server(("127.0.0.1", 0), self.c)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            request = urllib.request.Request("http://127.0.0.1:" + str(server.server_port) + "/api/v1/workers/worker/claim",
                data=b"{}", headers={"Content-Type": "application/json", "Authorization": "Bearer " + self.keys["worker"]})
            with patch.object(self.c.router, "choose", side_effect=AssertionError("No inference for invalid source")), urllib.request.urlopen(request, timeout=3) as response:
                self.assertEqual(response.status, 200)
                self.assertIsNone(json.load(response)["job"])
        finally:
            server.shutdown(); server.server_close()
        saved = self.c.store.get("jobs", job["id"])
        self.assertEqual(saved["status"], "blocked")
        self.assertTrue(saved["dispatch_blocked"])
        self.assertEqual(saved["attempt"], 0)
        self.assertIsNone(saved["worker_id"])
        self.assertIsNone(saved["lease_token"])
        self.assertNotIn("routing_pending", saved)
        self.assertNotIn("started_at", saved)
        self.assertNotIn("session_id", saved["result"])
        self.assertEqual(saved["result"]["data"]["git"]["head"], "b" * 40)
        public = self.c.get_run(run["id"])
        self.assertEqual(public["status"], "blocked")
        self.assertTrue(public["retry"]["available"])
        self.assertTrue(any(event["kind"] == "job.dispatch_blocked" for event in public["events"]))
        self.assertFalse(any(event["kind"] in {"job.started", "route.selected", "worker.session.started"} for event in public["events"]))

    def test_fixed_policy_owner_retry_reclaims_same_zero_attempt_job_and_checkpoint(self):
        run, jobs = self.prepare(); job = jobs[0]
        self.remove_source(); self.c.claim("worker")
        self.restore_source()
        body = {"job_id": job["id"], "idempotency_key": "policy-fixed"}
        retry = self.c.retry(run["id"], body)
        self.assertEqual(retry["next_attempt"], 1)
        self.assertEqual(self.c.retry(run["id"], body), retry)
        self.assertNotIn("dispatch_blocked", self.c.store.get("jobs", job["id"]))
        replacement = self.c.claim("worker")["job"]
        self.assertEqual(replacement["id"], job["id"])
        self.assertEqual(replacement["attempt"], 1)
        self.assertEqual(replacement["workspace"]["base_commit"], "a" * 40)
        self.assertEqual(replacement["workspace"]["source_context"]["branch"], "main")
        self.assertEqual(self.c.store.get("jobs", job["id"])["attempt_history"][-1]["attempt"], 0)

    def test_zero_attempt_is_retryable_only_for_dispatch_blocked_not_arbitrary_failure(self):
        run, jobs = self.prepare(); job = jobs[0]
        self.remove_source(); self.c.claim("worker")
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", job["id"]); saved.pop("dispatch_blocked")
            self.c.store.put("jobs", saved)
        self.assertFalse(self.c.retry_advice(self.c.store.get("runs", run["id"]), saved)["available"])
        with self.assertRaises(Conflict):
            self.c.retry(run["id"], {"job_id": job["id"], "idempotency_key": "not-dispatch"})

    def test_policy_change_while_router_runs_is_blocked_before_second_phase_lease(self):
        run, jobs = self.prepare()
        def changed(job, workers):
            self.remove_source()
            return Router().choose(job, workers)
        with patch.object(self.c.router, "choose", side_effect=changed):
            self.assertIsNone(self.c.claim("worker")["job"])
        saved = self.c.store.get("jobs", jobs[0]["id"])
        self.assertTrue(saved["dispatch_blocked"])
        self.assertEqual(saved["attempt"], 0)
        self.assertFalse(any(event["kind"] == "job.started" for event in self.c.get_run(run["id"])["events"]))

    def test_parallel_workflow_queues_cancel_but_readonly_question_stays_queued(self):
        run, jobs = self.prepare(parallel=True)
        self.c.config["evidence_answer_workers"] = ["offline-reader"]
        with self.c.lock, self.c.store.transaction():
            saved_run = self.c.store.get("runs", run["id"])
            answer = self.c._job(saved_run, "answer", "Read existing evidence", harness="codex", evidence_only=True)
        self.remove_source(); self.c.claim("worker")
        self.assertEqual(self.c.store.get("jobs", jobs[0]["id"])["status"], "blocked")
        self.assertEqual(self.c.store.get("jobs", jobs[1]["id"])["status"], "cancelled")
        self.assertEqual(self.c.store.get("jobs", answer["id"])["status"], "queued")

    def test_evidence_only_answer_never_preflights_a_repository_workspace(self):
        self.c.config["evidence_answer_workers"] = ["worker"]
        run, _ = self.prepare()
        self.c.cancel(run["id"])
        self.remove_source()
        response = self.c.message(run["id"], {"text": "Explain the recorded facts"})
        self.assertTrue(response["job"]["evidence_only"])
        with patch.object(self.c, "_workspace", side_effect=AssertionError("No private history checkout")):
            claimed = self.c.claim("worker")["job"]
        self.assertTrue(claimed["evidence_only"])
        self.assertEqual(claimed["workspace"], {})


if __name__ == "__main__": unittest.main()
