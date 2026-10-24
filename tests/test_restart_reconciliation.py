import json
import tempfile
import time
import unittest

from swarmhub.controller import Controller


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(w["id"] for w in workers)[0], "harness": job["harness"], "source": "test", "reason": "fixture", "usage": {}}


class RestartReconciliationTests(unittest.TestCase):
    """Restarting a worker (e.g. a rollout) must not strand its interrupted implementation."""
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.c = Controller({"data_dir": self.temp.name, "projects": {"demo": {
            "authorization": "fixture", "allowed_harnesses": ["codex"], "test_commands": [["true"]],
            "recovery": {"enabled": True}}}}, router=FirstRouter())
        self.register()
        self.c.submit({"project": "demo", "idea": "Add CSV export", "idempotency_key": "restart"})
        plan = self.c.claim("alpha")["job"]
        tasks = [{"id": "code", "title": "CSV", "prompt": "Implement CSV", "harness": "codex", "depends_on": []}]
        self.c.complete("alpha", {"job_id": plan["id"], "lease_token": plan["lease_token"], "result": {
            "ok": True, "summary": json.dumps({"summary": "CSV", "tasks": tasks}), "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}}}})
        self.job = self.c.claim("alpha")["job"]
        self.assertEqual(self.job["stage"], "implement")

    def tearDown(self):
        self.c.store.close()
        self.temp.cleanup()

    def register(self):
        self.c.register_worker({"id": "alpha", "machine": "alpha", "harnesses": ["codex"], "projects": ["demo"]}, "alpha")

    def expire(self):
        with self.c.lock, self.c.store.transaction():
            job = self.c.store.get("jobs", self.job["id"])
            job["lease_until"] = time.time() - 1
            self.c.store.put("jobs", job)
        self.c.tick()
        return self.c.store.get("jobs", self.job["id"])

    def retried(self):
        with self.c.lock, self.c.store.transaction():
            state = self.c.store.setting("recovery:" + self.job["run_id"], {})
            for job_id in list(state.get("waiting", {})):
                state["waiting"][job_id]["not_before"] = 0
            self.c.store.set_setting("recovery:" + self.job["run_id"], state)
        self.c.tick()
        with self.c.lock, self.c.store.transaction():
            job = self.c.store.get("jobs", self.job["id"])
            job["recovery_not_before"] = 0  # skip the bounded retry backoff
            self.c.store.put("jobs", job)
        return self.c.claim("alpha")["job"]

    def test_restart_before_lease_expiry_reconciles_at_fencing(self):
        time.sleep(0.01)
        self.register()
        job = self.expire()
        self.assertTrue(job["outcome_reconciled"])
        retry = self.retried()
        self.assertEqual((retry["stage"], retry["id"]), ("implement", self.job["id"]))

    def test_restart_after_lease_expiry_reconciles_on_registration(self):
        job = self.expire()
        self.assertFalse(job.get("outcome_reconciled"))
        self.register()
        self.assertTrue(self.c.store.get("jobs", self.job["id"])["outcome_reconciled"])
        retry = self.retried()
        self.assertEqual(retry["id"], self.job["id"])

    def test_without_a_restart_the_uncertain_outcome_still_waits(self):
        job = self.expire()
        self.assertFalse(job.get("outcome_reconciled"))
        self.assertIsNone(self.retried())


if __name__ == "__main__":
    unittest.main()
