import copy
import hashlib
import json
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub.controller import Controller
from swarmhub.board import get_board
from swarmhub.session_history import SessionHistory, grants, record_paths


class Reader:
    def __init__(self, items): self.items = items
    def list_page(self, **kwargs): return {"items": copy.deepcopy(self.items), "next_cursor": None}


class SessionHistoryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {
            "authorization": "History questions only", "history_only": True,
            "allowed_harnesses": ["codex", "claude"], "completion_action": "verify",
            "history_directories": [{"machine": "macbook", "path": "/home/user/project", "subtree": False}]}},
            "worker_tokens": {"reader": "/private/reader.key"}, "evidence_answer_workers": ["reader"], "session_history": {"enabled": True, "answer_workers": ["reader"]},
            "history_worker_projects": {"reader": ["demo"]}}
        self.c = Controller(copy.deepcopy(self.config)); self.addCleanup(self.c.store.close)
        with self.c.lock, self.c.store.transaction():
            self.c.store.put("nodes", {"id": "reader", "machine": "macbook", "projects": [], "enabled": True})
            self.c.store.put("workers", {"id": "reader", "machine": "macbook", "projects": [], "capacity": 1,
                "harnesses": ["codex"], "evidence_answers": True, "evidence_harnesses": ["codex"],
                "private_history": True, "private_history_node": "macbook", "last_seen": time.time()})
        self.meta = {"session_key": "a" * 64, "source_session_id": "saved-session", "provider": "codex",
            "machine": "macbook", "project": "/home/user/project", "title": "Prior implementation discussion",
            "message_count": 8, "first_message_at": "2026-01-01T00:00:00Z", "last_message_at": "2026-01-02T00:00:00Z",
            "updated_at": "2026-01-02T00:01:00Z", "last_observed_turn_state": "finished"}
        self.reader = Reader([self.meta]); self.history = SessionHistory(self.c, self.reader)

    def imported(self):
        self.history.refresh()
        card = get_board(self.c).board("demo")["cards"][0]
        return card, self.c.get_run(card["followup"]["run_id"])

    def test_import_is_metadata_only_done_without_execution(self):
        card, run = self.imported()
        self.assertEqual((card["lane"], card["status"]), ("done", "imported_history"))
        self.assertFalse(card["completion"]["verified"])
        self.assertIsNone(card["run_id"])
        self.assertEqual(run["kind"], "session_history")
        self.assertEqual(run["jobs"], [])
        self.assertEqual(run["messages"], [])
        self.assertEqual(self.c.snapshot()["runs"], [])
        self.assertNotIn("verified_commit", run)
        self.assertEqual(card["available_transitions"], [])
        with self.assertRaises(ValueError): get_board(self.c).move_card(card["id"], {"lane": "plan"})

    def test_history_pages_keep_live_cards_and_scope_counts_without_skipping(self):
        self.reader.items = [{**self.meta, "source_session_id": "session-" + str(i),
            "session_key": hashlib.sha256(str(i).encode()).hexdigest()} for i in range(6)]
        self.history.refresh()
        board = get_board(self.c)
        draft = board.create_card({"project": "demo", "title": "Future work", "autopilot": False, "start_immediately": False})
        seen = set(); cursor = None
        for number in range(3):
            page = board.board("demo", limit=2, cursor=cursor)
            self.assertEqual((page["total"], page["history_total"]), (7, 6))
            self.assertIn(draft["id"], [x["id"] for x in page["cards"]])
            history_ids = {x["id"] for x in page["cards"] if x.get("status") == "imported_history"}
            self.assertFalse(seen & history_ids)
            seen |= history_ids; cursor = page["next_cursor"]
        self.assertEqual(len(seen), 6); self.assertIsNone(cursor)
        hidden = board.board("demo", include_history=False)
        self.assertEqual([card["id"] for card in hidden["cards"]], [draft["id"]])
        self.assertEqual(hidden["next_cursor"], "0")
        self.assertEqual(hidden["history_total"], 6)
        found = board.board("demo", search="session-0", limit=1)
        self.assertEqual(found["total"], 1)
        self.assertEqual(found["cards"][0]["origin"]["thread_id"], "session-0")
        self.assertEqual(board.board("demo", search="not present anywhere")["total"], 0)
        self.assertEqual(board.board(allowed_projects=[])["total"], 0)
        for invalid in ("-1", "1.0", "1000001"):
            with self.assertRaises(ValueError): board.board(cursor=invalid)

    def test_duplicate_and_updated_scan_preserve_questions(self):
        card, run = self.imported()
        self.c.message(run["id"], {"text": "Why this approach?", "idempotency_key": "one"})
        self.reader.items[0]["updated_at"] = "2026-01-03T00:00:00Z"
        self.history.refresh(); self.history.refresh()
        cards = get_board(self.c).board("demo")["cards"]
        self.assertEqual([x["id"] for x in cards], [card["id"]])
        self.assertEqual(len(self.c.store.all("jobs", run["id"])), 1)
        self.assertEqual(self.c.get_run(run["id"])["messages"][0]["text"], "Why this approach?")

    def test_catalog_cannot_start_code_jobs(self):
        with self.assertRaisesRegex(ValueError, "history"):
            self.c.submit({"project": "demo", "idea": "Implement", "idempotency_key": "run"})
        self.assertEqual(self.c.store.all("jobs"), [])
        board = get_board(self.c)
        with self.assertRaises(ValueError):
            board.create_card({"project": "demo", "title": "Future work"})
        draft = board.create_card({"project": "demo", "title": "Future work", "autopilot": False, "start_immediately": False})
        self.assertEqual(draft["available_transitions"], [])
        with self.assertRaises(ValueError):
            board.update_card(draft["id"], {"autopilot": True})

    def test_active_subagent_wrong_directory_and_provider_are_not_imported(self):
        self.reader.items = [{**self.meta, **change} for change in (
            {"last_observed_turn_state": "started"}, {"source_session_id": "id:subagent:child"},
            {"project": "/home/user/project-other"}, {"project": "/home/user/project/child"}, {"provider": "gemini"})]
        self.history.refresh()
        self.assertEqual(get_board(self.c).board("demo")["cards"], [])

    def test_question_claims_private_context_without_checkout_or_public_reference(self):
        card, run = self.imported()
        response = self.c.message(run["id"], {"text": "Summarize the decision", "idempotency_key": "question"})
        self.assertEqual(self.c.snapshot()["runs"][0]["id"], run["id"])
        job = response["job"]
        self.assertTrue(job["evidence_only"])
        self.assertNotIn("private_context_ref", job)
        self.assertNotIn("private_context_ref_sha256", job)
        claimed = self.c.claim("reader")["job"]
        self.assertEqual(claimed["private_context_ref"]["session_key"], self.meta["session_key"])
        self.assertEqual(claimed["workspace"], {})
        self.assertEqual(claimed["project_config"], {})
        self.assertEqual(claimed["context"], [])
        self.assertEqual(claimed["history_project"], "demo")
        self.assertNotIn("private_context_ref", self.c.get_run(run["id"])["jobs"][0])

    def test_scope_removed_does_not_fall_back_to_regular_repository(self):
        card, run = self.imported()
        self.c.config["projects"]["demo"].pop("history_only")
        worker = self.c.store.get("workers", "reader"); worker["projects"] = ["demo"]
        self.c.store.put("workers", worker)
        self.c.config["history_worker_projects"] = {}
        self.c.message(run["id"], {"text": "What happened?"})
        self.assertIsNone(self.c.claim("reader")["job"])
        self.assertEqual(grants(self.c, "reader"), {"bindings": []})

    def test_reader_outage_preserves_imported_records(self):
        card, _ = self.imported()
        self.reader.list_page = lambda **_: (_ for _ in ()).throw(OSError("private sentinel"))
        status = self.history.refresh()
        self.assertEqual(status["availability"], "unavailable")
        self.assertNotIn("sentinel", json.dumps(status))
        self.assertEqual(get_board(self.c).board("demo")["cards"][0]["id"], card["id"])

    def test_known_kordlet_session_is_not_duplicated(self):
        with self.c.lock, self.c.store.transaction():
            self.c.store.put("jobs", {"id": "existing-job", "run_id": "other-run", "status": "succeeded",
                "stage": "plan", "harness": "codex", "result": {"session_id": "saved-session"}})
        self.history.refresh()
        self.assertEqual(get_board(self.c).board("demo")["cards"], [])

    def test_exact_hub_card_is_linked_without_moving_active_lane(self):
        board = get_board(self.c)
        with self.c.lock, self.c.store.transaction():
            board._put({"id": "hub-card", "project": "demo", "title": "Active work", "description": "Reported task",
                "lane": "implement", "status": "implementing", "managed_externally": True,
                "origin": {"source": "agent_hub", "thread_id": "saved-session", "machine": "macbook", "tool": "codex"}})
        card, _ = self.imported()
        self.assertEqual((card["id"], card["lane"], card["origin"]["source"]), ("hub-card", "implement", "agent_hub"))

    def test_pinned_archive_key_rejects_source_header_rewrites_and_preserves_questions(self):
        card, run = self.imported()
        self.c.message(run["id"], {"text": "Why was that decision made?", "idempotency_key": "pinned"})
        reference = copy.deepcopy(self.c.store.setting("history_context:" + run["id"]))
        original_origin = copy.deepcopy(self.c.store.get("runs", run["id"])["origin"])
        self.c.config["projects"]["demo"]["history_directories"].extend([
            {"machine": "macbook", "path": "/home/user/another-approved", "subtree": False},
            {"machine": "ubuntu-vm", "path": "/home/user/project", "subtree": False}])
        for fields in ({"provider": "claude"}, {"source_session_id": "different-source-session"},
                       {"machine": "ubuntu-vm"}, {"project": "/home/user/not-approved"}):
            with self.subTest(fields=fields):
                self.reader.items = [{**self.meta, **fields, "updated_at": "2026-01-04T00:00:00Z"}]
                self.history.refresh()
                self.assertEqual(self.c.store.setting("history_context:" + run["id"]), reference)
                self.assertEqual(self.c.store.get("runs", run["id"])["origin"], original_origin)
                self.assertEqual([item["id"] for item in get_board(self.c).board("demo")["cards"]], [card["id"]])
                self.assertEqual(len(self.c.store.all("jobs", run["id"])), 1)
                self.assertEqual(self.c.store.all("messages", run["id"])[0]["text"], "Why was that decision made?")

    def test_directory_can_change_only_within_the_same_approved_project(self):
        card, run = self.imported()
        self.c.config["projects"]["demo"]["history_directories"].append(
            {"machine": "macbook", "path": "/home/user/project/approved-child", "subtree": False})
        self.reader.items = [{**self.meta, "project": "/home/user/project/approved-child", "updated_at": "2026-01-05T00:00:00Z"}]
        self.history.refresh()
        current = self.c.get_run(run["id"])
        self.assertEqual(current["origin"]["project_path"], "/home/user/project/approved-child")
        self.assertEqual(get_board(self.c).board("demo")["cards"][0]["id"], card["id"])

    def test_same_source_identity_key_rotation_rebinds_one_durable_card_and_run(self):
        card, run = self.imported()
        self.c.message(run["id"], {"text": "Keep this discussion", "idempotency_key": "rotation-question"})
        original_job = copy.deepcopy(self.c.store.all("jobs", run["id"])[0])
        self.reader.items = [{**self.meta, "session_key": "b" * 64, "updated_at": "2026-01-04T00:00:00Z"}]
        self.history.refresh(); self.history.refresh()
        current = get_board(self.c).board("demo")["cards"]
        self.assertEqual([item["id"] for item in current], [card["id"]])
        self.assertEqual(current[0]["followup"]["run_id"], run["id"])
        self.assertEqual(len(self.c.store.all("runs")), 1)
        self.assertEqual(self.c.store.setting("history_context:" + run["id"])["session_key"], "b" * 64)
        self.assertEqual(self.c.store.all("jobs", run["id"])[0], original_job, "A queued lease keeps its original private reference")
        self.c.store.close()
        self.c = Controller(copy.deepcopy(self.config)); self.addCleanup(self.c.store.close)
        self.history = SessionHistory(self.c, self.reader)
        self.history.refresh()
        self.assertEqual([item["id"] for item in get_board(self.c).board("demo")["cards"]], [card["id"]])
        self.assertEqual(len(self.c.store.all("runs")), 1)
        self.assertEqual(self.c.store.all("messages", run["id"])[0]["text"], "Keep this discussion")

    def test_history_followup_survives_original_hub_card_rebuild(self):
        from swarmhub.hub_intake import HubIntake
        self.c.config["projects"]["demo"]["managed"] = True
        self.c.config["hub_intake"] = {"enabled": True, "command": ["never-executed-read-only-fixture"],
            "since": "2026-01-01T00:00:00Z", "project_map": {"/home/user/project": "demo"}}
        task = {"id": "task-original", "project": "/home/user/project", "status": "active",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
            "title": "Original external work", "owner": "original-codex", "created_by": "original-codex",
            "note": "Stage: implement\nImplementation underway"}
        agent = {"id": "original-codex", "tool": "codex", "machine": "macbook", "thread": "saved-session"}
        intake = HubIntake(self.c)
        def rows(settings, action):
            return copy.deepcopy([task] if action == "tasks" else [agent])
        with patch.object(intake, "_read", side_effect=rows):
            intake.refresh()
            card, run = self.imported()
            self.c.message(run["id"], {"text": "Discuss existing work", "idempotency_key": "hub-question"})
            task.update(note="Stage: test\nOriginal agent is now testing", updated_at="2026-01-05T00:00:00Z")
            intake.refresh()
        current = get_board(self.c).card(card["id"])
        self.assertEqual(current["lane"], "test")
        self.assertEqual(current["origin"]["source"], "agent_hub")
        self.assertEqual(current["followup"]["run_id"], run["id"])
        self.assertEqual(self.c.store.all("messages", run["id"])[0]["text"], "Discuss existing work")
        self.history.refresh()  # Unchanged archive metadata must keep the durable link.
        self.assertEqual(get_board(self.c).card(card["id"])["followup"]["run_id"], run["id"])

    def test_history_controller_allowlist_is_separate_but_local_isolation_optin_required(self):
        self.c.config["evidence_answer_workers"] = []
        _, run = self.imported()
        worker = self.c.store.get("workers", "reader")
        worker["evidence_answers"] = False
        self.c.store.put("workers", worker)
        response = self.c.message(run["id"], {"text": "Which decisions were discussed?"})
        self.assertIsNone(self.c.claim("reader")["job"])
        worker["evidence_answers"] = True
        self.c.store.put("workers", worker)
        claimed = self.c.claim("reader")["job"]
        self.assertIsNotNone(claimed)
        self.assertEqual(claimed["id"], response["job"]["id"])
        self.assertTrue(claimed["evidence_only"])
        self.assertEqual(claimed["workspace"], {})


if __name__ == "__main__": unittest.main()
