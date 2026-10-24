"""Publication polls retain the exact verified source and original pull request."""
import time
import unittest
from unittest.mock import patch

import test_followups as fixtures
from swarmhub.board import get_board
from swarmhub.controller import Controller


class PublicationWaitTests(unittest.TestCase):
    def setUp(self):
        self.fixture = fixtures.FollowupTests()
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.c = self.fixture.c

    def ready_merge(self):
        f = self.fixture
        parent, _ = f.verified()
        parent = f.enroll_publisher(parent)
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=f.remote_metadata):
            action = f.action(parent, kind="merge", text="merge", key="pending-child")["message"]["action"]
            child = self.c.store.get("runs", action["run_id"])
            impl = self.c.claim("worker")["job"]
            f.finish(impl, {"ok": True, "summary": "Integrated", "data": {"git": f.git(impl, "d" * 40)}})
            test = self.c.claim("worker")["job"]
            f.finish(test, {"ok": True, "summary": "Checked", "data": {"git": f.git(test, "d" * 40),
                "commands": [{"argv": f.project["test_commands"][0], "returncode": 0}]}})
            review = self.c.claim("worker")["job"]
            f.finish(review, {"ok": True, "summary": '{"approved":true,"summary":"Reviewed"}',
                "data": {"git": {"base_commit": "c" * 40, "head": "d" * 40}}})
            get_board(self.c).tick()
            merge = self.c.claim("worker")["job"]
        self.assertEqual(merge["stage"], "merge")
        return self.c.store.get("runs", child["id"]), merge

    def pending(self, job, pr_number=17):
        return {"ok": False, "error": "publication_pending", "summary": "GitHub checks are pending", "data": {
            "git": {"base_commit": "c" * 40, "head": "d" * 40},
            "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0}],
            "publication_pending": {"pending": True, "pr_number": pr_number,
                "pr_url": "https://github.com/owner/repo/pull/" + str(pr_number), "head": "d" * 40,
                "target_branch": "release", "phase": "waiting_checks"},
            "failure": {"category": "publication", "reason": "checks_pending"}}}

    def complete(self, job, result):
        return self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def resume(self, seconds=121):
        future = time.time() + seconds
        with patch("swarmhub.controller.time.time", return_value=future):
            self.c.heartbeat("worker", {})
            return self.c.claim("worker")["job"]

    def success(self, number=17):
        return {"ok": True, "summary": "GitHub verified the merge", "data": {
            "git": {"base_commit": "c" * 40, "head": "d" * 40},
            "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0}],
            "merge": {"merged": True, "head": "d" * 40, "target_branch": "release", "pr_number": number,
                "pr_url": "https://github.com/owner/repo/pull/" + str(number), "verified_via": "github_api",
                "merge_commit": "e" * 40, "tree": "f" * 40}}}

    def test_pending_requeues_same_job_and_duplicate_completion_is_durable(self):
        run, job = self.ready_merge()
        count = len(self.c.store.all("jobs", run["id"]))
        result = self.pending(job)
        self.complete(job, result)
        queued = self.c.store.get("jobs", job["id"])
        self.assertEqual(queued["status"], "queued")
        self.assertEqual(queued["publication_pending"]["pr_number"], 17)
        self.assertGreater(queued["publication_not_before"], time.time())
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "merging")
        self.assertNotIn("completion", self.c.store.get("runs", run["id"]))
        self.assertIsNone(self.c.claim("worker")["job"])
        self.assertTrue(self.complete(job, result)["idempotent"])
        self.assertEqual(len(self.c.store.get("jobs", job["id"])["attempt_history"]), 1)
        self.assertEqual(len(self.c.store.all("jobs", run["id"])), count)

    def test_restart_resumes_original_pr_and_final_proof_must_match(self):
        run, job = self.ready_merge()
        self.complete(job, self.pending(job))
        self.c.store.close()
        self.c = Controller(self.fixture.config, router=fixtures.FirstRouter())
        self.fixture.c = self.c
        self.assertTrue(self.complete(job, self.pending(job))["idempotent"])
        resumed = self.resume()
        self.assertEqual((resumed["id"], resumed["attempt"]), (job["id"], 2))
        self.assertEqual(resumed["publication_pending"]["pr_number"], 17)
        self.complete(resumed, self.success(18))
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "blocked")
        self.assertNotIn("completion", self.c.store.get("runs", run["id"]))

    def test_matching_live_github_proof_completes_only_after_poll(self):
        run, job = self.ready_merge()
        self.complete(job, self.pending(job))
        resumed = self.resume()
        self.complete(resumed, self.success())
        self.assertEqual(self.c.store.get("runs", run["id"])["completion"]["action"], "merge")

    def test_pending_with_wrong_source_is_blocked(self):
        run, job = self.ready_merge()
        result = self.pending(job)
        result["data"]["publication_pending"]["head"] = "e" * 40
        self.complete(job, result)
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "blocked")
        self.assertNotIn("publication_pending", self.c.store.get("jobs", job["id"]))

    def test_pending_with_nonzero_command_is_blocked(self):
        run, job = self.ready_merge()
        result = self.pending(job)
        result["data"]["commands"][0]["returncode"] = 1
        self.complete(job, result)
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "blocked")
        self.assertNotIn("publication_pending", self.c.store.get("jobs", job["id"]))

    def test_deadline_bounds_queued_poll_even_without_worker(self):
        run, job = self.ready_merge()
        self.complete(job, self.pending(job))
        with patch("swarmhub.controller.time.time", return_value=time.time() + 10801): self.c.tick()
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "blocked")
        self.assertEqual(self.c.store.get("jobs", job["id"])["status"], "blocked")

    def test_poll_budget_is_not_reset_by_another_successful_pending_command(self):
        run, job = self.ready_merge()
        self.complete(job, self.pending(job))
        queued = self.c.store.get("jobs", job["id"])
        first = queued["publication_polling"]["first_pending_at"]
        queued["publication_polling"]["polls"] = 90
        self.c.store.put("jobs", queued)
        resumed = self.resume()
        self.complete(resumed, self.pending(resumed))
        stopped = self.c.store.get("jobs", job["id"])
        self.assertEqual(stopped["status"], "blocked")
        self.assertEqual(stopped["publication_polling"]["first_pending_at"], first)
        self.assertEqual(stopped["publication_pending"]["pr_number"], 17)

    def test_substituted_pending_pr_and_worker_reconciliation_claim_are_rejected(self):
        run, job = self.ready_merge()
        self.complete(job, self.pending(job))
        resumed = self.resume()
        substituted = self.pending(resumed, 18)
        self.complete(resumed, substituted)
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "blocked")
        self.assertEqual(self.c.store.get("jobs", job["id"])["publication_pending"]["pr_number"], 17)

    def test_worker_cannot_assert_owner_preflight(self):
        run, job = self.ready_merge()
        forged = self.pending(job)
        forged["data"]["publication_pending"]["reconciled_via"] = "github_api"
        self.complete(job, forged)
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "blocked")
        self.assertNotIn("publication_pending", self.c.store.get("jobs", job["id"]))

    def test_valid_pending_with_foreign_artifact_records_invalid_evidence_without_rollback(self):
        run, job = self.ready_merge()
        test = self.c.store.get("jobs", run["tested_job_id"])
        bundle = test["result"]["data"]["git"]["bundle"]
        result = self.pending(job)
        result["artifacts"] = [{"id": bundle["id"], "sha256": bundle["sha256"]}]
        self.assertEqual(self.complete(job, result), {"ok": True})
        stored = self.c.store.get("jobs", job["id"])
        self.assertEqual(stored["status"], "failed")
        self.assertIn("Invalid worker evidence", stored["result"]["summary"])
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "blocked")

    def test_resumed_command_failure_stops_known_pr_without_stale_waiting_status(self):
        run, job = self.ready_merge()
        self.complete(job, self.pending(job))
        resumed = self.resume()
        self.complete(resumed, {"ok": False, "summary": "GitHub rejected a failed required check",
            "data": {"git": {"base_commit": "c" * 40, "head": "d" * 40},
                "commands": [{"argv": ["@adapter:github-merge"], "returncode": 1}]}})
        state = self.c.store.get("runs", run["id"])
        self.assertEqual(state["status"], "blocked")
        self.assertEqual(state["publication_wait"]["status"], "needs_owner")
        self.assertIn("failed required check", state["summary"])
        self.assertNotIn("completion", state)

    def test_same_body_on_new_lease_counts_as_new_poll_but_old_lease_only_acknowledges(self):
        run, job = self.ready_merge()
        result = self.pending(job)
        self.complete(job, result)
        resumed = self.resume()
        self.complete(resumed, result)
        queued = self.c.store.get("jobs", job["id"])
        self.assertEqual(queued["publication_polling"]["polls"], 2)
        self.assertEqual(len(queued["attempt_history"]), 2)
        self.assertTrue(self.complete(job, result)["idempotent"])
        self.assertTrue(self.complete(resumed, result)["idempotent"])
        self.assertEqual(self.c.store.get("jobs", job["id"])["publication_polling"]["polls"], 2)

    def test_pause_and_cancel_never_reopen_pending_publication(self):
        run, job = self.ready_merge()
        self.complete(job, self.pending(job))
        self.c.store.set_setting("paused", True)
        with patch("swarmhub.controller.time.time", return_value=time.time() + 10801):
            self.c.tick()
            self.assertIsNone(self.c.claim("worker")["job"])
        self.assertEqual(self.c.store.get("jobs", job["id"])["status"], "queued")
        self.c.cancel(run["id"])
        self.c.store.set_setting("paused", False)
        self.assertIsNone(self.c.claim("worker")["job"])
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "cancelled")
        self.assertTrue(self.complete(job, self.pending(job))["idempotent"])
        self.assertEqual(self.c.store.get("runs", run["id"])["status"], "cancelled")

    def test_operator_reconciliation_preserves_original_failed_command_receipt(self):
        run, job = self.ready_merge()
        failed = {"ok": False, "summary": "Previous helper timed out", "data": {"git": {"base_commit": "c" * 40, "head": "d" * 40},
            "commands": [{"argv": ["@adapter:github-merge"], "returncode": 1}]}}
        self.complete(job, failed)
        run = self.c.store.get("runs", run["id"]); stored = self.c.store.get("jobs", job["id"])
        result = self.pending(job); result["data"].pop("commands")
        result["data"]["publication_pending"].update(phase="reconciling", reconciled_via="github_api")
        with self.c.lock, self.c.store.transaction():
            self.assertTrue(self.c._publication_wait(run, stored, result, operator=True))
        queued = self.c.store.get("jobs", job["id"])
        self.assertEqual(queued["attempt_history"][-1]["result"], failed)
        self.assertEqual(queued["publication_pending"]["pr_number"], 17)
        self.assertEqual(queued["publication_pending"]["phase"], "reconciling")


if __name__ == "__main__": unittest.main()
