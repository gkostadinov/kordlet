from datetime import datetime, timedelta, timezone
import json
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.board import BoardManager, LANES
from swarmhub.controller import Controller, Conflict
from swarmhub.store import now


class BoardTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {"authorization": "Local board fixture only", "allowed_harnesses": ["codex", "claude"],
            "test_commands": [["python3", "-m", "unittest"]], "merge_commands": [["/trusted/merge-helper"]], "merge_enabled": True,
            "merge_branches": ["main"], "github_repo": "owner/repo", "max_attempts": 1}}}
        self.c = Controller(self.config); self.addCleanup(self.c.store.close)
        self.board = BoardManager(self.c)
        self.c.register_worker({"id": "worker", "machine": "local", "harnesses": ["codex", "claude"], "projects": ["demo"]}, "worker")
        self.base = "a" * 40

    def finish(self, job, summary="Finished", data=None):
        payload = {"git": {"base_commit": self.base, "head": self.base}, **(data or {})}
        self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": True, "summary": summary, "data": payload}})

    def plan(self, card):
        job = self.c.claim("worker")["job"]
        self.assertEqual(job["stage"], "plan")
        self.finish(job, json.dumps({"summary": "Plan ready", "tasks": [{"id": "feature", "title": "Feature", "prompt": "Implement requested feature", "harness": "claude", "depends_on": []}]}))
        return self.board.card(card["id"])

    def verified(self):
        card = self.board.create_card({"description": "Add CSV export", "autopilot": False, "lane": "plan", "target_branch": "main"})
        card = self.plan(card)
        self.board.move_card(card["id"], {"lane": "implement"}); self.finish(self.c.claim("worker")["job"])
        self.board.move_card(card["id"], {"lane": "test"}); tests = self.c.claim("worker")["job"]
        self.finish(tests, data={"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]})
        self.board.move_card(card["id"], {"lane": "review"}); self.finish(self.c.claim("worker")["job"], '{"approved":true,"summary":"Reviewed"}')
        return self.board.card(card["id"])

    def test_one_prompt_defaults_to_autopilot_and_immediate_plan(self):
        with patch("swarmhub.board.GitHubAPI", side_effect=AssertionError("no branch wait during intake")):
            card = self.board.create_card({"description": "Add CSV export\nKeep filtering intact"})
        self.assertTrue(card["autopilot"])
        self.assertEqual(card["title"], "Add CSV export")
        self.assertEqual(card["lane"], "plan")
        self.assertEqual(card["status"], "planning")
        self.assertIsNotNone(card["run_id"])
        self.assertEqual(self.board.board()["lanes"], LANES)
        self.plan(card)
        self.assertEqual(self.c.claim("worker")["job"]["stage"], "implement")

    def test_recovery_status_is_shared_by_card_and_run_without_mutating_storage(self):
        card = self.board.create_card({"description": "Recover a temporary worker failure"})
        run = self.c.store.get("runs", card["run_id"])
        recovery = {"status": "waiting", "reason_code": "worker_unavailable", "summary": "Waiting for an eligible worker",
                    "attempt": 1, "limit": 8, "not_before": 123, "requires_owner": False, "stage": "plan"}
        run["recovery"] = recovery
        self.c.store.put("runs", run)
        self.c.store.set_setting("recovery:" + run["id"], {"history": [{"private": "internal-decision"}]})
        public = self.board.card(card["id"])
        self.assertEqual(public["recovery"], self.c.get_run(run["id"])["recovery"])
        self.assertNotIn("internal-decision", json.dumps(public))
        public["recovery"]["summary"] = "Changed by client"
        self.assertEqual(self.c.store.get("runs", run["id"])["recovery"]["summary"], recovery["summary"])

    def test_manual_lane_context_stops_until_requested_transition(self):
        card = self.board.create_card({"description": "Add CSV export", "autopilot": False, "lane": "plan"})
        card = self.plan(card)
        self.assertEqual(card["status"], "planned")
        self.assertIsNone(self.c.claim("worker")["job"])
        with self.assertRaises(Conflict):
            self.board.move_card(card["id"], {"lane": "review"})
        self.board.move_card(card["id"], {"lane": "implement"})
        job = self.c.claim("worker")["job"]
        self.assertEqual(job["harness"], "claude")
        self.finish(job)
        self.assertEqual(self.board.card(card["id"])["status"], "implemented")
        self.assertIsNone(self.c.claim("worker")["job"])

    def test_done_waits_for_real_merge_evidence_and_exact_target(self):
        card = self.verified()
        with patch.object(self.board, "branches", return_value={"available": True, "branches": [{"name": "main", "protected": True}]}):
            merging = self.board.move_card(card["id"], {"lane": "done"})
        self.assertEqual(merging["lane"], "review")
        self.assertEqual(merging["status"], "merging")
        job = self.c.claim("worker")["job"]
        self.assertEqual(job["target_branch"], "main")
        self.finish(job, data={"commands": [{"argv": ["/trusted/merge-helper"], "returncode": 0}], "merge": {"merged": True, "target_branch": "main", "head": self.base}})
        self.assertEqual(self.board.card(card["id"])["lane"], "done")

    def test_never_merge_project_policy_overrides_done_and_autopilot(self):
        card = self.verified()
        self.config["projects"]["demo"]["merge_policy"] = "never"
        current = self.board.card(card["id"])
        self.assertNotIn("done", current["available_transitions"])
        with patch.object(self.board, "branches", return_value={"available": True, "branches": [{"name": "main", "protected": True}]}), self.assertRaises(Conflict):
            self.board.move_card(card["id"], {"lane": "done"})
        self.assertEqual(self.board.card(card["id"])["lane"], "review")

    def test_assignment_is_pinned_without_confusing_runtime_worker_owner(self):
        card = self.board.create_card({"description": "Small task", "assignee": {"harness": "claude", "worker_id": "worker"}})
        job = self.c.store.all("jobs", card["run_id"])[0]
        self.assertEqual(job["harness"], "claude")
        self.assertEqual(job["requirements"]["worker_id"], "worker")
        self.assertIsNone(job["worker_id"])

    def test_worker_github_cache_is_real_fresh_and_repo_scoped(self):
        value = {"repo": "owner/repo", "default_branch": "main", "branches": [{"name": "main", "protected": True}], "observed_at": now()}
        self.c.store.set_setting("github:demo", value)
        with patch("swarmhub.board.GitHubAPI", side_effect=AssertionError("credentials stay on worker")):
            result = self.board.branches("demo")
        self.assertEqual(result["source"], "worker_github_api")
        self.assertEqual(result["default_branch"], "main")
        for changes in ({"repo": "other/repo"}, {"observed_at": (datetime.now(timezone.utc) - timedelta(minutes=6)).isoformat()}):
            self.c.store.set_setting("github:demo", {**value, **changes}); self.board._branches.clear()
            with patch("swarmhub.board.GitHubAPI") as api:
                api.return_value.branches.return_value = {"available": False, "branches": []}
                self.assertFalse(self.board.branches("demo")["available"])

    def test_unconfigured_github_never_invents_branch_names(self):
        self.config["projects"]["demo"].pop("github_repo")
        result = self.board.branches("demo")
        self.assertFalse(result["available"])
        self.assertEqual(result["branches"], [])

    def test_auto_todo_is_picked_but_manual_todo_waits(self):
        automatic = self.board.create_card({"description": "Queued automatic task", "start_immediately": False})
        manual = self.board.create_card({"description": "Manual task", "autopilot": False, "start_immediately": False})
        self.assertEqual(automatic["lane"], "backlog")
        self.assertTrue(automatic["queued_for_auto"])
        self.assertIsNone(manual["run_id"])
        self.board.tick()
        self.assertIsNotNone(self.board.card(automatic["id"])["run_id"])
        self.assertIsNone(self.board.card(manual["id"])["run_id"])

    def test_mode_toggle_during_current_stage_applies_only_to_next_stage(self):
        card = self.board.create_card({"description": "Toggle during planning"})
        job = self.c.claim("worker")["job"]
        self.assertEqual(job["stage"], "plan")
        self.board.update_card(card["id"], {"autopilot": False})
        self.finish(job, json.dumps({"summary": "Plan ready", "tasks": [{"id": "feature", "title": "Feature", "prompt": "Implement", "harness": "codex", "depends_on": []}]}))
        self.assertEqual(self.board.card(card["id"])["status"], "planned")
        self.assertIsNone(self.c.claim("worker")["job"])

    def test_manual_test_failure_does_not_start_unrequested_implementation(self):
        card = self.board.create_card({"description": "Manual test fixture", "autopilot": False, "lane": "plan"})
        self.plan(card)
        self.board.move_card(card["id"], {"lane": "implement"}); self.finish(self.c.claim("worker")["job"])
        self.board.move_card(card["id"], {"lane": "test"}); job = self.c.claim("worker")["job"]
        self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": False, "summary": "Tests fail"}})
        state = self.board.card(card["id"])
        self.assertEqual(state["lane"], "test")
        self.assertEqual(state["status"], "failed")
        self.assertNotIn("review", state["available_transitions"])
        self.assertIsNone(self.c.claim("worker")["job"])

    def test_auto_repair_returns_card_to_implementation_context(self):
        card = self.board.create_card({"description": "Repair visible lane"})
        self.plan(card)
        self.finish(self.c.claim("worker")["job"])
        tests = self.c.claim("worker")["job"]
        self.c.complete("worker", {"job_id": tests["id"], "lease_token": tests["lease_token"],
                                  "result": {"ok": False, "summary": "Behavior regression"}})
        state = self.board.card(card["id"])
        self.assertEqual(state["lane"], "implement")
        self.assertEqual(state["status"], "implementing")
        self.assertEqual(self.c.claim("worker")["job"]["stage"], "implement")

    def test_create_idempotency_and_started_receipt_have_real_evidence(self):
        body = {"description": "One logical request", "idempotency_key": "logical-card"}
        first = self.board.create_card(body)
        self.assertEqual(self.board.create_card(body)["id"], first["id"])
        self.assertEqual(len(self.board.board()["cards"]), 1)
        with self.assertRaises(Conflict):
            self.board.create_card({**body, "description": "A different request"})
        self.assertIsNone(first["dispatch_at"])
        self.assertIsNone(first["first_action_at"])
        job = self.c.claim("worker")["job"]
        dispatched = self.board.card(first["id"])
        self.assertIsNotNone(dispatched["dispatch_at"])
        self.assertIsNone(dispatched["first_action_at"])
        self.c.worker_event("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "kind": "session.started", "data": {"session_id": "provider-fixture-session"}})
        self.assertIsNotNone(self.board.card(first["id"])["first_action_at"])

    def test_repeated_move_does_not_duplicate_the_active_stage(self):
        card = self.board.create_card({"description": "Idempotent stage intent", "autopilot": False, "lane": "plan"})
        again = self.board.move_card(card["id"], {"lane": "plan"})
        self.assertEqual(again["run_id"], card["run_id"])
        self.assertEqual(len(self.c.store.all("jobs", card["run_id"])), 1)


if __name__ == "__main__":
    unittest.main()
