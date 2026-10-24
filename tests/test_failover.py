"""Behavioral checks for automatic recovery and externally supplied plans."""
import tempfile
import time
import unittest

from swarmhub.controller import Controller


class FailoverTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {"authorization": "Local recovery fixture only",
                       "allowed_harnesses": ["codex", "claude"], "max_attempts": 2, "max_parallel": 2}}}
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)

    def worker(self, name, harnesses):
        self.c.register_worker({"id": name, "machine": name, "harnesses": harnesses, "projects": ["demo"], "capacity": 1}, name)

    def submit(self, **extra):
        return self.c.submit({"project": "demo", "idea": "Implement feature", "idempotency_key": "request", **extra})

    def expire(self, job):
        with self.c.store.transaction():
            stored = self.c.store.get("jobs", job["id"])
            stored["lease_until"] = time.time() - 1
            self.c.store.put("jobs", stored)
        self.c.tick()

    def test_read_only_expiry_moves_to_another_worker_and_fences_old_lease(self):
        self.worker("a", ["codex", "claude"])
        self.worker("b", ["codex", "claude"])
        run = self.submit()
        old = self.c.claim("a")["job"]
        self.expire(old)
        replacement = self.c.claim("b")["job"]
        self.assertEqual(replacement["id"], old["id"])
        self.assertEqual(replacement["attempt"], 2)
        self.assertNotEqual(replacement["lease_token"], old["lease_token"])
        self.assertNotEqual(replacement["harness"], old["harness"])
        with self.assertRaises(PermissionError):
            self.c.complete("a", {"job_id": old["id"], "lease_token": old["lease_token"], "result": {"ok": False, "summary": "Late old outcome"}})
        self.assertEqual(self.c.get_run(run["id"])["status"], "planning")

    def test_failover_retains_a_viable_harness_on_a_single_harness_fleet(self):
        self.worker("a", ["codex"])
        self.worker("b", ["codex"])
        self.submit()
        old = self.c.claim("a")["job"]
        self.c.complete("a", {"job_id": old["id"], "lease_token": old["lease_token"], "result": {"ok": False, "summary": "Worker unavailable"}})
        replacement = self.c.claim("b")["job"]
        self.assertIsNotNone(replacement)
        self.assertEqual(replacement["harness"], "codex")
        self.assertEqual(replacement["attempt"], 2)

    def test_uncertain_deployment_is_blocked_and_never_replayed(self):
        self.worker("a", ["codex"])
        self.worker("b", ["codex"])
        run = self.submit()
        with self.c.store.transaction():
            planner = self.c.store.all("jobs", run["id"])[0]
            planner["status"] = "cancelled"
            self.c.store.put("jobs", planner)
            deploy = self.c._job(run, "deploy", "Trusted deployment")
        old = self.c.claim("a")["job"]
        self.assertEqual(old["id"], deploy["id"])
        self.expire(old)
        self.assertEqual(self.c.get_run(run["id"])["status"], "blocked")
        self.assertIsNone(self.c.claim("b")["job"])

    def test_controller_restart_keeps_recovery_fence_and_attempt_history(self):
        self.worker("a", ["codex", "claude"])
        self.worker("b", ["codex", "claude"])
        self.submit()
        old = self.c.claim("a")["job"]
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", old["id"])
            saved["lease_until"] = time.time() - 1
            self.c.store.put("jobs", saved)
        self.c.store.close()
        restarted = Controller(self.config)
        self.addCleanup(restarted.store.close)
        restarted.tick()
        replacement = restarted.claim("b")["job"]
        self.assertEqual(replacement["id"], old["id"])
        self.assertEqual(replacement["attempt"], 2)
        self.assertEqual(replacement["attempt_history"][0]["worker_id"], "a")
        with self.assertRaises(PermissionError):
            restarted.heartbeat("a", {"job_id": old["id"], "lease_token": old["lease_token"]})

    def test_external_plan_skips_internal_planner_and_pins_worker_base(self):
        self.worker("a", ["codex", "claude"])
        base = "a" * 40
        plan = {"summary": "External brain's plan", "tasks": [{"id": "feature", "title": "Implement", "prompt": "Approved feature", "harness": "claude", "depends_on": []}]}
        run = self.submit(external_plan=plan, base_commit=base, brain_harness="codex")
        state = self.c.get_run(run["id"])
        planner = next(j for j in state["jobs"] if j["stage"] == "plan")
        self.assertEqual(planner["status"], "succeeded")
        self.assertTrue(planner["external"])
        self.assertEqual(state["brain_mode"], "external")
        job = self.c.claim("a")["job"]
        self.assertEqual(job["stage"], "implement")
        self.assertEqual(job["workspace"]["base_commit"], base)

    def test_cyclic_external_plan_is_rejected_before_run_creation(self):
        plan = {"summary": "Invalid", "tasks": [{"id": "feature", "title": "Implement", "prompt": "No", "harness": "codex", "depends_on": ["feature"]}]}
        with self.assertRaises(ValueError):
            self.submit(external_plan=plan, base_commit="a" * 40)
        self.assertEqual(self.c.snapshot()["runs"], [])

    def test_no_change_test_snapshot_still_pins_the_exact_review_commit(self):
        self.worker("a", ["codex", "claude"])
        self.config["projects"]["demo"]["test_commands"] = [["python3", "-m", "unittest"]]
        base = "a" * 40
        plan = {"summary": "No source change needed", "tasks": [{"id": "inspect", "title": "Inspect", "prompt": "Check approved behavior", "harness": "codex", "depends_on": []}]}
        self.submit(external_plan=plan, base_commit=base)
        job = self.c.claim("a")["job"]
        self.c.complete("a", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": True, "summary": "Behavior already present", "data": {"git": {"base_commit": base, "head": base}}}})
        tests = self.c.claim("a")["job"]
        self.c.complete("a", {"job_id": tests["id"], "lease_token": tests["lease_token"], "result": {
            "ok": True, "summary": "Tests pass", "data": {"git": {"base_commit": base, "head": base},
                "commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}}})
        review = self.c.claim("a")["job"]
        self.assertEqual(review["stage"], "review")
        self.assertEqual(review["workspace"]["expected_commit"], base)


if __name__ == "__main__":
    unittest.main()
