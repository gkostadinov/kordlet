"""Queued fallback measures harness availability without mistaking busy for absent."""
import copy
import tempfile
import unittest

from swarmhub.controller import Controller


class SchedulerFallbackTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.project = {"authorization": "Local scheduler fixture only", "allowed_harnesses": ["codex", "claude"],
                        "planner_harness": "claude", "max_parallel": 2}
        self.c = Controller({"data_dir": self.temp.name, "projects": {"demo": self.project,
            "other": {"authorization": "Unrelated project"}}})
        self.addCleanup(self.c.store.close)

    def worker(self, name, harnesses, machine=None, capabilities=None, projects=None):
        self.c.register_worker({"id": name, "machine": machine or name, "harnesses": harnesses,
                                "projects": projects or ["demo"], "capabilities": capabilities or [], "capacity": 1}, name)

    def submit(self, key="request", requirements=None):
        run = self.c.submit({"project": "demo", "idea": "Implement approved behavior", "idempotency_key": key})
        job = self.c.store.all("jobs", run["id"])[0]
        if requirements:
            with self.c.store.transaction():
                job["requirements"] = requirements
                self.c.store.put("jobs", job)
        return run, job

    def test_unavailable_harness_falls_back_with_original_request_and_reason(self):
        self.worker("codex-node", ["codex"])
        run, original = self.submit()
        claimed = self.c.claim("codex-node")["job"]
        self.assertIsNotNone(claimed)
        self.assertEqual(claimed["id"], original["id"])
        self.assertEqual(claimed["harness"], "codex")
        self.assertEqual(claimed["requested_harness"], "claude")
        self.assertEqual(claimed["attempt"], 1)
        events = [event for event in self.c.get_run(run["id"])["events"] if event["kind"] == "job.harness_fallback"]
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["data"]["reason"], "requested_harness_unavailable_on_matching_fleet")

    def test_busy_requested_harness_keeps_its_queue_assignment(self):
        self.worker("claude-node", ["claude"])
        self.worker("codex-node", ["codex"])
        self.submit("occupy-claude")
        self.assertIsNotNone(self.c.claim("claude-node")["job"])
        run, original = self.submit("queued-behind-claude")
        self.assertIsNone(self.c.claim("codex-node")["job"])
        saved = self.c.store.get("jobs", original["id"])
        self.assertEqual(saved["harness"], "claude")
        self.assertEqual(saved["status"], "queued")
        self.assertEqual(saved["attempt"], 0)
        self.assertFalse(any(event["kind"] == "job.harness_fallback" for event in self.c.get_run(run["id"])["events"]))

    def test_fallback_retains_worker_machine_capability_and_stage_constraints(self):
        self.worker("pinned", ["codex"], machine="gpu-host", capabilities=["gpu"])
        self.worker("elsewhere", ["claude"], machine="other-host")
        self.project["stage_workers"] = {"plan": "pinned"}
        _, original = self.submit(requirements={"worker_id": "pinned", "machines": ["gpu-host"], "capabilities": ["gpu"]})
        self.assertIsNone(self.c.claim("elsewhere")["job"])
        claimed = self.c.claim("pinned")["job"]
        self.assertEqual(claimed["harness"], "codex")
        self.assertEqual(claimed["worker_id"], "pinned")
        self.assertEqual(claimed["requirements"], original["requirements"])

    def test_global_alternative_cannot_relax_missing_pinned_node_requirements(self):
        self.worker("elsewhere", ["codex"], machine="other-host")
        cases = [{"worker_id": "missing"}, {"machines": ["missing-host"]}, {"capabilities": ["gpu"]}]
        for index, requirements in enumerate(cases):
            _, job = self.submit("constrained-" + str(index), requirements=requirements)
            self.assertIsNone(self.c.claim("elsewhere")["job"])
            self.assertEqual(self.c.store.get("jobs", job["id"])["harness"], "claude")
        self.project["stage_workers"] = {"plan": "missing"}
        _, job = self.submit("stage-pinned")
        self.assertIsNone(self.c.claim("elsewhere")["job"])
        self.assertEqual(self.c.store.get("jobs", job["id"])["harness"], "claude")

    def test_explicit_failover_list_can_opt_out_or_exclude_alternative(self):
        self.worker("codex-node", ["codex"])
        for index, allowed in enumerate(([], ["claude"])):
            self.project["failover_harnesses"] = allowed
            _, job = self.submit("opt-out-" + str(index))
            self.assertIsNone(self.c.claim("codex-node")["job"])
            self.assertEqual(self.c.store.get("jobs", job["id"])["harness"], "claude")

    def test_stale_disabled_and_wrong_project_harnesses_do_not_block_fallback(self):
        self.worker("codex-node", ["codex"])
        self.worker("stale", ["claude"])
        self.worker("disabled", ["claude"])
        self.worker("other-project", ["claude"], projects=["other"])
        with self.c.store.transaction():
            stale = self.c.store.get("workers", "stale")
            stale["last_seen"] = 0
            self.c.store.put("workers", stale)
            self.c.store.put("nodes", {"id": "disabled", "enabled": False, "projects": ["demo"]})
        _, job = self.submit()
        claimed = self.c.claim("codex-node")["job"]
        self.assertEqual(claimed["id"], job["id"])
        self.assertEqual(claimed["harness"], "codex")

    def test_eligible_remains_a_pure_query(self):
        self.worker("codex-node", ["codex"])
        run, job = self.submit()
        original = copy.deepcopy(job)
        self.assertEqual(self.c._eligible(job, run, self.c.store.all("workers"), self.c.store.all("jobs")), [])
        self.assertEqual(job, original)
        self.assertEqual(self.c.store.get("jobs", job["id"]), original)


if __name__ == "__main__":
    unittest.main()
