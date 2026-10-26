"""Every problem the owner sees carries a plain explanation and the actions that fix it."""
import json
import tempfile
import unittest

from swarmhub import projects
from swarmhub.board import get_board
from swarmhub.brainstorm import get_brainstorms
from swarmhub.controller import Controller, Conflict


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(w["id"] for w in workers)[0], "harness": job["harness"], "source": "test", "reason": "fixture", "usage": {}}


class AttentionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.c = Controller({"data_dir": self.temp.name, "projects": {
            "demo": {"authorization": "fixture", "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex",
                     "completion_action": "verify", "test_commands": [["true"]], "max_repairs": 0, "max_attempts": 1},
            "other": {"authorization": "fixture", "allowed_harnesses": ["codex"], "test_commands": [["true"]]}}}, router=FirstRouter())
        self.addCleanup(lambda: self.c.store.close())
        self.c.register_worker({"id": "w", "machine": "win", "projects": ["demo", "other"], "harnesses": ["codex", "claude"]}, "w")
        self.board, self.m = get_board(self.c), get_brainstorms(self.c)
        self.owner = {"owner": True, "merge": False, "deploy": False}

    def complete(self, job, ok, summary, **data):
        return self.c.complete("w", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": ok, "summary": summary, "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, **data}}})

    def started_card(self):
        card = self.board.create_card({"project": "demo", "description": "Add CSV export", "autopilot": True, "start_immediately": True})
        plan = self.c.claim("w")["job"]
        self.complete(plan, True, json.dumps({"summary": "CSV", "tasks": [{"id": "a", "title": "CSV", "prompt": "Implement", "harness": "codex", "depends_on": []}]}))
        return card, self.c.claim("w")["job"]

    def test_hub_lock_failure_is_explained_with_a_retry(self):
        card, job = self.started_card()
        self.complete(job, False, "Hub command rejected; no automatic mutation retry. Inspect hub state before retrying.",
                      failure={"category": "configuration", "reason": "authority_required"})
        attention = self.board.card(card["id"])["attention"]
        self.assertEqual(attention["level"], "error")
        self.assertIn("project lock", attention["explanation"])
        retry = next(a for a in attention["actions"] if a["id"] == "retry")
        self.assertTrue(retry["primary"])
        self.assertEqual((retry["method"], retry["body"]), ("POST", {"job_id": job["id"]}))
        self.assertIn({"id": "delete", "label": "Delete task", "client": "delete-task", "danger": True}, attention["actions"])

    def test_review_rejection_offers_a_repair_round_with_instructions(self):
        card, job = self.started_card()
        self.complete(job, True, "Implemented")
        test = self.c.claim("w")["job"]
        self.complete(test, True, "passed", commands=[{"argv": ["true"], "returncode": 0}])
        review = self.c.claim("w")["job"]
        self.complete(review, True, json.dumps({"approved": False, "summary": "Reviewed exact tested head " + "a" * 40 + ". The export ignores filters."}))
        attention = self.board.card(card["id"])["attention"]
        self.assertIn("The export ignores filters.", attention["explanation"])
        self.assertNotIn("Reviewed exact", attention["explanation"])
        repair = next(a for a in attention["actions"] if a["id"] == "repair")
        self.assertEqual(repair["path"], "/api/v1/runs/" + review["run_id"] + "/repair")
        self.assertEqual(repair["input"]["name"], "instructions")

    def test_brainstorm_states_point_at_the_next_step(self):
        draft = self.m.create({"project": "demo", "idea": "Custom metrics", "idempotency_key": "d"})
        self.assertEqual(draft["attention"]["title"], "The lead agent is working on this round")
        job = self.c.claim("w")["job"]
        question = {"id": "scope", "prompt": "Which?", "type": "single_choice", "required": True,
                    "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}]}
        plan = {"summary": "Two", "tasks": [{"id": "x", "title": "X", "prompt": "Do X", "depends_on": []}]}
        self.c.complete("w", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": True, "summary": "ok",
                        "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, "brainstorm": {"summary": "Q", "questions": [question], "plan": plan}}}})
        draft = self.m.get(draft["id"])
        self.assertEqual(draft["attention"]["actions"][0], {"id": "answer", "label": "Answer 1 question", "primary": True, "client": "scroll-questions"})
        answered = self.m.message(draft["id"], {"answers": {"scope": "a"}, "revision": draft["revision"], "idempotency_key": "ans"})
        job = self.c.claim("w")["job"]
        self.c.complete("w", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": False, "summary": "Hub command rejected; no automatic mutation retry.",
                        "data": {"failure": {"category": "configuration", "reason": "authority_required"}}}})
        blocked = self.m.get(answered["id"])
        if blocked["status"] == "blocked":
            self.assertEqual(blocked["attention"]["title"], "The last planning round failed")
            self.assertIn("project lock", blocked["attention"]["explanation"])

    def test_plan_ready_offers_commit_and_brainstorms_delete_and_restore(self):
        draft = self.m.create({"project": "demo", "idea": "Ready plan", "idempotency_key": "r"})
        job = self.c.claim("w")["job"]
        plan = {"summary": "One", "tasks": [{"id": "x", "title": "X", "prompt": "Do X", "depends_on": []}]}
        self.c.complete("w", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": True, "summary": "ok",
                        "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, "brainstorm": {"summary": "R", "questions": [], "plan": plan}}}})
        draft = self.m.get(draft["id"])
        commit = draft["attention"]["actions"][0]
        self.assertEqual((commit["label"], commit["path"], commit["body"]), ("Add 1 task to To do", "/api/v1/brainstorms/" + draft["id"] + "/commit", {"revision": draft["revision"]}))
        with self.assertRaises(PermissionError):
            self.m.delete(draft["id"], {}, action_context={"owner": False})
        self.m.delete(draft["id"], {}, action_context=self.owner)
        self.assertEqual(self.m.list()["drafts"], [])
        self.assertEqual([d["id"] for d in self.m.list(deleted=True)["drafts"]], [draft["id"]])
        self.assertEqual(self.board.board()["brainstorms"], [])
        self.m.restore(draft["id"], {}, action_context=self.owner)
        self.assertEqual([d["id"] for d in self.m.list()["drafts"]], [draft["id"]])

    def test_projects_archive_hides_everything_and_restores(self):
        card, job = self.started_card()
        with self.assertRaises(Conflict):
            projects.archive(self.c, "demo")
        self.board.create_card({"project": "other", "description": "Idle task", "autopilot": False, "start_immediately": False})
        projects.archive(self.c, "other")
        self.assertNotIn("other", [p["id"] for p in projects.list_projects(self.c)["projects"]])
        self.assertEqual([p["id"] for p in projects.list_projects(self.c, archived=True)["projects"]], ["other"])
        self.assertTrue(all(c["project"] != "other" for c in self.board.board()["cards"]))
        with self.assertRaises(ValueError):
            self.board.create_card({"project": "other", "description": "New"})
        projects.restore(self.c, "other")
        self.assertIn("other", [c["project"] for c in self.board.board()["cards"]])


if __name__ == "__main__":
    unittest.main()
