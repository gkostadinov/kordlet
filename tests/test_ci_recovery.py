"""Known CI failures create bounded, source-bound repair and publication chains."""
from copy import deepcopy
import json
import time
import unittest
from unittest.mock import patch

import test_publication_wait as fixtures
from swarmhub import ci_recovery
from swarmhub.board import get_board
from swarmhub.controller import Controller, Conflict
from swarmhub.followups import verified_source
from swarmhub.task_management import get_tasks


class CIRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.wait = fixtures.PublicationWaitTests(); self.wait.setUp(); self.addCleanup(self.wait.doCleanups)
        self.c = self.wait.c; self.f = self.wait.fixture; self.board = get_board(self.c)
        self.root, self.merge = self.wait.ready_merge()

    def failure(self, job, target="e" * 40, number=17):
        run = self.c.store.get("runs", job["run_id"])
        return {"ok": False, "error": "ci_failed", "summary": "CI failed on a known open PR", "data": {
            "git": {"base_commit": run["base_commit"], "head": run["verified_commit"]},
            "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0}],
            "ci_failure": {"failed": True, "pr_number": number, "pr_url": "https://github.com/owner/repo/pull/" + str(number),
                "head": run["verified_commit"], "target_branch": "release", "target_head": target,
                "source_branch": "codex/kordlet/" + run["id"], "observed_at": time.time(), "verified_via": "github_api",
                "checks": [{"id": 700, "name": "Windows engine tests", "conclusion": "failure"}],
                "diagnostics": [{"check_id": 700, "text": "thread frame_fixture panicked: expected LF line endings, received CRLF\nFAILED frame_fixture"}]},
            "failure": {"category": "publication", "reason": "ci_failed"}}}

    def complete(self, job, result):
        return self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def start(self):
        self.last_failure = self.failure(self.merge)
        self.complete(self.merge, self.last_failure)
        state = self.c.store.setting("ci_recovery:" + self.root["id"])
        return self.c.store.get("runs", state["active_run_id"])

    def drive_to_merge(self, child, head="f" * 40):
        impl = self.c.claim("worker")["job"]
        self.assertEqual((impl["stage"], impl["run_id"]), ("implement", child["id"]))
        self.complete(impl, {"ok": True, "summary": "Fixed CI setup while preserving tests", "data": {
            "git": self.f.git(impl, head), "ci_source_progress": {"starting_tree": "1" * 40, "final_tree": "2" * 40, "changed": True}}})
        test = self.c.claim("worker")["job"]
        self.complete(test, {"ok": True, "summary": "All trusted commands passed", "data": {"git": self.f.git(test, head),
            "commands": [{"argv": self.f.project["test_commands"][0], "returncode": 0}]}})
        review = self.c.claim("worker")["job"]
        self.complete(review, {"ok": True, "summary": '{"approved":true,"summary":"Real CI correction; no checks weakened"}',
            "data": {"git": {"base_commit": child["base_commit"], "head": head}}})
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.f.remote_metadata):
            self.board.tick()
        merge = self.c.claim("worker")["job"]
        self.assertEqual(merge["stage"], "merge")
        return merge

    def merge_success(self, job, number=18):
        run = self.c.store.get("runs", job["run_id"])
        return {"ok": True, "summary": "GitHub verified the merged result", "data": {
            "git": {"base_commit": run["base_commit"], "head": run["verified_commit"]},
            "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0}],
            "merge": {"merged": True, "head": run["verified_commit"], "target_branch": "release", "pr_number": number,
                "pr_url": "https://github.com/owner/repo/pull/" + str(number), "verified_via": "github_api", "merge_commit": "9" * 40, "tree": "8" * 40}}}

    def test_exact_failure_restarts_durably_and_only_completes_via_fresh_test_review_and_merge(self):
        original_test = deepcopy(self.c.store.get("jobs", self.root["tested_job_id"]))
        child = self.start()
        self.assertEqual(child["base_commit"], "e" * 40)
        self.assertEqual(child["source_context"]["branch"], "release")
        self.assertNotIn("completion", self.c.store.get("runs", self.root["id"]))
        impl = self.c.store.all("jobs", child["id"])[-1]
        integration = self.c._workspace(impl, child)["integration"]
        self.assertEqual((integration["base_commit"], integration["head"]), ("c" * 40, "d" * 40))
        self.assertEqual(self.c._artifact_meta(integration["bundle"]["id"])["run_id"], child["id"])
        self.assertTrue(impl["ci_source_repair_required"])
        self.assertIn("Never weaken, disable, skip or replace tests/checks/protection", impl["prompt"])
        self.assertTrue(self.complete(self.merge, self.last_failure)["idempotent"])
        self.c.store.close(); self.c = Controller(self.f.config, router=fixtures.fixtures.FirstRouter())
        self.wait.c = self.c; self.f.c = self.c; self.board = get_board(self.c)
        merge = self.drive_to_merge(child)
        self.assertNotEqual(self.board.card(self.root["card_id"])["lane"], "done")
        self.complete(merge, self.merge_success(merge))
        root = self.c.store.get("runs", self.root["id"])
        self.assertEqual(root["ci_recovery"]["status"], "recovered")
        self.assertEqual(root["completion"]["via_run_id"], child["id"])
        self.assertEqual(root["completion"]["head"], "f" * 40)
        self.assertEqual(root["verified_commit"], "d" * 40)
        self.assertEqual(self.c.store.get("jobs", original_test["id"]), original_test)
        self.assertEqual(self.board.card(root["card_id"])["lane"], "done")
        source = verified_source(self.c, root, verify_bytes=True)
        self.assertEqual((source["base_commit"], source["head"]), ("e" * 40, "f" * 40))
        answer = self.c.message(root["id"], {"kind": "question", "text": "Inspect how the CI repair changed the source", "idempotency_key": "inspect-current"})["job"]
        workspace = self.c._workspace(self.c.store.get("jobs", answer["id"]), root)
        self.assertEqual((workspace["base_commit"], workspace["expected_commit"]), ("e" * 40, "f" * 40))
        self.assertEqual(self.c._artifact_meta(workspace["bundles"][0]["id"])["run_id"], root["id"])
        leased_answer = self.c.claim("worker")["job"]
        self.complete(leased_answer, {"ok": True, "summary": "The repaired source is the actual published result", "data": {
            "git": {"base_commit": "e" * 40, "head": "f" * 40}}})
        self.assertEqual(self.c.store.get("runs", root["id"])["base_commit"], "c" * 40)
        self.f.project.update(auto_merge=False, completion_action="verify", merge_enabled=False)
        followup = self.c.message(root["id"], {"kind": "task", "text": "A verified-only follow-up", "idempotency_key": "after-ci"},
            action_context={"task": True, "merge": False, "deploy": False})
        next_run = self.c.store.get("runs", followup["message"]["action"]["run_id"])
        self.assertEqual(next_run["base_commit"], "e" * 40)
        self.assertEqual(next_run["continuation"]["source_head"], "f" * 40)
        self.assertEqual(self.c._artifact_meta(next_run["continuation"]["bundle"]["id"])["run_id"], next_run["id"])

    def test_optout_and_unactionable_diagnosis_do_not_start_repair(self):
        card = self.board._raw(self.root["card_id"]); card["ci_autofix"] = False; self.board._put(card)
        self.complete(self.merge, self.failure(self.merge))
        self.assertEqual(len(self.c.store.setting("ci_recovery:" + self.root["id"])["entries"]), 0)
        root = self.c.store.get("runs", self.root["id"])
        self.assertEqual(root["ci_recovery"]["status"], "needs_owner")
        self.assertIn("disabled", root["ci_recovery"]["summary"])

    def test_wrong_pr_or_unverified_evidence_never_queues_source_work(self):
        result = self.failure(self.merge); result["data"]["ci_failure"]["verified_via"] = "model"
        self.complete(self.merge, result)
        self.assertIsNone(self.c.store.setting("ci_recovery:" + self.root["id"]))
        self.assertEqual(self.c.store.get("runs", self.root["id"])["status"], "blocked")

    def test_no_actionable_logs_stops_with_actual_reason(self):
        result = self.failure(self.merge)
        result["data"]["ci_failure"]["diagnostics"] = [{"check_id": 700, "text": "Process completed with exit code 1"}]
        self.complete(self.merge, result)
        public = self.c.store.get("runs", self.root["id"])["ci_recovery"]
        self.assertEqual((public["status"], public["attempt"]), ("needs_owner", 0))
        self.assertIn("no actionable", public["summary"])

    def test_toggle_pauses_after_checkpoint_then_resumes_without_repeating_implementation(self):
        child = self.start(); impl = self.c.claim("worker")["job"]
        self.board.update_card(self.root["card_id"], {"ci_autofix": False})
        self.complete(impl, {"ok": True, "summary": "Source repair recorded", "data": {"git": self.f.git(impl, "f" * 40),
            "ci_source_progress": {"starting_tree": "1" * 40, "final_tree": "2" * 40, "changed": True}}})
        self.assertFalse(any(job["stage"] == "test" for job in self.c.store.all("jobs", child["id"])))
        self.assertIsNone(self.c.claim("worker")["job"])
        self.board.update_card(self.root["card_id"], {"ci_autofix": True}); self.c.tick()
        resumed = self.c.claim("worker")["job"]
        self.assertEqual(resumed["stage"], "test")
        self.assertEqual(len([job for job in self.c.store.all("jobs", child["id"]) if job["stage"] == "implement"]), 1)

    def test_original_task_trash_cancels_linked_repair_and_cannot_resurrect_from_question(self):
        child = self.start()
        get_tasks(self.c).delete(self.root["card_id"], {"idempotency_key": "trash"})
        self.c.tick(); self.assertIsNone(self.c.claim("worker")["job"])
        self.assertEqual(self.c.store.get("runs", child["id"])["status"], "cancelled")
        with self.assertRaises(Conflict): self.c.message(self.root["id"], {"kind": "question", "text": "What happened?"})
        self.assertTrue(self.c.get_run(self.root["id"])["view_only"])

    def test_two_repairs_are_bounded_across_restarts_and_third_ci_failure_stops(self):
        first = self.start(); merge = self.drive_to_merge(first)
        self.complete(merge, self.failure(merge, "1" * 40, 18))
        state = self.c.store.setting("ci_recovery:" + self.root["id"])
        self.assertEqual(state["attempts"], 2)
        second = self.c.store.get("runs", state["active_run_id"])
        merge = self.drive_to_merge(second, "2" * 40)
        self.complete(merge, self.failure(merge, "3" * 40, 19))
        state = self.c.store.setting("ci_recovery:" + self.root["id"])
        self.assertEqual((state["attempts"], len(state["entries"])), (2, 2))
        self.assertEqual(self.c.store.get("runs", self.root["id"])["ci_recovery"]["status"], "needs_owner")

    def test_current_time_limit_fences_a_queued_stage(self):
        child = self.start(); state = self.c.store.setting("ci_recovery:" + self.root["id"])
        with patch("swarmhub.controller.time.time", return_value=state["first_failure_at"] + 2 * 3600 + 1):
            self.assertIsNone(ci_recovery.run_block_reason(self.c, child))  # a slow queue is not a reason to stop
        with patch("swarmhub.controller.time.time", return_value=state["first_failure_at"] + ci_recovery.WINDOW + 1):
            self.assertIsNone(self.c.claim("worker")["job"])
        self.assertFalse(any(job["status"] == "running" for job in self.c.store.all("jobs", child["id"])))

    def test_optout_or_policy_change_after_merge_lease_still_records_actual_done_without_new_work(self):
        child = self.start(); merge = self.drive_to_merge(child)
        count = len(self.c.store.all("jobs"))
        self.board.update_card(self.root["card_id"], {"ci_autofix": False})
        self.f.project.update(merge_enabled=False, completion_action="verify", merge_commands=[["new-policy-command"]])
        self.complete(merge, self.merge_success(merge))
        root = self.c.store.get("runs", self.root["id"])
        self.assertEqual(root["status"], "completed")
        self.assertEqual(root["completion"]["via_run_id"], child["id"])
        self.assertEqual(len(self.c.store.all("jobs")), count)
        self.assertFalse("publication_lease_context" in self.c.get_run(child["id"])["jobs"][-1])

    def test_deleted_task_records_already_leased_merge_observation_without_resurrection(self):
        child = self.start(); merge = self.drive_to_merge(child)
        get_tasks(self.c).delete(self.root["card_id"], {"idempotency_key": "during-publication"})
        response = self.complete(merge, self.merge_success(merge))
        self.assertTrue(response["cancelled"])
        observed = self.c.store.get("jobs", merge["id"])["observed_publication"]
        self.assertTrue(observed["merged"])
        self.assertEqual(self.c.store.get("runs", child["id"])["status"], "cancelled")
        self.assertNotEqual(self.board.card(self.root["card_id"])["lane"], "done")
        self.assertTrue(self.c.get_run(self.root["id"])["view_only"])

    def test_publishing_dependent_card_uses_validated_delegated_merge_owner(self):
        child = self.start(); merge = self.drive_to_merge(child)
        self.complete(merge, self.merge_success(merge))
        card = self.board.create_card({"project": "demo", "description": "Build on the repaired task", "autopilot": False, "start_immediately": False})
        raw = self.board._raw(card["id"]); raw["depends_on_cards"] = [self.root["card_id"]]; self.board._put(raw)
        self.assertNotIn("dependency_blocked_reason", self.board.card(card["id"]))
        result = self.board.move_card(card["id"], {"lane": "plan"})
        plan = self.c.store.all("jobs", result["run_id"])[0]
        self.assertEqual(self.c._workspace(plan, self.c.store.get("runs", result["run_id"]))["required_ancestor_commits"], ["9" * 40])

    def test_ci_repair_preserves_hard_prerequisite_merge_ancestry(self):
        saved = self.c.store.get("runs", self.root["id"])
        saved["required_ancestor_commits"] = ["7" * 40]; self.c.store.put("runs", saved)
        child = self.start()
        self.assertEqual(child["required_ancestor_commits"], ["7" * 40])
        impl = self.c.store.all("jobs", child["id"])[-1]
        self.assertEqual(self.c._workspace(impl, child)["required_ancestor_commits"], ["7" * 40])

    def test_fresh_observation_of_same_parent_ci_failure_does_not_create_parallel_repair(self):
        self.complete(self.merge, self.failure(self.merge, "c" * 40))
        before = self.c.store.setting("ci_recovery:" + self.root["id"])
        self.assertEqual(self.c.store.get("runs", self.root["id"])["status"], "blocked")
        from swarmhub.publication import reconcile
        row = {"number": 17, "html_url": "https://github.com/owner/repo/pull/17", "state": "open", "merged": False, "draft": False,
            "head": {"sha": "d" * 40, "ref": "codex/kordlet/" + self.root["id"], "repo": {"full_name": "owner/repo"}},
            "base": {"ref": "release", "repo": {"full_name": "owner/repo"}}}
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=lambda path: row if path == "/pulls/17" else {"name": "release", "commit": {"sha": "c" * 40}}):
            reconcile(self.c, self.root["id"], {"job_id": self.merge["id"], "pr_number": 17, "idempotency_key": "read-again"})
        resumed = self.c.claim("worker")["job"]
        self.assertEqual(resumed["id"], self.merge["id"])
        self.complete(resumed, self.failure(resumed, "c" * 40))
        after = self.c.store.setting("ci_recovery:" + self.root["id"])
        self.assertEqual((after["attempts"], after["active_run_id"]), (1, before["active_run_id"]))
        self.assertEqual(len(after["entries"]), 1)

    def test_legacy_direct_plan_is_visible_without_rewriting_history(self):
        direct = self.c.submit({"project": "demo", "idea": "Legacy direct plan", "idempotency_key": "legacy-direct", "ci_autofix": False,
            "external_plan": {"summary": "Historical plan", "tasks": [{"id": "one", "title": "One", "prompt": "Implement one", "harness": "codex"}]},
            "base_commit": "a" * 40})
        saved = self.c.store.get("runs", direct["id"]); saved.pop("plan"); saved["cycle"] = 2; self.c.store.put("runs", saved)
        before = deepcopy(saved); jobs = deepcopy(self.c.store.all("jobs", saved["id"]))
        public = self.c.get_run(saved["id"])
        self.assertEqual(public["plan"]["summary"], "Historical plan")
        self.assertTrue(public["plan_source"]["historical"])
        self.assertFalse(public["ci_autofix"])
        self.assertEqual(self.c.store.get("runs", saved["id"]), before)
        self.assertEqual(self.c.store.all("jobs", saved["id"]), jobs)


if __name__ == "__main__": unittest.main()
