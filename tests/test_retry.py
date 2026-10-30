"""Explicit retry must reuse durable source checkpoints without replaying publication."""
import tempfile
import unittest

from swarmhub.controller import Conflict, Controller
from swarmhub.board import get_board


class RetryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {
            "authorization": "Local retry fixture only", "parallel_steps": True, "allowed_harnesses": ["codex"],
            "max_attempts": 2, "max_repairs": 0, "test_commands": [["@python", "-m", "unittest"]]}}}
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.c.register_worker({"id": "worker", "machine": "local", "harnesses": ["codex"], "projects": ["demo"]}, "worker")

    def failed_test(self):
        run = self.c.submit({"project": "demo", "idea": "Verify existing behavior", "idempotency_key": "idea",
                             "base_commit": "a" * 40, "external_plan": {"summary": "Inspect", "tasks": [
                                 {"id": "inspect", "title": "Inspect", "prompt": "Inspect approved behavior", "harness": "codex"}]}})
        implementation = self.c.claim("worker")["job"]
        self.c.complete("worker", {"job_id": implementation["id"], "lease_token": implementation["lease_token"],
            "result": {"ok": True, "summary": "Behavior exists", "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}}}})
        test = self.c.claim("worker")["job"]
        self.c.complete("worker", {"job_id": test["id"], "lease_token": test["lease_token"],
            "result": {"ok": False, "summary": "Incorrect discovery configuration", "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}}}})
        self.assertEqual(self.c.get_run(run["id"])["status"], "failed")
        return run, test

    def test_retry_preserves_failure_and_source_then_fences_old_lease(self):
        run, old = self.failed_test()
        body = {"job_id": old["id"], "idempotency_key": "explicit-retry"}
        response = self.c.retry(run["id"], body)
        self.assertEqual(response["next_attempt"], 2)
        self.assertEqual(self.c.retry(run["id"], body), response)
        saved = self.c.store.get("jobs", old["id"])
        self.assertEqual(saved["status"], "queued")
        self.assertEqual(saved["result"]["summary"], "Incorrect discovery configuration")
        self.assertEqual(saved["attempt_history"][-1]["result"]["data"]["git"]["head"], "a" * 40)
        self.assertNotIn("started_at", saved)
        with self.assertRaises(PermissionError):
            self.c.complete("worker", {"job_id": old["id"], "lease_token": old["lease_token"],
                                       "result": {"ok": False, "summary": "Late response"}})
        replacement = self.c.claim("worker")["job"]
        self.assertEqual(replacement["id"], old["id"])
        self.assertEqual(replacement["attempt"], 2)
        self.assertEqual(replacement["workspace"]["base_commit"], "a" * 40)
        self.assertNotEqual(replacement["lease_token"], old["lease_token"])
        self.c.complete("worker", {"job_id": replacement["id"], "lease_token": replacement["lease_token"],
            "result": {"ok": True, "summary": "Tests passed", "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40},
                "commands": [{"argv": ["@python", "-m", "unittest"], "returncode": 0}]}}})
        self.assertEqual(self.c.claim("worker")["job"]["stage"], "review")

    def test_retry_receipt_survives_controller_restart(self):
        run, old = self.failed_test()
        body = {"job_id": old["id"], "idempotency_key": "durable"}
        result = self.c.retry(run["id"], body)
        self.c.store.close()
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.assertEqual(self.c.retry(run["id"], body), result)
        events = [event for event in self.c.get_run(run["id"])["events"] if event["kind"] == "run.retry_requested"]
        self.assertEqual(len(events), 1)
        with self.assertRaises(Conflict):
            self.c.retry(run["id"], {**body, "job_id": "different-job"})

    def test_identical_failures_on_different_leases_are_not_http_replays(self):
        run = self.c.submit({"project": "demo", "idea": "Read-only planner failover", "idempotency_key": "same-result"})
        first = self.c.claim("worker")["job"]
        result = {"ok": False, "summary": "Temporary network unavailable", "error": "network",
                  "data": {"failure": {"category": "network", "reason": "transport_unavailable"}}}
        self.c.complete("worker", {"job_id": first["id"], "lease_token": first["lease_token"], "result": result})
        second = self.c.claim("worker")["job"]
        self.assertEqual(second["attempt"], 2); self.assertNotEqual(second["lease_token"], first["lease_token"])
        response = self.c.complete("worker", {"job_id": second["id"], "lease_token": second["lease_token"], "result": result})
        self.assertFalse(response.get("idempotent", False))
        self.assertEqual(self.c.store.get("jobs", second["id"])["status"], "failed")
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "failed")
        repeated = self.c.complete("worker", {"job_id": second["id"], "lease_token": second["lease_token"], "result": result})
        self.assertTrue(repeated["idempotent"])

    def test_explicit_third_attempt_does_not_increase_automatic_budget(self):
        run, old = self.failed_test()
        with self.c.store.transaction():
            job = self.c.store.get("jobs", old["id"])
            job["attempt"] = 2
            self.c.store.put("jobs", job)
        self.c.retry(run["id"], {"job_id": old["id"], "idempotency_key": "third"})
        job = self.c.claim("worker")["job"]
        self.assertEqual(job["attempt"], 3)
        self.assertEqual(job["max_attempts"], 2)
        self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"],
                                   "result": {"ok": False, "summary": "Still failing"}})
        self.assertEqual(self.c.get_run(run["id"])["status"], "failed")
        with self.assertRaises(Conflict):
            self.c.retry(run["id"], {"job_id": old["id"], "idempotency_key": "fourth"})

    def test_cancelled_unstarted_parallel_tasks_resume_from_original_plan(self):
        plan = {"summary": "Two tasks", "tasks": [{"id": name, "title": name, "prompt": name,
                "harness": "codex"} for name in ("first", "second")]}
        run = self.c.submit({"project": "demo", "idea": "Parallel fixture", "idempotency_key": "parallel",
                             "external_plan": plan, "base_commit": "a" * 40})
        first = self.c.claim("worker")["job"]
        with self.c.store.transaction():
            for job in self.c.store.all("jobs", run["id"]):
                if job["stage"] != "implement":
                    continue
                if job["id"] == first["id"]:
                    job.update(status="failed", result={"ok": False, "summary": "Startup failure"})
                else:
                    job["status"] = "cancelled"
                self.c.store.put("jobs", job)
            saved = self.c.store.get("runs", run["id"])
            saved["status"] = "failed"
            self.c.store.put("runs", saved)
        result = self.c.retry(run["id"], {"job_id": first["id"], "idempotency_key": "resume-parallel"})
        self.assertEqual(len(result["resumed_jobs"]), 2)
        for _ in range(2):
            job = self.c.claim("worker")["job"]
            self.assertEqual(job["stage"], "implement")
            self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
                "ok": True, "summary": "Verified existing behavior", "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}}}})
        self.assertEqual(self.c.claim("worker")["job"]["stage"], "test")

    def test_publication_exhaustion_active_jobs_and_old_cycles_are_rejected(self):
        run, old = self.failed_test()
        original = self.c.store.get("jobs", old["id"])
        for patch in ({"stage": "merge"}, {"stage": "deploy"}, {"attempt": 3}, {"cycle": 1}, {"status": "succeeded"}):
            with self.subTest(patch=patch):
                with self.c.store.transaction():
                    self.c.store.put("jobs", {**original, **patch})
                with self.assertRaises(Conflict):
                    self.c.retry(run["id"], {"job_id": old["id"], "idempotency_key": "reject"})
        with self.c.store.transaction():
            self.c.store.put("jobs", original)
            self.c._job(run, "implement", "Already queued work", harness="codex")
        with self.assertRaises(Conflict):
            self.c.retry(run["id"], {"job_id": old["id"], "idempotency_key": "active"})

    def test_lane_retry_restores_current_stage_without_creating_a_new_run(self):
        board = get_board(self.c)
        card = board.create_card({"project": "demo", "description": "A manual task", "autopilot": False})
        card = board.move_card(card["id"], {"lane": "plan"})
        run = self.c.store.get("runs", card["run_id"])
        job = self.c.claim("worker")["job"]
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", job["id"])
            saved.update(status="failed", result={"ok": False, "summary": "Startup failed"})
            self.c.store.put("jobs", saved)
            run["status"] = "failed"
            self.c.store.put("runs", run)
        result = self.c.retry(run["id"], {"job_id": job["id"], "idempotency_key": "manual"})
        self.assertEqual(result["status"], "planning")
        self.assertEqual(board.card(card["id"])["run_id"], run["id"])
        self.assertEqual(board.card(card["id"])["lane"], "plan")


if __name__ == "__main__":
    unittest.main()
