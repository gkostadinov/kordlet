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
            "demo": {"authorization": "fixture", "parallel_steps": True, "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex",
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

    def started_parallel_card(self, names):
        for worker, machine in (("x", "mac"), ("y", "linux")):
            self.c.register_worker({"id": worker, "machine": machine, "projects": ["demo"], "harnesses": ["claude"]}, worker)
        card = self.board.create_card({"project": "demo", "description": "Add exports", "autopilot": True, "start_immediately": True})
        plan = self.c.claim("w")["job"]
        self.complete(plan, True, json.dumps({"summary": "Exports", "tasks": [
            {"id": name, "title": name, "prompt": "Implement " + name, "harness": "claude", "depends_on": []} for name in names]}))
        return card

    def finish_as(self, job, ok, summary, **data):
        return self.c.complete(job["worker_id"], {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": ok, "summary": summary, "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, **data}}})

    def test_usage_limit_names_the_agent_and_reset_time(self):
        card, job = self.started_card()
        self.complete(job, False, "Agent failed (provider): You've hit your session limit · resets 4:50am (Europe/Sofia)",
                      failure={"category": "provider", "message": "You've hit your session limit · resets 4:50am (Europe/Sofia)"})
        attention = self.board.card(card["id"])["attention"]
        self.assertEqual(attention["title"], "Codex hit its usage limit")
        self.assertIn("resets 4:50am (Europe/Sofia)", attention["explanation"])
        self.assertIn("Nothing is wrong with the code", attention["explanation"])
        self.assertTrue(next(a for a in attention["actions"] if a["id"] == "retry")["primary"])
        self.assertFalse(next(a for a in attention["actions"] if a["id"] == "restart").get("primary"))

    def test_full_disk_during_review_is_not_reported_as_review_findings(self):
        card, job = self.started_card()
        self.complete(job, True, "Implemented")
        test = self.c.claim("w")["job"]
        self.complete(test, True, "passed", commands=[{"argv": ["true"], "returncode": 0}])
        review = self.c.claim("w")["job"]
        self.complete(review, False, "This machine is out of disk space: fatal: cannot create directory at 'x': No space left on device",
                      failure={"category": "runtime", "reason": "disk_full"})
        attention = self.board.card(card["id"])["attention"]
        self.assertEqual(attention["title"], "win ran out of disk space")
        self.assertNotIn("asked for changes", attention["explanation"])
        ids = [a["id"] for a in attention["actions"]]
        self.assertNotIn("repair", ids)
        self.assertIn("open-machines", ids)
        self.assertEqual(ids[0], "retry")

    def test_an_unreadable_review_verdict_is_not_reported_as_findings(self):
        card, job = self.started_card()
        self.complete(job, True, "Implemented")
        test = self.c.claim("w")["job"]
        self.complete(test, True, "passed", commands=[{"argv": ["true"], "returncode": 0}])
        review = self.c.claim("w")["job"]
        self.complete(review, False, "Invalid worker evidence: Expected a JSON object from the agent")
        attention = self.board.card(card["id"])["attention"]
        self.assertEqual(attention["title"], "Couldn't read the review's verdict")
        self.assertNotIn("asked for changes", attention["explanation"])
        ids = [a["id"] for a in attention["actions"]]
        self.assertNotIn("repair", ids)
        self.assertEqual(ids[0], "retry")

    def test_several_stopped_steps_are_listed_and_retried_together(self):
        card = self.started_parallel_card(["one", "two", "three"])
        first, second = self.c.claim("w")["job"], self.c.claim("x")["job"]
        self.finish_as(first, True, "Implemented")
        third = next(job for job in (self.c.claim(worker)["job"] for worker in ("w", "y")) if job)
        for job in (second, third):
            self.finish_as(job, False, "Agent failed (provider): You've hit your session limit · resets 4:50am",
                           failure={"category": "quota", "message": "You've hit your session limit · resets 4:50am"})
        attention = self.board.card(card["id"])["attention"]
        self.assertEqual(attention["title"], "Claude hit its usage limit")
        self.assertTrue(attention["explanation"].startswith("2 of 3 implementation steps stopped. 1 finished and is kept."), attention["explanation"])
        self.assertEqual(sorted(item["step"] for item in attention["causes"]), ["three", "two"])
        self.assertIn(("two", "mac"), [(item["step"], item["machine"]) for item in attention["causes"]])
        retry = next(a for a in attention["actions"] if a["id"] == "retry")
        self.assertEqual(retry["label"], "Retry 2 stopped steps")
        response = self.c.retry(first["run_id"], {**retry["body"], "idempotency_key": "retry-both"})
        self.assertEqual(sorted(response["resumed_jobs"]), sorted([second["id"], third["id"]]))
        claimed = {(self.c.claim(worker)["job"] or {}).get("id") for worker in ("w", "x", "y")}
        self.assertLessEqual({second["id"], third["id"]}, claimed)
        self.assertEqual(self.c.store.get("jobs", first["id"])["status"], "succeeded")  # finished work is kept

    def test_one_stopped_step_beside_running_ones_says_what_happens_next(self):
        # The 2026-10-28 Orbit card: one step cut off, siblings still running, recovery out of machines.
        card = self.started_parallel_card(["clip", "wire", "engine", "docs"])
        clip, wire = self.c.claim("w")["job"], self.c.claim("x")["job"]
        self.c.complete("w", {"job_id": clip["id"], "lease_token": clip["lease_token"], "result": {
            "ok": False, "error": "output_limit", "summary": "I'll inspect the current tests, then send the parent exact test cases.",
            "data": {"duration_s": 72.8, "git": {"base_commit": "a" * 40, "head": "a" * 40}}}})
        with self.c.store.transaction():
            run = self.c.store.get("runs", clip["run_id"])
            if run["status"] not in {"blocked", "failed"}:  # recovery gave up waiting for a free machine
                run.update(status="blocked", recovery={"reason_code": "recovery_target_unavailable", "job_id": clip["id"],
                                                       "summary": "No authorized worker became available for recovery"})
                self.c.store.put("runs", run)
            stored = self.c.store.get("jobs", clip["id"])
            stored["status"] = "blocked"
            self.c.store.put("jobs", stored)
        attention = self.board.card(card["id"])["attention"]
        self.assertEqual(attention["title"], "Claude was cut off on win")
        self.assertTrue(attention["explanation"].startswith("“clip” stopped. The worker on win stopped Claude after 73 s"), attention["explanation"])
        self.assertNotIn("send the parent", attention["explanation"])  # the agent's last words are not the cause
        self.assertIn("1 other step is still running", attention["explanation"])
        self.assertIn("2 steps haven't started yet and start when you retry", attention["explanation"])
        self.assertEqual(attention["progress"], {"total": 4, "stopped": 1, "finished": 0, "running": 1, "waiting": 2})
        retry = next(a for a in attention["actions"] if a["id"] == "retry")
        self.assertEqual((retry["label"], retry.get("primary")), ("Retry this step", True))
        self.assertFalse(next(a for a in attention["actions"] if a["id"] == "restart").get("primary"))
        self.assertIn("clip: output_limit (win, claude, attempt 1)", attention["detail"])
        self.c.retry(clip["run_id"], {**retry["body"], "idempotency_key": "retry-clip"})
        self.finish_as(wire, True, "Implemented")  # the step that kept running still counts
        self.assertEqual(self.c.store.get("jobs", wire["id"])["status"], "succeeded")

    def test_review_rejection_offers_a_repair_round_with_instructions(self):
        card, job = self.started_card()
        self.complete(job, True, "Implemented")
        test = self.c.claim("w")["job"]
        self.complete(test, True, "passed", commands=[{"argv": ["true"], "returncode": 0}])
        review = self.c.claim("w")["job"]
        self.assertIn("[P2]/[P3] findings (rare edge cases", review["prompt"])  # what blocks approval is stated
        self.assertNotIn("Earlier reviews", review["prompt"])
        self.complete(review, True, json.dumps({"approved": False, "summary": "Reviewed exact tested head " + "a" * 40 + ". The export ignores filters."}))
        attention = self.board.card(card["id"])["attention"]
        self.assertIn("The export ignores filters.", attention["explanation"])
        self.assertNotIn("Reviewed exact", attention["explanation"])
        repair = next(a for a in attention["actions"] if a["id"] == "repair")
        self.assertEqual(repair["path"], "/api/v1/runs/" + review["run_id"] + "/repair")
        self.assertEqual(repair["input"]["name"], "instructions")
        # Running the same review again would only repeat its findings (2026-10-29 the card suggested exactly that).
        self.assertEqual([a["id"] for a in attention["actions"] if a.get("primary")], ["repair"])
        run = self.c.store.get("runs", review["run_id"]); run["cycle"] = 1; self.c.store.put("runs", run)
        brief = self.c._review_brief(run)
        self.assertIn("This is repair round 1", brief)
        self.assertIn("- Round 1: Reviewed exact tested head " + "a" * 40 + ". The export ignores filters.", brief)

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
