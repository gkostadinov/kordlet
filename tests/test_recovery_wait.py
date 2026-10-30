"""A step waiting to be moved to another machine must not stop its own task.

On 2026-10-28 an Orbit step failed on Windows while two sibling steps held the
other machines. Recovery waited only for the busy MacBook, stopped the task after
five minutes, and left the unstarted steps queued, so retry stayed unavailable.
"""
import tempfile
import time
import unittest

from swarmhub.controller import Controller


class RecoveryWaitTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.c = Controller({"data_dir": self.temp.name, "projects": {"demo": {
            "authorization": "Local recovery fixture only", "parallel_steps": True, "allowed_harnesses": ["codex"], "max_attempts": 2, "max_parallel": 3}}})
        self.addCleanup(self.c.store.close)
        for name in ("b", "c"):
            self.c.register_worker({"id": name, "machine": name, "harnesses": ["codex"], "projects": ["demo"], "capacity": 1}, name)
        plan = {"summary": "Four parts", "tasks": [{"id": name, "title": name, "prompt": name, "harness": "codex"}
                                                   for name in ("clip", "wire", "engine", "docs")]}
        self.run = self.c.submit({"project": "demo", "idea": "Sequence", "idempotency_key": "seq", "external_plan": plan, "base_commit": "a" * 40})
        self.jobs = {job["title"]: job["id"] for job in self.c.store.all("jobs", self.run["id"]) if job["stage"] == "implement"}
        # "clip" already failed once elsewhere; it waits for "b" while b and c run "wire" and "engine".
        self.hold("clip", recovery_not_before=time.time() + 3600)
        self.hold("docs", recovery_not_before=time.time() + 3600)
        self.wire = self.c.claim("b")["job"]
        self.engine = self.c.claim("c")["job"]
        self.assertEqual((self.wire["title"], self.engine["title"]), ("wire", "engine"))
        self.hold("docs", recovery_not_before=0)
        self.hold("clip", attempt=1, failed_workers=["windows"], recovery_failure_id="f" * 64, recovery_target={"worker_id": "b", "harness": "codex"},
                  recovery_queue_since=time.time() - 3600, recovery_not_before=0)

    def hold(self, title, **fields):
        with self.c.store.transaction():
            job = self.c.store.get("jobs", self.jobs[title])
            job.update(fields)
            self.c.store.put("jobs", job)

    def job(self, title):
        return self.c.store.get("jobs", self.jobs[title])

    def finish(self, worker, job):
        self.c.complete(worker, {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": True, "summary": "Done", "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}}}})

    def test_running_sibling_steps_keep_the_wait_open(self):
        with self.c.lock, self.c.store.transaction():
            self.c._refresh_recovery_queue()
        self.assertEqual(self.c.get_run(self.run["id"])["status"], "running")
        self.assertEqual(self.job("clip")["status"], "queued")
        self.assertGreater(self.job("clip")["recovery_queue_since"], time.time() - 60)

    def test_a_busy_target_is_swapped_for_a_machine_that_is_free(self):
        self.finish("c", self.engine)
        with self.c.lock, self.c.store.transaction():
            self.c._refresh_recovery_queue()
        self.assertEqual(self.job("clip")["recovery_target"]["worker_id"], "c")
        claimed = self.c.claim("c")["job"]
        self.assertEqual(claimed["id"], self.jobs["clip"])

    def test_a_real_stop_cancels_unstarted_steps_and_retry_resumes_them(self):
        with self.c.store.transaction():
            for worker in self.c.store.all("workers"):  # no machine is left that can take "clip"
                worker["projects"] = []
                self.c.store.put("workers", worker)
            for title in ("wire", "engine"):  # nothing else of the task runs any more
                job = self.job(title)
                job.update(status="succeeded")
                self.c.store.put("jobs", job)
        with self.c.lock, self.c.store.transaction():
            self.c._refresh_recovery_queue()
        self.assertEqual(self.c.get_run(self.run["id"])["status"], "blocked")
        self.assertEqual((self.job("clip")["status"], self.job("docs")["status"]), ("blocked", "cancelled"))
        advice = self.c.retry_advice(self.c.get_run(self.run["id"]))
        self.assertTrue(advice["available"], advice)
        response = self.c.retry(self.run["id"], {"job_id": self.jobs["clip"], "idempotency_key": "after-stop"})
        self.assertEqual(set(response["resumed_jobs"]), {self.jobs["clip"], self.jobs["docs"]})

    def test_a_task_stopped_with_queued_and_running_steps_can_still_be_retried(self):
        # The state the old code left behind: stopped task, sibling still running, unstarted steps still "queued".
        with self.c.store.transaction():
            clip = self.job("clip")
            clip.update(status="blocked")
            self.c.store.put("jobs", clip)
            run = self.c.store.get("runs", self.run["id"])
            run["status"] = "blocked"
            self.c.store.put("runs", run)
        tool = {"id": "tool-1", "kind": "tool", "status": "running", "text": "pwsh", "ts": 1.0}
        for title in ("clip", "wire"):  # the step's last command was cut off; the sibling's is still running
            self.c.store.upsert_transcript(self.jobs[title], self.run["id"], [tool])
        advice = self.c.retry_advice(self.c.get_run(self.run["id"]))
        self.assertTrue(advice["available"], advice)
        self.c.retry(self.run["id"], {"job_id": self.jobs["clip"], "idempotency_key": "stuck"})
        self.assertEqual(self.c.get_run(self.run["id"])["status"], "running")
        self.assertEqual(self.c.store.transcript_entry(self.jobs["clip"], "tool-1")["status"], "stopped")
        self.assertEqual(self.c.store.transcript_entry(self.jobs["wire"], "tool-1")["status"], "running")
        self.finish("b", self.wire)  # a sibling that ran through the stop still completes normally
        self.assertEqual(self.job("wire")["status"], "succeeded")
        self.assertEqual(self.c.store.transcript_entry(self.jobs["wire"], "tool-1")["status"], "stopped")
        claimed = {self.c.claim("b")["job"]["title"]}
        self.assertLessEqual(claimed, {"clip", "docs"})


if __name__ == "__main__":
    unittest.main()
