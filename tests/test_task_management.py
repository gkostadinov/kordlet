import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.board import get_board
from swarmhub.controller import Controller, Conflict
from swarmhub.task_management import get_tasks, run_block_reason


class TaskManagementTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "projects": {name: {"authorization": "Isolated lifecycle fixture", "allowed_harnesses": ["codex"],
            "completion_action": "verify", "test_commands": [["python3", "-m", "unittest"]]} for name in ("demo", "other")}}
        self.c = Controller(self.config); self.addCleanup(self.c.store.close)
        self.board = get_board(self.c); self.tasks = get_tasks(self.c)
        self.c.register_worker({"id": "worker", "machine": "fixture", "projects": ["demo", "other"], "harnesses": ["codex"]}, "worker")

    def card(self, **fields):
        return self.board.create_card({"project": "demo", "description": "Retain evidence and source", "autopilot": False, **fields})

    def test_delete_active_requests_cancellation_without_claiming_the_process_stopped(self):
        card = self.card(lane="plan"); job = self.c.claim("worker")["job"]
        sentinel = Path(self.temp.name) / "provider-history"; sentinel.write_text("Unchanged")
        deleted = self.tasks.delete(card["id"], {"idempotency_key": "delete-one"})
        self.assertEqual(deleted["deletion"], {"status": "cancellation_requested", "active_job_ids": [job["id"]]})
        self.assertEqual(deleted["available_transitions"], []); self.assertFalse(deleted["autopilot"])
        self.assertTrue(self.c.store.get("runs", card["run_id"])["task_deleted"])
        self.assertEqual(self.c.store.get("jobs", job["id"])["status"], "cancelled")
        self.assertTrue(self.c.heartbeat("worker", {"job_id": job["id"], "lease_token": job["lease_token"]})["cancelled"])
        self.assertEqual(self.tasks.delete(card["id"], {"idempotency_key": "delete-one"})["deleted_at"], deleted["deleted_at"])
        self.assertEqual(self.tasks.trash("demo")["cards"][0]["id"], card["id"])
        self.assertEqual(self.tasks.trash("other")["cards"], []); self.assertEqual(self.board.board("demo")["cards"], [])
        self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": False, "summary": "Cancelled", "error": "cancelled"}})
        self.assertEqual(self.board.card(card["id"])["deletion"]["status"], "hidden")
        self.assertEqual(sentinel.read_text(), "Unchanged")

    def test_restore_preserves_history_and_requires_explicit_manual_restart(self):
        card = self.card(lane="plan"); original = card["run_id"]
        self.tasks.delete(card["id"], {"idempotency_key": "delete"})
        restored = self.tasks.restore(card["id"], {"idempotency_key": "restore"})
        self.assertIsNone(restored["deleted_at"]); self.assertFalse(restored["autopilot"])
        self.assertEqual(restored["status"], "restored_paused"); self.assertEqual(restored["run_id"], original)
        self.assertEqual(restored["available_transitions"], ["plan"])
        self.assertIn("deleted", run_block_reason(self.c, self.c.store.get("runs", original)))
        with self.assertRaises(ValueError): self.board.update_card(card["id"], {"autopilot": True})
        self.board.tick(); self.assertIsNone(self.c.claim("worker")["job"])
        restarted = self.board.move_card(card["id"], {"lane": "plan"})
        self.assertNotEqual(restarted["run_id"], original); self.assertFalse(restarted["autopilot"])
        self.assertIn(original, self.board._raw(card["id"])["run_history"])
        self.assertIsNone(run_block_reason(self.c, self.c.store.get("runs", restarted["run_id"])))
        # Replaying the previous delete is a receipt replay, never a new cycle.
        self.assertIsNone(self.tasks.delete(card["id"], {"idempotency_key": "delete"})["deleted_at"])

    def test_hidden_import_cannot_resurrect_on_intake_replacement(self):
        card = self.card(); raw = self.board._raw(card["id"])
        raw.update(managed_externally=True, status="externally_reported", lane="done", origin={"source": "agent_hub", "task_id": "task-fixture"})
        with self.c.store.transaction(): self.board._put(raw)
        history = {"id": "run-history", "project": "demo", "status": "completed", "kind": "session_history", "history_only": True, "source_card_id": card["id"], "created_at": "2026-10-24T00:00:00Z"}
        with self.c.store.transaction(): self.c.store.put("runs", history)
        self.tasks.delete(card["id"], {"idempotency_key": "hide"})
        self.assertIsNotNone(run_block_reason(self.c, self.c.store.get("runs", history["id"])))
        # Hub intake builds replacement metadata instead of preserving extra fields.
        replacement = {key: value for key, value in raw.items() if key not in {"deleted_at", "deletion"}}
        replacement["title"] = "New upstream note"
        with self.c.store.transaction(): self.board._put(replacement)
        self.assertEqual(self.board.board("demo")["cards"], [])
        self.assertEqual(self.tasks.trash("demo")["cards"][0]["title"], "New upstream note")
        restored = self.tasks.restore(card["id"], {"idempotency_key": "unhide"})
        self.assertTrue(restored["managed_externally"]); self.assertFalse(restored["restore_paused"])
        self.assertEqual(restored["available_transitions"], []); self.assertEqual(len(self.board.board("demo")["cards"]), 1)
        self.assertIsNone(run_block_reason(self.c, self.c.store.get("runs", history["id"])))

    def test_deleted_prerequisite_cancels_and_blocks_dependent_work(self):
        prior = self.card(); dependent = self.card(lane="plan")
        with self.c.store.transaction():
            raw = self.board._raw(dependent["id"]); raw.update(depends_on_cards=[prior["id"]], origin={"draft_id": "draft-one"}); self.board._put(raw)
            raw = self.board._raw(prior["id"]); raw["origin"] = {"draft_id": "draft-one"}; self.board._put(raw)
        self.tasks.delete(prior["id"], {"idempotency_key": "delete-prereq"})
        blocked = self.board.card(dependent["id"])
        self.assertEqual(blocked["status"], "waiting_dependencies"); self.assertIn("Trash", blocked["dependency_blocked_reason"])
        self.assertEqual(blocked["available_transitions"], []); self.assertFalse(blocked["autopilot"])
        self.assertTrue(all(job["status"] == "cancelled" for job in self.c.store.all("jobs", dependent["run_id"])))
        self.tasks.restore(prior["id"], {"idempotency_key": "restore-prereq"})
        self.assertIn("restored paused", self.board.card(dependent["id"])["dependency_blocked_reason"])

    def test_a_chain_under_a_trashed_task_says_so_and_offers_the_fix(self):
        prior, middle, last = self.card(), self.card(), self.card()
        with self.c.store.transaction():
            for card, deps in ((prior, []), (middle, [prior["id"]]), (last, [middle["id"]])):
                raw = self.board._raw(card["id"]); raw.update(depends_on_cards=deps, origin={"draft_id": "draft-one"}); self.board._put(raw)
        self.assertEqual(self.board.card(last["id"])["attention"]["title"], "Waiting for earlier tasks")
        self.tasks.delete(prior["id"], {"idempotency_key": "delete-prereq"})
        for card, direct in ((middle, True), (last, False)):
            attention = self.board.card(card["id"])["attention"]
            self.assertEqual((attention["level"], attention["title"]), ("warning", "An earlier task is in Trash"))
            self.assertIn(prior["title"], attention["explanation"])
            self.assertEqual(attention["explanation"].startswith("This task builds on "), direct)
            self.assertEqual(attention["actions"][0]["path"], "/api/v1/cards/" + prior["id"] + "/restore")
            self.assertEqual(attention["actions"][1]["client"], "delete-task")
        self.tasks.restore(prior["id"], {"idempotency_key": "restore-prereq"})
        attention = self.board.card(last["id"])["attention"]
        self.assertEqual(attention["title"], "An earlier task is paused")
        self.assertEqual((attention["actions"][0]["path"], attention["actions"][0]["body"]), ("/api/v1/cards/" + prior["id"] + "/move", {"lane": "plan"}))
        self.board.move_card(prior["id"], {"lane": "plan"})
        self.assertEqual(self.board.card(last["id"])["attention"]["title"], "Waiting for earlier tasks")

    def test_restart_durable_tombstone_and_action_identity_conflicts(self):
        card = self.card(); other = self.card()
        self.tasks.delete(card["id"], {"idempotency_key": "same"})
        with self.assertRaises(Conflict): self.tasks.restore(card["id"], {"idempotency_key": "same"})
        with self.assertRaises(Conflict): self.tasks.delete(other["id"], {"idempotency_key": "same"})
        reopened = Controller(self.config); self.addCleanup(reopened.store.close)
        self.assertEqual(get_board(reopened).board("demo")["cards"][0]["id"], other["id"])
        self.assertEqual(get_tasks(reopened).trash("demo")["cards"][0]["id"], card["id"])
        for body in ({}, {"idempotency_key": "x", "purge": True}, {"idempotency_key": []}):
            with self.assertRaises(ValueError): self.tasks.delete(card["id"], body)

    def test_interrupted_cancel_replay_retains_original_running_identity(self):
        card = self.card(lane="plan"); job = self.c.claim("worker")["job"]
        real_cancel = self.c.cancel
        def interrupted(run_id):
            real_cancel(run_id); raise RuntimeError("Simulated controller exit")
        with patch.object(self.c, "cancel", side_effect=interrupted):
            with self.assertRaises(RuntimeError): self.tasks.delete(card["id"], {"idempotency_key": "crash"})
        deleted = self.tasks.delete(card["id"], {"idempotency_key": "crash"})
        self.assertEqual(deleted["deletion"]["active_job_ids"], [job["id"]])

    def test_ci_autofix_default_owner_override_and_immutable_request_digest(self):
        enabled = self.card(idempotency_key="flag"); self.assertTrue(enabled["ci_autofix"])
        with self.assertRaises(Conflict): self.card(ci_autofix=False, idempotency_key="flag")
        self.config["projects"]["demo"]["ci_autofix"] = False
        self.assertTrue(self.card(idempotency_key="flag")["ci_autofix"], "Default changes cannot invalidate an existing request receipt")
        disabled = self.card(lane="plan"); self.assertFalse(disabled["ci_autofix"])
        updated = self.board.update_card(disabled["id"], {"ci_autofix": True}); self.assertTrue(updated["ci_autofix"])
        self.assertTrue(self.c.store.get("runs", disabled["run_id"])["ci_autofix"])
        for value in ("true", 1, None):
            with self.assertRaises(ValueError): self.card(ci_autofix=value)

    def test_ci_lineage_follows_exact_same_project_root_and_trash_scope_counts(self):
        parent = self.card(lane="plan"); child = self.card(lane="plan"); unrelated = self.card(project="other", lane="plan")
        with self.c.store.transaction():
            run = self.c.store.get("runs", child["run_id"])
            run.update(ci_recovery_root_run_id=parent["run_id"], ci_recovery_root_card_id=parent["id"])
            self.c.store.put("runs", run)
        self.tasks.delete(parent["id"], {"idempotency_key": "delete-ci-root"})
        child_run = self.c.store.get("runs", child["run_id"])
        self.assertEqual(child_run["status"], "cancelled"); self.assertIsNotNone(run_block_reason(self.c, child_run))
        self.assertEqual(self.c.store.get("runs", unrelated["run_id"])["status"], "planning")
        self.tasks.delete(unrelated["id"], {"idempotency_key": "delete-other"})
        scoped = self.tasks.trash(allowed_projects=["demo"])
        self.assertEqual(scoped["total"], 1); self.assertEqual(scoped["cards"][0]["id"], parent["id"])
        self.assertEqual(self.tasks.trash(allowed_projects=[]), {"cards": [], "total": 0})
        forged = {"id": "untrusted-child", "project": "other", "ci_recovery_root_run_id": parent["run_id"], "ci_recovery_root_card_id": parent["id"]}
        self.assertIn("lineage", run_block_reason(self.c, forged))

    def test_legacy_card_missing_completion_action_can_be_restored_and_restarted(self):
        card = self.card()
        with self.c.store.transaction():
            raw = self.board._raw(card["id"]); raw.pop("completion_action"); self.board._put(raw)
        self.tasks.delete(card["id"], {"idempotency_key": "legacy-delete"})
        restored = self.tasks.restore(card["id"], {"idempotency_key": "legacy-restore"})
        self.assertEqual(restored["completion_action"], "merge")
        restarted = self.board.move_card(card["id"], {"lane": "plan"})
        self.assertEqual(restarted["status"], "planning"); self.assertFalse(restarted["autopilot"])

    def test_card_carries_recorded_ci_status_without_mutating_the_run(self):
        card = self.card(lane="plan")
        recovery = {"status": "running", "summary": "Repairing exact PR checks", "attempt": 1, "limit": 2, "reason_code": "ci_failed", "requires_owner": False, "run_id": "repair-child"}
        with self.c.store.transaction():
            run = self.c.store.get("runs", card["run_id"]); run["ci_recovery"] = recovery; self.c.store.put("runs", run)
        public = self.board.card(card["id"])
        self.assertEqual(public["ci_recovery"], recovery)
        public["ci_recovery"]["summary"] = "Changed by client"
        self.assertEqual(self.c.store.get("runs", card["run_id"])["ci_recovery"]["summary"], recovery["summary"])


if __name__ == "__main__": unittest.main()
