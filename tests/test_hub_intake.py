"""Existing Hub work is observed exactly once and never becomes execution authority."""
from datetime import datetime, timedelta, timezone
import copy
import json
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

from swarmhub.board import get_board
from swarmhub.controller import Conflict, Controller
from swarmhub.hub_intake import EXTERNAL_REASON, HubIntake, poll


class HubIntakeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.fixture = self.root / "fixture.json"
        self.cli = self.root / "read_only_hub.py"
        self.cli.write_text("import json,sys\nfrom pathlib import Path\n"
            "if sys.argv[1:] not in ([\"tasks\"],[\"agents\"]): raise SystemExit(92)\n"
            "print(json.dumps(json.loads(Path(__file__).with_name('fixture.json').read_text())[sys.argv[1]]))\n")
        self.at = datetime.now(timezone.utc)
        self.task = {"id": "task-approved-1", "title": "Approved external feature", "description": "Human-authorized existing work",
                     "project": "/original/source", "created_by": "direct-codex", "owner": "direct-codex",
                     "created_at": self.at.isoformat(), "updated_at": self.at.isoformat(), "status": "active",
                     "note": "Stage: plan\nInspecting the approved source", "claim": {"machine": "original-machine"}}
        self.agent = {"id": "direct-codex", "machine": "original-machine", "tool": "codex",
                      "thread": "original-chat-123", "heartbeat_at": self.at.isoformat()}
        self.rows = {"tasks": [self.task], "agents": [self.agent]}
        self.write()
        self.config = {"data_dir": str(self.root / "controller"), "projects": {
            "approved": {"managed": True, "authorization": "Observe approved existing external work", "completion_action": "verify"},
            "fixture": {"authorization": "Separate operator fixture"}}, "hub_intake": {
            "enabled": True, "command": [sys.executable, str(self.cli)], "project_map": {"/original/source": "approved"},
            "since": (self.at - timedelta(minutes=1)).isoformat(), "interval_s": 30, "timeout_s": 3}}
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.intake = HubIntake(self.c)
        self.board = get_board(self.c)

    def write(self):
        self.fixture.write_text(json.dumps(self.rows))

    def advance(self, status="active", note="Stage: implement\nImplementation underway", seconds=1):
        self.at += timedelta(seconds=seconds)
        self.task.update(status=status, note=note, updated_at=self.at.isoformat())
        self.write()
        return self.intake.refresh()

    def cards(self):
        return self.board.board()["cards"]

    def test_fixed_read_only_cli_imports_origin_without_launching_duplicate_work(self):
        with patch.object(self.c, "submit", side_effect=AssertionError("must not start a run")), \
             patch.object(self.c, "_job", side_effect=AssertionError("must not launch an agent")):
            result = self.intake.refresh()
            self.board.tick()
        self.assertEqual(result["imported"], 1)
        card = self.cards()[0]
        self.assertEqual(card["lane"], "plan")
        self.assertEqual(card["status"], "planning")
        self.assertEqual(card["external_progress"], "Inspecting the approved source")
        self.assertEqual(card["assignee"], {"harness": "codex"})
        self.assertTrue(card["managed_externally"])
        self.assertTrue(card["read_only"])
        self.assertFalse(card["autopilot"])
        self.assertIsNone(card["run_id"])
        self.assertEqual(card["origin"], {"source": "agent_hub", "task_id": "task-approved-1", "agent_id": "direct-codex",
            "machine": "original-machine", "tool": "codex", "thread_id": "original-chat-123",
            "task_reference": "tasks/task-approved-1/task.json", "task_show_argv": ["task-show", "--task", "task-approved-1"]})
        self.assertEqual(card["active_jobs"], [])
        self.assertIsNone(card["current_stage_started_at"])
        self.assertEqual(self.c.store.all("runs"), [])
        self.assertEqual(self.c.store.all("jobs"), [])
        self.assertFalse(card["terminal_permissions"]["merge"])
        self.assertFalse(card["terminal_permissions"]["deploy"])

    def test_stage_transitions_use_only_exact_first_line(self):
        self.intake.refresh()
        original = self.cards()[0]["id"]
        for stage, expected in (("implement", "implementing"), ("test", "testing"), ("review", "reviewing")):
            self.advance(note="Stage: " + stage + "\nRecorded external progress")
            self.assertEqual(self.cards()[0]["lane"], stage)
            self.assertEqual(self.cards()[0]["status"], expected)
            self.assertEqual(self.cards()[0]["id"], original)
        for ambiguous in ("Testing the feature", "stage: test\nNot the convention", " Stage: test\nLeading space", "Progress\nStage: review", "Stage: test now"):
            self.advance(note=ambiguous)
            self.assertEqual(self.cards()[0]["lane"], "review")
            self.assertEqual(self.cards()[0]["external_progress"], ambiguous)

    def test_first_unknown_active_stage_defaults_to_work_and_known_stage_does_not_regress(self):
        self.task["note"] = "Working on the authorized task"
        self.write(); self.intake.refresh()
        self.assertEqual(self.cards()[0]["lane"], "implement")
        self.advance(note="Stage: test\nRunning checks")
        self.advance(note="Checks still running; no new stage marker")
        self.assertEqual(self.cards()[0]["lane"], "test")
        self.assertEqual(self.cards()[0]["status"], "testing")
        self.advance(note="Stage: review\nIndependent review")
        self.advance(note="Review update without marker")
        self.assertEqual(self.cards()[0]["lane"], "review")

    def test_malformed_timestamp_neighbor_cannot_abort_healthy_import(self):
        broken = copy.deepcopy(self.task)
        broken.update(id="task-invalid-time", updated_at="0001-01-01T00:00:00+01:00")
        self.rows["tasks"].insert(0, broken)
        self.write()
        result = self.intake.refresh()
        self.assertEqual(result["availability"], "available")
        self.assertEqual(result["imported"], 1)
        self.assertEqual(self.cards()[0]["origin"]["task_id"], self.task["id"])

    def test_queued_failed_blocked_and_completed_have_truthful_distinct_states(self):
        self.advance(status="queued", note="Waiting for its original agent")
        self.assertEqual(self.cards()[0]["lane"], "backlog")
        self.assertEqual(self.cards()[0]["status"], "idle")
        self.advance(note="Stage: test\nTesting")
        self.advance(status="blocked", note="Waiting for original operator input")
        self.assertEqual((self.cards()[0]["lane"], self.cards()[0]["status"]), ("test", "blocked"))
        self.advance(status="failed", note="External test failed")
        self.assertEqual((self.cards()[0]["lane"], self.cards()[0]["status"]), ("test", "failed"))
        self.advance(status="done", note="External agent reports all checks passed")
        card = self.cards()[0]
        self.assertEqual(card["lane"], "done")
        self.assertEqual(card["status"], "externally_reported")
        self.assertEqual(card["completion"]["action"], "externally_reported")
        self.assertFalse(card["completion"]["verified"])
        self.assertIn("Kordlet has not verified", card["summary"])
        self.assertNotIn("head", card["completion"])
        self.assertEqual(self.c.store.all("jobs"), [])

    def test_cards_reject_move_edit_and_mode_change_even_idempotent_done(self):
        self.intake.refresh()
        card = self.cards()[0]
        self.assertEqual(card["available_transitions"], [])
        self.assertEqual(card["mutation_blocked"], EXTERNAL_REASON)
        for body in ({"title": "Hijack"}, {"autopilot": True}, {"assignee": {"harness": "claude"}}):
            with self.assertRaisesRegex(ValueError, "original Agent Hub"):
                self.board.update_card(card["id"], body)
        for lane in ("plan", "implement", "done", "backlog"):
            with self.assertRaisesRegex(Conflict, "original Agent Hub"):
                self.board.move_card(card["id"], {"lane": lane})
        self.advance(status="done", note="Completed elsewhere")
        with self.assertRaises(Conflict):
            self.board.move_card(card["id"], {"lane": "done"})

    def test_origin_dedup_survives_restart_and_unchanged_polls_do_not_add_events(self):
        self.intake.refresh()
        first = self.cards()[0]
        count = len(self.c.store.events())
        self.assertEqual(self.intake.refresh()["imported"], 0)
        self.assertEqual(len(self.c.store.events()), count)
        self.c.store.close()
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.intake = HubIntake(self.c)
        self.board = get_board(self.c)
        result = self.intake.refresh()
        self.assertEqual(result["imported"], 0)
        self.assertEqual(result["updated"], 0)
        self.assertEqual(self.cards()[0]["id"], first["id"])

    def test_stale_source_snapshot_cannot_move_card_backwards(self):
        self.intake.refresh()
        original_time = self.task["updated_at"]
        self.advance(note="Stage: review\nReviewing")
        newer = self.cards()[0]
        self.task.update(updated_at=original_time, note="Stage: plan\nStale view")
        self.write()
        self.intake.refresh()
        self.assertEqual(self.cards()[0], newer)

    def test_since_unknown_project_unmanaged_target_and_own_worker_tasks_are_excluded(self):
        old = copy.deepcopy(self.task); old.update(id="task-old", updated_at=(self.at - timedelta(days=1)).isoformat())
        unknown = copy.deepcopy(self.task); unknown.update(id="task-unknown", project="/not-enrolled")
        own = copy.deepcopy(self.task); own.update(id="task-own", owner="kordlet-worker")
        self.rows["tasks"].extend([old, unknown, own])
        self.rows["agents"].append({"id": "kordlet-worker", "tool": "swarmhub", "machine": "machine"})
        self.write()
        self.intake.refresh()
        self.assertEqual(len(self.cards()), 1)
        self.config["hub_intake"]["project_map"]["/original/source"] = "fixture"
        self.advance(note="Stage: implement\nShould not switch project")
        self.assertEqual(len(self.cards()), 1)
        self.assertEqual(self.cards()[0]["project"], "approved")

    def test_automatic_mapping_supports_unique_plain_name_windows_posix_and_canonical_repo(self):
        self.config["projects"]["approved"]["github_repo"] = "owner/Orbit"
        self.config["hub_intake"].update(project_map={}, auto_map_projects=True)
        for index, source in enumerate(("Orbit", "C:\\Users\\Person\\Development\\Orbit", "/home/user/code/Orbit/", "owner/Orbit")):
            with self.subTest(source=source):
                task = copy.deepcopy(self.task)
                task.update(id="task-auto-" + str(index), project=source)
                self.rows["tasks"] = [task]
                self.write()
                result = self.intake.refresh()
                self.assertEqual(result["imported"], 1)
        self.assertEqual(len(self.cards()), 4)
        self.assertTrue(all(card["project"] == "approved" for card in self.cards()))
        self.assertEqual(self.c.store.all("runs"), [])
        self.assertEqual(self.c.store.all("jobs"), [])

    def test_automatic_mapping_is_opt_in_ambiguous_names_skip_and_exact_map_wins(self):
        self.config["projects"]["approved"]["github_repo"] = "first/Orbit"
        self.config["projects"]["second"] = {"managed": True, "github_repo": "second/Orbit", "authorization": "Observe only"}
        self.config["hub_intake"].update(project_map={}, auto_map_projects=True)
        self.task["project"] = "/code/Orbit"
        self.write()
        result = self.intake.refresh()
        self.assertEqual(result["ambiguous"], 1)
        self.assertEqual(self.cards(), [])
        self.task["project"] = "first/Orbit"
        self.write()
        self.assertEqual(self.intake.refresh()["imported"], 1)
        # Explicit owner mapping wins over the otherwise ambiguous basename.
        self.task.update(id="task-explicit-map", project="/code/Orbit")
        self.config["hub_intake"]["project_map"] = {"/code/Orbit": "second"}
        self.write()
        self.assertEqual(self.intake.refresh()["imported"], 1)
        mapped = next(card for card in self.cards() if card["origin"]["task_id"] == "task-explicit-map")
        self.assertEqual(mapped["project"], "second")

    def test_automatic_mapping_never_matches_other_owner_repo_or_credential_url(self):
        self.config["projects"]["approved"]["github_repo"] = "owner/Orbit"
        self.config["hub_intake"].update(project_map={}, auto_map_projects=True)
        for source in ("other/Orbit", "https://github.com/owner/Orbit", "https://user:password@example.invalid/Orbit", "Unknown"):
            self.task["project"] = source
            self.write()
            result = self.intake.refresh()
            self.assertEqual(result["unmatched"], 1)
        self.assertEqual(self.cards(), [])

    def test_missing_agent_metadata_is_unknown_without_fabricating_harness_or_links(self):
        self.rows["agents"] = []
        self.write()
        self.intake.refresh()
        card = self.cards()[0]
        self.assertEqual(card["assignee"], {})
        self.assertIsNone(card["origin"]["tool"])
        self.assertIsNone(card["origin"]["thread_id"])
        self.assertNotIn("thread_url", card["origin"])
        self.assertEqual(card["origin"]["machine"], "original-machine")

    def test_credentials_control_sequences_and_untrusted_execution_fields_are_not_imported(self):
        self.task.update(note="Stage: implement\nBearer abcdefghijklmnop API_KEY=private-fixture-value\x00\x1b[31m",
                         authorization="private authorization never copied", autopilot=True,
                         external_plan={"tasks": [{"prompt": "Never execute"}]}, target_branch="main")
        self.agent["thread"] = "https://user:credential@example.invalid/path?token=sensitive"
        self.write()
        self.intake.refresh()
        serialized = json.dumps(self.cards())
        for value in ("abcdefghijklmnop", "private-fixture-value", "private authorization", "Never execute", "credential@example", "sensitive"):
            self.assertNotIn(value, serialized)
        self.assertFalse(self.cards()[0]["autopilot"])
        self.assertIsNone(self.cards()[0]["target_branch"])
        self.assertIsNone(self.cards()[0]["origin"]["thread_id"])

    def test_disabled_or_invalid_intake_does_not_start_a_read(self):
        for settings in ({"enabled": False}, {"enabled": True}, {**self.config["hub_intake"], "command": [sys.executable, str(self.cli), "transcripts"]}):
            self.config["hub_intake"] = settings
            with patch.object(self.intake, "_read", side_effect=AssertionError("must not touch the hub")):
                result = self.intake.poll()
            self.assertIn(result["availability"], {"disabled", "unavailable"})
        self.assertEqual(self.cards(), [])

    def test_unavailable_hub_preserves_cards_and_does_not_publish_raw_diagnostics(self):
        self.intake.refresh()
        first = self.cards()[0]
        self.cli.write_text("import sys\nprint('Bearer fixture-private-diagnostic',file=sys.stderr)\nraise SystemExit(3)\n")
        result = self.intake.refresh()
        self.assertEqual(result["availability"], "unavailable")
        self.assertEqual(result["reason"], "hub_unavailable")
        self.assertNotIn("fixture-private", json.dumps(result))
        self.assertEqual(self.cards()[0], first)
        self.assertIn("last_success_at", result)

    def test_poll_is_nonblocking_single_flight_and_never_holds_controller_lock_during_read(self):
        entered = threading.Event(); finish = threading.Event()
        original = self.intake._read
        def waits(settings, action):
            self.assertFalse(self.c.lock._is_owned())
            entered.set(); finish.wait(3)
            return original(settings, action)
        try:
            with patch.object(self.intake, "_read", side_effect=waits):
                start = time.monotonic()
                self.intake.poll()
                self.assertLess(time.monotonic() - start, .2)
                self.assertTrue(entered.wait(1))
                thread = self.intake.thread
                self.intake.next_poll = 0
                self.intake.poll()
                self.assertIs(self.intake.thread, thread)
                start = time.monotonic()
                self.c.snapshot()
                self.assertLess(time.monotonic() - start, .2)
                finish.set(); thread.join(5)
                self.assertFalse(thread.is_alive())
        finally:
            finish.set()
            if self.intake.thread:
                self.intake.thread.join(5)
        self.assertEqual(len(self.cards()), 1)

    def test_import_budget_eventually_admits_all_changed_tasks(self):
        self.config["hub_intake"]["max_tasks_per_poll"] = 1
        second = copy.deepcopy(self.task); second["id"] = "task-approved-2"
        self.rows["tasks"].append(second)
        self.write()
        self.assertEqual(self.intake.refresh()["imported"], 1)
        self.assertEqual(self.intake.refresh()["imported"], 1)
        self.assertEqual(len(self.cards()), 2)
        self.assertEqual(self.intake.refresh()["imported"], 0)


if __name__ == "__main__":
    unittest.main()
