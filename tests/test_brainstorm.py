"""Brainstorming cannot execute its plan before an explicit owner commit."""
from copy import deepcopy
import tempfile
import unittest

from swarmhub.brainstorm import get_brainstorms, validate_plan
from swarmhub.board import get_board
from swarmhub.controller import Controller, Conflict


class NeverRouter:
    def choose(self, *args): raise AssertionError("The selected main brain must dispatch without swarm routing")


class BrainstormTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {"authorization": "Only isolated brainstorm fixture", "parallel_steps": True,
            "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex", "completion_action": "verify",
            "test_commands": [["@python", "check.py"]], "max_repairs": 0}}}
        self.c = Controller(self.config, router=NeverRouter()); self.addCleanup(lambda: self.c.store.close())
        self.c.register_worker({"id": "worker", "machine": "fixture", "projects": ["demo"], "harnesses": ["codex", "claude"]}, "worker")
        self.m = get_brainstorms(self.c); self.board = get_board(self.c)
        self.owner = {"owner": True, "merge": False, "deploy": False}

    def create(self, **extra):
        return self.m.create({"project": "demo", "idea": "Build a small feature and its follow-up", "idempotency_key": "draft", **extra})

    def plan(self):
        return {"summary": "Two dependent feature cards", "tasks": [
            {"id": "first", "title": "First feature", "prompt": "Implement the first feature", "depends_on": [], "acceptance_criteria": ["The first behavior works"]},
            {"id": "second", "title": "Second feature", "prompt": "Extend the first feature", "depends_on": ["first"]}]}

    def finish(self, value):
        job = self.c.claim("worker")["job"]
        self.assertEqual(job["stage"], "brainstorm")
        self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": True, "summary": "Structured response", "session_id": "session-round-" + str(job["attempt"]),
            "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, "brainstorm": value}}})
        return self.m.get(job["brainstorm_id"])

    def ready(self, **extra):
        self.create(**extra)
        return self.finish({"summary": "A clear request needs no extra questions", "questions": [], "plan": self.plan()})

    def test_one_readonly_brain_and_no_work_until_explicit_owner_commit(self):
        draft = self.create(brain_harness="claude")
        self.assertFalse(draft["can_commit"])
        self.assertEqual(self.board.board()["cards"], [])
        self.assertEqual(self.board.board()["brainstorms"][0]["id"], draft["id"])
        self.assertEqual(len(self.c.store.all("runs")), 1)
        self.assertEqual(self.c.store.all("jobs")[0]["harness"], "claude")
        ready = self.finish({"summary": "Plan ready", "questions": [], "plan": self.plan()})
        self.assertTrue(ready["can_commit"])
        self.assertEqual(self.board.board()["cards"], [])
        with self.assertRaises(PermissionError):
            self.m.commit(ready["id"], {"revision": ready["revision"], "idempotency_key": "unauthorized"}, {"task": True})
        response = self.m.commit(ready["id"], {"revision": ready["revision"], "idempotency_key": "commit"}, self.owner)
        self.assertEqual(len(response["created_cards"]), 2)
        self.assertTrue(all(card["lane"] == "backlog" and not card["autopilot"] and card["run_id"] is None for card in response["created_cards"]))
        self.assertTrue(all(job["stage"] == "brainstorm" for job in self.c.store.all("jobs")))
        self.assertIn("Acceptance criteria", response["created_cards"][0]["description"])

    def test_questions_answers_and_editable_plan_are_versioned_before_commit(self):
        self.create()
        question = {"id": "audience", "prompt": "Who is it for?", "type": "single_choice", "required": True,
                    "options": [{"id": "team", "label": "Team"}, {"id": "public", "label": "Public"}]}
        draft = self.finish({"summary": "One material choice", "questions": [question], "plan": self.plan()})
        self.assertEqual(draft["status"], "needs_answers")
        with self.assertRaises(ValueError): self.m.commit(draft["id"], {"revision": draft["revision"], "idempotency_key": "early"}, self.owner)
        round_two = self.m.message(draft["id"], {"answers": {"audience": "team"}, "revision": draft["revision"], "idempotency_key": "answer"})
        self.assertEqual(round_two["brain_run_id"], draft["brain_run_id"])
        self.assertFalse(round_two["can_commit"])
        done = self.finish({"summary": "Plan adapted to the team", "questions": [], "plan": self.plan()})
        self.assertEqual(done["answers"], {"audience": "team"})
        self.assertTrue(done["can_commit"])
        edited = deepcopy(done["plan"]); edited["tasks"][0]["title"] = "Owner edited feature"
        saved = self.m.update(done["id"], {"plan": edited, "revision": done["revision"], "idempotency_key": "edit"})
        self.assertEqual(saved["plan"]["tasks"][0]["title"], "Owner edited feature")
        with self.assertRaises(Conflict): self.m.update(saved["id"], {"plan": edited, "revision": done["revision"], "idempotency_key": "stale"})

    def test_atomic_commit_and_idempotency_survive_restart_without_creating_jobs(self):
        draft = self.ready(); body = {"revision": draft["revision"], "idempotency_key": "commit"}
        first = self.m.commit(draft["id"], body, self.owner)
        self.c.store.close(); self.c = Controller(self.config, router=NeverRouter()); self.m = get_brainstorms(self.c)
        self.assertEqual(self.m.commit(draft["id"], body, self.owner), first)
        self.assertEqual(len(get_board(self.c).board()["cards"]), 2)
        self.assertEqual(len(self.c.store.all("jobs")), 1)
        with self.assertRaises(Conflict): self.m.commit(draft["id"], {"revision": draft["revision"], "idempotency_key": "another"}, self.owner)

    def test_required_question_cannot_be_deleted_or_reinterpreted_by_main_brain(self):
        self.create()
        question = {"id": "scope", "prompt": "Which behavior?", "type": "text", "required": True}
        draft = self.finish({"summary": "Clarify scope", "questions": [question], "plan": self.plan()})
        draft = self.m.message(draft["id"], {"text": "Please refine the plan", "revision": draft["revision"], "idempotency_key": "refine"})
        draft = self.finish({"summary": "Refined", "questions": [], "plan": self.plan()})
        self.assertFalse(draft["can_commit"])
        self.assertEqual(draft["questions"][0]["id"], "scope")

    def test_invalid_model_plan_fails_closed_without_receipt_rollback_or_code_repair(self):
        self.create(); invalid = self.plan(); invalid["tasks"][0]["depends_on"] = ["second"]
        draft = self.finish({"summary": "Bad cyclic plan", "questions": [], "plan": invalid})
        self.assertEqual(draft["status"], "blocked")
        self.assertFalse(draft["can_commit"])
        self.assertEqual(len(self.c.store.all("jobs")), 1)
        self.assertEqual(self.c.store.all("jobs")[0]["status"], "failed")

    def test_dependent_manual_and_auto_cards_cannot_start_ahead_of_prerequisites(self):
        draft = self.ready(autopilot=True)
        response = self.m.commit(draft["id"], {"revision": draft["revision"], "idempotency_key": "commit"}, self.owner)
        first, second = response["created_cards"]
        self.assertEqual(second["status"], "waiting_dependencies")
        self.assertEqual(second["depends_on_cards"], [first["id"]])
        with self.assertRaises(Conflict): self.board.move_card(second["id"], {"lane": "plan"})
        self.board.tick()
        self.assertIsNotNone(self.board.card(first["id"])["run_id"])
        self.assertIsNone(self.board.card(second["id"])["run_id"])

    def test_settings_only_save_and_plan_schema_preserve_manual_defaults(self):
        self.create(); draft = self.finish({"summary": "Need a plan", "questions": [], "plan": None})
        saved = self.m.update(draft["id"], {"autopilot": True, "revision": draft["revision"], "idempotency_key": "mode"})
        self.assertTrue(saved["autopilot"]); self.assertFalse(saved["can_commit"])
        with self.assertRaises(ValueError): validate_plan({"summary": "x", "tasks": []}, "codex")
        unsafe = self.plan(); unsafe["tasks"][0]["command"] = ["execute"]
        with self.assertRaises(ValueError): validate_plan(unsafe, "codex")


if __name__ == "__main__": unittest.main()
